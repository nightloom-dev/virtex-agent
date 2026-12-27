//! Нагрузка `postgres`: переводы между счетами, каждый — строкой журнала в той же транзакции. Номер строки берётся из
//! счётчика под его блокировкой, поэтому порядок журнала — порядок COMMIT. Изредка клиент читает сумму счетов; весь журнал
//! читает в конце отдельный читатель по новому соединению.

use std::io;
use std::os::unix::ffi::OsStringExt as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use lazarus_bench::history::{Op, Outcome};
use lazarus_bench::summary::{Client, Group, Refused};
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};
use tokio::time::{Instant, sleep, timeout};
use tokio_postgres::error::{Severity, SqlState};
use tokio_postgres::{Config, Error, NoTls, SimpleQueryMessage};

use crate::conn;
use crate::run::{self, CONNECT, DRAIN, History, Live, Signals, Waited};

const PASSWORD: &str = "LAZARUS_PG_PASSWORD";
/// Ключи истории: сумма счетов и список переводов.
const ACCOUNTS: &str = "accounts";
const JOURNAL: &str = "journal";
const BALANCE: i64 = 1000;
/// Каждая такая по счёту операция клиента читает сумму.
const TOTAL_EVERY: u64 = 10;
const TOTAL_SQL: &str = "SELECT coalesce(sum(balance), 0)::bigint FROM bench_accounts";
const JOURNAL_SQL: &str = "SELECT value FROM bench_journal ORDER BY n";

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    live: Live,
    #[arg(long)]
    user: String,
    #[arg(long)]
    database: String,
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(2..))]
    accounts: u32,
}

struct Session {
    pg: tokio_postgres::Client,
    /// Задача, ведущая соединение: кончается, когда оно больше не годится.
    link: JoinHandle<Result<(), Error>>,
}

/// Ошибка со всей цепочкой причин: сама по себе она говорит только `db error`.
fn why(e: Error) -> String {
    format!("{:#}", anyhow!(e))
}

/// Сервер отказал и соединение цело: операция точно не применена.
fn refused(e: &Error) -> bool {
    e.as_db_error().is_some_and(|d| d.parsed_severity() == Some(Severity::Error))
}

/// Почему кончилась задача, ведущая соединение: настоящая причина обрыва у неё, а не у команды.
fn death(link: Result<Result<(), Error>, JoinError>) -> String {
    match link {
        Ok(Err(e)) => why(e),
        _ => "the server closed the connection".into(),
    }
}

/// Первый столбец всех строк ответа, одним обменом с сервером.
async fn column(pg: &tokio_postgres::Client, sql: &str) -> Result<Vec<String>, Error> {
    let mut values = Vec::new();
    for message in pg.simple_query(sql).await? {
        if let SimpleQueryMessage::Row(row) = message {
            values.push(row.try_get(0)?.unwrap_or_default().to_owned());
        }
    }
    Ok(values)
}

async fn total(pg: &tokio_postgres::Client) -> Result<i64> {
    let sum = column(pg, TOTAL_SQL).await?;
    sum.first().and_then(|s| s.parse().ok()).context("cannot read the sum of the accounts")
}

/// Перевод одной транзакцией и одним обменом с сервером: блокировка счётчика не ждёт ответа клиента, и пропавший клиент
/// не держит остальных. Отказ до COMMIT кончает весь запрос, COMMIT тогда не выполняется.
async fn transfer(pg: &tokio_postgres::Client, value: &str, from: u32, to: u32, amount: u32) -> Result<(), Error> {
    // Сначала счётчик: его блокировка держится до COMMIT, и переводы не ждут счетов друг друга по кругу.
    let sql = format!(
        "BEGIN; \
         UPDATE bench_counter SET n = n + 1; \
         UPDATE bench_accounts SET balance = balance + CASE id WHEN {from} THEN -{amount} ELSE {amount} END \
         WHERE id IN ({from}, {to}); \
         INSERT INTO bench_journal SELECT n, '{value}' FROM bench_counter; \
         COMMIT"
    );
    let done = pg.batch_execute(&sql).await;
    if done.as_ref().is_err_and(refused) {
        pg.batch_execute("ROLLBACK").await?;
    }
    done
}

struct Load {
    args: Args,
    config: Config,
    history: History,
    refused: Mutex<Refused>,
}

impl Load {
    async fn open(&self, group: Group) -> io::Result<(Session, Option<String>)> {
        let (socket, capped_refused) = conn::socket(&self.args.live.to, group).await?;
        let (pg, connection) = self.config.connect_raw(socket, NoTls).await.map_err(|e| io::Error::other(why(e)))?;
        Ok((Session { pg, link: tokio::spawn(connection) }, capped_refused))
    }

    /// Заводит таблицы заново. Начальная сумма — в истории только после подтверждения.
    async fn fund(&self) -> Result<()> {
        let accounts = self.args.accounts;
        let (session, _) = self.open(Group::Plain).await?;
        let call = self.history.now();
        // Несколько команд одним запросом — одна транзакция.
        let sql = format!(
            "DROP TABLE IF EXISTS bench_accounts, bench_counter, bench_journal; \
             CREATE TABLE bench_accounts (id int PRIMARY KEY, balance bigint NOT NULL); \
             INSERT INTO bench_accounts SELECT g, {BALANCE} FROM generate_series(1, {accounts}) g; \
             CREATE TABLE bench_counter (n bigint NOT NULL); \
             INSERT INTO bench_counter VALUES (0); \
             CREATE TABLE bench_journal (n bigint PRIMARY KEY, value text NOT NULL)"
        );
        session.pg.batch_execute(&sql).await?;
        let sum = i64::from(accounts) * BALANCE;
        self.history.write(self.args.live.reader(), 0, Op::Fund(sum), ACCOUNTS, call, Outcome::Ok)?;
        Ok(())
    }

    /// Переводит и читает сумму, пока прогон идёт и соединение цело. `Err` — не записалась история.
    async fn client(&self, mut me: Client, mut session: Session, stop: watch::Receiver<bool>) -> io::Result<Client> {
        let accounts = self.args.accounts;
        let (mut number, mut transfers) = (0u64, 0u64);
        while !*stop.borrow() {
            number += 1;
            let write = !number.is_multiple_of(TOTAL_EVERY);
            let (key, op, outcome, broken, at) = if write {
                transfers += 1;
                let value = format!("c{}-{transfers}", me.client);
                let from = fastrand::u32(1..=accounts);
                let to = (from - 1 + fastrand::u32(1..accounts)) % accounts + 1;
                let command = transfer(&session.pg, &value, from, to, fastrand::u32(1..=10));
                let Waited { reply, at } = run::wait_reply(&self.history, &mut me, &stop, DRAIN, command).await;
                let (outcome, broken) = self.outcome(reply.map(|r| r.map_err(anyhow::Error::from)));
                (JOURNAL, Op::Append(value), outcome, broken, at)
            } else {
                let Waited { reply, at } =
                    run::wait_reply(&self.history, &mut me, &stop, DRAIN, total(&session.pg)).await;
                let sum = reply.as_ref().and_then(|r| r.as_ref().ok().copied()).unwrap_or_default();
                let (outcome, broken) = self.outcome(reply.map(|r| r.map(drop)));
                (ACCOUNTS, Op::Total(sum), outcome, broken, at)
            };
            let broken = match broken {
                Some(e) if e.downcast_ref().is_some_and(Error::is_closed) => Some(death((&mut session.link).await)),
                other => other.map(|e| format!("{e:#}")),
            };
            if self.history.done(&mut me, op, key, at, outcome, broken)? {
                break;
            }
            if self.args.live.pause_ms > 0 {
                let dead = run::pause(&mut session.link, &stop, self.args.live.pause_ms).await;
                if let Some(end) = dead {
                    self.history.close(&mut me, death(end))?;
                    break;
                }
            }
        }
        Ok(me)
    }

    /// Исход операции для истории и ошибка, после которой соединение больше не годится. `None` — ответа не дождались.
    fn outcome(&self, reply: Option<Result<()>>) -> (Outcome, Option<anyhow::Error>) {
        match reply {
            Some(Ok(())) => (Outcome::Ok, None),
            Some(Err(e)) if e.downcast_ref().is_some_and(refused) => {
                self.refused.lock().expect("server refusals").add(format!("{e:#}"));
                (Outcome::Fail, None)
            }
            Some(Err(e)) => (Outcome::Unknown, Some(e)),
            None => (Outcome::Unknown, None),
        }
    }

    /// Журнал и сумма по новому соединению. Таблиц нет — сервер вернулся без них: переводов и денег не осталось.
    async fn look(&self) -> Result<(Vec<String>, i64)> {
        let (session, _) = self.open(Group::Plain).await?;
        match column(&session.pg, JOURNAL_SQL).await {
            Err(e) if e.code() == Some(&SqlState::UNDEFINED_TABLE) => Ok((vec![], 0)),
            journal => Ok((journal?, total(&session.pg).await?)),
        }
    }

    /// Итоговая сверка: отдельный читатель, а не переподключение клиентов нагрузки. Возвращает, сколько ключей из двух
    /// прочитать не вышло.
    async fn read_back(&self) -> io::Result<usize> {
        let wait = Duration::from_secs(self.args.live.verify_s);
        let deadline = Instant::now() + wait;
        let (reader, mut number) = (self.args.live.reader(), 0);
        while Instant::now() < deadline {
            number += 1;
            let call = self.history.now();
            // Ошибка — сервер ещё не готов или снова пропал.
            if let Ok(Ok((journal, sum))) = timeout(wait, self.look()).await {
                self.history.write(reader, number, Op::List(journal), JOURNAL, call, Outcome::Ok)?;
                self.history.write(reader, number, Op::Total(sum), ACCOUNTS, call, Outcome::Ok)?;
                return Ok(0);
            }
            sleep(Duration::from_millis(100)).await;
        }
        Ok(2)
    }
}

pub async fn run(args: Args) -> Result<()> {
    // Байтами: ошибка о пароле не в UTF-8 напечатала бы его.
    let password = std::env::var_os(PASSWORD)
        .with_context(|| format!("the password is taken from the environment variable {PASSWORD}"))?;
    let mut config = Config::new();
    config.user(&args.user).dbname(&args.database).password(password.into_vec());
    let mut signals = Signals::new()?;
    let history = History::create(&args.live.history)?;
    let load = Arc::new(Load { args, config, history, refused: Mutex::default() });
    let Some(funded) = signals.unless(timeout(CONNECT, load.fund())).await else {
        return run::print(run::summary(vec![], 0.0), 2, &load.refused);
    };
    funded.context("the tables were not created in time")?.context("cannot create the tables")?;

    let (summary, ran) = run::launch(
        &load.history,
        &load.args.live,
        signals,
        async |group| load.open(group).await,
        |me, session, stop| {
            let load = load.clone();
            async move { load.client(me, session, stop).await }
        },
    )
    .await?;
    // Прерванному до первого клиента сверять нечего, а молчащий сервер держал бы нас весь `--verify-s`.
    let unread = if ran { load.read_back().await.context("final check")? } else { 2 };
    run::print(summary, unread, &load.refused)
}

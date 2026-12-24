//! Нагрузка `postgres`: переводы между счетами, каждый — строкой журнала в той же транзакции. Номер строки берётся из
//! счётчика под его блокировкой, поэтому порядок журнала — порядок COMMIT. Изредка клиент читает сумму счетов; весь журнал
//! читает в конце отдельный читатель по новому соединению.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use lazarus_bench::history::{Op, Outcome};
use lazarus_bench::summary::{Client, Group, Refused};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};
use tokio_postgres::error::Severity;
use tokio_postgres::{Config, Error, NoTls, SimpleQueryMessage};

use crate::conn;
use crate::run::{self, CONNECT, History, Live, Signals, Waited};

const PASSWORD: &str = "LAZARUS_PG_PASSWORD";
/// Ключи истории: сумма счетов и список переводов.
const ACCOUNTS: &str = "accounts";
const JOURNAL: &str = "journal";
const BALANCE: i64 = 1000;
/// Каждая такая по счёту операция клиента читает сумму.
const TOTAL_EVERY: u64 = 10;
const TOTAL_SQL: &str = "SELECT sum(balance)::bigint FROM bench_accounts";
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
    sum.first().and_then(|s| s.parse().ok()).context("сумма счетов не прочитана")
}

/// Перевод одной транзакцией. COMMIT идёт отдельным обменом: до него сервер ещё может отказать.
async fn transfer(pg: &tokio_postgres::Client, value: &str, from: u32, to: u32, amount: u32) -> Result<(), Error> {
    // Сначала счётчик: его блокировка держится до COMMIT, и переводы не ждут счетов друг друга по кругу.
    let body = format!(
        "BEGIN; \
         UPDATE bench_counter SET n = n + 1; \
         UPDATE bench_accounts SET balance = balance + CASE id WHEN {from} THEN -{amount} ELSE {amount} END \
         WHERE id IN ({from}, {to}); \
         INSERT INTO bench_journal SELECT n, '{value}' FROM bench_counter"
    );
    let done = match pg.batch_execute(&body).await {
        Ok(()) => pg.batch_execute("COMMIT").await,
        failed => failed,
    };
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
            let (key, op, outcome, broken, waited, call) = if write {
                transfers += 1;
                let value = format!("c{}-{transfers}", me.client);
                let from = fastrand::u32(1..=accounts);
                let to = (from - 1 + fastrand::u32(1..accounts)) % accounts + 1;
                let command = transfer(&session.pg, &value, from, to, fastrand::u32(1..=10));
                let Waited { reply, call_us, took_us } = run::wait_reply(&self.history, &mut me, &stop, command).await;
                let (outcome, broken) = self.outcome(reply.map(|r| r.map_err(anyhow::Error::from)));
                (JOURNAL, Op::Append(value), outcome, broken, took_us, call_us)
            } else {
                let Waited { reply, call_us, took_us } =
                    run::wait_reply(&self.history, &mut me, &stop, total(&session.pg)).await;
                let sum = reply.as_ref().and_then(|r| r.as_ref().ok().copied()).unwrap_or_default();
                let (outcome, broken) = self.outcome(reply.map(|r| r.map(drop)));
                (ACCOUNTS, Op::Total(sum), outcome, broken, took_us, call_us)
            };
            self.history.write(me.client, 1, op, key, call, outcome)?;
            if outcome == Outcome::Ok {
                me.acked += u64::from(write);
                me.latencies.push(waited);
            }
            if let Some(why) = broken {
                self.history.close(&mut me, why)?;
                break;
            }
            if outcome == Outcome::Unknown {
                break;
            }
            if self.args.live.pause_ms > 0 {
                let dead = run::pause(&mut session.link, &stop, self.args.live.pause_ms).await;
                if let Some(end) = dead {
                    let text = match end {
                        Ok(Err(e)) => why(e),
                        _ => "сервер закрыл соединение".into(),
                    };
                    self.history.close(&mut me, text)?;
                    break;
                }
            }
        }
        Ok(me)
    }

    /// Исход операции для истории и почему соединение больше не годится. `None` — ответа не дождались.
    fn outcome(&self, reply: Option<Result<()>>) -> (Outcome, Option<String>) {
        match reply {
            Some(Ok(())) => (Outcome::Ok, None),
            Some(Err(e)) if e.downcast_ref().is_some_and(refused) => {
                self.refused.lock().expect("отказы сервера").add(format!("{e:#}"));
                (Outcome::Fail, None)
            }
            Some(Err(e)) => (Outcome::Unknown, Some(format!("{e:#}"))),
            None => (Outcome::Unknown, None),
        }
    }

    /// Журнал и сумма по новому соединению.
    async fn look(&self) -> Result<(Vec<String>, i64)> {
        let (session, _) = self.open(Group::Plain).await?;
        Ok((column(&session.pg, JOURNAL_SQL).await?, total(&session.pg).await?))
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
    let password = std::env::var(PASSWORD).with_context(|| format!("пароль берётся из окружения {PASSWORD}"))?;
    let mut config = Config::new();
    config.user(&args.user).dbname(&args.database).password(password);
    let signals = Signals::new()?;
    let history = History::create(&args.live.history)?;
    let load = Arc::new(Load { args, config, history, refused: Mutex::default() });
    timeout(CONNECT, load.fund()).await.context("таблицы не заведены в срок")?.context("таблицы не заведены")?;

    let mut summary = run::launch(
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
    summary.unread = load.read_back().await.context("итоговая сверка")?;
    summary.refused = std::mem::take(&mut *load.refused.lock().expect("отказы сервера"));
    println!("{}", serde_json::to_string(&summary)?);
    Ok(())
}

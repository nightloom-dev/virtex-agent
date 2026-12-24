//! Нагрузка `redis`: у каждого клиента своё соединение и свои ключи, каждая запись — в новый ключ, поэтому потерянное
//! ничем не перезаписано. В конце все ключи читаются по отдельному новому соединению.

use std::fs::File;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use lazarus_bench::history::{Op, Outcome, Record};
use serde::Serialize;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};

use crate::conn::{Conn, Group, Reply};

/// Сколько по концу ждём ответа на уже посланное.
const DRAIN: Duration = Duration::from_secs(5);
const CONNECT: Duration = Duration::from_secs(10);
const READ_BATCH: usize = 500;

#[derive(clap::Args)]
pub struct Args {
    /// Адрес Redis, ХОСТ:ПОРТ.
    #[arg(long)]
    to: String,
    /// Файл истории, перезаписывается.
    #[arg(long)]
    history: PathBuf,
    /// Клиенты с keepalive: половина plain, половина capped.
    #[arg(long, default_value_t = 4)]
    clients: u32,
    /// Ещё столько клиентов без keepalive.
    #[arg(long, default_value_t = 0)]
    no_keepalive: u32,
    #[arg(long, default_value_t = 100)]
    value_bytes: usize,
    /// Пауза клиента между записями.
    #[arg(long, default_value_t = 0)]
    pause_ms: u64,
    /// Без него — до SIGTERM или SIGINT.
    #[arg(long)]
    seconds: Option<u64>,
    /// Сколько итоговая сверка ждёт сервер, не продвигаясь.
    #[arg(long, default_value_t = 10)]
    verify_s: u64,
}

/// История на диске: строка записана до того, как операция попала в сводку и клиент послал следующую.
struct History {
    file: Mutex<File>,
    start: Instant,
    start_us: i64,
}

impl History {
    /// Unix-микросекунды по монотонным часам: перевод системных часов посреди прогона историю не ломает.
    fn now(&self) -> i64 {
        self.start_us + self.start.elapsed().as_micros() as i64
    }

    fn write(&self, client: u32, conn: u32, op: Op, key: &str, call_us: i64, outcome: Outcome) -> io::Result<()> {
        let return_us = (outcome != Outcome::Unknown).then(|| self.now());
        let record = Record { client, conn, op, key: key.into(), call_us, return_us, outcome };
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        self.file.lock().expect("история").write_all(&line)
    }
}

#[derive(Serialize)]
struct Closed {
    at_us: i64,
    why: String,
}

#[derive(Serialize)]
struct Client {
    client: u32,
    group: Group,
    /// Подтверждённые записи.
    acked: u64,
    closed: Option<Closed>,
    /// Самое долгое ожидание ответа, в том числе не дождавшееся.
    longest_us: i64,
    #[serde(skip)]
    latencies: Vec<i64>,
    #[serde(skip)]
    keys: Vec<String>,
}

#[derive(Serialize)]
struct Summary {
    clients: Vec<Client>,
    acked: u64,
    seconds: f64,
    /// Подтверждённые операции, записи и чтения, в секунду.
    rps: f64,
    p50_us: Option<i64>,
    p95_us: Option<i64>,
    p99_us: Option<i64>,
    /// Ядро не приняло предел паузы: группа `capped` шла без него.
    capped_refused: Option<String>,
    /// Ключи, которые итоговая сверка не прочитала.
    unread: usize,
}

/// Что пишется в ключ: сам ключ (он же значение в истории) и набивка до `bytes`.
fn payload(key: &str, bytes: usize) -> Vec<u8> {
    let mut value = format!("{key}:").into_bytes();
    value.resize(bytes.max(value.len()), b'x');
    value
}

/// Прочитанное для истории: целое значение сворачивается в ключ, любое другое пишется как есть.
fn seen(key: &str, bytes: usize, data: Option<Vec<u8>>) -> Op {
    Op::Read(data.map(|d| if d == payload(key, bytes) { key.into() } else { String::from_utf8_lossy(&d).into() }))
}

/// Ждёт конца прогона и ещё `grace`.
async fn stopped(mut stop: watch::Receiver<bool>, grace: Duration) {
    // Ошибка — отправителя нет: прогон тоже кончен.
    let _ = stop.wait_for(|s| *s).await;
    sleep(grace).await;
}

struct Load {
    args: Args,
    history: History,
}

impl Load {
    /// Обрыв — событие в истории и в сводке.
    fn close(&self, me: &mut Client, why: String) -> io::Result<()> {
        let at_us = self.history.now();
        self.history.write(me.client, 1, Op::Closed(why.clone()), "", at_us, Outcome::Ok)?;
        me.closed = Some(Closed { at_us, why });
        Ok(())
    }

    /// Пишет и читает, пока прогон идёт и соединение цело. `Err` — не записалась история.
    async fn client(&self, mut me: Client, mut conn: Conn, stop: watch::Receiver<bool>) -> io::Result<Client> {
        let grace = if me.group == Group::NoKeepalive { Duration::ZERO } else { DRAIN };
        let bytes = self.args.value_bytes;
        let mut write = true;
        while !*stop.borrow() {
            let key = if write {
                format!("b{:x}:{}:{}", self.history.start_us, me.client, me.keys.len())
            } else {
                me.keys[fastrand::usize(..me.keys.len())].clone()
            };
            let value = payload(&key, bytes);
            let command: &[&[u8]] = if write { &[b"SET", key.as_bytes(), &value] } else { &[b"GET", key.as_bytes()] };
            let call = self.history.now();
            let reply = tokio::select! {
                reply = conn.call(command) => Some(reply),
                () = stopped(stop.clone(), grace) => None,
            };
            let waited = self.history.now() - call;
            me.longest_us = me.longest_us.max(waited);
            let (op, outcome, broken) = match reply {
                Some(Ok(Reply::Status)) if write => (Op::Write(key.clone()), Outcome::Ok, None),
                Some(Ok(Reply::Bulk(data))) if !write => (seen(&key, bytes, data), Outcome::Ok, None),
                other => {
                    let op = if write { Op::Write(key.clone()) } else { Op::Read(None) };
                    match other {
                        Some(Ok(Reply::Error(_))) => (op, Outcome::Fail, None),
                        Some(Ok(reply)) => (op, Outcome::Unknown, Some(format!("неожиданный ответ {reply:?}"))),
                        Some(Err(e)) => (op, Outcome::Unknown, Some(e.to_string())),
                        None => (op, Outcome::Unknown, None),
                    }
                }
            };
            self.history.write(me.client, 1, op, &key, call, outcome)?;
            if outcome == Outcome::Ok {
                me.acked += u64::from(write);
                me.latencies.push(waited);
            }
            if write {
                me.keys.push(key);
            }
            if let Some(why) = broken {
                self.close(&mut me, why)?;
                break;
            }
            if outcome == Outcome::Unknown {
                break;
            }
            // За записью с вероятностью 1/2 идёт чтение своего ключа.
            write = !write || fastrand::bool();
            if write && self.args.pause_ms > 0 {
                // Обрыв виден и в паузе: иначе он остался бы незамеченным до следующей команды или конца прогона.
                let broken = tokio::select! {
                    biased;
                    why = conn.broken() => Some(why),
                    () = stopped(stop.clone(), Duration::ZERO) => None,
                    () = sleep(Duration::from_millis(self.args.pause_ms)) => None,
                };
                if let Some(why) = broken {
                    self.close(&mut me, why)?;
                    break;
                }
            }
        }
        Ok(me)
    }

    /// Итоговая сверка: читает все ключи. Это отдельный читатель со своими номерами соединений, а не переподключение
    /// клиентов нагрузки. Возвращает, сколько ключей прочитать не вышло.
    async fn read_back(&self, reader: u32, keys: &[String]) -> io::Result<usize> {
        let wait = Duration::from_secs(self.args.verify_s);
        let (mut left, mut conn, mut number) = (keys, None, 0);
        let mut deadline = Instant::now() + wait;
        while !left.is_empty() && Instant::now() < deadline {
            let Some(open) = &mut conn else {
                number += 1;
                conn = timeout(wait, Conn::open(&self.args.to, Group::Plain)).await.ok().and_then(Result::ok);
                if conn.is_none() {
                    sleep(Duration::from_millis(100)).await;
                }
                continue;
            };
            let batch = &left[..left.len().min(READ_BATCH)];
            let mut command: Vec<&[u8]> = vec![b"MGET"];
            command.extend(batch.iter().map(|k| k.as_bytes()));
            let call = self.history.now();
            match timeout(wait, open.call(&command)).await {
                Ok(Ok(Reply::Array(items))) if items.len() == batch.len() => {
                    for (key, item) in batch.iter().zip(items) {
                        let Reply::Bulk(data) = item else {
                            return Err(io::Error::new(io::ErrorKind::InvalidData, "MGET вернул не строку"));
                        };
                        let op = seen(key, self.args.value_bytes, data);
                        self.history.write(reader, number, op, key, call, Outcome::Ok)?;
                    }
                    left = &left[batch.len()..];
                    deadline = Instant::now() + wait;
                }
                // Сервер ещё не готов или снова пропал.
                _ => {
                    conn = None;
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
        Ok(left.len())
    }
}

pub async fn run(args: Args) -> Result<()> {
    // Обработчики — до первой операции: bash запускает фоновые команды с игнорируемым SIGINT.
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let file = File::create(&args.history).context("история не создана")?;
    let start_us = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as i64;
    let history = History { file: Mutex::new(file), start: Instant::now(), start_us };
    let load = Arc::new(Load { args, history });

    let (with, without) = (load.args.clients, load.args.no_keepalive);
    let mut connected = Vec::new();
    let mut failed = Vec::new();
    let mut capped_refused = None;
    for client in 1..=with + without {
        let group = match client {
            c if c > with => Group::NoKeepalive,
            c if c % 2 == 0 => Group::Capped,
            _ => Group::Plain,
        };
        let me = Client { client, group, acked: 0, closed: None, longest_us: 0, latencies: vec![], keys: vec![] };
        match timeout(CONNECT, Conn::open(&load.args.to, group)).await.map_err(io::Error::from).flatten() {
            Ok(conn) => {
                capped_refused = capped_refused.or_else(|| conn.capped_refused.clone());
                connected.push((me, conn));
            }
            Err(e) => failed.push((me, e.to_string())),
        }
    }
    ensure!(!connected.is_empty(), "не подключились: {}", failed.first().map_or("клиентов нет", |f| &f.1));

    let mut clients = Vec::new();
    for (mut me, why) in failed {
        load.close(&mut me, why)?;
        clients.push(me);
    }
    let (stop, stopping) = watch::channel(false);
    let began = Instant::now();
    let mut tasks = JoinSet::new();
    for (me, conn) in connected {
        let (load, stopping) = (load.clone(), stopping.clone());
        tasks.spawn(async move { load.client(me, conn, stopping).await });
    }
    let time_up = async {
        match load.args.seconds {
            Some(s) => sleep(Duration::from_secs(s)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(time_up);
    // Все соединения закрылись — задачи кончились, и ждать конца срока незачем.
    while !tasks.is_empty() {
        tokio::select! {
            Some(done) = tasks.join_next() => clients.push(done?.context("история не записана")?),
            () = &mut time_up, if !*stop.borrow() => { stop.send_replace(true); }
            _ = term.recv() => { stop.send_replace(true); }
            _ = int.recv() => { stop.send_replace(true); }
        }
    }
    let seconds = began.elapsed().as_secs_f64();
    clients.sort_by_key(|c| c.client);

    let keys: Vec<String> = clients.iter_mut().flat_map(|c| std::mem::take(&mut c.keys)).collect();
    let unread = load.read_back(with + without + 1, &keys).await.context("итоговая сверка")?;

    let mut latencies: Vec<i64> = clients.iter_mut().flat_map(|c| std::mem::take(&mut c.latencies)).collect();
    latencies.sort_unstable();
    // Ближайший ранг.
    let percentile = |p: usize| latencies.get((latencies.len() * p).div_ceil(100).saturating_sub(1)).copied();
    let summary = Summary {
        acked: clients.iter().map(|c| c.acked).sum(),
        seconds,
        rps: latencies.len() as f64 / seconds,
        p50_us: percentile(50),
        p95_us: percentile(95),
        p99_us: percentile(99),
        capped_refused,
        unread,
        clients,
    };
    println!("{}", serde_json::to_string(&summary)?);
    Ok(())
}

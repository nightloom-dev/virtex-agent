//! Нагрузка `redis`: у каждого клиента своё соединение, у ключа один писатель, каждая запись — в новый ключ, поэтому
//! потерянное ничем не перезаписано. Читают клиенты и свои, и чужие ключи. В конце все ключи читаются по отдельному новому
//! соединению.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use lazarus_bench::history::{Op, Outcome};
use lazarus_bench::summary::{Client, Group, Refused};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};

use crate::conn::{Conn, Reply};
use crate::run::{self, CONNECT, DRAIN, History, Signals, stopped};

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

/// Что пишется в ключ: сам ключ (он же значение в истории) и набивка до `bytes`.
fn payload(key: &str, bytes: usize) -> Vec<u8> {
    let mut value = format!("{key}:").into_bytes();
    value.resize(bytes.max(value.len()), b'x');
    value
}

/// Прочитанное для истории: целое значение сворачивается в ключ. Любое другое помечается: обрезанное до самого ключа
/// иначе сошло бы за целое.
fn seen(key: &str, bytes: usize, data: Option<Vec<u8>>) -> Op {
    Op::Read(data.map(|d| {
        if d == payload(key, bytes) {
            key.into()
        } else {
            format!("испорчено: {}", String::from_utf8_lossy(&d))
        }
    }))
}

struct Load {
    args: Args,
    history: History,
    /// Ключи каждого писателя, по номеру клиента с 1. Ключ здесь с момента посылки, ещё без ответа.
    keys: Vec<Mutex<Vec<String>>>,
    refused: Mutex<Refused>,
}

impl Load {
    fn keys_of(&self, writer: usize) -> MutexGuard<'_, Vec<String>> {
        self.keys[writer].lock().expect("ключи")
    }

    fn new_key(&self, client: u32) -> String {
        let mut mine = self.keys_of(client as usize - 1);
        let key = format!("b{:x}:{client}:{}", self.history.start_us, mine.len());
        mine.push(key.clone());
        key
    }

    /// Ключ для чтения: примерно поровну свой и чужой. Только по своим ключам и своему соединению параллельных операций
    /// нет, и линеаризуемость выполнялась бы по построению.
    fn pick_key(&self, client: u32) -> String {
        let (own, writers) = (client as usize - 1, self.keys.len());
        let mut from = own;
        if writers > 1 && fastrand::bool() {
            let other = (own + 1 + fastrand::usize(..writers - 1)) % writers;
            if !self.keys_of(other).is_empty() {
                from = other;
            }
        }
        let keys = self.keys_of(from);
        keys[fastrand::usize(..keys.len())].clone()
    }

    fn refuse(&self, why: String) {
        let mut refused = self.refused.lock().expect("отказы сервера");
        refused.count += 1;
        refused.first.get_or_insert(why);
    }

    /// Пишет и читает, пока прогон идёт и соединение цело. `Err` — не записалась история.
    async fn client(&self, mut me: Client, mut conn: Conn, stop: watch::Receiver<bool>) -> io::Result<Client> {
        let grace = if me.group == Group::NoKeepalive { Duration::ZERO } else { DRAIN };
        let bytes = self.args.value_bytes;
        let mut write = true;
        while !*stop.borrow() {
            let key = if write { self.new_key(me.client) } else { self.pick_key(me.client) };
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
                        Some(Ok(Reply::Error(why))) => {
                            self.refuse(why);
                            (op, Outcome::Fail, None)
                        }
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
            if let Some(why) = broken {
                self.history.close(&mut me, why)?;
                break;
            }
            if outcome == Outcome::Unknown {
                break;
            }
            // За записью с вероятностью 1/2 идёт чтение.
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
                    self.history.close(&mut me, why)?;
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
    let signals = Signals::new()?;
    let history = History::create(&args.history)?;
    let writers = args.clients + args.no_keepalive;
    let keys = (0..writers).map(|_| Mutex::default()).collect();
    let load = Arc::new(Load { args, history, keys, refused: Mutex::default() });

    let (with, without) = (load.args.clients, load.args.no_keepalive);
    let mut connected = Vec::new();
    let mut clients = Vec::new();
    let mut capped_refused = None;
    for client in 1..=with + without {
        let group = match client {
            c if c > with => Group::NoKeepalive,
            c if c % 2 == 0 => Group::Capped,
            _ => Group::Plain,
        };
        let mut me = run::client(client, group);
        match timeout(CONNECT, Conn::open(&load.args.to, group)).await.map_err(io::Error::from).flatten() {
            Ok(conn) => {
                capped_refused = capped_refused.or_else(|| conn.capped_refused.clone());
                connected.push((me, conn));
            }
            Err(e) => {
                // Сразу: время события — время этого отказа, а не конца всех подключений.
                load.history.close(&mut me, e.to_string())?;
                clients.push(me);
            }
        }
    }
    run::ensure_connected(connected.len(), &clients)?;
    let (stop, stopping) = watch::channel(false);
    let mut tasks = JoinSet::new();
    for (me, conn) in connected {
        let (load, stopping) = (load.clone(), stopping.clone());
        tasks.spawn(async move { load.client(me, conn, stopping).await });
    }
    let (done, seconds) = run::drive(tasks, stop, load.args.seconds, signals).await?;
    clients.extend(done);

    let keys: Vec<String> = (0..load.keys.len()).flat_map(|w| std::mem::take(&mut *load.keys_of(w))).collect();
    let unread = load.read_back(with + without + 1, &keys).await.context("итоговая сверка")?;

    let mut summary = run::summary(clients, seconds);
    summary.capped_refused = capped_refused;
    summary.refused = std::mem::take(&mut *load.refused.lock().expect("отказы сервера"));
    summary.unread = unread;
    println!("{}", serde_json::to_string(&summary)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_whole_value_reads_as_the_key() {
        let whole = payload("k", 8);
        assert_eq!(whole, b"k:xxxxxx");
        assert_eq!(seen("k", 8, Some(whole.clone())), Op::Read(Some("k".into())));
        assert_eq!(seen("k", 8, None), Op::Read(None));
        for broken in [&b"k"[..], &whole[..7], b"k:xxxxxy", b"k:xxxxxxx"] {
            let Op::Read(Some(value)) = seen("k", 8, Some(broken.to_vec())) else { panic!("{broken:?}") };
            assert_ne!(value, "k", "{broken:?}");
        }
    }
}

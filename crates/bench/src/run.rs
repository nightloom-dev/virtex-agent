//! Общее для нагрузок по живым соединениям: история на диске, конец прогона и сводка.

use std::fs::File;
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use lazarus_bench::history::{Op, Outcome, Record};
use lazarus_bench::summary::{Client, Closed, Group, Summary, percentile};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};

/// Сколько по концу ждём ответа на уже посланное.
pub const DRAIN: Duration = Duration::from_secs(5);
pub const CONNECT: Duration = Duration::from_secs(10);

/// История на диске: строка записана до того, как операция попала в сводку и клиент послал следующую.
pub struct History {
    file: Mutex<File>,
    start: Instant,
    pub start_us: i64,
}

impl History {
    pub fn create(path: &Path) -> Result<Self> {
        let file = File::create(path).context("история не создана")?;
        let start_us = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as i64;
        Ok(Self { file: Mutex::new(file), start: Instant::now(), start_us })
    }

    /// Unix-микросекунды по монотонным часам: перевод системных часов посреди прогона историю не ломает.
    pub fn now(&self) -> i64 {
        self.start_us + self.start.elapsed().as_micros() as i64
    }

    pub fn write(&self, client: u32, conn: u32, op: Op, key: &str, call_us: i64, outcome: Outcome) -> io::Result<()> {
        let return_us = (outcome != Outcome::Unknown).then(|| self.now());
        let record = Record { client, conn, op, key: key.into(), call_us, return_us, outcome };
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        self.file.lock().expect("история").write_all(&line)
    }

    /// Обрыв — событие в истории и в сводке.
    pub fn close(&self, me: &mut Client, why: String) -> io::Result<()> {
        let at_us = self.now();
        self.write(me.client, 1, Op::Closed(why.clone()), "", at_us, Outcome::Ok)?;
        me.closed = Some(Closed { at_us, why });
        Ok(())
    }
}

pub fn client(client: u32, group: Group) -> Client {
    Client { client, group, acked: 0, closed: None, longest_us: 0, latencies: vec![] }
}

/// Ждёт конца прогона и ещё `grace`.
async fn stopped(mut stop: watch::Receiver<bool>, grace: Duration) {
    // Ошибка — отправителя нет: прогон тоже кончен.
    let _ = stop.wait_for(|s| *s).await;
    sleep(grace).await;
}

/// Пауза клиента между командами; кончается и по концу прогона. Обрыв виден и в ней: иначе он остался бы незамеченным
/// до следующей команды или конца прогона. `Some` — соединение оборвалось.
pub async fn pause<T>(broken: impl Future<Output = T>, stop: &watch::Receiver<bool>, ms: u64) -> Option<T> {
    tokio::select! {
        biased;
        why = broken => Some(why),
        () = stopped(stop.clone(), Duration::ZERO) => None,
        () = sleep(Duration::from_millis(ms)) => None,
    }
}

/// Ответ на команду клиента: ждём, пока прогон идёт, и ещё `DRAIN` после; без keepalive после конца не ждём.
pub struct Waited<T> {
    /// `None` — не дождались.
    pub reply: Option<T>,
    pub call_us: i64,
    pub took_us: i64,
}

pub async fn wait_reply<T>(
    history: &History,
    me: &mut Client,
    stop: &watch::Receiver<bool>,
    command: impl Future<Output = T>,
) -> Waited<T> {
    let grace = if me.group == Group::NoKeepalive { Duration::ZERO } else { DRAIN };
    let call_us = history.now();
    let reply = tokio::select! {
        reply = command => Some(reply),
        () = stopped(stop.clone(), grace) => None,
    };
    let took_us = history.now() - call_us;
    me.longest_us = me.longest_us.max(took_us);
    Waited { reply, call_us, took_us }
}

/// SIGTERM и SIGINT. Заводить до первой операции: bash запускает фоновые команды с игнорируемым SIGINT.
pub struct Signals {
    term: Signal,
    int: Signal,
}

impl Signals {
    pub fn new() -> io::Result<Self> {
        Ok(Self { term: signal(SignalKind::terminate())?, int: signal(SignalKind::interrupt())? })
    }
}

/// Хоть один клиент подключился; иначе прогона не было, и названа причина первого.
pub fn ensure_connected(connected: usize, failed: &[Client]) -> Result<()> {
    let why = failed.first().and_then(|c| c.closed.as_ref()).map_or("клиентов нет", |c| &c.why);
    ensure!(connected > 0, "не подключились: {why}");
    Ok(())
}

/// Ведёт клиентов до конца срока, сигнала или пока все не кончили сами. Ответ — их итоги и длительность в секундах.
pub async fn drive<T: 'static>(
    mut tasks: JoinSet<io::Result<T>>,
    stop: watch::Sender<bool>,
    seconds: Option<u64>,
    mut signals: Signals,
) -> Result<(Vec<T>, f64)> {
    let began = Instant::now();
    let time_up = async {
        match seconds {
            Some(s) => sleep(Duration::from_secs(s)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(time_up);
    let mut done = Vec::new();
    // Все соединения закрылись — задачи кончились, и ждать конца срока незачем.
    while !tasks.is_empty() {
        tokio::select! {
            Some(task) = tasks.join_next() => done.push(task?.context("история не записана")?),
            () = &mut time_up, if !*stop.borrow() => { stop.send_replace(true); }
            _ = signals.term.recv() => { stop.send_replace(true); }
            _ = signals.int.recv() => { stop.send_replace(true); }
        }
    }
    Ok((done, began.elapsed().as_secs_f64()))
}

/// Сводка по клиентам; поля, которые у нагрузки свои, она дописывает сама.
pub fn summary(mut clients: Vec<Client>, seconds: f64) -> Summary {
    clients.sort_by_key(|c| c.client);
    let mut latencies: Vec<i64> = clients.iter_mut().flat_map(|c| std::mem::take(&mut c.latencies)).collect();
    latencies.sort_unstable();
    Summary {
        acked: clients.iter().map(|c| c.acked).sum(),
        seconds,
        rps: latencies.len() as f64 / seconds,
        p50_us: percentile(&latencies, 50),
        p95_us: percentile(&latencies, 95),
        p99_us: percentile(&latencies, 99),
        capped_refused: None,
        refused: Default::default(),
        unread: 0,
        same: None,
        clients,
    }
}

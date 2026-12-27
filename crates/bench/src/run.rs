//! Общее для нагрузок по живым соединениям: история на диске, конец прогона и сводка.

use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use lazarus_bench::history::{Op, Outcome, Record};
use lazarus_bench::summary::{Client, Group, Moment, Refused, Summary, percentile};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};

/// Сколько по концу ждут ответа на уже посланное `redis` и `postgres`.
pub const DRAIN: Duration = Duration::from_secs(5);
pub const CONNECT: Duration = Duration::from_secs(10);

/// Флаги, общие нагрузкам по своим соединениям (`redis`, `postgres`).
#[derive(clap::Args)]
pub struct Live {
    /// Server address, HOST:PORT.
    #[arg(long)]
    pub to: String,
    /// History file, overwritten.
    #[arg(long)]
    pub history: PathBuf,
    /// Clients with keepalive: half plain, half capped.
    #[arg(long, default_value_t = 4)]
    pub clients: u32,
    /// This many more clients without keepalive.
    #[arg(long, default_value_t = 0)]
    pub no_keepalive: u32,
    /// Pause of a client between writes.
    #[arg(long, default_value_t = 0)]
    pub pause_ms: u64,
    /// Without it the run lasts until SIGTERM or SIGINT.
    #[arg(long)]
    pub seconds: Option<u64>,
    /// How long the final check waits for the server without progress.
    #[arg(long, default_value_t = 10)]
    pub verify_s: u64,
}

impl Live {
    /// Номер читателя итоговой сверки: следующий за клиентами.
    pub fn reader(&self) -> u32 {
        self.clients + self.no_keepalive + 1
    }
}

/// История на диске: строка записана до того, как операция попала в сводку и клиент послал следующую.
pub struct History {
    file: Mutex<File>,
    start: Instant,
    pub start_us: i64,
}

impl History {
    pub fn create(path: &Path) -> Result<Self> {
        let file = File::create(path).context("cannot create the history file")?;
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
        self.file.lock().expect("history").write_all(&line)
    }

    /// Конец операции клиента: строка истории, счёт в сводку и обрыв, если `broken` называет причину. `true` — по этому
    /// соединению клиенту больше делать нечего.
    pub fn done(
        &self,
        me: &mut Client,
        op: Op,
        key: &str,
        at: At,
        outcome: Outcome,
        broken: Option<String>,
    ) -> io::Result<bool> {
        let write = matches!(op, Op::Write(_) | Op::Append(_));
        self.write(me.client, 1, op, key, at.call_us, outcome)?;
        if outcome == Outcome::Ok {
            me.acked += u64::from(write);
            me.latencies.push(at.took_us);
        }
        let dropped = broken.is_some();
        if let Some(why) = broken {
            self.close(me, why)?;
        }
        Ok(dropped || outcome == Outcome::Unknown)
    }

    /// Обрыв — событие в истории и в сводке.
    pub fn close(&self, me: &mut Client, why: String) -> io::Result<()> {
        let at_us = self.now();
        self.write(me.client, 1, Op::Closed(why.clone()), "", at_us, Outcome::Ok)?;
        me.closed = Some(Moment { at_us, why });
        Ok(())
    }
}

pub fn client(client: u32, group: Group) -> Client {
    Client { client, group, acked: 0, closed: None, opened_us: None, changed: None, longest_us: 0, latencies: vec![] }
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

/// Ответ на команду клиента: ждём, пока прогон идёт, и ещё `drain` после; без keepalive после конца не ждём.
pub struct Waited<T> {
    /// `None` — не дождались.
    pub reply: Option<T>,
    pub at: At,
}

/// Когда послана команда и сколько ждали ответа.
#[derive(Clone, Copy)]
pub struct At {
    pub call_us: i64,
    pub took_us: i64,
}

pub async fn wait_reply<T>(
    history: &History,
    me: &mut Client,
    stop: &watch::Receiver<bool>,
    drain: Duration,
    command: impl Future<Output = T>,
) -> Waited<T> {
    let grace = if me.group == Group::NoKeepalive { Duration::ZERO } else { drain };
    let call_us = history.now();
    let reply = tokio::select! {
        reply = command => Some(reply),
        () = stopped(stop.clone(), grace) => None,
    };
    let took_us = history.now() - call_us;
    me.longest_us = me.longest_us.max(took_us);
    Waited { reply, at: At { call_us, took_us } }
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

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.term.recv() => {}
            _ = self.int.recv() => {}
        }
    }

    /// Открытие соединения до первого сигнала: `None` — он пришёл, `work` брошена. Сигнал этим истрачен, и дальше прогон
    /// начинают уже конченым.
    pub async fn unless<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            () = self.recv() => None,
            done = work => Some(done),
        }
    }
}

/// Хоть один клиент подключился; иначе прогона не было, и названа причина первого.
pub fn ensure_connected(connected: usize, failed: &[Client]) -> Result<()> {
    let why = failed.first().and_then(|c| c.closed.as_ref()).map_or("no clients", |c| &c.why);
    ensure!(connected > 0, "could not connect: {why}");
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
            Some(task) = tasks.join_next() => done.push(task?.context("cannot write the history")?),
            () = &mut time_up, if !*stop.borrow() => { stop.send_replace(true); }
            () = signals.recv() => { stop.send_replace(true); }
        }
    }
    Ok((done, began.elapsed().as_secs_f64()))
}

/// Подключает клиентов по группам и ведёт их до конца прогона. `open` — одно соединение и почему ядро не приняло предел
/// паузы; `client` — работа клиента на нём. Сигнал во время подключения бросает его: кого не успели подключить, тех в
/// сводке нет. `false` во втором значении — сигнал пришёл раньше, чем подключился хоть один.
pub async fn launch<C, F>(
    history: &History,
    live: &Live,
    mut signals: Signals,
    open: impl AsyncFn(Group) -> io::Result<(C, Option<String>)>,
    work: impl Fn(Client, C, watch::Receiver<bool>) -> F,
) -> Result<(Summary, bool)>
where
    F: Future<Output = io::Result<Client>> + Send + 'static,
{
    let mut connected = Vec::new();
    let mut clients = Vec::new();
    let mut capped_refused = None;
    let mut interrupted = false;
    for number in 1..live.reader() {
        let group = match number {
            n if n > live.clients => Group::NoKeepalive,
            n if n % 2 == 0 => Group::Capped,
            _ => Group::Plain,
        };
        let mut me = client(number, group);
        let Some(opened) = signals.unless(timeout(CONNECT, open(group))).await else {
            interrupted = true;
            break;
        };
        match opened.map_err(io::Error::from).flatten() {
            Ok((conn, refused)) => {
                capped_refused = capped_refused.or(refused);
                connected.push((me, conn));
            }
            Err(e) => {
                // Сразу: время события — время этого отказа, а не конца всех подключений.
                history.close(&mut me, e.to_string())?;
                clients.push(me);
            }
        }
    }
    if !interrupted {
        ensure_connected(connected.len(), &clients)?;
    }
    let ran = !interrupted || !connected.is_empty();
    let (stop, stopping) = watch::channel(interrupted);
    let mut tasks = JoinSet::new();
    for (me, conn) in connected {
        tasks.spawn(work(me, conn, stopping.clone()));
    }
    let (done, seconds) = drive(tasks, stop, live.seconds, signals).await?;
    clients.extend(done);
    Ok((Summary { capped_refused, ..summary(clients, seconds) }, ran))
}

/// Дописывает в сводку то, что известно после сверки, и печатает её.
pub fn print(mut summary: Summary, unread: usize, refused: &Mutex<Refused>) -> Result<()> {
    summary.unread = unread;
    summary.refused = std::mem::take(&mut *refused.lock().expect("server refusals"));
    println!("{}", serde_json::to_string(&summary)?);
    Ok(())
}

/// Сводка по клиентам; поля, которые у нагрузки свои, она дописывает сама.
pub fn summary(mut clients: Vec<Client>, seconds: f64) -> Summary {
    clients.sort_by_key(|c| c.client);
    let mut latencies: Vec<i64> = clients.iter_mut().flat_map(|c| std::mem::take(&mut c.latencies)).collect();
    latencies.sort_unstable();
    Summary {
        acked: clients.iter().map(|c| c.acked).sum(),
        seconds,
        // Прерванный до первого клиента прогон длится ноль: 0/0 ушло бы в JSON как `null`.
        rps: if latencies.is_empty() { 0.0 } else { latencies.len() as f64 / seconds },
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

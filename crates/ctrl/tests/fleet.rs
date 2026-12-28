//! Исполнитель и разводка на подделке: настоящий SDK и настоящий `Link`, гость в памяти, хост — поток `Link::open`, который
//! передаёт команды агенту через `Inside/Call`.

mod common;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::IpAddr;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};
use std::time::Duration;

use common::{english, signed};
use contracts::lazarus::event::What;
use contracts::lazarus::failover_step::Step;
use contracts::lazarus::host_said::Said;
use contracts::lazarus::operator_client::OperatorClient;
use contracts::lazarus::operator_server::Operator as _;
use contracts::lazarus::{
    Alarm, Answered, CtrlSaid, EpochDone, Event, EventsRequest, FailoverStep, Heartbeat, HostSaid, OutputDirty,
    PromoteRequest, ProtectRequest, ReleaseRequest, SealRequest, State, StatusAnswer, StatusRequest, Unit, UnitsAnswer,
    UnitsRequest, WindowKind, WindowOpened, WindowReason, Worker,
};
use contracts::{GUEST_SERVICE, GuardCall, guard};
use lazarus_ctrl::access::Token;
use lazarus_ctrl::cloud::{Cloud, CloudEvent, Everything, Failure, Mark, Node, Opened, Pool, Share, Virtax};
use lazarus_ctrl::failover::{Clean, Decision, End, Failover, Raise};
use lazarus_ctrl::fleet::{Fleet, Settings};
use lazarus_ctrl::journal::Journal;
use lazarus_ctrl::link::{Inside, Link, LinkEvent};
use lazarus_ctrl::machine;
use lazarus_ctrl::operator::Operator;
use lazarus_fake_virtax::{Delays, Fake, NETWORK, Reach, WORKERS};
use prost::Message;
use tokio::sync::{Barrier, Notify, mpsc};
use tokio::task::{AbortHandle, JoinSet};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Server};
use tonic::{Code, Request, Status};
use virtax::{
    Client, DiskId, Error, Exhausted, Net, Point, PointState, PortProtocol, PublicPort, Size, Target, UsesService,
};

const WITHIN: Duration = Duration::from_secs(20);
/// То же для перебора убийств: случаев идёт восемь сразу, и в каждом failover, а то и два.
const LOADED: Duration = Duration::from_secs(120);
const HOUR: Duration = Duration::from_secs(3600);
const HOSTS: [&str; 2] = ["127.0.0.1", "127.0.0.2"];
/// Срок heartbeat у воркера, чьё молчание тест не проверяет: сам `Link` считает 300 мс, и занятая машина роняла бы в
/// `SUSPECT` посторонние тесты. Пропажу короче этого разводке не отдаём.
const PATIENCE: Duration = Duration::from_secs(5);
/// Слова virtax 0.1.18 о 64-м слое (docs/architecture/virtax-0.1.18.md).
const LAYERS: &str = "its capture as point {point} has not gone through yet, and is tried again: its memory on this \
                      worker has 64 layers, as many as a region may have, and cannot be frozen once more";

/// Окна по простою открывают только тесты окон: прочим они меняли бы E_last посреди проверки.
fn settings() -> Settings {
    let machine = machine::Settings { idle: Duration::MAX, ..Default::default() };
    Settings { machine, ..Default::default() }
}

/// Машина и сигнал, которого ждёт её чтение.
type Holds = Arc<Mutex<Option<(String, Arc<Notify>)>>>;

/// Машина, сигнал «прочитана» и сигнал, после которого прочитанное отдают.
type Late = Arc<Mutex<Option<(String, Arc<Notify>, Arc<Notify>)>>>;

/// Сигнал «вызов дошёл» и сигнал, после которого его исполняют.
type Gate = (Arc<Notify>, Arc<Notify>);

/// Подделка и сколько ещё машин в ней умрёт, едва запустившись.
type Losing = (Arc<Fake>, u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unraised {
    /// Отказ, который повтором не исправить.
    Refused,
    /// Места на воркере нет: такой отказ повторяют.
    NoRoom,
    /// Машина создана, а ответ пропал.
    Lost,
    /// Ответа нет, а исполнится вызов потом.
    Late,
}

type Creating = Pin<Box<dyn Future<Output = Result<String, Failure>> + Send>>;

/// Настоящий `Virtax`, у которого тест может подвесить `Capture` одной машины и добавить событие кластера.
#[derive(Clone)]
struct Wrapped {
    real: Virtax,
    hangs: Arc<Mutex<Option<String>>>,
    /// Следующий `Capture` ответит проваленной точкой.
    breaks: Arc<AtomicBool>,
    /// Следующий `Capture` кластер отклонит.
    refuses: Arc<AtomicBool>,
    /// Что агент «говорит» в `StatusAnswer.dropped`.
    dropped: Arc<AtomicU32>,
    inject: Arc<Mutex<Option<mpsc::Sender<CloudEvent>>>>,
    /// События настоящего кластера проходят мимо.
    deaf: Arc<AtomicBool>,
    /// Эту машину остановить, когда подготовка читает её точки: саму машину она уже прочитала.
    stops: Arc<Mutex<Option<(Client, String)>>>,
    /// Чтения точек этой машины не кончаются; второе — было ли уже такое.
    stalls: Arc<Mutex<(Option<String>, bool)>>,
    /// Следующее чтение узлов столько ждёт.
    slow_nodes: Arc<Mutex<Option<Duration>>>,
    /// Следующее чтение этой машины ждёт сигнала.
    holds: Holds,
    /// Следующее чтение этой машины читает сразу, а отвечает по сигналу.
    late: Late,
    /// Что кластер пишет в `Machine.waiting`, пока у машины есть неготовая точка; `{point}` — её id.
    waiting: Arc<Mutex<Option<String>>>,
    /// Чтения машины не проходят.
    unread: Arc<AtomicBool>,
    /// О проваленных точках кластер не говорит: они просто не готовы.
    silent: Arc<AtomicBool>,
    /// Эту точку кластер называет проваленной.
    failed: Arc<Mutex<Option<String>>>,
    /// Воркеры, о чьём молчании разводка узнаёт сразу, без [`PATIENCE`].
    sharp: Arc<Mutex<HashSet<String>>>,
    /// Что о heartbeat отдано разводке: воркер и пропал ли он.
    beats: Arc<Mutex<Vec<(String, bool)>>>,
    agent: Arc<Agent>,
    kill: Arc<Kill>,
    /// Столько следующих запущенных машин failover теряет: VMM убит.
    doomed: Arc<Mutex<Option<Losing>>>,
    /// Чем кончается `Create` из точки на первом воркере, если не машиной.
    unraised: Arc<Mutex<Option<Unraised>>>,
    /// `Create`, который исполнится, когда машину поднимают уже на другом воркере.
    belated: Arc<Mutex<Option<Creating>>>,
    /// Следующее решение о failover доходит до кластера через столько.
    slow_decision: Arc<Mutex<Option<Duration>>>,
    /// Две правки меток машины начинаются разом.
    together: Arc<Mutex<Option<Arc<Barrier>>>>,
    /// Что вместо подделки отвечают на вопрос о месте в пуле.
    pool: Arc<Mutex<Option<Result<Pool, Failure>>>>,
    /// Сколько раз о нём спросили.
    pool_asked: Arc<AtomicU32>,
    /// Придерживает следующий `Seal`.
    seal: Arc<Mutex<Option<Gate>>>,
    /// Стёртые метки кластер возвращать отказывается, и сколько раз уже отказал.
    unmarked: Arc<Mutex<Option<u32>>>,
}

/// Действие и который раз оно сделано.
type Deed = (String, usize);

/// Когда убить контроллер: сразу после этого действия. Оно сделано, а ответа контроллер не увидит, и больше он ничего не
/// сделает. Чтения не считаются: они ничего не меняют.
#[derive(Default)]
struct Kill {
    after: Mutex<Option<Deed>>,
    done: Mutex<Vec<Deed>>,
    dead: AtomicBool,
    /// Случается вместо смерти контроллера: он жив и ответ увидит.
    blow: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Действия, что ещё идут: до кластера они дойдут и без контроллера.
    going: AtomicUsize,
}

/// Пока жив, действие идёт: его могут и бросить на полпути.
struct Going<'a>(&'a AtomicUsize);

impl Drop for Going<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Kill {
    fn arm(&self, after: Option<Deed>) {
        self.done.lock().unwrap().clear();
        *self.after.lock().unwrap() = after;
    }

    /// Больше не убивать. Отдаёт, что сделано и убили ли уже.
    fn spare(&self) -> (Vec<Deed>, bool) {
        let done = self.done.lock().unwrap();
        *self.after.lock().unwrap() = None;
        (done.clone(), self.dead.load(Ordering::SeqCst))
    }
}

impl Wrapped {
    async fn together(&self) {
        let together = self.together.lock().unwrap().clone();
        if let Some(together) = together {
            together.wait().await;
        }
    }

    async fn act<T>(&self, step: &str, action: impl Future<Output = T>) -> T {
        let kill = &self.kill;
        if !kill.dead.load(Ordering::SeqCst) {
            kill.going.fetch_add(1, Ordering::SeqCst);
            let going = Going(&kill.going);
            let answer = action.await;
            let mut done = kill.done.lock().unwrap();
            drop(going);
            if !kill.dead.load(Ordering::SeqCst) {
                let step = step.rsplit('/').next().unwrap_or_default();
                let deed = (step.to_owned(), 1 + done.iter().filter(|(known, _)| known == step).count());
                done.push(deed.clone());
                if *kill.after.lock().unwrap() != Some(deed) {
                    return answer;
                }
                if let Some(blow) = kill.blow.lock().unwrap().take() {
                    blow();
                    return answer;
                }
                kill.dead.store(true, Ordering::SeqCst);
            }
        }
        std::future::pending().await
    }
}

/// Действия failover настоящего `Virtax`; те, что меняют кластер, считает [`Kill`].
macro_rules! failover {
    ($($step:ident($($name:ident: $type:ty),*) -> $answer:ty;)*) => {
        #[tonic::async_trait]
        impl Failover for Wrapped {
            async fn decision(&self, point: &str) -> Result<Option<u64>, Failure> {
                self.real.decision(point).await
            }
            async fn ports(&self, machine: &str) -> Result<Vec<PublicPort>, Failure> {
                self.real.ports(machine).await
            }
            async fn parked(&self, nets: &[String]) -> Result<Option<String>, Failure> {
                self.real.parked(nets).await
            }
            async fn detached(&self) -> Result<Vec<virtax::Machine>, Failure> {
                self.real.detached().await
            }
            // Стоянка в переборе уже заведена: её только находят.
            async fn parking(&self, nets: &[String]) -> Result<String, Failure> {
                self.real.parking(nets).await
            }
            async fn running(&self, machine: &str, within: Duration) -> Result<(), Failure> {
                let answer = self.real.running(machine, within).await;
                let mut doomed = self.doomed.lock().unwrap();
                if let Some((fake, left)) = doomed.as_mut().filter(|_| answer.is_ok()) {
                    fake.kill_vmm(machine).expect("VMM убит");
                    *left -= 1;
                }
                doomed.take_if(|(_, left)| *left == 0);
                answer
            }
            async fn decide(&self, point: &str, decision: &Decision) -> Result<(), Failure> {
                let slow = self.slow_decision.lock().unwrap().take();
                tokio::time::sleep(slow.unwrap_or_default()).await;
                self.act("decide", self.real.decide(point, decision)).await
            }
            async fn raised(&self, point: &str) -> Result<Vec<virtax::Machine>, Failure> {
                self.real.raised(point).await
            }
            async fn raise(
                &self,
                point: &str,
                disks: &BTreeMap<String, DiskId>,
                how: &Raise<'_>,
            ) -> Result<String, Failure> {
                let unraised = self.unraised.lock().unwrap().filter(|_| how.on == WORKERS[0]);
                let belated = self.belated.lock().unwrap().take_if(|_| unraised.is_none());
                if let Some(belated) = belated {
                    belated.await.expect("опоздавшая машина");
                }
                match unraised {
                    None => {}
                    Some(Unraised::Refused) => return Err(Failure::Refused("the worker takes no machines".into())),
                    Some(Unraised::NoRoom) => {
                        return Err(Error::Exhausted(Exhausted::NoRoom { why: None, lacks: Vec::new() }).into());
                    }
                    Some(Unraised::Lost) => {
                        self.real.raise(point, disks, how).await?;
                        return Err(Failure::Retry("the answer is lost".into()));
                    }
                    Some(Unraised::Late) => {
                        let (real, point, disks, on) = (self.real.clone(), point.to_owned(), disks.clone(), WORKERS[0]);
                        let own = |(key, value): &(&str, &str)| (key.to_string(), value.to_string());
                        let (marks, term, e_last): (Vec<_>, _, _) = (how.marks.iter().map(own).collect(), how.term, how.e_last);
                        *self.belated.lock().unwrap() = Some(Box::pin(async move {
                            let marks: Vec<_> = marks.iter().map(|(key, value)| (key.as_str(), value.as_str())).collect();
                            real.raise(&point, &disks, &Raise { on, term, e_last, marks: &marks }).await
                        }));
                        return Err(Failure::Retry("the cluster did not answer in time".into()));
                    }
                }
                self.act("raise", self.real.raise(point, disks, how)).await
            }
            $(async fn $step(&self, $($name: $type),*) -> Result<$answer, Failure> {
                self.act(stringify!($step), self.real.$step($($name),*)).await
            })*
        }
    };
}

failover! {
    end(point: &str, term: u64, end: End) -> ();
    stop(machine: &str) -> ();
    remove(machine: &str) -> bool;
    detach(machine: &str, unit: &str) -> ();
    remove_disk(disk: &str) -> ();
    copy_disks(point: &str, term: u64, old: &BTreeMap<String, DiskId>, clean: Option<&Clean>)
        -> BTreeMap<String, DiskId>;
    copy_clean(point: &str, clean: &Clean) -> (u64, u64);
    drop_clean(unit: &str, but: Option<&Clean>) -> ();
    move_port(port: &PublicPort, machine: &str) -> ();
}

/// Что тест делает с вызовами агента — и через хост, и запасным путём.
#[derive(Default)]
struct Agent {
    /// Вызовы не получают ответа.
    mute: AtomicBool,
    /// Столько следующих вызовов получат отказ с этим кодом.
    refusal: Mutex<Option<(Code, u32)>>,
    /// Следующий ответ на `Status` столько идёт.
    lag: Mutex<Option<Duration>>,
    /// Сколько раз звали `Status`.
    asked: AtomicU32,
    /// Все вызовы агента.
    calls: AtomicU32,
    /// Замолчать с первым вызовом в открытом окне.
    mute_in_window: AtomicBool,
    /// Замолчать с первым `Promote`.
    mute_at_promote: AtomicBool,
}

#[tonic::async_trait]
impl Inside for Wrapped {
    async fn call(&self, machine: &str, method: &str, request: Vec<u8>) -> Result<Vec<u8>, Status> {
        let status = method == StatusRequest::METHOD;
        self.agent.asked.fetch_add(u32::from(status), Ordering::SeqCst);
        self.agent.calls.fetch_add(1, Ordering::SeqCst);
        // Отказы раньше молчания: так тест задаёт «столько-то отказов, дальше тишина» одним махом.
        if let Some((code, left)) = self.agent.refusal.lock().unwrap().as_mut()
            && *left > 0
        {
            *left -= 1;
            return Err(Status::new(*code, "refused by the test"));
        }
        if self.agent.mute.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let held = self.seal.lock().unwrap().take_if(|_| method == SealRequest::METHOD);
        if let Some((sealing, go)) = held {
            sealing.notify_one();
            go.notified().await;
        }
        let answer = self.act(method, self.real.call(machine, method, request)).await;
        let lag = self.agent.lag.lock().unwrap().take_if(|_| status);
        if let Some(lag) = lag {
            tokio::time::sleep(lag).await;
        }
        answer
    }
}

#[tonic::async_trait]
impl Cloud for Wrapped {
    async fn machine(&self, machine: &str) -> Result<Option<virtax::Machine>, Failure> {
        if self.unread.load(Ordering::SeqCst) {
            return Err(Failure::Retry("the cluster is unreachable".into()));
        }
        let waiting = self.waiting.lock().unwrap().clone();
        if let Some(waiting) = waiting {
            let points = self.real.points(machine).await?;
            let stuck = points.iter().find(|point| point.state != PointState::Ready);
            let mut read = self.real.machine(machine).await?;
            if let Some(read) = &mut read {
                read.waiting = stuck.map(|point| waiting.replace("{point}", point.id.as_ref()));
            }
            return Ok(read);
        }
        let held = self.holds.lock().unwrap().take_if(|(held, _)| held == machine);
        if let Some((_, go)) = held {
            go.notified().await;
        }
        let answer = self.real.machine(machine).await;
        let late = self.late.lock().unwrap().take_if(|(late, ..)| late == machine);
        if let Some((_, read, go)) = late {
            read.notify_one();
            go.notified().await;
        }
        answer
    }

    async fn range(&self, network: &str) -> Result<Option<String>, Failure> {
        self.real.range(network).await
    }

    async fn points(&self, machine: &str) -> Result<Vec<Point>, Failure> {
        let stalled = {
            let mut stalls = self.stalls.lock().unwrap();
            let stalled = stalls.0.as_deref() == Some(machine);
            stalls.1 |= stalled;
            stalled
        };
        if stalled {
            std::future::pending::<()>().await;
        }
        let stops = self.stops.lock().unwrap().take_if(|(_, stopped)| stopped == machine);
        if let Some((client, stopped)) = stops {
            client.machine(stopped.as_str()).stop().force().wait().await.expect("остановка");
            // Событие об остановке успевает прийти, пока машина не подготовлена.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let mut points = self.real.points(machine).await?;
        if self.silent.load(Ordering::SeqCst) {
            let failed = points.iter_mut().filter(|point| matches!(point.state, PointState::Failed { .. }));
            failed.for_each(|point| point.state = PointState::Keeping);
        }
        if let Some(failed) = self.failed.lock().unwrap().as_deref() {
            let named = points.iter_mut().filter(|point| point.id.to_string() == failed);
            named.for_each(|point| point.state = PointState::Failed { why: "the pool is full".into() });
        }
        Ok(points)
    }

    async fn capture(&self, machine: &str, mark: &Mark) -> Result<Point, Failure> {
        if self.hangs.lock().unwrap().as_deref() == Some(machine) {
            std::future::pending::<()>().await;
        }
        if self.refuses.swap(false, Ordering::SeqCst) {
            return Err(Failure::Retry("the pool is full".into()));
        }
        let mut point = self.act("capture", self.real.capture(machine, mark)).await?;
        if self.breaks.swap(false, Ordering::SeqCst) {
            point.state = PointState::Failed { why: "the pool is full".into() };
        }
        Ok(point)
    }

    async fn remove_point(&self, point: &str) -> Result<(), Failure> {
        self.act("remove_point", self.real.remove_point(point)).await
    }

    async fn add_guest(&self, machine: &str) -> Result<(), Failure> {
        self.act("add_guest", self.real.add_guest(machine)).await
    }

    /// Машины — от старых к новым. Подделка отдаёт их по строке id, `mch-19` раньше `mch-3`: какая из двух отделённых
    /// первая, решал бы случай.
    async fn everything(&self) -> Result<Everything, Failure> {
        let mut all = self.real.everything().await?;
        all.machines.sort_by_key(|machine| machine.made);
        Ok(all)
    }

    async fn set_window(&self, machine: &str, window: Option<(WindowKind, u64)>) -> Result<(), Failure> {
        self.together().await;
        self.act("set_window", self.real.set_window(machine, window)).await
    }

    async fn set_standby(&self, machine: &str, standby: &str, begun: Option<(&str, u64)>) -> Result<(), Failure> {
        self.together().await;
        self.act("set_standby", self.real.set_standby(machine, standby, begun)).await
    }

    async fn restore_marks(&self, machine: &str, marks: &[(&str, String)], open: Opened<'_>) -> Result<bool, Failure> {
        if let Some(times) = self.unmarked.lock().unwrap().as_mut() {
            *times += 1;
            return Err(Failure::Retry("the cluster is unreachable".into()));
        }
        self.act("restore_marks", self.real.restore_marks(machine, marks, open)).await
    }

    async fn set_failed(&self, machine: &str, words: &str) -> Result<(), Failure> {
        self.act("set_failed", self.real.set_failed(machine, words)).await
    }

    async fn nodes(&self) -> Result<Vec<Node>, Failure> {
        let slow = self.slow_nodes.lock().unwrap().take();
        if let Some(slow) = slow {
            tokio::time::sleep(slow).await;
        }
        self.real.nodes().await
    }

    async fn pool(&self) -> Result<Pool, Failure> {
        self.pool_asked.fetch_add(1, Ordering::SeqCst);
        let told = self.pool.lock().unwrap().clone();
        match told {
            Some(told) => told,
            None => self.real.pool().await,
        }
    }

    fn failover(&self) -> &dyn Failover {
        self
    }

    fn events(&self) -> mpsc::Receiver<CloudEvent> {
        let mut real = self.real.events();
        let (tell, told) = mpsc::channel(64);
        *self.inject.lock().unwrap() = Some(tell.clone());
        let deaf = self.deaf.clone();
        tokio::spawn(async move {
            while let Some(event) = real.recv().await {
                if !deaf.load(Ordering::SeqCst) && tell.send(event).await.is_err() {
                    return;
                }
            }
        });
        told
    }
}

/// Что видел хост в момент `Release`.
#[derive(Clone, Debug)]
struct Release {
    machine: String,
    epoch: u64,
    /// Точка этой эпохи уже готова.
    ready: bool,
    /// Сколько пакетов машины успело уйти.
    sent: usize,
    /// В журнале открыто окно без гарантии.
    window: bool,
}

struct Host {
    say: mpsc::UnboundedSender<Result<HostSaid, Status>>,
    /// Задача heartbeat: без неё поток открыт и команды идут, а хост молчит.
    beat: AbortHandle,
    _tasks: JoinSet<()>,
}

impl Host {
    /// Только `OutputDirty`: пакет и `boot_id` — забота теста.
    fn says_dirty(&self, machine: &str, boot_id: String) {
        let dirty = OutputDirty { machine: machine.into(), held: 1, boot_id };
        self.say.send(Ok(HostSaid { said: Some(Said::Dirty(dirty)) })).unwrap();
    }
}

struct Rig {
    fake: Arc<Fake>,
    client: Client,
    cloud: Wrapped,
    link: Link,
    fleet: Watched,
    /// Место последнего прочитанного события.
    at: u64,
    past: Vec<Event>,
    releases: Arc<Mutex<Vec<Release>>>,
    /// Что агент «говорит» в `StatusAnswer.fault`.
    fault: Arc<Mutex<String>>,
    /// `Release` и `Promote` до агента не доходят.
    mute: Arc<AtomicBool>,
    /// VMM умрёт сразу после ответа агента на `Release` этой эпохи.
    dies: Arc<AtomicU64>,
    /// Что ушло из машины к моменту `Promote`.
    promotes: Promotes,
}

/// Машина и пакеты, ушедшие из неё до `Promote`.
type Promotes = Arc<Mutex<Vec<(String, Vec<String>)>>>;

/// Контроллер, у которого всё сказанное оператору — по-английски (A-47). Проверяется, когда его роняют: рестартом или в
/// конце теста.
struct Watched {
    fleet: Arc<Fleet>,
    refusals: Arc<Mutex<Vec<Status>>>,
}

impl Deref for Watched {
    type Target = Arc<Fleet>;

    fn deref(&self) -> &Arc<Fleet> {
        &self.fleet
    }
}

impl Watched {
    /// [`Fleet::protect`], но отказ запоминается, даже если тест его не ждёт.
    fn protect(&self, machine: &str, standby: &str) -> mpsc::Receiver<Result<(), Status>> {
        let mut answered = self.fleet.protect(machine, standby);
        let (tell, told) = mpsc::channel(1);
        let refusals = self.refusals.clone();
        tokio::spawn(async move {
            while let Some(answer) = answered.recv().await {
                refusals.lock().unwrap().extend(answer.clone().err());
                let _ = tell.send(answer).await;
            }
        });
        told
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        // Тест уже упал: вторая паника оборвала бы весь прогон.
        if std::thread::panicking() {
            return;
        }
        self.refusals.lock().unwrap().iter().for_each(|refusal| english(refusal.message()));
        let mut at = 0;
        loop {
            let read = self.fleet.journal().read(at);
            let Some(last) = read.last() else { return };
            at = last.at;
            for event in read {
                match event.what {
                    Some(What::Alarm(alarm)) => english(&alarm.text),
                    Some(What::State(change)) => english(&change.why),
                    Some(What::PointFailed(failed)) => english(&failed.why),
                    _ => {}
                }
            }
        }
    }
}

fn fleet_of(cloud: &Wrapped, settings: Settings) -> (Link, Watched) {
    let (link, heard) = Link::new(Token::new("host").unwrap(), cloud.clone());
    let heard = patient(link.clone(), heard, cloud.clone());
    let table = format!("{}={},{}={}", WORKERS[0], HOSTS[0], WORKERS[1], HOSTS[1]);
    let fleet = Fleet::start(Arc::new(cloud.clone()), link.clone(), heard, table, settings);
    (link, Watched { fleet: Arc::new(fleet), refusals: Arc::default() })
}

/// Стоит между `Link` и разводкой: пропажу heartbeat отдаёт, когда молчание дошло до срока этого воркера, а вернувшийся
/// раньше — ни пропажи, ни возврата.
fn patient(
    link: Link,
    mut heard: mpsc::UnboundedReceiver<LinkEvent>,
    cloud: Wrapped,
) -> mpsc::UnboundedReceiver<LinkEvent> {
    let (tell, told) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut waiting = HashSet::new();
        let pass = |event: LinkEvent| {
            let beat = match &event {
                LinkEvent::HeartbeatLost { worker } => Some((worker.clone(), true)),
                LinkEvent::HeartbeatBack { worker } => Some((worker.clone(), false)),
                LinkEvent::Dirty { .. } => None,
            };
            cloud.beats.lock().unwrap().extend(beat);
            // Получателя нет, когда защиту уронили.
            let _ = tell.send(event);
        };
        loop {
            tokio::select! {
                event = heard.recv() => match event {
                    Some(LinkEvent::HeartbeatLost { worker }) => drop(waiting.insert(worker)),
                    Some(LinkEvent::HeartbeatBack { worker }) if waiting.remove(&worker) => {}
                    Some(event) => pass(event),
                    None => return,
                },
                () = tokio::time::sleep(Duration::from_millis(10)), if !waiting.is_empty() => {}
            }
            let sharp = cloud.sharp.lock().unwrap().clone();
            let patience = |worker: &String| if sharp.contains(worker) { Duration::ZERO } else { PATIENCE };
            for worker in waiting.extract_if(|worker| link.heard(worker).1 >= patience(worker)) {
                pass(LinkEvent::HeartbeatLost { worker });
            }
        }
    });
    told
}

async fn rig(settings: Settings) -> Rig {
    let fake = Fake::start_free().await.expect("свободный адрес");
    let key = "secret".parse::<virtax::ApiKey>().expect("ключ");
    let client = Client::connect(&fake.ip().to_string().parse().expect("адрес API"), key).await.expect("клиент");
    let cloud = Wrapped {
        real: Virtax::new(client.clone()),
        hangs: Arc::default(),
        breaks: Arc::default(),
        refuses: Arc::default(),
        dropped: Arc::default(),
        inject: Arc::default(),
        deaf: Arc::default(),
        stops: Arc::default(),
        stalls: Arc::default(),
        slow_nodes: Arc::default(),
        holds: Arc::default(),
        late: Arc::default(),
        waiting: Arc::default(),
        unread: Arc::default(),
        silent: Arc::default(),
        failed: Arc::default(),
        sharp: Arc::default(),
        beats: Arc::default(),
        agent: Arc::default(),
        kill: Arc::default(),
        doomed: Arc::default(),
        unraised: Arc::default(),
        belated: Arc::default(),
        slow_decision: Arc::default(),
        together: Arc::default(),
        pool: Arc::default(),
        pool_asked: Arc::default(),
        seal: Arc::default(),
        unmarked: Arc::default(),
    };
    let (link, fleet) = fleet_of(&cloud, settings);
    let (releases, fault, past, mute, dies, promotes) = Default::default();
    Rig { fake: Arc::new(fake), client, cloud, link, fleet, at: 0, past, releases, fault, mute, dies, promotes }
}

impl Rig {
    async fn machine(&self) -> String {
        common::machine(&self.client).await
    }

    /// Хост воркера `n`: heartbeat каждые 100 мс и передача команд агенту.
    async fn host(&self, n: usize) -> Host {
        let peer: IpAddr = HOSTS[n].parse().unwrap();
        let (say, mut heard) = tokio::time::timeout(WITHIN, async {
            loop {
                let (say, said) = mpsc::unbounded_channel();
                // Пускают только после того, как прочитаны узлы.
                if let Ok(heard) = self.link.open(peer, UnboundedReceiverStream::new(said)) {
                    return (say, heard);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("поток принят");
        let mut tasks = JoinSet::new();
        let beat = say.clone();
        let beating = tasks.spawn(async move {
            for sequence in 0..=u64::MAX {
                let heartbeat = Heartbeat { worker: WORKERS[n].into(), sequence };
                let _ = beat.send(Ok(HostSaid { said: Some(Said::Heartbeat(heartbeat)) }));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        let relay = Relay {
            fake: self.fake.clone(),
            cloud: self.cloud.clone(),
            say: say.clone(),
            releases: self.releases.clone(),
            journal: self.fleet.journal().clone(),
            fault: self.fault.clone(),
            mute: self.mute.clone(),
            dies: self.dies.clone(),
            promotes: self.promotes.clone(),
        };
        tasks.spawn(async move {
            let mut calls = JoinSet::new();
            while let Some(Ok(command)) = heard.next().await {
                calls.spawn(relay.clone().forward(command));
            }
        });
        Host { say, beat: beating, _tasks: tasks }
    }

    /// Тест про молчание этого воркера: пропажа heartbeat доходит через 300 мс, как в `Link`.
    fn sharp(&self, n: usize) {
        self.cloud.sharp.lock().unwrap().insert(WORKERS[n].into());
    }

    /// Хост этого воркера с открытым потоком, но без heartbeat; о молчании разводка узнаёт сразу.
    async fn mute_host(&self, n: usize) -> Host {
        let host = self.host(n).await;
        self.sharp(n);
        host.beat.abort();
        host
    }

    /// Ждёт, пока разводке не скажут о heartbeat воркера `n`: пропал (`lost`) или вернулся.
    async fn beat_told(&self, n: usize, lost: bool) {
        tokio::time::timeout(WITHIN, async {
            while !self.cloud.beats.lock().unwrap().contains(&(WORKERS[n].into(), lost)) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("весть о heartbeat");
    }

    /// Хост воркера `n` замолкает, поток открыт, и разводка об этом уже знает.
    async fn hushes(&self, n: usize, host: &Host) {
        self.sharp(n);
        host.beat.abort();
        self.beat_told(n, true).await;
    }

    async fn quiet(&mut self) {
        let seen = tokio::time::timeout(Duration::from_millis(300), self.next()).await;
        assert!(seen.is_err(), "{seen:?}");
    }

    /// Событие кластера мимо настоящего потока.
    async fn inject(&self, event: CloudEvent) {
        let inject = self.cloud.inject.lock().unwrap().clone().expect("подписка");
        inject.send(event).await.expect("разводка жива");
    }

    /// Приложение отдаёт пакет, хост говорит `OutputDirty`.
    async fn dirty(&self, host: &Host, machine: &str, packet: &str) {
        let status = self.status(machine).await;
        self.fake.packet(machine, packet).expect("пакет");
        host.says_dirty(machine, status.boot_id);
    }

    async fn status(&self, machine: &str) -> StatusAnswer {
        let answer = tokio::time::timeout(WITHIN, async {
            loop {
                let asked = self.cloud.real.call(machine, guard::STATUS, StatusRequest {}.encode_to_vec()).await;
                if let Ok(answer) = asked {
                    return answer;
                }
            }
        });
        StatusAnswer::decode(answer.await.expect("агент").as_slice()).unwrap()
    }

    async fn next(&mut self) -> Event {
        let journal = self.fleet.journal();
        let mut grown = journal.grown();
        let read = tokio::time::timeout(WITHIN, async {
            loop {
                if let Some(event) = journal.read(self.at).into_iter().next() {
                    return event;
                }
                grown.changed().await.expect("журнал жив");
            }
        });
        let seen = read.await.unwrap_or_else(|_| panic!("тишина после {:#?}", self.past));
        self.at = seen.at;
        self.past.push(seen.clone());
        seen
    }

    /// Следующая смена состояния этой машины в `to`; отдаёт причину.
    async fn state(&mut self, machine: &str, to: State) -> String {
        loop {
            let seen = self.next().await;
            if let Some(What::State(change)) = seen.what
                && seen.unit == machine
                && change.to == i32::from(to)
            {
                return change.why;
            }
        }
    }

    async fn epoch(&mut self, machine: &str) -> EpochDone {
        loop {
            let seen = self.next().await;
            if let Some(What::Epoch(done)) = seen.what
                && seen.unit == machine
            {
                return done;
            }
        }
    }

    /// Эпоха, выпустившая пакеты.
    async fn released(&mut self, machine: &str) -> EpochDone {
        loop {
            let done = self.epoch(machine).await;
            if done.packets > 0 {
                return done;
            }
        }
    }

    async fn protected(&mut self, machine: &str) {
        self.fleet.protect(machine, WORKERS[1]);
        self.state(machine, State::Protected).await;
        self.epoch(machine).await;
    }

    async fn points_settle(&self, machine: &str, at_most: usize) {
        tokio::time::timeout(WITHIN, async {
            while self.cloud.points(machine).await.map_or(usize::MAX, |points| points.len()) > at_most {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("старые точки удалены");
    }
}

/// Машина на первом воркере под защитой и его хост.
async fn guarded() -> (Rig, String, Host) {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    let host = rig.host(0).await;
    rig.protected(&machine).await;
    (rig, machine, host)
}

#[derive(Clone)]
struct Relay {
    fake: Arc<Fake>,
    cloud: Wrapped,
    say: mpsc::UnboundedSender<Result<HostSaid, Status>>,
    releases: Arc<Mutex<Vec<Release>>>,
    journal: Arc<Journal>,
    fault: Arc<Mutex<String>>,
    mute: Arc<AtomicBool>,
    dies: Arc<AtomicU64>,
    promotes: Promotes,
}

impl Relay {
    async fn forward(self, command: CtrlSaid) {
        let CtrlSaid { call, machine, method, request, .. } = command;
        let release = || ReleaseRequest::decode(request.as_slice()).unwrap().epoch;
        let released = (method == ReleaseRequest::METHOD).then(release);
        if let Some(epoch) = released {
            let points = self.cloud.points(&machine).await.unwrap_or_default();
            let ready = points.iter().any(|point| {
                point.state == PointState::Ready && Mark::read(&point.labels).is_some_and(|mark| mark.epoch == epoch)
            });
            let sent = self.fake.sent(&machine).len();
            // Пока контроллер зовёт Release, окно не открывается: эпоха одна.
            let window = self.journal.units(&machine).iter().any(|unit| unit.window.is_some());
            let release = Release { machine: machine.clone(), epoch, ready, sent, window };
            self.releases.lock().unwrap().push(release);
        }
        if method == PromoteRequest::METHOD {
            let sent = self.fake.sent(&machine);
            self.promotes.lock().unwrap().push((machine.clone(), sent));
        }
        let agent = &self.cloud.agent;
        let window = || self.journal.units(&machine).iter().any(|unit| unit.window.is_some());
        let at_promote = method == PromoteRequest::METHOD && agent.mute_at_promote.load(Ordering::SeqCst);
        if at_promote || agent.mute_in_window.load(Ordering::SeqCst) && window() {
            agent.mute.store(true, Ordering::SeqCst);
        }
        let mut answered = Answered { call, ..Default::default() };
        let held = (released.is_some() || method == PromoteRequest::METHOD) && self.mute.load(Ordering::SeqCst);
        let asked = match held {
            true => Err(Status::unavailable("the call is held back")),
            false => self.cloud.call(&machine, &method, request).await,
        };
        if asked.is_ok() && released == Some(self.dies.load(Ordering::SeqCst)) {
            // Ответ уже в пути, а кластер о смерти ещё не говорит.
            self.cloud.deaf.store(true, Ordering::SeqCst);
            self.fake.kill_vmm(&machine).expect("VMM убит");
        }
        match asked {
            Ok(answer) => answered.answer = answer,
            // Здесь за хост отвечает `Inside/Call`. Настоящий спрашивает `Hosted` своего воркера и об этом отказе говорит
            // контроллеру кодом 5 (`relayed` в `host`).
            Err(status) if status.message().contains("no machine on this worker") => {
                (answered.code, answered.error) = (Code::NotFound as u32, status.message().to_owned());
            }
            Err(status) => (answered.code, answered.error) = (status.code() as u32, status.message().to_owned()),
        }
        let fault = self.fault.lock().unwrap().clone();
        if method == StatusRequest::METHOD && answered.code == 0 {
            let status = StatusAnswer::decode(answered.answer.as_slice()).unwrap();
            let dropped = self.cloud.dropped.load(Ordering::SeqCst);
            answered.answer = StatusAnswer { fault, dropped, ..status }.encode_to_vec();
        }
        let _ = self.say.send(Ok(HostSaid { said: Some(Said::Answered(answered)) }));
    }
}

#[tokio::test]
async fn forty_epochs_release_only_after_their_point_is_ready() {
    let (mut rig, machine, host) = guarded().await;
    let mut packets = Vec::new();
    let mut last = 1;
    for n in 0..40 {
        let packet = format!("p{n}");
        if n == 20 {
            // Обрыв посреди эпохи: точка снята, но ещё не готова.
            rig.fake.set_delays(Delays { ready: Duration::from_millis(300), ..Delays::default() });
        }
        rig.dirty(&host, &machine, &packet).await;
        packets.push(packet);
        if n == 20 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(rig.fake.sent(&machine).len(), n, "эпоха ещё идёт");
            rig.fake.cut();
            rig.fake.set_delays(Delays::default());
        }
        let done = rig.released(&machine).await;
        assert!(done.epoch > last && !done.base, "{done:?}");
        last = done.epoch;
        assert_eq!((done.packets, done.chain), (1, n as u32 + 1));
        assert!(done.seal_us > 0 && done.confirm_us > 0 && done.release_us > 0, "{done:?}");
        assert_eq!(rig.fake.sent(&machine), packets);
        let releases = rig.releases.lock().unwrap().clone();
        let release = releases.iter().find(|r| r.epoch == done.epoch && r.machine == machine).expect("Release");
        assert_eq!(release.sent, n, "до Release пакет не уходил");
        rig.points_settle(&machine, 2).await;
    }
    let releases = rig.releases.lock().unwrap();
    assert!(releases.iter().all(|release| release.ready), "{releases:?}");
}

#[tokio::test]
async fn hanging_capture_holds_neither_events_nor_the_neighbour() {
    let mut rig = rig(settings()).await;
    let (stuck, other) = (rig.machine().await, rig.machine().await);
    let host = rig.host(0).await;
    rig.protected(&stuck).await;
    rig.protected(&other).await;
    *rig.cloud.hangs.lock().unwrap() = Some(stuck.clone());
    rig.dirty(&host, &stuck, "held").await;
    for n in 0..3 {
        rig.dirty(&host, &other, &format!("p{n}")).await;
        rig.released(&other).await;
    }
    assert!(rig.fake.sent(&stuck).is_empty());
    // Остановка в обход контроллера доходит и до машины с висящим вызовом.
    rig.client.machine(stuck.as_str()).stop().force().await.expect("остановка");
    let why = rig.state(&stuck, State::Fencing).await;
    assert_eq!(why, format!("the machine stopped on {}", WORKERS[0]));
}

#[tokio::test]
async fn failed_point_is_told_and_the_epoch_is_captured_again() {
    let (mut rig, machine, host) = guarded().await;
    rig.cloud.breaks.store(true, Ordering::SeqCst);
    rig.dirty(&host, &machine, "p").await;
    let failed = loop {
        if let Some(What::PointFailed(failed)) = rig.next().await.what {
            break failed;
        }
    };
    assert_eq!(failed.why, "the pool is full");
    assert_eq!(rig.released(&machine).await.epoch, failed.epoch);
    assert_eq!(rig.fake.sent(&machine), ["p"]);
}

#[tokio::test]
async fn lost_stream_suspects_then_goes_around_and_dead_node_fences() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    let (host, stranger) = (rig.host(0).await, rig.host(1).await);
    rig.protected(&machine).await;
    rig.sharp(0);

    // Чужой воркер о машине не говорит: принятый чужой boot_id увёл бы её в FENCING.
    let dirty = OutputDirty { machine: machine.clone(), held: 1, boot_id: "чужой".into() };
    stranger.say.send(Ok(HostSaid { said: Some(Said::Dirty(dirty)) })).unwrap();
    rig.quiet().await;

    drop(host);
    rig.state(&machine, State::Suspect).await;
    assert_eq!(rig.state(&machine, State::Protected).await, "the agent answered over the fallback path");
    // OutputDirty сказать некому: вывод находит опрос Status.
    rig.fake.packet(&machine, "quiet").expect("пакет");
    rig.released(&machine).await;
    assert_eq!(rig.fake.sent(&machine), ["quiet"]);

    // Старая машина не останавливается, и failover стоит в FENCING.
    rig.fake.set_delays(Delays { stop: HOUR, ..Delays::default() });
    rig.inject(CloudEvent::NodeHealth { node: WORKERS[0].into(), alive: false }).await;
    assert_eq!(rig.state(&machine, State::Fencing).await, format!("node {} is dead", WORKERS[0]));
    assert!(matches!(rig.next().await.what, Some(What::Failover(step)) if step.step() == Step::Verdict));
    // Повтор во время failover защиту заново не заводит: прошлому поколению выпускать нечего. Сменить резервный воркер
    // уже нельзя.
    for (standby, expected) in
        [(WORKERS[1], Ok(())), (WORKERS[0], Err(Code::FailedPrecondition)), ("worker-9", Err(Code::FailedPrecondition))]
    {
        let answer = rig.fleet.protect(&machine, standby).recv().await.expect("ответ");
        assert_eq!(answer.map_err(|e| e.code()), expected, "{standby}");
    }
    rig.quiet().await;
}

#[tokio::test]
async fn unfit_machines_are_refused_with_a_reason() {
    let mut rig = rig(Settings { arm_within: Duration::from_secs(2), ..settings() }).await;
    let _host = rig.host(0).await;
    let boot = rig.client.disks().from_image("library/redis:8").wait().await.expect("диск");
    let efi = rig.client.machines().create_efi(&boot.id, Size::default()).await.expect("efi").id.to_string();
    let stopped = rig.machine().await;
    rig.client.machine(stopped.as_str()).stop().force().wait().await.expect("остановка");
    let good = rig.machine().await;

    for (machine, standby, expected) in [
        ("mch-none", WORKERS[1], "no such machine: mch-none"),
        (efi.as_str(), WORKERS[1], "not an oci machine"),
        (stopped.as_str(), WORKERS[1], "is not running"),
        (good.as_str(), "worker-9", "no such standby worker: worker-9"),
    ] {
        rig.fleet.protect(machine, standby);
        let why = rig.state(machine, State::Failed).await;
        assert!(why.contains(expected), "{why}");
    }

    // Отказ получают все, кто ждал подготовки.
    let twice = [(); 2].map(|()| rig.fleet.protect(&good, "worker-9"));
    for mut call in twice {
        let refused = call.recv().await.expect("ответ").expect_err("отказ");
        assert_eq!(refused.code(), Code::FailedPrecondition);
    }
    rig.state(&good, State::Failed).await;

    *rig.fault.lock().unwrap() = "the rule is not up".into();
    rig.fleet.protect(&good, WORKERS[1]);
    let why = rig.state(&good, State::Failed).await;
    assert!(why.contains("the rule is not up"), "{why}");
    rig.fault.lock().unwrap().clear();
    // После отказа защиту можно начать заново.
    rig.protected(&good).await;

    rig.fake.set_delays(Delays { guest: HOUR, ..Delays::default() });
    let mute = rig.machine().await;
    rig.fleet.protect(&mute, WORKERS[1]);
    let why = rig.state(&mute, State::Failed).await;
    assert!(why.contains("the agent does not answer"), "{why}");
}

#[tokio::test]
async fn new_run_of_the_controller_numbers_epochs_above_the_old_ones() {
    let (mut rig, machine, host) = guarded().await;
    rig.dirty(&host, &machine, "before").await;
    let before = rig.released(&machine).await.epoch;

    (rig.link, rig.fleet) = fleet_of(&rig.cloud, settings());
    rig.at = 0;
    drop(host);
    let host = rig.host(0).await;
    rig.fleet.protect(&machine, WORKERS[1]);
    let base = rig.epoch(&machine).await;
    assert!(base.base && base.epoch > before, "{base:?} после {before}");
    rig.dirty(&host, &machine, "after").await;
    rig.released(&machine).await;
    assert_eq!(rig.fake.sent(&machine), ["before", "after"]);
}

#[tokio::test]
async fn heartbeat_lost_before_the_base_point_is_the_reason_of_suspect() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    let _host = rig.mute_host(0).await;
    // Heartbeat пропадает через 300 мс молчания.
    tokio::time::sleep(Duration::from_millis(500)).await;
    rig.fleet.protect(&machine, WORKERS[1]);
    let why = rig.state(&machine, State::Suspect).await;
    assert_eq!(why, format!("heartbeat of {} is lost", WORKERS[0]));
}

#[tokio::test]
async fn machine_stopped_during_preparation_is_noticed() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    let _host = rig.host(0).await;
    *rig.cloud.stops.lock().unwrap() = Some((rig.client.clone(), machine.clone()));
    rig.fleet.protect(&machine, WORKERS[1]);
    let why = rig.state(&machine, State::Failed).await;
    assert_eq!(why, format!("the machine stopped on {}", WORKERS[0]));
}

#[tokio::test]
async fn restarted_agent_refuses_release_and_the_next_epoch_opens_the_output() {
    let (mut rig, machine, host) = guarded().await;
    rig.fake.set_delays(Delays { ready: Duration::from_millis(400), ..Delays::default() });
    rig.dirty(&host, &machine, "old").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.agent_restarts(&machine).await;
    rig.fake.set_delays(Delays::default());
    rig.dirty(&host, &machine, "new").await;
    rig.released(&machine).await;
    // Очередь убитого агента пропала вместе с ним.
    assert_eq!(rig.fake.sent(&machine), ["new"]);
}

#[tokio::test]
async fn reread_catches_up_with_events_that_passed_by() {
    let (mut rig, machine, host) = guarded().await;
    rig.cloud.deaf.store(true, Ordering::SeqCst);
    rig.fake.set_delays(Delays { ready: Duration::from_millis(200), ..Delays::default() });
    rig.dirty(&host, &machine, "p").await;
    // Точка этой эпохи готова — вторая после базовой, — но сказать об этом некому.
    tokio::time::timeout(WITHIN, async {
        loop {
            let points = rig.cloud.points(&machine).await.expect("точки");
            if points.iter().filter(|point| point.state == PointState::Ready).count() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("точка эпохи готова");
    rig.quiet().await;
    assert!(rig.fake.sent(&machine).is_empty());
    rig.inject(CloudEvent::Reread).await;
    rig.released(&machine).await;
    assert_eq!(rig.fake.sent(&machine), ["p"]);

    rig.client.machine(machine.as_str()).stop().force().wait().await.expect("остановка");
    rig.quiet().await;
    rig.inject(CloudEvent::Reread).await;
    rig.state(&machine, State::Fencing).await;
}

/// Помечает машину, как прошлый запуск, и заводит новый контроллер.
async fn restart_over_a_marked_machine(rig: &mut Rig, machine: &str, settings: Settings) {
    rig.cloud.set_standby(machine, WORKERS[1], None).await.expect("метка");
    (rig.link, rig.fleet) = fleet_of(&rig.cloud, settings);
    rig.at = 0;
}

#[tokio::test]
async fn marked_machine_is_shown_even_if_the_operator_came_before_the_list() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    rig.fake.set_delays(Delays { guest: HOUR, ..Delays::default() });
    let settings = Settings { arm_within: Duration::from_secs(2), ..settings() };
    restart_over_a_marked_machine(&mut rig, &machine, settings).await;
    // Без ожиданий между запуском и вызовом: список помеченных ещё не прочитан.
    let mut call = rig.fleet.protect(&machine, WORKERS[1]);
    let refused = call.recv().await.expect("ответ оператору").expect_err("агент молчит");
    assert_eq!(refused.code(), Code::FailedPrecondition);
    let units = rig.fleet.journal().units("");
    let [unit] = &units[..] else { panic!("{units:?}") };
    assert_eq!(unit.state(), State::Failed);
    assert!(unit.alarm.contains("the agent does not answer"), "{unit:?}");
}

#[tokio::test]
async fn failed_marked_machine_is_protected_again_with_a_fresh_alarm() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    *rig.fault.lock().unwrap() = "the rule is not up".into();
    restart_over_a_marked_machine(&mut rig, &machine, settings()).await;
    let _host = rig.host(0).await;
    rig.state(&machine, State::Failed).await;
    let failed = rig.fleet.journal().units("").remove(0);
    assert!(failed.alarm.contains("the rule is not up"), "{failed:?}");

    rig.fault.lock().unwrap().clear();
    rig.fleet.protect(&machine, WORKERS[0]).recv().await.expect("ответ").expect("Protect");
    rig.state(&machine, State::Protected).await;
    let again = rig.fleet.journal().units("").remove(0);
    assert!(again.alarm.contains("only from a VMM crash"), "{again:?}");
}

/// SPEC §3.5: `FAILED` — с тревогой и у защиты, которую не начали и в `Status` не показали. Снимает её удачный `Protect`.
#[tokio::test]
async fn refused_protection_is_an_alarm_until_a_protect_succeeds() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    let _host = rig.host(0).await;
    *rig.fault.lock().unwrap() = "the rule is not up".into();
    let mut last = String::new();
    for (standby, why) in [
        (WORKERS[1], "the agent does not hold output: the rule is not up"),
        ("worker-9", "no such standby worker: worker-9"),
    ] {
        rig.fleet.protect(&machine, standby);
        last = format!("protection did not start: {why}");
        assert_eq!(rig.told(alarm).await, Alarm { text: last.clone(), raised: true });
        assert_eq!(rig.state(&machine, State::Failed).await, why);
        assert!(rig.fleet.journal().units("").is_empty());
    }
    rig.fault.lock().unwrap().clear();
    rig.fleet.protect(&machine, WORKERS[1]);
    assert_eq!(rig.told(alarm).await, Alarm { text: last, raised: false });
    rig.state(&machine, State::Protected).await;
    assert_eq!(rig.unit().alarm, "");
}

/// A-44: сеть со своим блоком сама раздаёт адреса, которые `Create` назвать не даст. Без блока (`NETWORK`) проверять
/// нечего: так защищают все прочие тесты.
#[tokio::test]
async fn protect_refuses_a_machine_whose_address_cannot_be_named() {
    let mut rig = rig(settings()).await;
    let network = rig.client.networks().create().name("own").range("10.140.0.0/24").await.expect("сеть").id;
    // Без названного адреса подделка, как virtax, берёт наименьший свободный: все 256 по порядку.
    let mut machines = Vec::new();
    for _ in 0..256 {
        let boot = rig.client.disks().from_image("library/redis:8").wait().await.expect("диск");
        let net = Net::new("net0", network.clone());
        let create = rig.client.machines().create_oci(&boot.id, Size::default()).net(net).on(WORKERS[0]);
        match tokio::time::timeout(WITHIN, create.wait()).await.expect("вовремя").expect("машина") {
            virtax::Arrival::Arrived(machine) => machines.push(machine.id.to_string()),
            other => panic!("машина не дошла: {other:?}"),
        }
    }
    for (n, machine) in [(0, &machines[0]), (1, &machines[1]), (255, &machines[255])] {
        let refused = rig.refused(machine).await;
        assert_eq!(refused.code(), Code::FailedPrecondition);
        let words = refused.message();
        assert!(
            words.contains(&format!("address 10.140.0.{n} of card net0")) && words.contains("explicit address"),
            "{words}"
        );
        let now = rig.client.machine(machine.as_str()).get().await.expect("машина");
        assert!(now.inside.is_none_or(|inside| inside.services.iter().all(|s| s.service != GUEST_SERVICE)));
        assert!(now.labels.is_empty(), "{:?}", now.labels);
    }
    let _host = rig.host(0).await;
    rig.protected(&machines[2]).await;
}

/// Точка снята уже после перезагрузки, между `Seal` и снимком: её память не той загрузки, что в метке. Эпоху её никто не
/// выпускал, и поднимать надо из предыдущей.
#[tokio::test]
async fn point_taken_after_a_reboot_is_passed_over_for_the_previous_one() {
    let Doomed { mut rig, unit, hosts, port, epoch, old } = doomed(settings()).await;
    let mark = Mark { term: 1, epoch: 1000, boot_id: "прежняя загрузка".into() };
    let point = rig.cloud.capture(&unit, &mark).await.expect("снимок").id.to_string();
    rig.client.point(point.as_str()).ready().await.expect("готова");

    drop(hosts);
    restart(&mut rig).await;
    let _hosts = [rig.host(0).await, rig.host(1).await];
    let why = rig.state(&unit, State::Fencing).await;
    assert_eq!(why, "the machine rebooted: its boot_id changed");
    rig.state(&unit, State::Protected).await;
    // Дважды поднята из негодной, и оба раза загрузка одна и та же.
    rig.moved(&old, &port, 4, epoch, WORKERS[1]).await;
    assert!([2, 3].iter().all(|term| rig.steps(*term).iter().all(|step| step.epoch == 1000)));
}

/// Воркера, названного прошлым запуском, больше нет в кластере: машина жива, и вывод надо открыть.
#[tokio::test]
async fn standby_that_left_the_cluster_is_an_alarm_and_the_protection_goes_on() {
    let (mut rig, machine, host) = guarded().await;
    rig.cloud.set_standby(&machine, "worker-9", None).await.expect("метка");
    drop(host);
    restart(&mut rig).await;
    let host = rig.host(0).await;
    rig.state(&machine, State::Protected).await;
    rig.dirty(&host, &machine, "after").await;
    rig.released(&machine).await;
    let now = rig.unit();
    assert!(now.standby == "worker-9" && now.alarm == dead_standby("worker-9"), "{now:?}");
    rig.fleet.protect(&machine, WORKERS[1]).recv().await.expect("ответ").expect("Protect");
    assert_eq!((rig.unit().standby.as_str(), rig.unit().alarm.as_str()), (WORKERS[1], ""));
    assert_eq!(rig.record(&machine).await.labels["lazarus.standby"], WORKERS[1]);
}

#[tokio::test]
async fn standby_that_died_without_the_controller_is_an_alarm_until_it_is_back() {
    let (mut rig, machine, host) = guarded().await;
    drop(host);
    rig.killed(1, |worker| !worker.alive).await;
    restart(&mut rig).await;
    let _host = rig.host(0).await;
    rig.state(&machine, State::Protected).await;
    assert_eq!(rig.unit().alarm, dead_standby(WORKERS[1]));
    rig.fake.return_worker(WORKERS[1]);
    rig.becomes(|unit| unit.alarm.is_empty()).await;
    assert_eq!(rig.unit().state(), State::Protected);
}

fn dead_standby(worker: &str) -> String {
    format!("standby worker {worker} is dead: nowhere to restore the machine")
}

impl Rig {
    /// О мёртвом резервном воркере сказано один раз, и эпохи идут; вернулся — тревога снята. Всё это время `PROTECTED`.
    async fn standby_dead_then_back(&mut self, host: &Host, machine: &str) {
        for packet in ["one", "two", "three"] {
            self.dirty(host, machine, packet).await;
            self.released(machine).await;
        }
        assert_eq!((self.unit().state(), self.unit().alarm), (State::Protected, dead_standby(WORKERS[1])));
        self.fake.return_worker(WORKERS[1]);
        self.told(|what| alarm(what).filter(|alarm| !alarm.raised)).await;
        self.untouched(machine, host).await;
        let told = [true, false].map(|raised| Alarm { text: dead_standby(WORKERS[1]), raised });
        assert_eq!(self.alarms(), told);
    }
}

/// SPEC §4.6, строка «`worker-2` умер».
#[tokio::test]
async fn standby_that_dies_is_one_alarm_until_it_is_back_and_epochs_go_on() {
    // Ответ о пуле тревоги пересматривает тоже: здесь он не поможет.
    let (mut rig, machine, host) = guarded_with(Settings { pool_every: HOUR, ..settings() }).await;
    rig.killed(1, |worker| !worker.alive).await;
    rig.told(alarm).await;
    rig.fleet.protect(&machine, WORKERS[1]).recv().await.expect("ответ").expect("Protect");
    rig.standby_dead_then_back(&host, &machine).await;
}

#[tokio::test]
async fn protect_with_a_dead_standby_succeeds_with_an_alarm_that_another_standby_lifts() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    let host = rig.host(0).await;
    rig.killed(1, |worker| !worker.alive).await;
    rig.fleet.protect(&machine, WORKERS[1]).recv().await.expect("ответ").expect("Protect");
    assert_eq!(rig.unit().alarm, dead_standby(WORKERS[1]));
    rig.state(&machine, State::Protected).await;
    rig.standby_dead_then_back(&host, &machine).await;

    rig.killed(1, |worker| !worker.alive).await;
    rig.told(alarm).await;
    rig.fleet.protect(&machine, WORKERS[0]).recv().await.expect("ответ").expect("Protect");
    assert!(rig.unit().alarm.contains("only from a VMM crash"), "{:?}", rig.unit());
    assert!(!rig.unit().alarm.contains("is dead"), "{:?}", rig.unit());
}

/// Агент молчит, и подготовка не кончается: резервный меняют и до неё. Прежний назвал — ждёт ответа агента.
#[tokio::test]
async fn standby_is_changed_before_the_agent_of_a_continued_protection_answers() {
    let (mut rig, machine, host) = guarded().await;
    rig.cloud.set_standby(&machine, "worker-9", None).await.expect("метка");
    drop(host);
    rig.cloud.agent.mute.store(true, Ordering::SeqCst);
    restart(&mut rig).await;
    let _hosts = [rig.host(0).await, rig.host(1).await];
    let mut same = rig.fleet.protect(&machine, "worker-9");
    let unknown = rig.fleet.protect(&machine, "worker-8").recv().await.expect("ответ").expect_err("нет такого");
    assert!(unknown.message().contains("no such standby worker: worker-8"), "{unknown}");
    let mut repeated = None;
    for standby in [WORKERS[0], WORKERS[1]] {
        rig.fleet.protect(&machine, standby).recv().await.expect("ответ").expect("Protect");
        assert_eq!((rig.unit().state(), rig.unit().standby.as_str()), (State::Arming, standby));
        assert_eq!(rig.record(&machine).await.labels["lazarus.standby"], standby);
        // Прежний назвали раньше, чем сменили: поздний Protect он не отменит, хотя такой воркер в кластере есть.
        repeated.get_or_insert_with(|| rig.fleet.protect(&machine, standby));
    }
    assert!(same.try_recv().is_err(), "агент ещё молчит");
    rig.cloud.agent.mute.store(false, Ordering::SeqCst);
    for mut earlier in [same, repeated.expect("второй")] {
        earlier.recv().await.expect("ответ").expect("Protect");
    }
    rig.state(&machine, State::Protected).await;
    let (now, label) = (rig.unit(), rig.record(&machine).await.labels["lazarus.standby"].clone());
    assert_eq!((now.standby.as_str(), label.as_str(), now.alarm.as_str()), (WORKERS[1], WORKERS[1], ""));
}

/// `Protect` с другим резервным и метка открытого окна правят метки машины разом: целы обе.
#[tokio::test]
async fn standby_changed_as_a_window_opens_keeps_both_labels() {
    let (mut rig, machine, host) = brisk_guarded(two()).await;
    *rig.cloud.together.lock().unwrap() = Some(Arc::new(Barrier::new(2)));
    window_of_two(&mut rig, &host, &machine).await;
    rig.fleet.protect(&machine, WORKERS[0]).recv().await.expect("ответ").expect("Protect");
    *rig.cloud.together.lock().unwrap() = None;
    // Точки удаляют только после метки окна.
    rig.points_settle(&machine, 1).await;
    let labels = rig.record(&machine).await.labels;
    let label = |key: &str| labels.get(key).map(String::as_str);
    assert_eq!((label("lazarus.standby"), label("lazarus.window")), (Some(WORKERS[0]), Some("WINDOW_KIND_GENERATION")));
}

/// Приговор прочли, контроллер тут же убит, а точка начатой эпохи стала готовой: `E_last` та же, что в приговоре.
#[tokio::test]
async fn point_that_got_ready_after_the_verdict_is_not_taken_by_the_next_controller() {
    let Doomed { mut rig, unit, hosts, epoch, old, .. } = doomed(settings()).await;
    let point = rig.unit().point;
    rig.fake.set_delays(Delays { ready: Duration::from_millis(500), stop: HOUR, ..Delays::default() });
    rig.dirty(hosts[0].as_ref().expect("хост"), &unit, "held").await;
    tokio::time::timeout(WITHIN, async { while rig.marked(&unit).await.last() == Some(&epoch) {} })
        .await
        .expect("снимок");
    *rig.cloud.slow_decision.lock().unwrap() = Some(Duration::from_millis(100));
    rig.inject(CloudEvent::NodeHealth { node: WORKERS[0].into(), alive: false }).await;
    rig.step(2, Step::Verdict).await;
    rig.cloud.kill.dead.store(true, Ordering::SeqCst);
    let newer = async || {
        let points = rig.cloud.points(&unit).await.expect("точки");
        let ready = points.iter().filter(|point| point.state == PointState::Ready);
        ready.filter_map(|point| Mark::read(&point.labels)).any(|mark| mark.epoch > epoch)
    };
    tokio::time::timeout(WITHIN, async { while !newer().await {} }).await.expect("точка новее готова");

    rig.fake.set_delays(Delays::default());
    rig.fake.kill_vmm(&unit).expect("VMM убит");
    let _hosts = relieve(&mut rig, hosts).await;
    rig.state(&unit, State::Protected).await;
    let steps = rig.steps(2);
    assert!(rig.unit().term == 2 && steps.iter().all(|step| step.epoch == epoch), "{epoch}: {steps:?}");
    assert_eq!(rig.record(&rig.unit().machine).await.labels["lazarus.point"], point);
    rig.gone(&old).await;
}

/// Готовых точек у эпохи бывает две: повтор `Capture` после тайм-аута. Решение записано на одной, из неё и поднимают.
#[tokio::test]
async fn twin_of_the_decided_point_is_not_taken_by_the_next_controller() {
    let Doomed { mut rig, unit, hosts, old, .. } = doomed(settings()).await;
    let decided = rig.unit().point;
    rig.twin(&unit, &decided).await;

    rig.cloud.kill.arm(Some(("raise".to_owned(), 1)));
    rig.fake.kill_vmm(&unit).expect("VMM убит");
    rig.controller_killed().await;
    let [made] = &rig.machines().await[..] else { panic!("старой машины нет, новая одна") };
    let _hosts = relieve(&mut rig, hosts).await;
    rig.state(&unit, State::Protected).await;
    assert_eq!((rig.unit().machine, rig.unit().term), (made.clone(), 2));
    assert_eq!(rig.record(made).await.labels["lazarus.point"], decided);
    rig.gone(&old).await;
}

#[tokio::test]
async fn machine_rebooted_without_the_controller_is_failed_over() {
    let Doomed { mut rig, unit, hosts, port, epoch, old } = doomed(settings()).await;
    let boot = rig.status(&unit).await.boot_id;
    (rig.link, rig.fleet) = fleet_of(&rig.cloud, Settings { cloud_timeout: Duration::ZERO, ..settings() });
    drop(hosts);
    rig.reboot(WORKERS[0]);
    tokio::time::timeout(WITHIN, async { while rig.status(&unit).await.boot_id == boot {} }).await.expect("загрузка");
    rig.fake.packet(&unit, "after").expect("пакет");
    restart(&mut rig).await;
    let _hosts = [rig.host(0).await, rig.host(1).await];
    rig.failed_over(&unit).await;
    let new = rig.moved(&old, &port, 2, epoch, WORKERS[1]).await;
    assert_eq!((rig.fake.written(&new), rig.fake.sent(&unit)), (vec!["before".to_owned()], vec!["before".to_owned()]));
}

const SECRET: &str = "operator";

type Asker = OperatorClient<Channel>;

/// `Operator` этой защиты на настоящем порту.
async fn operator(rig: &Rig) -> (Asker, JoinSet<()>) {
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).expect("порт");
    let address = incoming.local_addr().expect("адрес");
    let operator = Operator::new(Token::new(SECRET).unwrap(), rig.fleet.clone()).service();
    let mut server = JoinSet::new();
    server.spawn(async move { Server::builder().add_service(operator).serve_with_incoming(incoming).await.unwrap() });
    let client = OperatorClient::connect(format!("http://{address}")).await.expect("соединение");
    (client, server)
}

fn protect(machine: &str, standby: &str) -> Request<ProtectRequest> {
    signed(ProtectRequest { machine: machine.into(), standby: standby.into() }, SECRET)
}

async fn units(operator: &mut Asker) -> UnitsAnswer {
    operator.status(signed(UnitsRequest::default(), SECRET)).await.expect("Status").into_inner()
}

/// Всё, что журнал помнит после `after`.
async fn journal(operator: &mut Asker, run: &str, after: u64) -> Vec<Event> {
    let asked = EventsRequest { after, follow: false, run: run.into() };
    let events = operator.events(signed(asked, SECRET)).await.expect("Events").into_inner();
    events.map(|event| event.expect("событие")).collect().await
}

#[tokio::test]
async fn operator_protects_and_reports_and_the_journal_resumes_from_a_place() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    let host = rig.host(0).await;
    let (mut operator, _server) = operator(&rig).await;
    let follow = EventsRequest { follow: true, ..Default::default() };
    let mut live = operator.events(signed(follow, SECRET)).await.expect("Events").into_inner();

    let unit = operator.protect(protect(&machine, WORKERS[1])).await.expect("Protect").into_inner().unit;
    let unit = unit.expect("машина");
    assert_eq!((unit.machine.as_str(), unit.standby.as_str(), unit.term), (machine.as_str(), WORKERS[1], 1));
    assert!(matches!(unit.state(), State::Arming | State::Protected), "{unit:?}");
    rig.state(&machine, State::Protected).await;
    rig.cloud.breaks.store(true, Ordering::SeqCst);
    rig.cloud.refuses.store(true, Ordering::SeqCst);
    rig.cloud.dropped.store(3, Ordering::SeqCst);
    rig.dirty(&host, &machine, "p").await;
    let done = rig.released(&machine).await;

    let status = units(&mut operator).await;
    let [unit] = &status.units[..] else { panic!("{status:?}") };
    assert_eq!((unit.state(), unit.epoch, unit.chain), (State::Protected, done.epoch, 1));
    assert!(!unit.point.is_empty() && unit.alarm.is_empty() && status.now_us > 0);
    let counters = unit.counters.expect("счётчики");
    assert_eq!((counters.epochs, counters.packets_released, counters.points_failed), (2, 1, 1));
    assert_eq!((counters.captures_refused, counters.packets_dropped), (1, 3));
    let worker = status.workers.iter().find(|worker| worker.name == WORKERS[0]).expect("воркер");
    assert!(worker.alive && worker.linked && worker.silent_ms < 300, "{worker:?}");
    // У второго воркера хоста нет: потока нет, молчит с запуска.
    let idle = status.workers.iter().find(|worker| worker.name == WORKERS[1]).expect("второй воркер");
    assert!(!idle.linked && idle.silent_ms > 0, "{idle:?}");
    for (asked, found) in [(machine.as_str(), 1), ("mch-none", 0)] {
        let request = signed(UnitsRequest { unit: asked.into() }, SECRET);
        let answer = operator.status(request).await.expect("Status").into_inner();
        assert_eq!(answer.units.len(), found, "{asked}");
    }

    // Счётчик агента растёт с запуска: прибавляется только прирост.
    rig.cloud.dropped.store(5, Ordering::SeqCst);
    rig.dirty(&host, &machine, "q").await;
    rig.released(&machine).await;
    assert_eq!(units(&mut operator).await.units[0].counters.expect("счётчики").packets_dropped, 5);

    // Повтор — успех; новый резервный воркер должен быть в кластере. Свой воркер годится, но с тревогой.
    operator.protect(protect(&machine, WORKERS[1])).await.expect("повтор");
    let unfit = operator.protect(protect(&machine, "worker-9")).await.expect_err("нет такого");
    assert_eq!(unfit.code(), Code::FailedPrecondition);
    let same = operator.protect(protect(&machine, WORKERS[0])).await.expect("свой воркер").into_inner();
    let same = same.unit.expect("машина");
    assert_eq!(same.standby, WORKERS[0]);
    assert!(same.alarm.contains("only from a VMM crash"), "{same:?}");
    let moved = operator.protect(protect(&machine, WORKERS[1])).await.expect("обратно").into_inner();
    let moved = moved.unit.expect("машина");
    assert_eq!(moved.standby, WORKERS[1]);
    assert!(moved.alarm.is_empty(), "{moved:?}");

    let all = journal(&mut operator, "", 0).await;
    assert_eq!(all.iter().map(|event| event.at).collect::<Vec<_>>(), (1..=all.len() as u64).collect::<Vec<_>>());
    assert!(all.iter().all(|event| event.run == status.run && event.unit == machine));
    assert_eq!(journal(&mut operator, &status.run, 3).await, all[3..]);
    // Место чужого запуска не в счёт.
    assert_eq!(journal(&mut operator, "прошлый", 3).await, all);
    for expected in &all {
        let event = tokio::time::timeout(WITHIN, live.next()).await.expect("вовремя").expect("поток");
        assert_eq!(&event.expect("событие"), expected);
    }
}

#[tokio::test]
async fn operator_refuses_with_a_reason_and_without_its_token() {
    let rig = rig(Settings { arm_within: Duration::from_secs(2), ..settings() }).await;
    let _host = rig.host(0).await;
    let machine = rig.machine().await;
    let (mut operator, _server) = operator(&rig).await;

    let none = operator.protect(protect("mch-none", WORKERS[1])).await.expect_err("нет машины");
    assert_eq!((none.code(), none.message()), (Code::NotFound, "no such machine: mch-none"));
    let unfit = operator.protect(protect(&machine, "worker-9")).await.expect_err("нет воркера");
    assert_eq!((unfit.code(), unfit.message()), (Code::FailedPrecondition, "no such standby worker: worker-9"));
    assert!(units(&mut operator).await.units.is_empty());
    // Отказ не мешает начать заново.
    operator.protect(protect(&machine, WORKERS[1])).await.expect("Protect");

    for token in ["host", ""] {
        let asked = ProtectRequest { machine: machine.clone(), standby: WORKERS[1].into() };
        let codes = [
            operator.protect(signed(asked, token)).await.map(drop),
            operator.status(signed(UnitsRequest::default(), token)).await.map(drop),
            operator.events(signed(EventsRequest::default(), token)).await.map(drop),
        ];
        for answer in codes {
            let refused = answer.expect_err("чужой токен");
            assert_eq!(
                (refused.code(), refused.message()),
                (Code::Unauthenticated, "this service needs its own token")
            );
        }
    }
    let bare = operator.status(UnitsRequest::default()).await.expect_err("без токена");
    assert_eq!(bare.code(), Code::Unauthenticated);
}

/// `Protect` пришёл, когда защиту уже бросают: его никто не прочтёт, и за исполнителя отвечает сам `Operator`.
#[tokio::test]
async fn protect_that_came_as_protection_ends_is_told_where_the_reason_is() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    let _host = rig.host(0).await;
    rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    rig.fleet.protect(&machine, WORKERS[1]).recv().await.expect("ответ").expect("Protect");
    let operator = Operator::new(Token::new(SECRET).unwrap(), rig.fleet.clone());
    let again = protect(&machine, WORKERS[1]);
    let (tell, told) = tokio::sync::oneshot::channel();
    // Метка `FAILED` уже на машине, а исполнитель об этом ещё не знает. Первый опрос доводит вызов до его очереди.
    let asks = move || {
        let mut call = Box::pin(async move { operator.protect(again).await.map(drop) });
        assert!(call.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        assert!(tell.send(call).is_ok());
    };
    *rig.cloud.kill.blow.lock().unwrap() = Some(Box::new(asks));
    rig.cloud.kill.arm(Some(("set_failed".to_owned(), 1)));
    rig.fake.kill_vmm(&machine).expect("VMM убит");
    rig.state(&machine, State::Failed).await;
    let refused = told.await.expect("вызов").await.expect_err("защиты больше нет");
    let expected = (Code::FailedPrecondition, "protection ended, the reason is in the events");
    assert_eq!((refused.code(), refused.message()), expected);
}

#[tokio::test]
async fn restarted_controller_has_another_run() {
    let mut rig = rig(settings()).await;
    let (mut first, _server) = operator(&rig).await;
    let before = units(&mut first).await.run;
    (rig.link, rig.fleet) = fleet_of(&rig.cloud, settings());
    let (mut second, _server) = operator(&rig).await;
    assert_ne!(units(&mut second).await.run, before);
}

#[tokio::test]
async fn last_standby_wins_even_if_an_earlier_caller_left() {
    let (rig, machine, _host) = guarded().await;
    let (mut operator, _server) = operator(&rig).await;
    *rig.cloud.slow_nodes.lock().unwrap() = Some(Duration::from_millis(600));
    let abandoned =
        tokio::time::timeout(Duration::from_millis(200), operator.protect(protect(&machine, WORKERS[0]))).await;
    assert!(abandoned.is_err());
    let last = operator.protect(protect(&machine, WORKERS[1])).await.expect("второй").into_inner().unit.unwrap();
    assert_eq!(last.standby, WORKERS[1]);
    // Дольше медленного чтения узлов: ранний запрос не должен перебить поздний.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let now = units(&mut operator).await.units.remove(0);
    assert_eq!((now.standby.as_str(), now.alarm.as_str()), (WORKERS[1], ""));
}

#[tokio::test]
async fn protects_during_preparation_are_answered_and_the_last_standby_wins() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    let _host = rig.host(0).await;
    rig.fake.set_delays(Delays { guest: Duration::from_millis(500), ..Delays::default() });
    let calls = [WORKERS[1], WORKERS[0], WORKERS[1]].map(|standby| rig.fleet.protect(&machine, standby));
    for mut call in calls {
        assert!(call.recv().await.expect("ответ").is_ok());
    }
    rig.state(&machine, State::Protected).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(rig.fleet.journal().units("")[0].standby, WORKERS[1]);
}

#[tokio::test]
async fn protect_answers_before_the_base_point() {
    let rig = rig(settings()).await;
    let machine = rig.machine().await;
    let _host = rig.host(0).await;
    let (mut operator, _server) = operator(&rig).await;
    rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    let answered = tokio::time::timeout(WITHIN, operator.protect(protect(&machine, WORKERS[1]))).await;
    let unit = answered.expect("ответ не ждёт базовой точки").expect("Protect").into_inner().unit.unwrap();
    assert_eq!(unit.state(), State::Arming);
}

/// Публичный порт на машину. Стоянку под него заводит защита; [`parking`] — чтобы не ждать её.
async fn published(rig: &Rig, machine: &str) -> String {
    let public = rig.client.ports().allocate("public", PortProtocol::Tcp);
    let public = public.to(Target::new(machine, "net0", 6379)).await.expect("порт");
    public.id.to_string()
}

async fn parking(rig: &Rig) {
    rig.cloud.failover().parking(&["net0".to_owned()]).await.expect("стоянка");
}

/// Защищённая машина с обоими хостами, публичным портом и стоянкой.
async fn served(rig: &mut Rig) -> (String, [Option<Host>; 2], String) {
    let placed = placed(rig).await;
    rig.protected(&placed.0).await;
    placed
}

/// То же без защиты.
async fn placed(rig: &mut Rig) -> (String, [Option<Host>; 2], String) {
    let unit = rig.machine().await;
    let hosts = [Some(rig.host(0).await), Some(rig.host(1).await)];
    let port = published(rig, &unit).await;
    parking(rig).await;
    (unit, hosts, port)
}

/// Что из `Status` обязано пережить рестарт: счёт каждый запуск ведёт свой.
fn seen(unit: Unit) -> Unit {
    let window = unit.window.map(|window| contracts::lazarus::Window { since_us: 0, reason: 0, ..window });
    Unit { counters: None, chain: 0, window, ..unit }
}

impl Rig {
    /// Всё в кластере, кроме машины `but` и её точек: диски, порты и метки тоже.
    async fn left(&self, but: &str) -> BTreeSet<String> {
        let Everything { points, machines, disks, ports } = self.cloud.real.everything().await.expect("кластер");
        let points = points.iter().filter(|point| point.of.as_ref() != but).map(|point| format!("{point:?}"));
        let machines = machines.iter().filter(|now| now.id.as_ref() != but).map(|now| format!("{now:?}"));
        let disks = disks.iter().filter(|disk| !disk.frozen).map(|disk| format!("{disk:?}"));
        points.chain(machines).chain(disks).chain(ports.iter().map(|port| format!("{port:?}"))).collect()
    }

    fn unit(&self) -> Unit {
        let mut units = self.fleet.journal().units("");
        assert_eq!(units.len(), 1, "{units:?}");
        units.remove(0)
    }

    /// Ждёт конца failover: новая базовая точка подтверждена. Отдаёт причину.
    async fn failed_over(&mut self, unit: &str) -> String {
        let why = self.state(unit, State::Fencing).await;
        self.state(unit, State::Restoring).await;
        self.state(unit, State::Arming).await;
        self.state(unit, State::Protected).await;
        why
    }

    /// Шаги failover этого поколения, по порядку журнала.
    fn steps(&self, term: u64) -> Vec<FailoverStep> {
        let steps = self.past.iter().filter_map(|event| match &event.what {
            Some(What::Failover(step)) if step.term == term => Some(step.clone()),
            _ => None,
        });
        steps.collect()
    }

    fn alarms(&self) -> Vec<Alarm> {
        let alarms = self.past.iter().filter_map(|event| match &event.what {
            Some(What::Alarm(alarm)) => Some(alarm.clone()),
            _ => None,
        });
        alarms.collect()
    }

    async fn record(&self, machine: &str) -> virtax::Machine {
        self.client.machine(machine).get().await.expect("машина")
    }

    /// Старой машины, её точек и дисков не осталось: диски и точки удаляются фоном.
    async fn gone(&self, old: &virtax::Machine) {
        let id = old.id.to_string();
        assert!(self.client.machines().get(id.as_str()).await.is_err(), "старая машина {id} удалена");
        self.points_settle(&id, 0).await;
        tokio::time::timeout(WITHIN, async {
            for block in old.shape.blocks() {
                while self.client.disk(&block.disk).get().await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        })
        .await
        .expect("старые диски удалены");
    }

    /// Перезагрузка воркера быстрее `dead_after`: о ней говорит только новый `boot_id` машин.
    fn reboot(&self, worker: &str) {
        self.fake.set_delays(Delays { dead: HOUR, ..Delays::default() });
        self.fake.kill_worker(worker);
        self.fake.return_worker(worker);
        self.fake.set_delays(Delays::default());
    }

    /// Ещё треть секунды машина остаётся защищённой тем же поколением.
    async fn no_second_failover(&self) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!((self.unit().state(), self.unit().term), (State::Protected, 2));
    }

    /// Ждёт шага failover этого поколения и отдаёт новую машину, если она уже есть.
    async fn step(&mut self, term: u64, step: Step) -> String {
        loop {
            if let Some(told) = self.steps(term).into_iter().find(|told| told.step() == step) {
                return told.machine;
            }
            self.next().await;
        }
    }

    /// Всё, что должно быть правдой после failover машины `old`.
    async fn moved(&mut self, old: &virtax::Machine, port: &str, term: u64, epoch: u64, onto: &str) -> String {
        let unit = self.unit();
        // Погибший воркер теперь резервный: пока он не вернулся, тревога только о нём.
        let dead = self.fleet.workers().iter().any(|worker| worker.name == unit.standby && !worker.alive);
        let alarm = if dead { dead_standby(&unit.standby) } else { String::new() };
        assert_eq!(unit.alarm, alarm);
        self.gone(old).await;
        self.replaced(old, port, term, epoch, onto).await
    }

    /// То же, но сама `old` могла и остаться в кластере.
    async fn replaced(&mut self, old: &virtax::Machine, port: &str, term: u64, epoch: u64, onto: &str) -> String {
        let unit = self.unit();
        let new = unit.machine.clone();
        assert_ne!(new, old.id.to_string());
        assert_eq!((unit.worker.as_str(), unit.term), (onto, term));
        let made = self.record(&new).await;
        let address = |machine: &virtax::Machine| machine.shape.nets().next().expect("карта").address.clone();
        assert_eq!(address(&made), address(old), "прежний адрес");
        assert_eq!(made.labels.get("lazarus.unit"), Some(&unit.unit));
        assert_eq!(made.labels.get("lazarus.standby"), Some(&unit.standby));
        assert_eq!(self.fake.reach(port), Some(Reach::Machine(new.clone())));
        let seen = self.fake.reached(port);
        assert!(!seen.contains(&Reach::Refused), "порт был без цели: {seen:?}");

        let steps = self.steps(term);
        let order: Vec<_> = steps.iter().map(|step| step.step() as i32).collect();
        assert_eq!(order, (Step::Verdict as i32..=Step::Promoted as i32).collect::<Vec<_>>());
        for step in &steps {
            let machine = if step.step() >= Step::Created { new.as_str() } else { "" };
            assert_eq!((step.epoch, step.machine.as_str()), (epoch, machine), "{step:?}");
        }
        new
    }
}

#[tokio::test]
async fn five_worker_deaths_in_a_row_need_no_hands() {
    let mut rig = rig(settings()).await;
    let (unit, mut hosts, port) = served(&mut rig).await;
    let mut released: Vec<String> = Vec::new();

    for round in 0..5usize {
        let (on, onto) = (round % 2, (round + 1) % 2);
        let old = rig.record(&rig.unit().machine).await;
        let old_id = old.id.to_string();
        // Ответ, который E_last удержала: эпоха подтверждена, а Release до агента не дошёл.
        rig.mute.store(true, Ordering::SeqCst);
        let held = format!("reply-{round}");
        let before = rig.unit().epoch;
        rig.dirty(hosts[on].as_ref().expect("хост"), &old_id, &held).await;
        tokio::time::timeout(WITHIN, async {
            while rig.unit().epoch == before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("эпоха подтверждена");
        let epoch = rig.unit().epoch;
        assert!(!rig.fake.sent(&old_id).contains(&held));

        hosts[on] = None;
        rig.fake.kill_worker(WORKERS[on]);
        rig.state(&unit, State::Fencing).await;
        rig.mute.store(false, Ordering::SeqCst);
        rig.state(&unit, State::Restoring).await;
        rig.state(&unit, State::Protected).await;

        let new = rig.moved(&old, &port, round as u64 + 2, epoch, WORKERS[onto]).await;
        assert_eq!(rig.unit().standby, WORKERS[on]);
        let promotes = rig.promotes.lock().unwrap().clone();
        let at_promote: Vec<_> = promotes.iter().filter(|(machine, _)| *machine == new).collect();
        assert!(!at_promote.is_empty() && at_promote.iter().all(|(_, sent)| sent.is_empty()), "{at_promote:?}");
        assert_eq!(rig.fake.sent(&new), std::slice::from_ref(&held), "удержанный ответ вышел после Promote");
        released.push(held);
        let written = rig.fake.written(&new);
        assert!(released.iter().all(|packet| written.contains(packet)), "{released:?} в {written:?}");

        rig.fake.return_worker(WORKERS[on]);
        hosts[on] = Some(rig.host(on).await);
    }
    // Защита одна, и зовут её по любому из двух id.
    let now = rig.unit();
    assert_eq!(now.unit, unit);
    assert_eq!(now.counters.expect("счётчики").failovers, 5);
    for id in [&now.unit, &now.machine] {
        rig.fleet.protect(id, &now.standby).recv().await.expect("ответ").expect("Protect");
        assert_eq!(rig.unit().unit, unit);
    }
}

#[tokio::test]
async fn killed_vmm_and_reboot_on_a_live_worker_are_failed_over_too() {
    let mut rig = rig(settings()).await;
    let unit = rig.machine().await;
    let hosts = [rig.host(0).await, rig.host(1).await];
    let port = published(&rig, &unit).await;
    parking(&rig).await;
    rig.protected(&unit).await;
    rig.dirty(&hosts[0], &unit, "before").await;
    let epoch = rig.released(&unit).await.epoch;

    let old = rig.record(&unit).await;
    rig.fake.kill_vmm(&unit).expect("VMM убит");
    let why = rig.failed_over(&unit).await;
    assert_eq!(why, format!("the machine stopped on {}", WORKERS[0]));
    let second = rig.moved(&old, &port, 2, epoch, WORKERS[1]).await;
    assert!(rig.fake.written(&second).contains(&"before".to_owned()));

    rig.dirty(&hosts[1], &second, "again").await;
    let epoch = rig.released(&unit).await.epoch;
    let old = rig.record(&second).await;
    let boot = rig.status(&second).await.boot_id;
    rig.reboot(WORKERS[1]);
    tokio::time::timeout(WITHIN, async {
        while rig.status(&second).await.boot_id == boot {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("машина загрузилась заново");
    rig.dirty(&hosts[1], &second, "lost").await;
    let why = rig.failed_over(&unit).await;
    assert_eq!(why, "the machine rebooted: its boot_id changed");
    let third = rig.moved(&old, &port, 3, epoch, WORKERS[0]).await;
    let written = rig.fake.written(&third);
    assert!(["before", "again"].iter().all(|packet| written.contains(&(*packet).to_owned())), "{written:?}");
}

#[tokio::test]
async fn without_a_parking_the_failover_goes_on_with_an_alarm() {
    let mut rig = rig(settings()).await;
    let unit = rig.machine().await;
    let _hosts = [rig.host(0).await, rig.host(1).await];
    let port = published(&rig, &unit).await;
    // Диск стоянки не готовится: защита её не заведёт.
    rig.fake.set_delays(Delays { empty: HOUR, ..Delays::default() });
    rig.protected(&unit).await;
    rig.fake.kill_vmm(&unit).expect("VMM убит");
    rig.failed_over(&unit).await;
    let now = rig.unit();
    assert_eq!(rig.fake.reach(&port), Some(Reach::Machine(now.machine)));
    let alarms = rig.alarms();
    assert!(alarms.iter().any(|alarm| alarm.raised && alarm.text.contains("ports are not parked")), "{alarms:?}");
    // Тревоги старой машины к новой не относятся.
    assert!(now.alarm.is_empty() && !alarms.last().expect("снята").raised, "{alarms:?}");
    assert!(rig.client.machines().list().label("lazarus", "parking").await.expect("машины").is_empty());
}

#[tokio::test]
async fn new_machine_that_does_not_start_is_an_alarm_and_the_standby_stays() {
    let mut rig = rig(Settings { start_within: Duration::from_millis(300), ..settings() }).await;
    let unit = rig.machine().await;
    let _hosts = [rig.host(0).await, rig.host(1).await];
    rig.protected(&unit).await;
    rig.fake.set_delays(Delays { start: HOUR, ..Delays::default() });
    rig.fake.kill_vmm(&unit).expect("VMM убит");
    let alarm = loop {
        if let Some(What::Alarm(alarm)) = rig.next().await.what {
            break alarm;
        }
    };
    let expected = format!("the new machine does not start on {}", WORKERS[1]);
    assert!(alarm.raised && alarm.text.contains(&expected), "{alarm:?}");
    let now = rig.unit();
    assert_eq!((now.state(), now.unit.as_str()), (State::Restoring, unit.as_str()));
    assert_ne!(now.machine, unit);
    // С шага CREATED `Status` — о новой машине: её воркер и будущий резервный.
    assert_eq!((now.worker.as_str(), now.standby.as_str()), (WORKERS[1], WORKERS[0]));
    // Резервный воркер посреди failover уже не сменить, показанному — успех.
    for (standby, expected) in [(WORKERS[0], Ok(())), (WORKERS[1], Err(Code::FailedPrecondition))] {
        let answer = rig.fleet.protect(&now.machine, standby).recv().await.expect("ответ");
        assert_eq!(answer.map_err(|e| e.code()), expected, "{standby}");
    }
    // Кластер её ещё запустит: сколько бы сроков ни вышло, ждём эту машину, а не поднимаем следующую.
    tokio::time::sleep(Duration::from_millis(900)).await;
    let now = rig.unit();
    assert_eq!((now.state(), now.term), (State::Restoring, 2));
}

/// Защита с одной выпущенной эпохой, портом и стоянкой: что случится с новой машиной, решает тест.
struct Doomed {
    rig: Rig,
    unit: String,
    hosts: [Option<Host>; 2],
    port: String,
    /// Эпоха E_last.
    epoch: u64,
    old: virtax::Machine,
}

async fn doomed(settings: Settings) -> Doomed {
    let mut rig = rig(settings).await;
    let (unit, hosts, port) = served(&mut rig).await;
    rig.dirty(hosts[0].as_ref().expect("хост"), &unit, "before").await;
    let epoch = rig.released(&unit).await.epoch;
    let old = rig.record(&unit).await;
    Doomed { rig, unit, hosts, port, epoch, old }
}

impl Doomed {
    /// Агенты снова отвечают.
    fn answers(&self) {
        *self.rig.cloud.agent.refusal.lock().unwrap() = None;
    }

    /// Первый failover стоит после перевода портов: агентам отказано, пока тест не позовёт [`Doomed::answers`].
    /// Задержкой `Delays::guest` этого не сделать: в памяти точки агент уже слушает.
    async fn stuck(&mut self) -> virtax::Machine {
        *self.rig.cloud.agent.refusal.lock().unwrap() = Some((Code::Unavailable, u32::MAX));
        self.rig.fake.kill_vmm(&self.unit).expect("VMM убит");
        self.running(2).await
    }

    /// Машина поколения `term`, когда порты уже на ней, а сама она запущена.
    async fn running(&mut self, term: u64) -> virtax::Machine {
        let made = self.rig.step(term, Step::Ports).await;
        tokio::time::timeout(WITHIN, async {
            while self.rig.record(&made).await.phase != virtax::Phase::Running {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("новая машина запущена");
        self.rig.record(&made).await
    }

    /// Вторым поколением машина поднята на `onto` из той же `E_last`; от первых двух ничего не осталось.
    async fn raised_again(&mut self, lost: &virtax::Machine, onto: &str) {
        self.rig.state(&self.unit, State::Fencing).await;
        self.rig.state(&self.unit, State::Protected).await;
        let new = self.rig.moved(&self.old.clone(), &self.port, 3, self.epoch, onto).await;
        self.rig.gone(lost).await;
        let first: Vec<_> = self.rig.steps(2).iter().map(FailoverStep::step).collect();
        assert!(!first.contains(&Step::Running) && !first.contains(&Step::Promoted), "{first:?}");
        assert!(self.rig.fake.written(&new).contains(&"before".to_owned()));
        let promotes = self.rig.promotes.lock().unwrap().clone();
        assert!(promotes.iter().all(|(machine, _)| *machine != lost.id.to_string()), "{promotes:?}");
    }

    /// Поднята на своём воркере, резервный прежний.
    async fn left_home(&mut self) {
        let new = self.rig.moved(&self.old.clone(), &self.port, 2, self.epoch, WORKERS[0]).await;
        assert_eq!(self.rig.unit().standby, WORKERS[1], "резервный прежний");
        assert!(self.rig.fake.written(&new).contains(&"before".to_owned()));
    }

    /// Первый failover остался единственным: выпущенное в памяти новой машины, от старой ничего нет.
    async fn left_alone(&mut self) {
        self.rig.no_second_failover().await;
        let new = self.rig.moved(&self.old.clone(), &self.port, 2, self.epoch, WORKERS[1]).await;
        assert!(self.rig.fake.written(&new).contains(&"before".to_owned()));
    }
}

#[tokio::test]
async fn standby_that_dies_under_the_new_machine_and_returns_is_failed_over_again() {
    // Быстрая перезагрузка и возврат после `dead`.
    for dead in [HOUR, Delays::default().dead] {
        let mut case = doomed(settings()).await;
        let lost = case.stuck().await;
        case.rig.fake.set_delays(Delays { dead, ..Delays::default() });
        case.rig.fake.kill_worker(WORKERS[1]);
        tokio::time::sleep(Delays::default().dead * 3).await;
        case.rig.fake.set_delays(Delays::default());
        case.rig.fake.return_worker(WORKERS[1]);
        case.answers();
        case.raised_again(&lost, WORKERS[0]).await;
    }
}

/// Обычному failover отступать некуда: отказ в `Create` повторяют тем же поколением, с тревогой, пока он не пройдёт.
#[tokio::test]
async fn refused_create_of_an_ordinary_failover_is_repeated_until_it_passes() {
    let mut case = doomed(settings()).await;
    case.hosts[1] = None;
    case.rig.killed(1, |worker| !worker.linked).await;
    *case.rig.cloud.unraised.lock().unwrap() = Some(Unraised::Refused);
    case.rig.fake.kill_vmm(&case.unit).expect("VMM убит");
    case.rig.step(2, Step::Disks).await;
    case.rig.becomes(|unit| unit.alarm.contains("the worker takes no machines")).await;
    *case.rig.cloud.unraised.lock().unwrap() = None;
    case.rig.state(&case.unit, State::Protected).await;
    case.left_home().await;
}

/// Метки точки переходят и на машину, которую человек поднял из неё сам: по ним она похожа на нашу, но failover её не тронет.
#[tokio::test]
async fn machine_a_human_raised_from_our_point_outlives_the_failover() {
    let mut case = doomed(settings()).await;
    let own = case.rig.machine().await;
    let point = case.rig.unit().point;
    let marks = case.rig.client.machine(own.as_str()).update().label("lazarus.point", point);
    marks.label("lazarus.term", "1").await.expect("метки");
    case.rig.fake.kill_vmm(&case.unit).expect("VMM убит");
    case.rig.failed_over(&case.unit).await;
    case.left_alone().await;
    assert_eq!(case.rig.record(&own).await.wanted, virtax::Phase::Running);
}

#[tokio::test]
async fn new_machine_whose_vmm_is_killed_before_the_agent_answers_is_raised_again() {
    // Срок ответа агента действует и на первую подготовку защиты: 300 мс ей под чужой нагрузкой мало.
    let (arm_within, start_within) = (Duration::from_secs(2), Duration::from_millis(300));
    let mut case = doomed(Settings { arm_within, start_within, ..settings() }).await;
    let lost = case.stuck().await;
    case.rig.fake.kill_vmm(lost.id.as_ref()).expect("VMM новой убит");
    case.answers();
    case.raised_again(&lost, WORKERS[0]).await;
}

#[tokio::test]
async fn silent_standby_leaves_the_machine_on_its_own_worker() {
    let mut case = doomed(settings()).await;
    case.hosts[1] = None;
    case.rig.killed(1, |worker| !worker.linked).await;
    case.rig.fake.kill_vmm(&case.unit).expect("VMM убит");
    case.rig.failed_over(&case.unit).await;
    case.left_home().await;
}

impl Rig {
    /// Убивает воркер `n` и ждёт, пока контроллер не увидит `seen`.
    async fn killed(&self, n: usize, seen: fn(&Worker) -> bool) {
        self.fake.kill_worker(WORKERS[n]);
        tokio::time::timeout(WITHIN, async {
            while !self.fleet.workers().iter().any(|worker| worker.name == WORKERS[n] && seen(worker)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("воркер убит");
    }
}

/// Хоста у воркера нет, а кластер уже считает его мёртвым.
fn buried(worker: &Worker) -> bool {
    !worker.alive && !worker.linked
}

#[tokio::test]
async fn rebooted_worker_of_the_machine_is_taken_over_a_dead_standby_before_its_host_returns() {
    let mut case = doomed(settings()).await;
    case.hosts[1] = None;
    case.rig.killed(1, buried).await;
    // Хост воркера машины пропал вместе с перезагрузкой и не вернулся: агент отвечает запасным путём.
    case.hosts[0] = None;
    case.rig.reboot(WORKERS[0]);
    let why = case.rig.failed_over(&case.unit).await;
    assert_eq!(why, "the machine rebooted: its boot_id changed");
    assert!(case.rig.fleet.workers().iter().all(|worker| !worker.linked), "потоки хостов не возвращались");
    case.left_home().await;
    // `moved` видит только тревогу в конце, а подъём прочие уже снял бы: смотрим, что была только эта.
    let alarms = case.rig.alarms();
    assert!(alarms.iter().all(|alarm| alarm.text == dead_standby(WORKERS[1])), "{alarms:?}");
}

#[tokio::test]
async fn with_neither_host_heard_and_both_workers_alive_the_standby_is_taken() {
    let mut case = doomed(settings()).await;
    case.hosts = [None, None];
    tokio::time::timeout(WITHIN, async {
        while case.rig.fleet.workers().iter().any(|worker| worker.linked) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("потоки закрыты");
    assert!(case.rig.fleet.workers().iter().all(|worker| worker.alive), "{:?}", case.rig.fleet.workers());
    case.rig.fake.kill_vmm(&case.unit).expect("VMM убит");
    case.rig.failed_over(&case.unit).await;
    case.rig.moved(&case.old.clone(), &case.port, 2, case.epoch, WORKERS[1]).await;
    assert_eq!(case.rig.unit().standby, WORKERS[0]);
    let alarms = case.rig.alarms();
    assert!(alarms.is_empty(), "{alarms:?}");
}

#[tokio::test]
async fn with_both_workers_dead_the_standby_is_awaited_and_status_still_shows_the_old_machine() {
    let mut case = doomed(settings()).await;
    case.hosts = [None, None];
    case.rig.killed(1, buried).await;
    case.rig.fake.kill_worker(WORKERS[0]);
    case.rig.state(&case.unit, State::Fencing).await;
    let expected = format!("waiting for standby {}", WORKERS[1]);
    tokio::time::timeout(WITHIN, async {
        while !case.rig.unit().alarm.contains(&expected) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{:?}", case.rig.unit()));
    // До шага CREATED всё о старой машине.
    let now = case.rig.unit();
    let shown = (now.machine.as_str(), now.worker.as_str(), now.standby.as_str());
    assert_eq!(shown, (case.unit.as_str(), WORKERS[0], WORKERS[1]));
    for (standby, expected) in [(WORKERS[1], Ok(())), (WORKERS[0], Err(Code::FailedPrecondition))] {
        let answer = case.rig.fleet.protect(&case.unit, standby).recv().await.expect("ответ");
        assert_eq!(answer.map_err(|e| e.code()), expected, "{standby}");
    }
    case.rig.fake.return_worker(WORKERS[1]);
    case.rig.state(&case.unit, State::Protected).await;
    case.rig.moved(&case.old.clone(), &case.port, 2, case.epoch, WORKERS[1]).await;
}

/// Новая машина поднята, а её базовая точка не будет готова: убиваем `times` таких машин подряд.
async fn lose_new_machines(case: &mut Doomed, times: u32) {
    case.rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    case.rig.fake.kill_vmm(&case.unit).expect("VMM убит");
    for lost in 1..=times {
        case.rig.state(&case.unit, State::Arming).await;
        // Тревога — со второй потери и переживает следующий failover.
        let alarm = case.rig.unit().alarm;
        let expected = format!("the new machine is lost again and again: {}", lost - 1);
        assert_eq!(alarm, if lost > 2 { expected } else { String::new() }, "перед потерей {lost}");
        if lost == times {
            // Решает вызывающий, будет ли точка у следующей машины.
            return;
        }
        case.rig.fake.kill_vmm(&case.rig.unit().machine).expect("VMM новой убит");
    }
}

#[tokio::test]
async fn fifth_new_machine_lost_in_a_row_leaves_the_point_to_the_operator() {
    let mut case = doomed(settings()).await;
    lose_new_machines(&mut case, 5).await;
    let last = case.rig.unit();
    case.rig.fake.kill_vmm(&last.machine).expect("VMM пятой убит");
    case.rig.state(&case.unit, State::Failed).await;
    let now = case.rig.unit();
    let expected = format!("again and again: 5; giving up: restore it by hand from point {}", now.point);
    assert!(now.alarm.contains(&expected), "{}", now.alarm);
    assert_eq!((now.state(), now.term, now.machine.as_str()), (State::Failed, 6, last.machine.as_str()));
    assert_eq!(now.epoch, case.epoch);
    // Раз поднявшись, тревога висит: следующие failover её не снимают и на время.
    let alarms = case.rig.alarms();
    assert!(alarms.iter().all(|alarm| alarm.raised || !alarm.text.contains("again and again")), "{alarms:?}");
    // Ничего не удаляется: ни точка E_last, ни машина последней попытки с дисками.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let points = case.rig.cloud.points(&case.unit).await.expect("точки");
    let kept = points.iter().find(|point| point.id.to_string() == now.point).expect("точка E_last");
    assert_eq!(kept.state, PointState::Ready);
    let machine = case.rig.record(&now.machine).await;
    for block in machine.shape.blocks() {
        case.rig.client.disk(&block.disk).get().await.expect("диск последней попытки");
    }
}

impl Doomed {
    /// Новый контроллер; хосты подключаются к нему заново.
    async fn restarted(&mut self) {
        self.hosts = relieve(&mut self.rig, std::mem::take(&mut self.hosts)).await.map(Some);
    }

    fn shown(&self, unit: &str) -> Unit {
        let units = self.rig.fleet.journal().units(unit);
        let [unit] = &units[..] else { panic!("{units:?}") };
        seen(unit.clone())
    }

    /// Попытки вышли, защита в `FAILED`, но последняя машина жива: она перезагрузилась. Отдаёт защиту до того.
    async fn given_up_alive(&mut self) -> Unit {
        lose_new_machines(self, 5).await;
        let now = self.rig.unit();
        let host = usize::from(now.worker != WORKERS[0]);
        self.rig.reboot(&now.worker);
        self.rig.dirty(self.hosts[host].as_ref().expect("хост"), &now.machine, "lost").await;
        self.rig.state(&self.unit, State::Failed).await;
        now
    }

    /// Потеряны все попытки, защита в `FAILED`. Отдаёт её вид и последнюю машину.
    async fn given_up(&mut self) -> Unit {
        lose_new_machines(self, 5).await;
        self.rig.fake.kill_vmm(&self.rig.unit().machine).expect("VMM пятой убит");
        self.rig.state(&self.unit, State::Failed).await;
        self.rig.fake.set_delays(Delays::default());
        tokio::time::timeout(WITHIN, async { while !self.rig.spared().await {} }).await.expect("копии попыток удалены");
        self.shown(&self.unit)
    }
}

impl Rig {
    /// Ждёт, пока [`Kill`] не убьёт контроллер.
    async fn controller_killed(&self) {
        tokio::time::timeout(WITHIN, async {
            while !self.cloud.kill.dead.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("контроллер убит");
    }

    /// Чужая машина, которая держит этот диск.
    async fn holder(&self, disk: &DiskId) -> String {
        let create = self.client.machines().create_oci(disk, Size::default()).on(WORKERS[1]);
        let made = tokio::time::timeout(WITHIN, create.wait()).await.expect("вовремя").expect("машина");
        made.machine().id.to_string()
    }

    /// Копий дисков для машин, потерянных раньше последней, не осталось.
    async fn spared(&self) -> bool {
        let term = self.unit().term;
        let old = |disk: &virtax::Disk| disk.labels.get("lazarus.term").is_some_and(|of| *of != term.to_string());
        !self.client.disks().list().await.expect("диски").iter().any(|disk| !disk.frozen && old(disk))
    }
}

/// Человек сделал, что велит тревога: поднял машину из точки, перевёл на неё порт и защитил её. Новый контроллер ни порта,
/// ни остального не трогает.
#[tokio::test]
async fn new_controller_leaves_a_given_up_protection_and_the_hand_raised_machine_as_they_are() {
    let mut case = doomed(settings()).await;
    let failed = case.given_up().await;
    let client = case.rig.client.clone();
    let kept = client.point(failed.point.as_str()).get().await.expect("точка");
    let boot = client.disk(&kept.disks[0].disk).copy().await.expect("копия").id;
    client.disk(&boot).ready().await.expect("копия готова");
    let create = client.machines().create_from_point(failed.point.as_str(), &boot).on(WORKERS[0]);
    let hand = match create.net(Net::new("net0", NETWORK)).wait().await.expect("машина") {
        virtax::Arrival::Arrived(machine) => machine.id.to_string(),
        other => panic!("машина не дошла: {other:?}"),
    };
    let port = client.port(case.port.as_str());
    port.point(Some(Target::new(hand.as_str(), "net0", 6379))).await.expect("порт");
    case.rig.protected(&hand).await;

    let (raised, left) = (case.shown(&hand), case.rig.left(&hand).await);
    case.restarted().await;
    case.rig.state(&hand, State::Protected).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((case.shown(&case.unit), case.rig.left(&hand).await), (failed, left));
    let again = case.shown(&hand);
    assert!(again.epoch > raised.epoch && again.alarm.is_empty(), "{again:?}");
    assert_eq!((again.machine.as_str(), again.standby, again.term), (hand.as_str(), raised.standby, raised.term));
    assert_eq!(case.rig.fake.reach(&case.port), Some(Reach::Machine(hand.clone())));
    let before = case.rig.fake.sent(&hand).len();
    case.rig.dirty(case.hosts[0].as_ref().expect("хост"), &hand, "after").await;
    case.rig.released(&hand).await;
    assert_eq!(case.rig.fake.sent(&hand)[before..], ["after"]);
}

#[tokio::test]
async fn new_controller_raises_nothing_after_a_human_removed_the_last_lost_machine() {
    let mut case = doomed(settings()).await;
    let failed = case.given_up().await;
    case.rig.client.machine(failed.machine.as_str()).remove().await.expect("удаление");
    let left = case.rig.left("").await;
    case.restarted().await;
    case.rig.state(&case.unit, State::Failed).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((case.rig.machines().await, case.rig.left("").await), (vec![], left));
    // Удалённую машину назвать уже некому.
    let now = Unit { machine: failed.machine.clone(), ..case.shown(&case.unit) };
    assert_eq!(now, failed);
}

/// Последняя машина жива, но перезагрузилась. Человек защитил её такой: `FAILED` позади и для следующего контроллера, хотя
/// базовой точки у неё ещё нет.
#[tokio::test]
async fn protection_started_anew_after_failed_is_not_failed_for_the_next_controller() {
    let mut case = doomed(settings()).await;
    let now = case.given_up_alive().await;
    case.rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    case.rig.fleet.protect(&case.unit, &now.standby).recv().await.expect("ответ").expect("Protect");
    assert_eq!(case.shown(&case.unit).alarm, "");
    case.rig.fake.set_delays(Delays::default());
    case.restarted().await;
    case.rig.state(&case.unit, State::Protected).await;
    let again = case.shown(&case.unit);
    assert_eq!((again.machine, again.term, again.alarm.as_str()), (now.machine, now.term, ""));
    // Теперь есть кому убрать и за потерянными.
    case.rig.gone(&case.old).await;
}

/// Попытки вышли: копии дисков всех, кроме последней, удалены сразу, а то, из чего поднимают руками, цело — и машина
/// последней попытки со своим диском, и точка, и всё, что было до первого отказа. То же, если старый запуск этого не успел, а
/// одну из копий человек уже отдал своей машине.
// Поломки: `spare` не зовут; `spent` берёт и копии последней попытки или занятую. Проверено.
#[tokio::test]
async fn given_up_protection_keeps_only_the_disks_of_its_last_attempt() {
    for anew in [false, true] {
        let mut case = doomed(settings()).await;
        let mut before = case.rig.client.disks().list().await.expect("диски");
        if anew {
            lose_new_machines(&mut case, 5).await;
            // Этот контроллер успеет только записать `FAILED`.
            case.rig.cloud.kill.arm(Some(("end".to_owned(), 1)));
            case.rig.fake.kill_vmm(&case.rig.unit().machine).expect("VMM пятой убит");
            case.rig.controller_killed().await;
            let first = case.rig.client.disks().list().label("lazarus.term", "2").await.expect("диски").remove(0);
            case.rig.holder(&first.id).await;
            before.push(first);
            case.restarted().await;
            case.rig.state(&case.unit, State::Failed).await;
        } else {
            case.given_up().await;
        }
        let failed = case.rig.unit();
        let last = case.rig.record(&failed.machine).await;
        let kept: BTreeSet<_> =
            before.iter().map(|disk| &disk.id).chain(last.shape.blocks().map(|b| &b.disk)).collect();
        let left = tokio::time::timeout(WITHIN, async {
            loop {
                let left = case.rig.client.disks().list().await.expect("диски");
                if left.len() <= kept.len() {
                    return left;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let left = left.await.expect("копии потерянных попыток удалены");
        assert_eq!(left.iter().map(|disk| &disk.id).collect::<BTreeSet<_>>(), kept);
        let machines = case.rig.machines().await;
        assert!(machines.contains(&failed.machine) && machines.len() == 1 + usize::from(anew), "{machines:?}");
        let point = case.rig.client.point(failed.point.as_str()).get().await.expect("точка E_last");
        assert_eq!(point.state, PointState::Ready);
    }
}

/// Защитили заново последнюю машину: после первой её точки не остаётся ничего от прежних — ни точек, ни дисков. Список того,
/// что убирать, — из меток: и у того же контроллера, и у нового.
// Поломка: `clean` не читает меток. Проверено.
#[tokio::test]
async fn protection_started_anew_after_failed_cleans_up_what_the_former_one_left() {
    for anew in [false, true] {
        let mut case = doomed(settings()).await;
        let now = case.given_up_alive().await;
        case.rig.fake.set_delays(Delays::default());
        if anew {
            case.restarted().await;
            case.rig.state(&case.unit, State::Failed).await;
        }
        case.rig.fleet.protect(&now.machine, &now.standby).recv().await.expect("ответ").expect("Protect");
        case.rig.state(&case.unit, State::Protected).await;
        case.rig.gone(&case.old).await;
        // Диск машины и диск стоянки.
        tokio::time::timeout(WITHIN, async { while case.rig.own_disks().await != 2 {} }).await.expect("диски попыток");
        let points = case.rig.client.points().list().await.expect("точки");
        assert!(points.iter().all(|point| point.of.to_string() == now.machine), "{points:?}");
        case.rig.record(&now.machine).await;
        assert_eq!(case.rig.unit().alarm, "");
    }
}

/// Защитить остановленную машину не выйдет: отказ — тому, кто звал, а тревога и дальше говорит, откуда поднимать руками. И
/// снять защиту после такого отказа всё ещё можно.
// Поломка: `refuse` пишет свои слова. Проверено.
#[tokio::test]
async fn refused_protect_after_failed_does_not_overwrite_where_to_raise_from() {
    for anew in [false, true] {
        let mut case = doomed(settings()).await;
        let failed = case.given_up().await;
        assert!(failed.alarm.contains("restore it by hand from point"), "{failed:?}");
        if anew {
            case.restarted().await;
            case.rig.state(&case.unit, State::Failed).await;
        }
        let refused = case.rig.refused(&case.unit).await;
        assert!(refused.message().contains("the machine is not running"), "{refused}");
        assert_eq!(case.shown(&case.unit), failed);
        case.rig.switch_off(&failed.machine).await;
        case.rig.state(&case.unit, State::Unspecified).await;
        case.rig.pointless().await;
        assert!(case.rig.alarms().last().is_some_and(|alarm| !alarm.raised), "{:?}", case.rig.alarms());
    }
}

#[tokio::test]
async fn confirmed_base_point_lifts_the_alarm_about_lost_machines() {
    let mut case = doomed(settings()).await;
    lose_new_machines(&mut case, 3).await;
    // Третья машина поднята при прежней задержке: теряем и её, а четвёртой даём точку.
    let third = case.rig.unit().machine;
    case.rig.fake.set_delays(Delays::default());
    case.rig.fake.kill_vmm(&third).expect("VMM третьей убит");
    case.rig.state(&case.unit, State::Protected).await;
    let now = case.rig.unit();
    assert_eq!((now.term, now.alarm.as_str()), (5, ""));
    // Счёт с нуля: потерять эту машину и первую поднятую за ней — ещё не тревога.
    case.rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    case.rig.fake.kill_vmm(&now.machine).expect("VMM убит");
    case.rig.state(&case.unit, State::Arming).await;
    case.rig.fake.kill_vmm(&case.rig.unit().machine).expect("VMM новой убит");
    case.rig.state(&case.unit, State::Arming).await;
    assert_eq!((case.rig.unit().term, case.rig.unit().alarm.as_str()), (7, ""));
}

#[tokio::test]
async fn read_of_the_old_machine_that_ends_after_restored_is_ignored() {
    let mut case = doomed(settings()).await;
    case.stuck().await;
    // Запись старой машины failover уже прочитал: задержится только это чтение.
    let go = Arc::new(Notify::new());
    *case.rig.cloud.holds.lock().unwrap() = Some((case.unit.clone(), go.clone()));
    case.rig.inject(CloudEvent::Reread).await;
    tokio::time::timeout(WITHIN, async {
        while case.rig.cloud.holds.lock().unwrap().is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("чтение начато");
    case.answers();
    case.rig.state(&case.unit, State::Protected).await;
    go.notify_one();
    case.left_alone().await;
}

#[tokio::test]
async fn read_of_the_old_machine_that_ends_after_created_keeps_the_new_worker_in_status() {
    let mut case = doomed(settings()).await;
    // Машина ещё работает: `Stop` длится, `Remove` ждёт. Новая не запустится: failover стоит после CREATED и шаг не
    // повторяет — повтор записал бы в `Status` воркер заново и спрятал поломку.
    case.rig.fake.set_delays(Delays { stop: Duration::from_secs(1), start: HOUR, ..Delays::default() });
    case.hosts[0].as_ref().expect("хост").says_dirty(&case.unit, "another".into());
    case.rig.step(2, Step::Verdict).await;
    let (read, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *case.rig.cloud.late.lock().unwrap() = Some((case.unit.clone(), read.clone(), go.clone()));
    case.rig.inject(CloudEvent::Machine { machine: case.unit.clone() }).await;
    tokio::time::timeout(WITHIN, read.notified()).await.expect("чтение начато");
    assert_eq!(case.rig.record(&case.unit).await.on.expect("воркер").to_string(), WORKERS[0], "прочитана до Remove");
    let new = case.rig.step(2, Step::Ports).await;
    go.notify_one();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let now = case.rig.unit();
    let shown = (now.machine.as_str(), now.worker.as_str(), now.standby.as_str());
    assert_eq!((now.state(), shown), (State::Restoring, (new.as_str(), WORKERS[1], WORKERS[0])));
}

#[tokio::test]
async fn end_of_protection_lifts_the_alarm_about_lost_machines() {
    let mut case = doomed(settings()).await;
    lose_new_machines(&mut case, 3).await;
    let machine = case.rig.unit().machine;
    case.rig.switch_off(&machine).await;
    case.rig.stop(&machine).await;
    case.rig.state(&case.unit, State::Unspecified).await;
    let last = case.rig.alarms().pop().expect("тревоги были");
    assert!(!last.raised && last.text.contains("again and again"), "{last:?}");
}

#[tokio::test]
async fn death_of_the_former_worker_told_after_restored_leaves_the_new_machine_alone() {
    let mut case = doomed(settings()).await;
    case.rig.fake.kill_vmm(&case.unit).expect("VMM убит");
    // Смерти прежнего воркера идут без перерыва: очередь полна, и после переезда в ней остаются неразобранные.
    let inject = case.rig.cloud.inject.clone();
    let mut dying = JoinSet::new();
    dying.spawn(async move {
        let inject = inject.lock().unwrap().clone().expect("подписка");
        let dead = CloudEvent::NodeHealth { node: WORKERS[0].into(), alive: false };
        while inject.send(dead.clone()).await.is_ok() {}
    });
    case.rig.state(&case.unit, State::Arming).await;
    dying.abort_all();
    case.rig.state(&case.unit, State::Protected).await;
    case.left_alone().await;
}

/// До новой базовой точки поднимать больше не из чего: E_last цела, и следующий отказ начинает с неё (A-21).
#[tokio::test]
async fn new_machine_lost_before_its_base_point_is_raised_from_the_same_e_last() {
    let mut rig = rig(settings()).await;
    let (unit, _hosts, _port) = served(&mut rig).await;
    let epoch = rig.unit().epoch;
    rig.fake.kill_vmm(&unit).expect("VMM убит");
    rig.step(2, Step::Ports).await;
    // Копии дисков готовы, а новая базовая точка не будет.
    rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    rig.state(&unit, State::Arming).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    rig.fake.set_delays(Delays::default());
    rig.fake.kill_vmm(&rig.unit().machine).expect("VMM новой убит");
    rig.failed_over(&unit).await;
    assert_eq!(rig.unit().term, 3);
    assert!(rig.steps(3).iter().all(|step| step.epoch == epoch), "{:?}", rig.steps(3));
}

/// Настройки для прогонов в сотни эпох: задержки подделки и окно коалесцинга в миллисекунду.
fn brisk(machine: machine::Settings) -> Settings {
    let window = Duration::from_millis(1);
    Settings { machine: machine::Settings { window, ..machine }, ..settings() }
}

async fn brisk_guarded(machine: machine::Settings) -> (Rig, String, Host) {
    let mut rig = rig(brisk(machine)).await;
    let ms = Duration::from_millis(1);
    rig.fake.set_delays(Delays { taken: ms, ready: ms, merge: ms, ..Delays::default() });
    let machine = rig.machine().await;
    let host = rig.host(0).await;
    rig.protected(&machine).await;
    (rig, machine, host)
}

/// Окно по журналу: открытие, закрытие и сколько обычных эпох подтверждено после прошлого окна.
#[derive(Debug)]
struct Seen {
    kind: WindowKind,
    reason: WindowReason,
    opened_us: u64,
    closed_us: u64,
    epochs: usize,
    /// Закрыто подъёмом машины, а не новой базовой точкой.
    raised: bool,
}

/// Окна журнала с проверкой порядка: пары одного вида, внутри эпох нет, первая после окна — новая базовая, а после отказа
/// окно закрыто сразу за `PROMOTED` и той же точкой. Окно поколения, ставшее полным, закрыто прежней базовой, и полное
/// открыто сразу за ним.
fn windows(log: &[Event]) -> Vec<Seen> {
    let (mut seen, mut open, mut epochs, mut base_due) = (Vec::<Seen>::new(), None, 0, None);
    let (mut promoted, mut at) = (None, 0);
    for (n, event) in log.iter().enumerate() {
        // Новый запуск контроллера ведёт журнал с начала и начинает со своей базовой точки.
        if std::mem::replace(&mut at, event.at) >= event.at {
            base_due = None;
        }
        if let Some(What::Failover(step)) = &event.what {
            assert!(base_due.take().is_none() || !step.planned, "переезд до выпуска базовой эпохи: {step:?}");
        }
        let raised = match &event.what {
            Some(What::Failover(step)) => (step.step() == Step::Promoted).then_some(step.epoch),
            Some(What::Alarm(_)) => promoted,
            _ => None,
        };
        let promoted = std::mem::replace(&mut promoted, raised);
        match &event.what {
            Some(What::WindowOpened(opened)) => {
                assert!(open.is_none(), "окно открыто дважды: {event:?}");
                assert_eq!(opened.base_epoch == 0, opened.kind() == WindowKind::Full, "{opened:?}");
                open = Some((*opened, event.time_us));
            }
            Some(What::WindowClosed(closed)) => {
                let (opened, opened_us) = open.take().expect("закрыто неоткрытое окно");
                assert_eq!(closed.kind, opened.kind, "{event:?}");
                let raised = promoted == Some(closed.base_epoch);
                let next = log.get(n + 1).and_then(|next| next.what.clone()).and_then(self::opened);
                let worse = opened.kind() == WindowKind::Generation
                    && next.is_some_and(|next| next.kind() == WindowKind::Full && next.reason == opened.reason);
                if worse {
                    assert_eq!(closed.base_epoch, opened.base_epoch, "{closed:?}");
                } else {
                    assert!(raised || closed.base_epoch > opened.base_epoch, "{closed:?}");
                }
                base_due = (!raised && !worse).then_some(closed.base_epoch);
                let (kind, reason, closed_us) = (opened.kind(), opened.reason(), event.time_us);
                seen.push(Seen { kind, reason, opened_us, closed_us, epochs, raised });
                epochs = 0;
            }
            Some(What::Epoch(done)) => {
                assert!(open.is_none(), "в окне выпущена эпоха: {done:?}");
                match base_due.take() {
                    Some(base) => assert_eq!((done.epoch, done.base, done.chain), (base, true, 0)),
                    // Базовая точка самой защиты в счёт поколения не идёт.
                    None => epochs += usize::from(!done.base),
                }
            }
            _ => {}
        }
    }
    seen
}

impl Rig {
    /// Отдаёт пакеты по одному и ждёт выпуска каждого, пока `enough` не скажет хватит.
    async fn load(&mut self, host: &Host, machine: &str, enough: impl Fn(&Unit) -> bool) -> Vec<String> {
        let mut packets = Vec::new();
        while !enough(&self.unit()) {
            assert!(packets.len() < 1000, "конца не видно: {:?}", self.unit());
            let packet = format!("p{}", packets.len());
            self.dirty(host, machine, &packet).await;
            packets.push(packet);
            self.released(machine).await;
        }
        packets
    }

    async fn told<T>(&mut self, pick: impl Fn(What) -> Option<T>) -> T {
        loop {
            if let Some(found) = self.next().await.what.and_then(&pick) {
                return found;
            }
        }
    }

    /// Ждёт, пока `Status` машины не станет таким.
    async fn becomes(&self, such: impl Fn(&Unit) -> bool) -> Unit {
        let waited = tokio::time::timeout(WITHIN, async {
            while !such(&self.unit()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        waited.await.unwrap_or_else(|_| panic!("не дождались: {:?}", self.unit()));
        self.unit()
    }

    /// Эпохи точек машины, которые есть в кластере.
    async fn marked(&self, machine: &str) -> Vec<u64> {
        let points = self.cloud.points(machine).await.expect("точки");
        let mut epochs: Vec<_> = points.iter().filter_map(|point| Mark::read(&point.labels)).map(|m| m.epoch).collect();
        epochs.sort_unstable();
        epochs
    }

    /// Поколение [`pairs`] и окно, которое само не кончится: точки удалены, а снимок новой базовой висит.
    async fn stuck_window(&mut self, host: &Host) -> WindowOpened {
        let Unit { unit, machine, .. } = self.unit();
        self.dirty(host, &machine, "first").await;
        let epoch = self.released(&unit).await.epoch + 1;
        // Висеть должен снимок окна, а не этой эпохи.
        self.mute.store(true, Ordering::SeqCst);
        self.dirty(host, &machine, "second").await;
        self.becomes(|unit| unit.epoch == epoch).await;
        *self.cloud.hangs.lock().unwrap() = Some(machine.clone());
        self.mute.store(false, Ordering::SeqCst);
        let opened = self.told(opened).await;
        self.points_settle(&machine, usize::from(opened.base_epoch > 0)).await;
        opened
    }
}

fn alarm(what: What) -> Option<Alarm> {
    match what {
        What::Alarm(alarm) => Some(alarm),
        _ => None,
    }
}

fn opened(what: What) -> Option<WindowOpened> {
    match what {
        What::WindowOpened(opened) => Some(opened),
        _ => None,
    }
}

/// Поколения по две эпохи, полное — каждое `full_every`-е окно.
fn pairs(full_every: u32) -> machine::Settings {
    let merge = Duration::from_millis(30);
    machine::Settings { generation: 2, full_every, merge, idle: Duration::MAX, ..Default::default() }
}

/// [`pairs`] с чистыми копиями диска (ADR-0023).
fn copied() -> machine::Settings {
    machine::Settings { relocate: 80, ..pairs(1000) }
}

impl Rig {
    /// Чистые копии диска: id и счёт записей на метке.
    async fn clean(&self) -> Vec<(String, u64)> {
        let disks = self.client.disks().list().label("lazarus", "clean").await.expect("диски");
        let read = |disk: &virtax::Disk| (disk.id.to_string(), disk.labels["lazarus.writes"].parse().expect("число"));
        disks.iter().map(read).collect()
    }

    /// Ждёт, пока чистая копия не останется одна и с этим счётом.
    async fn clean_with(&self, writes: u64) -> String {
        let waited = tokio::time::timeout(WITHIN, async {
            loop {
                if let [(disk, count)] = &self.clean().await[..]
                    && *count == writes
                {
                    return disk.clone();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        waited.await.expect("чистая копия")
    }

    fn done(&self, step: &str) -> usize {
        self.cloud.kill.done.lock().unwrap().iter().filter(|(done, _)| done == step).count()
    }

    /// Нагрузка до конца следующего окна и чистой копии после него.
    async fn copied_window(&mut self, host: &Host) {
        let (Unit { machine, unit, .. }, windows, tidied) =
            (self.unit(), closed_windows(&self.unit()), self.done("drop_clean"));
        while closed_windows(&self.unit()) == windows {
            self.dirty(host, &machine, "p").await;
            self.released(&unit).await;
        }
        tokio::time::timeout(WITHIN, async {
            while self.done("drop_clean") == tidied {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("копия сделана");
    }
}

/// Базовые точки окон — у эпох 4, 7, 10, и первый срок переезда — у седьмой.
fn moving() -> machine::Settings {
    machine::Settings { relocate: 6, ..pairs(1000) }
}

impl Rig {
    /// Вышел ли пакет; машине, что сейчас под защитой, ещё не отдан — отдаёт. Прежнюю могли сменить раньше, чем он попал в
    /// её точку, и тогда клиент повторяет запрос; `asked` — кому отдан последний раз.
    async fn passes(&self, hosts: &[Option<Host>; 2], packet: &str, asked: &Mutex<String>) -> bool {
        let Unit { machine, worker, .. } = self.unit();
        let before = asked.lock().unwrap().clone();
        let has = |packets: Vec<String>| packets.iter().any(|known| known == packet);
        if has(self.fake.sent(&before)) || has(self.fake.sent(&machine)) {
            return true;
        }
        if before != machine
            && !has(self.fake.written(&machine))
            && let Ok(answer) = self.cloud.real.call(&machine, guard::STATUS, StatusRequest {}.encode_to_vec()).await
            && self.fake.packet(&machine, packet).is_ok()
        {
            let StatusAnswer { boot_id, .. } = StatusAnswer::decode(answer.as_slice()).unwrap();
            hosts[usize::from(worker != WORKERS[0])].as_ref().expect("хост").says_dirty(&machine, boot_id);
            *asked.lock().unwrap() = machine;
        }
        false
    }

    /// Пакеты по одному через все переезды, пока не подтверждена эпоха `epoch`. Отдаёт самую длинную цепочку диска: слой у
    /// подделки — 64 МиБ пула, копия делит слои с источником, и занятое в пуле — она и ещё не удалённое от прежней.
    async fn serve(&self, hosts: &[Option<Host>; 2], epoch: u64, packets: &mut Vec<String>) -> u64 {
        let mut longest = 0;
        while self.unit().epoch < epoch {
            let (packet, asked) = (format!("p{}", packets.len()), Mutex::default());
            let passed = tokio::time::timeout(WITHIN, async {
                while !self.passes(hosts, &packet, &asked).await {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            });
            passed.await.unwrap_or_else(|_| panic!("{packet} не вышел: {:?}", self.unit()));
            packets.push(packet);
            longest = longest.max(self.client.pool().await.expect("пул").volumes[0].used.get() / (64 << 20));
        }
        longest
    }
}

/// Настоящие поколения по 40 эпох и N = 80 (ADR-0023): цепочка не длиннее N и ещё поколения, от прежних машин ничего не
/// остаётся, выпущенное цело. А снаружи видно, что это не отказ: `planned` на каждом шаге, причины по-английски (A-47).
#[tokio::test]
async fn disk_never_outgrows_the_term_and_one_more_generation_in_four_hundred_epochs() {
    let (merge, ms) = (Duration::from_millis(30), Duration::from_millis(1));
    let mut rig =
        rig(brisk(machine::Settings { relocate: 80, merge, idle: Duration::MAX, ..Default::default() })).await;
    rig.fake.set_delays(Delays { taken: ms, ready: ms, merge: ms, ..Delays::default() });
    let (_, hosts, port) = served(&mut rig).await;
    let (mut packets, mut longest) = (Vec::new(), 0);
    let mut skipped = 0;
    for (term, taken) in [(2, 83), (3, 166), (4, 249), (5, 332)] {
        let old = rig.record(&rig.unit().machine).await;
        longest = longest.max(rig.serve(&hosts, taken + skipped + 8, &mut packets).await);
        rig.step(term, Step::Promoted).await;
        // Счёт — снятым эпохам: `Dirty` опоздал, пакет ушёл с прошлой — пустая занимает номер без точки (ADR-0026).
        let epoch = rig.steps(term)[0].epoch;
        let done = |event: &&Event| matches!(&event.what, Some(What::Epoch(done)) if done.epoch <= epoch);
        assert_eq!(rig.past.iter().filter(done).count() as u64, taken, "переезд на эпохе {epoch}");
        skipped = epoch - taken;
        let new = rig.moved(&old, &port, term, epoch, WORKERS[0]).await;
        let written = rig.fake.written(&new);
        assert!(packets.iter().all(|packet| written.contains(packet)), "выпущенное потеряно");
        assert!(rig.steps(term).iter().all(|step| step.planned) && !rig.fake.wrong_disk(&new));
    }
    longest = longest.max(rig.serve(&hosts, 400, &mut packets).await);
    // Короче срока она быть не может: тогда мерили не её.
    assert!((80..=120).contains(&longest), "{longest} слоёв");
    let Unit { term, standby, counters, .. } = rig.unit();
    assert_eq!((term, standby.as_str(), counters.expect("счётчики").failovers), (5, WORKERS[1], 0));
    rig.past.extend(rig.fleet.journal().read(rig.at));
    assert_eq!(rig.alarms(), []);
    // Fencing, Restoring, Arming и Protected каждого переезда.
    let why = |what: &What| matches!(what, What::State(change) if change.why == "planned move to a shorter disk");
    assert_eq!(rig.past.iter().filter_map(|event| event.what.as_ref()).filter(|what| why(what)).count(), 16);
}

/// Диск меняли — машина остаётся, и причина в журнале службы есть у каждого окна, где ей было пора, и только там.
#[tokio::test]
async fn service_log_says_once_a_window_why_the_machine_stays() {
    let (log, _guard) = service_log();
    let mut rig = rig(brisk(moving())).await;
    let (unit, hosts, _port) = served(&mut rig).await;
    rig.serve(&hosts, 5, &mut Vec::new()).await;
    rig.fake.write_disk(&unit).expect("запись");
    // Окна с базовыми точками 7, 10 и 13; у первого из них копию меняют на позднюю.
    rig.serve(&hosts, 14, &mut Vec::new()).await;
    assert_eq!(rig.unit().term, 1);
    let text = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    let said = |what| text.matches(what).count();
    assert_eq!((said(" отложен "), said("писали после чистой копии"), said("снята поздно")), (3, 1, 2), "{text}");
}

/// Чем кончилась попытка на чистой копии.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Short {
    Taken,
    /// Диск с неё не снялся.
    Uncopied,
    /// Машина умерла раньше своей базовой точки.
    Lost,
}

/// На чистой копии переезд пробуют один раз, дальше диски самой точки: они верны всегда. Откуда взяли, видно по слоям в пуле:
/// у чистой копии их меньше, чем эпох.
// Поломки: `restore` берёт копию и на повторе (`clean.clone()`); поколение после потери — тоже переезд. Проверено.
#[tokio::test]
async fn clean_copy_is_tried_once_and_then_the_disk_of_the_point_is_taken() {
    let mut layers = Vec::new();
    for short in [Short::Taken, Short::Uncopied, Short::Lost] {
        let mut rig = rig(brisk(moving())).await;
        let (unit, hosts, port) = served(&mut rig).await;
        let old = rig.record(&unit).await;
        let mut packets = Vec::new();
        rig.serve(&hosts, 5, &mut packets).await;
        let copy = if short == Short::Uncopied { HOUR } else { Delays::default().copy };
        rig.fake.set_delays(Delays { copy, ..Delays::default() });
        rig.serve(&hosts, 7, &mut packets).await;
        if short == Short::Lost {
            rig.step(2, Step::Verdict).await;
            rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
            rig.state(&unit, State::Arming).await;
            rig.fake.kill_vmm(&rig.unit().machine).expect("VMM новой убит");
            rig.fake.set_delays(Delays::default());
        }
        if short == Short::Uncopied {
            let failed = tokio::time::timeout(WITHIN, async {
                loop {
                    let made = rig.client.disks().list().label("lazarus.term", "2").label("lazarus.block", "0").await;
                    if let [made] = &made.expect("диски")[..] {
                        return made.id.to_string();
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            let failed = failed.await.expect("копия заведена");
            rig.fake.set_delays(Delays::default());
            rig.fake.fail_disk(&failed, "the pool did not write it").expect("отказ");
        }
        let (term, onto) = if short == Short::Lost { (3, WORKERS[1]) } else { (2, WORKERS[0]) };
        rig.step(term, Step::Promoted).await;
        rig.state(&unit, State::Protected).await;
        let new = rig.moved(&old, &port, term, 7, onto).await;
        let written = rig.fake.written(&new);
        assert!(packets.iter().all(|packet| written.contains(packet)) && !rig.fake.wrong_disk(&new), "{short:?}");
        layers.push(rig.client.pool().await.expect("пул").volumes[0].used.get() / (64 << 20));
    }
    let [taken, uncopied, lost] = layers[..] else { panic!("{layers:?}") };
    assert!(taken + 3 < uncopied.min(lost), "{layers:?}");
}

/// Стоянку портов завести не вышло: здоровую машину не переставляют, а причина в журнале службы (ADR-0017).
// Поломка: `Done::Parked` говорит автомату, что стоянка есть, при любом ответе. Проверено.
#[tokio::test]
async fn machine_without_a_parking_for_its_port_is_not_moved() {
    let (log, _guard) = service_log();
    let mut rig = rig(Settings { cloud_timeout: Duration::from_millis(500), ..brisk(moving()) }).await;
    rig.fake.set_delays(Delays { empty: HOUR, ..Delays::default() });
    let unit = rig.machine().await;
    let hosts = [Some(rig.host(0).await), Some(rig.host(1).await)];
    published(&rig, &unit).await;
    rig.protected(&unit).await;
    // Окна с базовыми точками 7 и 10: обычная машина переехала бы уже у первого.
    rig.serve(&hosts, 11, &mut Vec::new()).await;
    let now = rig.unit();
    assert_eq!((now.machine, now.term), (unit, 1));
    assert!(now.alarm.contains("no parking machine"), "{}", now.alarm);
    let text = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert_eq!(text.matches("стоянки портов нет").count(), 2, "{text}");
}

/// Почему машины переезда на прежнем воркере не будет.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stuck {
    /// `Create` не проходит; вторым — умирает ли потом и воркер.
    Create(Unraised, bool),
    /// Машина создана, но не запускается.
    Start,
    /// Кластер отменил её запуск.
    CalledOff,
}

/// Кластер новую машину переезда не создал или не запустил: её поднимает на резервном обычный failover из той же точки, и
/// от неудачи ничего не остаётся. Ответ `Create` мог и пропасть, а сам он — опоздать: лишней машины тоже нет.
#[tokio::test]
async fn move_that_does_not_raise_the_machine_ends_on_the_standby() {
    let create = [(Unraised::Refused, false), (Unraised::NoRoom, false), (Unraised::Late, false)];
    let create = create.into_iter().chain([(Unraised::NoRoom, true), (Unraised::Lost, true)]);
    for stuck in create.map(|(how, dies)| Stuck::Create(how, dies)).chain([Stuck::Start, Stuck::CalledOff]) {
        let mut settings = brisk(moving());
        match stuck {
            // Окончательный отказ и смерть воркера видны раньше любого срока.
            Stuck::Create(Unraised::Refused, _) | Stuck::Create(_, true) => settings.cloud_timeout = HOUR,
            Stuck::Create(..) => settings.cloud_timeout = Duration::from_secs(2),
            Stuck::Start => settings.start_within = Duration::from_millis(300),
            Stuck::CalledOff => settings.start_within = HOUR,
        }
        let mut rig = rig(settings).await;
        let (_, mut hosts, port) = served(&mut rig).await;
        let old = rig.record(&rig.unit().machine).await;
        let starts = matches!(stuck, Stuck::Create(..));
        rig.fake.set_delays(Delays { start: if starts { Delays::default().start } else { HOUR }, ..Delays::default() });
        *rig.cloud.unraised.lock().unwrap() = if let Stuck::Create(how, _) = stuck { Some(how) } else { None };
        let mut packets = Vec::new();
        rig.serve(&hosts, 7, &mut packets).await;
        match stuck {
            Stuck::Create(_, true) => {
                rig.step(2, Step::Disks).await;
                hosts[0] = None;
                rig.fake.kill_worker(WORKERS[0]);
            }
            Stuck::CalledOff => {
                let made = rig.step(2, Step::Ports).await;
                rig.fake.call_off_start(&made, "no room on the worker").expect("отмена");
            }
            _ => {}
        }
        rig.step(3, Step::Verdict).await;
        rig.fake.set_delays(Delays::default());
        rig.step(3, Step::Promoted).await;
        rig.serve(&hosts, 9, &mut packets).await;
        let new = rig.moved(&old, &port, 3, 7, WORKERS[1]).await;
        assert!(rig.steps(2).iter().all(|step| step.planned && step.step() < Step::Running), "{stuck:?}");
        assert!(rig.steps(3).iter().all(|step| !step.planned), "{stuck:?}");
        // Созданную назвали бы, даже если о ней не ответили.
        let created = rig.steps(2).iter().any(|step| step.step() == Step::Created);
        assert_eq!(created, !starts || stuck == Stuck::Create(Unraised::Lost, true), "{stuck:?}");
        let fenced = rig.past.iter().filter_map(|event| match &event.what {
            Some(What::State(change)) if change.to() == State::Fencing => Some(change.why.as_str()),
            _ => None,
        });
        let why = ["planned move to a shorter disk", "planned move failed: the new machine did not start"];
        assert_eq!(fenced.collect::<Vec<_>>(), why, "{stuck:?}");
        let written = rig.fake.written(&new);
        assert!(packets.iter().all(|packet| written.contains(packet)) && !rig.fake.wrong_disk(&new), "{stuck:?}");
        assert_eq!(rig.unit().counters.expect("счётчики").failovers, 1);
        let Everything { machines, disks, .. } = rig.cloud.real.everything().await.expect("кластер");
        // Машина и стоянка; диски их и чистая копия.
        assert_eq!((machines.len(), disks.iter().filter(|disk| !disk.frozen).count()), (2, 3), "{stuck:?}");
    }
}

/// Опоздавшую машину переезда virtax не отдаёт: ждут её одну, а диск и точки прежней удалены. Новый запуск, пока она цела, —
/// так же.
// Поломка: `discard` не спрашивает, чьи диски держат отделённые. Проверено.
#[tokio::test]
async fn late_machine_of_a_move_does_not_hold_the_cleanup_of_the_former_one() {
    for anew in [false, true] {
        let (cloud_timeout, remove_within) = (Duration::from_secs(2), Duration::from_millis(400));
        let mut rig = rig(Settings { cloud_timeout, remove_within, ..brisk(moving()) }).await;
        let (unit, mut hosts, _port) = served(&mut rig).await;
        let old = rig.record(&unit).await;
        *rig.cloud.unraised.lock().unwrap() = Some(Unraised::Late);
        let mut packets = Vec::new();
        rig.serve(&hosts, 7, &mut packets).await;
        rig.step(2, Step::Disks).await;
        rig.fake.set_delays(Delays { stop: HOUR, ..Delays::default() });
        if anew {
            rig.cloud.kill.arm(Some(("detach".to_owned(), 1)));
            rig.controller_killed().await;
            hosts = relieve(&mut rig, hosts).await.map(Some);
        }
        rig.step(3, Step::Promoted).await;
        rig.state(&unit, State::Protected).await;
        rig.serve(&hosts, 9, &mut packets).await;
        let [late] = &rig.cloud.real.detached().await.expect("отделённые")[..] else {
            panic!("опоздавшей нет")
        };
        assert_eq!(rig.record(late.id.as_ref()).await.labels["lazarus.term"], "2");
        rig.gone(&old).await;
        let now = rig.unit();
        let written = rig.fake.written(&now.machine);
        assert!(packets.iter().all(|packet| written.contains(packet)) && !rig.fake.wrong_disk(&now.machine));
        assert!(now.alarm.contains(late.id.as_ref()), "{now:?}");

        // Отдадут — уйдёт и она со своим диском.
        hosts[0] = None;
        rig.buried(0, late).await;
    }
}

/// Ответ `Create` пропал, а машина здорова: переезд кончается на ней, второй паузы ради резервного воркера нет.
#[tokio::test]
async fn move_whose_create_was_not_answered_ends_with_that_machine() {
    let mut rig = rig(Settings { cloud_timeout: Duration::from_secs(2), ..brisk(moving()) }).await;
    let (_, hosts, port) = served(&mut rig).await;
    let old = rig.record(&rig.unit().machine).await;
    *rig.cloud.unraised.lock().unwrap() = Some(Unraised::Lost);
    let mut packets = Vec::new();
    rig.serve(&hosts, 7, &mut packets).await;
    rig.step(2, Step::Disks).await;
    let created = tokio::time::timeout(WITHIN, async {
        loop {
            let made = rig.client.machines().list().label("lazarus.unit", old.id.to_string()).await.expect("машины");
            if let [made] = &made[..] {
                return made.id.to_string();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let created = created.await.expect("новая машина");
    rig.serve(&hosts, 9, &mut packets).await;
    rig.step(2, Step::Promoted).await;
    let new = rig.moved(&old, &port, 2, 7, WORKERS[0]).await;
    assert_eq!(new, created, "повтор не создаёт вторую и не удаляет первую");
    let written = rig.fake.written(&new);
    assert!(packets.iter().all(|packet| written.contains(packet)) && !rig.fake.wrong_disk(&new));
    assert_eq!(rig.unit().counters.expect("счётчики").failovers, 0);
}

/// Диск не меняли — копия прежняя, и через failover, и через рестарт; запись её меняет, конец защиты удаляет.
#[tokio::test]
async fn clean_copy_is_replaced_after_a_write_and_goes_with_the_protection() {
    let mut rig = rig(brisk(copied())).await;
    let (unit, hosts, _port) = served(&mut rig).await;
    let [here, there] = hosts.map(|host| host.expect("хост"));
    rig.copied_window(&here).await;
    let first = rig.clean_with(0).await;
    rig.copied_window(&here).await;
    assert_eq!(rig.clean_with(0).await, first);
    rig.fake.write_disk(&unit).expect("запись");
    rig.copied_window(&here).await;
    let second = rig.clean_with(1).await;
    assert_ne!(second, first);

    rig.fake.kill_vmm(&unit).expect("VMM убит");
    rig.failed_over(&unit).await;
    rig.copied_window(&there).await;
    assert_eq!(rig.clean_with(1).await, second, "память помнит счёт и на другой машине");

    drop((here, there));
    (rig.link, rig.fleet) = fleet_of(&rig.cloud, brisk(copied()));
    rig.at = 0;
    let _here = rig.host(0).await;
    let there = rig.host(1).await;
    rig.state(&unit, State::Protected).await;
    rig.copied_window(&there).await;
    assert_eq!(rig.clean_with(1).await, second, "новый запуск нашёл её по меткам");

    let machine = rig.unit().machine;
    rig.switch_off(&machine).await;
    rig.stop(&machine).await;
    rig.state(&unit, State::Unspecified).await;
    assert_eq!(rig.clean().await, []);
}

/// Запись после ответа на `Probe`: на диске точки уже не то, что обещал счёт.
#[tokio::test]
async fn write_inside_the_window_leaves_the_previous_copy_until_the_next_window() {
    let (mut rig, machine, host) = brisk_guarded(machine::Settings { merge: Duration::from_secs(1), ..copied() }).await;
    rig.copied_window(&host).await;
    let first = rig.clean_with(0).await;
    // Первая базовая точка и точка окна.
    rig.quiet().await;
    assert_eq!(rig.done("copy_clean"), 2);
    window_of_two(&mut rig, &host, &machine).await;
    rig.points_settle(&machine, 1).await;
    rig.fake.write_disk(&machine).expect("запись");
    assert!(rig.epoch(&machine).await.base);
    rig.quiet().await;
    assert_eq!((rig.clean().await, rig.done("copy_clean")), (vec![(first, 0)], 2));
    rig.copied_window(&host).await;
    rig.clean_with(1).await;
}

/// Копии остались от прошлого запуска, а хозяина нет: переезд выключили или защиту кончили без контроллера.
#[tokio::test]
async fn new_controller_removes_the_clean_copies_nobody_will_use() {
    for relocate in [0, 80] {
        let (mut rig, machine, host) = brisk_guarded(copied()).await;
        rig.copied_window(&host).await;
        rig.clean_with(0).await;
        if relocate > 0 {
            rig.cloud.deaf.store(true, Ordering::SeqCst);
            rig.switch_off(&machine).await;
        }
        drop(host);
        (rig.link, rig.fleet) = fleet_of(&rig.cloud, brisk(machine::Settings { relocate, ..copied() }));
        let gone = tokio::time::timeout(WITHIN, async {
            while !rig.clean().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        gone.await.expect("копии удалены");
        if relocate == 0 {
            let _host = rig.host(0).await;
            rig.becomes(|unit| unit.state() == State::Protected).await;
        }
    }
}

fn closed_windows(unit: &Unit) -> u64 {
    unit.counters.as_ref().map_or(0, |counters| counters.windows - u64::from(unit.window.is_some()))
}

/// Поколения по пять эпох: по 40 на подделке идут минутами. Настоящий размер — в `machine.rs`.
#[tokio::test]
async fn fifteen_generations_with_a_full_compaction_overrun_no_point() {
    let merge = Duration::from_millis(30);
    let short = machine::Settings { generation: 5, merge, idle: Duration::MAX, ..Default::default() };
    let (mut rig, machine, host) = brisk_guarded(short).await;
    let packets = rig.load(&host, &machine, |unit| closed_windows(unit) >= 15).await;
    assert_eq!(rig.fake.sent(&machine), packets);
    assert_eq!((rig.clean().await, rig.done("copy_clean") + rig.done("drop_clean")), (vec![], 0), "переезд выключен");

    // Нагрузка длиннее предела слоёв: без окон она в него упирается (соседний тест).
    assert!(packets.len() > 64, "{}", packets.len());

    let seen = windows(&rig.past);
    assert_eq!(seen.len(), 15);
    for (n, window) in seen.iter().enumerate() {
        let full = n == 11;
        assert_eq!(window.kind == WindowKind::Full, full, "{n}: {window:?}");
        assert_eq!(window.reason, WindowReason::Epochs);
        // Раньше срока окно не открывалось: ни одна точка его не вышла.
        assert_eq!(window.epochs, 5, "{n}: {window:?}");
    }
    assert!(!rig.past.iter().any(|event| matches!(event.what, Some(What::PointFailed(_) | What::Alarm(_)))));
    let releases = rig.releases.lock().unwrap().clone();
    assert!(releases.iter().all(|release| release.ready && !release.window), "Release в окне");

    // Доля защищённого времени (A-30) считается по событиям; число с подделки не результат и никуда не пишется.
    let inside: u64 = seen.iter().map(|window| window.closed_us - window.opened_us).sum();
    let protected_at = rig.past.iter().find_map(|event| match &event.what {
        Some(What::State(change)) => (change.to() == State::Protected).then_some(event.time_us),
        _ => None,
    });
    let whole = rig.past.last().expect("журнал").time_us - protected_at.expect("PROTECTED");
    let share = 1.0 - inside as f64 / whole as f64;
    assert!(share > 0.0 && share < 1.0, "{share}");
    let unit = rig.unit();
    assert_eq!(unit.counters.expect("счётчики").window_us, inside);
    assert_eq!(unit.generation, 3, "три поколения после полной компактификации");
}

#[tokio::test]
async fn without_windows_the_same_load_hits_the_layer_limit() {
    let never = machine::Settings {
        generation: u32::MAX,
        layers: u32::MAX,
        idle: Duration::MAX,
        ready: HOUR,
        ..Default::default()
    };
    let (mut rig, machine, host) = brisk_guarded(never).await;
    let mut stuck = None;
    for n in 0..100 {
        rig.dirty(&host, &machine, &format!("p{n}")).await;
        if tokio::time::timeout(Duration::from_secs(2), rig.released(&machine)).await.is_err() {
            stuck = Some(n);
            break;
        }
    }
    let stuck = stuck.expect("предел слоёв не достигнут");
    assert!((60..64).contains(&stuck), "{stuck}");
    let points = rig.cloud.points(&machine).await.expect("точки");
    assert!(points.iter().any(|point| point.state != PointState::Ready), "{points:?}");
}

#[tokio::test]
async fn series_of_failovers_without_idle_compacts_before_the_limit() {
    // Срок готовности — час: окно по нему не спасёт, упёршаяся точка повалит тест.
    let settings = brisk(machine::Settings {
        merge: Duration::from_millis(30),
        idle: Duration::MAX,
        ready: HOUR,
        ..Default::default()
    });
    let mut rig = rig(settings).await;
    let (unit, hosts, _) = served(&mut rig).await;
    for round in 0..8usize {
        let current = rig.unit().machine;
        let host = hosts[round % 2].as_ref().expect("хост");
        for n in 0..10 {
            rig.dirty(host, &current, &format!("r{round}-{n}")).await;
            rig.released(&unit).await;
        }
        rig.fake.kill_vmm(&current).expect("VMM убит");
        rig.failed_over(&unit).await;
    }
    let seen = windows(&rig.past);
    assert!(seen.iter().any(|window| window.kind == WindowKind::Full), "{seen:?}");
    assert!(!rig.past.iter().any(|event| matches!(event.what, Some(What::PointFailed(_)))));
    assert_eq!(rig.unit().counters.expect("счётчики").failovers, 8);
}

/// Настоящий сценарий A-36: 64-й слой не готовится, пока окно не освободит цепочку.
#[tokio::test]
async fn point_that_does_not_get_ready_opens_a_window_and_then_passes() {
    let late = machine::Settings {
        generation: 1000,
        layers: u32::MAX,
        idle: Duration::MAX,
        merge: Duration::from_millis(30),
        ready: Duration::from_secs(1),
        ..Default::default()
    };
    let (mut rig, machine, host) = brisk_guarded(late).await;
    *rig.cloud.waiting.lock().unwrap() = Some(LAYERS.into());
    let packets = rig.load(&host, &machine, |unit| closed_windows(unit) >= 1).await;
    assert_eq!(rig.fake.sent(&machine), packets);
    let seen = windows(&rig.past);
    assert_eq!((seen.len(), seen[0].kind, seen[0].reason), (1, WindowKind::Generation, WindowReason::Epochs));
    assert!((60..64).contains(&seen[0].epochs), "{seen:?}");
    assert_eq!(overdue(&rig.past), 1);
    assert_eq!(rig.unit().counters.expect("счётчики").points_failed, 1);
}

/// Точки, о которых журнал сказал «not ready in time», каждая по разу.
fn overdue(log: &[Event]) -> usize {
    let points: Vec<_> = log
        .iter()
        .filter_map(|event| match &event.what {
            Some(What::PointFailed(failed)) if failed.why == "not ready in time" => Some(failed.point.clone()),
            _ => None,
        })
        .collect();
    let distinct: std::collections::HashSet<_> = points.iter().collect();
    assert_eq!(distinct.len(), points.len(), "{points:?}");
    points.len()
}

/// Пул закрыт дольше двух сроков (SPEC §4.6): окна нет, точки целы, и та же эпоха выходит, когда он вернулся.
#[tokio::test]
async fn closed_pool_costs_no_point_and_the_same_epoch_passes_later() {
    let ready = Duration::from_millis(300);
    let soon = machine::Settings { ready, idle: Duration::MAX, ..Default::default() };
    let (mut rig, machine, host) = brisk_guarded(soon).await;
    rig.dirty(&host, &machine, "before").await;
    rig.released(&machine).await;
    // На занятой машине за этот срок могла не успеть и точка обычной эпохи.
    let (before, late) = (rig.unit(), overdue(&rig.past));
    rig.fake.stop_pool();
    rig.cloud.unread.store(true, Ordering::SeqCst);
    rig.dirty(&host, &machine, "held").await;
    // Не прочитана и машина: и об этом говорит тревога, а читать пробуют снова.
    let unread = rig.told(alarm).await;
    assert!(
        unread.raised && unread.text.contains("is not ready after 300ms: the cluster is unreachable"),
        "{unread:?}"
    );
    rig.cloud.unread.store(false, Ordering::SeqCst);
    let unnamed = rig.told(alarm).await;
    assert!(unnamed.raised && unnamed.text.contains("the cluster does not say why"), "{unnamed:?}");
    tokio::time::sleep(ready * 5 / 2).await;
    let now = rig.unit();
    assert_eq!((now.state(), now.epoch, &now.point), (State::Protected, before.epoch, &before.point));
    assert_eq!((now.alarm, now.counters.expect("счётчики").windows), (unnamed.text, 0));
    assert_eq!(rig.marked(&machine).await, [1, 2, 3]);

    rig.fake.start_pool();
    let done = rig.released(&machine).await;
    assert_eq!((done.epoch, done.chain), (3, 2));
    assert_eq!(rig.fake.sent(&machine), ["before", "held"]);
    assert_eq!((overdue(&rig.past) - late, rig.unit().alarm), (1, String::new()));
}

/// SPEC §4.6, строка «пул недоступен»: пока он закрыт, наружу не выходит ничего, а `E_last` остаётся в кластере.
#[tokio::test]
async fn pool_closed_under_load_holds_the_output_and_the_same_epoch_ends_without_a_failover() {
    let (mut rig, machine, host) = guarded().await;
    let mut packets = rig.load(&host, &machine, |unit| unit.epoch >= 4).await;
    let before = rig.unit();
    rig.fake.stop_pool();
    for n in 0..20 {
        let packet = format!("held-{n}");
        rig.dirty(&host, &machine, &packet).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(rig.fake.sent(&machine), packets[..packets.len() - n]);
        packets.push(packet);
    }
    let now = rig.unit();
    assert_eq!((now.state(), now.term, now.epoch, &now.point), (State::Protected, 1, before.epoch, &before.point));
    let last = rig.client.point(before.point.as_str()).get().await.expect("точка E_last");
    assert_eq!(last.state, PointState::Ready);

    rig.fake.start_pool();
    assert_eq!(rig.released(&machine).await.epoch, before.epoch + 1);
    tokio::time::timeout(WITHIN, async {
        while rig.fake.sent(&machine).len() < packets.len() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("вышло всё");
    assert_eq!(rig.fake.sent(&machine), packets);
    rig.untouched(&machine, &host).await;
    let now = rig.unit();
    assert_eq!((now.machine, now.term, now.counters.expect("счётчики").failovers), (machine, 1, 0));
}

/// Пул в 1024 ГиБ с запасом 64: из розданного воркерам не занято `own` ГиБ, а сверх запаса не роздано `free`.
fn pool(own: [u64; 2], free: u64) -> Pool {
    let (gib, handed) = (|count: u64| count << 30, 960 - free);
    let share = |n: usize| Share { worker: WORKERS[n].into(), handed: gib(handed / 2), used: gib(handed / 2 - own[n]) };
    Pool { size: gib(1024), handed: gib(handed), reserve: gib(64), shares: vec![share(0), share(1)] }
}

impl Rig {
    /// Теперь о пуле отвечают так, и контроллер это уже разобрал.
    async fn pool_is(&self, told: Result<Pool, Failure>) {
        *self.cloud.pool.lock().unwrap() = Some(told);
        let asked = || self.cloud.pool_asked.load(Ordering::SeqCst);
        let before = asked();
        tokio::time::timeout(WITHIN, async {
            while asked() < before + 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("пул читают снова и снова");
    }

    fn alarm_of(&self, machine: &str) -> String {
        self.fleet.journal().units(machine).remove(0).alarm
    }
}

/// Места в пуле мало (A-37): тревога ниже восьмой доли, снята выше четверти, у каждой машины — по её воркеру.
#[tokio::test]
async fn cramped_pool_is_one_alarm_between_its_two_marks_for_the_machines_of_that_worker() {
    let mut rig = rig(Settings { pool_every: Duration::from_millis(20), ..settings() }).await;
    let (machines, hosts) = apart(&mut rig).await;
    let unread = || Err(Failure::Retry("the cluster is unreachable".into()));
    for (told, expected) in [
        (unread(), [false, false]),
        // Ровно восьмая доля: 128 ГиБ.
        (Ok(pool([28, 200], 100)), [false, false]),
        (Ok(pool([27, 200], 100)), [true, false]),
        (unread(), [true, false]),
        (Ok(pool([28, 27], 100)), [true, true]),
        // Ровно четверть и больше.
        (Ok(pool([156, 157], 100)), [true, false]),
        (Ok(pool([157, 28], 100)), [false, false]),
        (Ok(pool([28, 28], 100)), [false, false]),
        (unread(), [false, false]),
    ] {
        rig.pool_is(told.clone()).await;
        let up = [0, 1].map(|n| rig.alarm_of(&machines[n]).contains("the pool is running out of space"));
        assert_eq!(up, expected, "{told:?}");
        for (machine, host) in machines.iter().zip(&hosts) {
            rig.untouched(machine, host).await;
        }
    }
    let told = |machine: &String| {
        let own = rig.past.iter().filter(|event| event.unit == *machine);
        own.filter_map(|event| event.what.clone().and_then(alarm)).map(|alarm| alarm.raised).collect::<Vec<_>>()
    };
    assert_eq!([0, 1].map(|n| told(&machines[n])), [[true, false], [true, false]]);
}

/// Пул больше не читается: о нём судят по последнему ответу и сразу — и у новой защиты, и на новом воркере.
#[tokio::test]
async fn alarm_about_the_pool_follows_the_machine_to_its_worker() {
    let mut rig = rig(Settings { pool_every: Duration::from_millis(20), ..settings() }).await;
    let hosts = [rig.host(0).await, rig.host(1).await];
    // У второго воркера — между порогами.
    for (own, after) in [([27, 28], false), ([28, 27], true)] {
        let machine = rig.machine().await;
        rig.pool_is(Ok(pool(own, 100))).await;
        rig.pool_is(Err(Failure::Retry("the cluster is unreachable".into()))).await;
        rig.fleet.protect(&machine, WORKERS[1]).recv().await.expect("ответ").expect("Protect");
        let text = |n: usize| format!("worker {} had less than 128 GiB above the reserve", WORKERS[n]);
        assert_eq!(rig.alarm_of(&machine).contains(&text(0)), !after);
        rig.state(&machine, State::Protected).await;
        rig.dirty(&hosts[0], &machine, "p").await;
        rig.released(&machine).await;
        rig.fake.kill_vmm(&machine).expect("VMM убит");
        rig.failed_over(&machine).await;
        let now = rig.alarm_of(&machine);
        assert_eq!((now.contains(&text(1)), now.is_empty()), (after, !after), "{now}");
    }
}

#[tokio::test]
async fn second_overdue_point_ends_the_window_and_opens_a_full_one() {
    let soon = machine::Settings {
        idle: Duration::MAX,
        merge: Duration::from_millis(30),
        ready: Duration::from_millis(300),
        ..Default::default()
    };
    let (mut rig, machine, host) = brisk_guarded(soon).await;
    rig.fake.stop_pool();
    rig.dirty(&host, &machine, "p").await;
    // О слоях кластер говорит только со второго срока: машину читают на каждом.
    rig.told(alarm).await;
    *rig.cloud.waiting.lock().unwrap() = Some(LAYERS.into());
    assert_eq!(rig.told(opened).await.kind(), WindowKind::Generation);
    // Журнал не молчит: по нему bench и AC-7 узнают машину, потерянную в полном окне.
    let full = tokio::time::timeout(WITHIN, rig.told(opened)).await.expect("открыто полное окно");
    assert_eq!((full.kind(), full.reason(), full.base_epoch), (WindowKind::Full, WindowReason::Epochs, 0));
    while !rig.told(alarm).await.text.contains("became a full compaction") {}
    assert_eq!(overdue(&rig.past), 2);
    let unit = rig.becomes(|unit| unit.epoch == 0).await;
    assert!(unit.counters.as_ref().expect("счётчики").points_failed >= 2, "{unit:?}");
    assert_eq!((unit.epoch, unit.point.as_str()), (0, ""));
    assert_eq!((unit.state(), unit.window.map(|window| window.kind())), (State::Compacting, Some(WindowKind::Full)));
    assert!(rig.fake.sent(&machine).is_empty());

    rig.fake.start_pool();
    rig.released(&machine).await;
    assert_eq!(rig.fake.sent(&machine), ["p"]);
    let seen: Vec<_> = windows(&rig.past).iter().map(|window| window.kind).collect();
    assert_eq!(seen, [WindowKind::Generation, WindowKind::Full]);
    let unit = rig.unit();
    assert_eq!((unit.state(), unit.generation, unit.alarm.as_str()), (State::Protected, 0, ""));
    assert_eq!(closed_windows(&unit), 2);
}

#[tokio::test]
async fn idle_opens_one_window() {
    let idle = Duration::from_millis(300);
    let merge = Duration::from_millis(30);
    let mut rig = rig(brisk(machine::Settings { idle, idle_from: 1, merge, ..Default::default() })).await;
    let machine = rig.machine().await;
    let host = rig.host(0).await;
    rig.protected(&machine).await;
    rig.quiet().await;
    rig.dirty(&host, &machine, "p").await;
    rig.released(&machine).await;
    let base = rig.epoch(&machine).await;
    assert!(base.base, "{base:?}");
    let seen = windows(&rig.past);
    assert_eq!((seen.len(), seen[0].kind, seen[0].reason), (1, WindowKind::Generation, WindowReason::Idle));
    // В окне осталась одна точка, и пустое поколение простой не кончает.
    rig.points_settle(&machine, 1).await;
    tokio::time::sleep(idle).await;
    rig.quiet().await;
}

/// Открытое окно поколения из двух эпох с долгой выдержкой.
async fn window_of_two(rig: &mut Rig, host: &Host, machine: &str) -> WindowOpened {
    for n in 0..2 {
        rig.dirty(host, machine, &format!("p{n}")).await;
        rig.released(machine).await;
    }
    rig.told(opened).await
}

fn two() -> machine::Settings {
    let merge = Duration::from_secs(3);
    machine::Settings { generation: 2, merge, idle: Duration::MAX, ..Default::default() }
}

/// Окно поколения оставляет базовую точку и снятые позже окна, остальные удаляет.
#[tokio::test]
async fn generation_window_removes_all_points_but_the_base_and_later_ones() {
    let (mut rig, machine, host) = brisk_guarded(two()).await;
    // Такую оставил бы снимок, сделанный после окна, когда до него доходит опоздавший повтор удаления.
    let boot_id = rig.status(&machine).await.boot_id;
    rig.cloud.capture(&machine, &Mark { term: 1, epoch: 1000, boot_id }).await.expect("точка");
    let base = window_of_two(&mut rig, &host, &machine).await.base_epoch;
    rig.points_settle(&machine, 2).await;
    assert_eq!((rig.unit().epoch, rig.unit().chain), (base, 0));
    // Удалять больше нечего, а новая базовая ещё не снята: выдержка на слияние.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.marked(&machine).await, [base, 1000]);
    assert!(rig.unit().window.is_some());
}

#[tokio::test]
async fn what_the_cluster_says_about_the_point_is_an_alarm_until_it_is_ready() {
    let (mut rig, machine, host) = guarded().await;
    rig.fake.stop_pool();
    rig.dirty(&host, &machine, "p").await;
    let point = tokio::time::timeout(WITHIN, async {
        loop {
            let points = rig.cloud.points(&machine).await.expect("точки");
            if let Some(point) = points.iter().find(|point| point.state != PointState::Ready) {
                return point.id.to_string();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("точка снята");
    let why = format!("its capture as point {point} has not gone through yet");
    *rig.cloud.waiting.lock().unwrap() = Some(why.clone());
    // Ответ Capture мог ещё не дойти.
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.inject(CloudEvent::Machine { machine: machine.clone() }).await;
    assert_eq!(rig.told(alarm).await, Alarm { text: why.clone(), raised: true });
    rig.fake.start_pool();
    assert_eq!(rig.told(alarm).await, Alarm { text: why, raised: false });
}

/// [`served`], которая уже выпустила `p0`: запись машины, хосты и порт.
async fn served_once(machine: machine::Settings) -> (Rig, virtax::Machine, [Option<Host>; 2], String) {
    let mut rig = rig(brisk(machine)).await;
    let (unit, hosts, port) = served(&mut rig).await;
    rig.dirty(hosts[0].as_ref().expect("хост"), &unit, "p0").await;
    rig.released(&unit).await;
    let old = rig.record(&unit).await;
    (rig, old, hosts, port)
}

impl Rig {
    /// Машину `old` поднимают из точки этой эпохи. `Promote` придержан: до него целы все три её точки.
    async fn raised_without_a_loss(&mut self, old: &virtax::Machine, port: &str, epoch: u64, written: &[&str]) {
        let unit = old.id.to_string();
        self.step(2, Step::Running).await;
        assert_eq!(self.marked(&unit).await, [1, 2, 3]);
        self.mute.store(false, Ordering::SeqCst);
        self.state(&unit, State::Protected).await;
        let new = self.moved(old, port, 2, epoch, WORKERS[1]).await;
        assert_eq!(self.fake.written(&new), written);
    }
}

/// Отказ в окне поколения (SPEC §4.4): откат к его базовой точке. Всё, что было до неё, цело, само поколение потеряно.
#[tokio::test]
async fn machine_lost_in_a_generation_window_is_raised_from_the_base_point() {
    let (mut rig, old, hosts, port) = served_once(pairs(12)).await;
    let (unit, host) = (old.id.to_string(), hosts[0].as_ref().expect("хост"));
    rig.dirty(host, &unit, "p1").await;
    rig.released(&unit).await;
    let base = rig.epoch(&unit).await;
    let opened = rig.stuck_window(host).await;
    assert_eq!((opened.kind(), opened.base_epoch), (WindowKind::Generation, base.epoch));
    rig.fake.kill_vmm(&unit).expect("VMM убит");
    rig.failed_over(&unit).await;
    let new = rig.moved(&old, &port, 2, base.epoch, WORKERS[1]).await;
    assert_eq!(rig.fake.written(&new), ["p0", "p1"]);
    let seen = windows(&rig.past);
    let seen: Vec<_> = seen.iter().map(|window| (window.kind, window.raised)).collect();
    assert_eq!(seen, [(WindowKind::Generation, false), (WindowKind::Generation, true)]);
}

/// Отказ в полном окне: поднимать не из чего. Окно закрывает новая защита — и той машины, что уже поднял failover.
#[tokio::test]
async fn machine_lost_in_a_full_window_fails_and_the_next_protection_closes_it() {
    let mut rig = rig(brisk(pairs(1))).await;
    let (unit, hosts, _port) = served(&mut rig).await;
    rig.fake.kill_vmm(&unit).expect("VMM убит");
    rig.failed_over(&unit).await;
    let machine = rig.unit().machine;
    let host = hosts[1].as_ref().expect("хост");
    let opened = rig.stuck_window(host).await;
    assert_eq!((opened.kind(), opened.base_epoch), (WindowKind::Full, 0));
    // После такого отказа машина работает, и её можно защитить снова.
    rig.reboot(WORKERS[1]);
    rig.dirty(host, &machine, "lost").await;
    rig.state(&unit, State::Failed).await;
    let lost = rig.unit();
    assert!(lost.alarm.contains("the window cannot be closed") && lost.window.is_some(), "{lost:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((rig.machines().await, rig.steps(3)), (vec![machine.clone()], vec![]));
    assert!(windows(&rig.past).is_empty());

    // Машина работает, но вывести её из FAILED вправе только человек.
    *rig.cloud.hangs.lock().unwrap() = None;
    let _hosts = relieve(&mut rig, hosts).await;
    rig.state(&unit, State::Failed).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(seen(rig.unit()), seen(lost));

    rig.fleet.protect(&machine, WORKERS[0]);
    rig.state(&unit, State::Protected).await;
    let now = rig.unit();
    assert_eq!((now.machine, now.window, now.alarm), (machine, None, String::new()));
    rig.epoch(&unit).await;
    let seen = windows(&rig.past);
    assert_eq!((seen.len(), seen[0].kind, seen[0].raised), (1, WindowKind::Full, false));
}

/// Машину теряют, когда точек нет: в полном окне или до первой точки. Перезагрузилась ли она до рестарта или вместе с
/// контроллером, итог один — `FAILED`, а не защита пустой памяти.
#[tokio::test]
async fn machine_lost_without_points_is_failed_for_the_next_controller_too() {
    for (window, alone) in [(true, true), (false, false), (false, true)] {
        let mut rig = rig(brisk(pairs(1))).await;
        let (unit, hosts) = (rig.machine().await, [rig.host(0).await, rig.host(1).await]);
        if window {
            rig.protected(&unit).await;
            rig.stuck_window(&hosts[0]).await;
            *rig.cloud.hangs.lock().unwrap() = None;
        } else {
            rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
            rig.fleet.protect(&unit, WORKERS[1]).recv().await.expect("ответ").expect("Protect");
        }
        let boot = rig.status(&unit).await.boot_id;
        if alone {
            // Этот контроллер ничего не сделает: о перезагрузке узнает следующий.
            (rig.link, rig.fleet) = fleet_of(&rig.cloud, Settings { cloud_timeout: Duration::ZERO, ..settings() });
        }
        rig.reboot(WORKERS[0]);
        tokio::time::timeout(WITHIN, async { while rig.status(&unit).await.boot_id == boot {} })
            .await
            .expect("загрузка");
        if !alone {
            rig.dirty(&hosts[0], &unit, "lost").await;
            assert_eq!(rig.state(&unit, State::Failed).await, "the machine rebooted: its boot_id changed");
        }
        let before = (!alone).then(|| seen(rig.unit()));
        let _hosts = relieve(&mut rig, hosts).await;
        rig.state(&unit, State::Failed).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let now = seen(rig.unit());
        let expected = if window { "the window cannot be closed" } else { "before its first point" };
        assert!(now.state() == State::Failed && now.alarm.contains(expected), "{now:?}");
        assert!(before.as_ref().is_none_or(|before| *before == now), "{before:?} {now:?}");
        // Выводит из FAILED новый Protect, и следующий контроллер его не забудет.
        rig.fleet.protect(&unit, WORKERS[1]).recv().await.expect("ответ").expect("Protect");
        restart(&mut rig).await;
        rig.state(&unit, State::Protected).await;
        assert_eq!((rig.unit().window, rig.unit().alarm.as_str()), (None, ""));
    }
}

/// VMM умер сразу после последнего `Release` поколения, и окно открылось у машины, которой уже нет (ADR-0005).
#[tokio::test]
async fn vmm_killed_right_before_the_window_costs_no_point() {
    for (full_every, kind) in [(12, WindowKind::Generation), (1, WindowKind::Full)] {
        let (mut rig, old, hosts, port) = served_once(pairs(full_every)).await;
        let (unit, host) = (old.id.to_string(), hosts[0].as_ref().expect("хост"));
        rig.dies.store(3, Ordering::SeqCst);
        rig.dirty(host, &unit, "p1").await;
        assert_eq!(rig.told(opened).await.kind(), kind);
        // Агента спрашивают снова и снова.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let now = rig.unit();
        assert_eq!((now.window.is_some(), now.epoch, now.chain), (true, 3, 2));
        assert_eq!(rig.marked(&unit).await, [1, 2, 3]);

        rig.mute.store(true, Ordering::SeqCst);
        rig.cloud.deaf.store(false, Ordering::SeqCst);
        rig.inject(CloudEvent::Machine { machine: unit }).await;
        rig.raised_without_a_loss(&old, &port, 3, &["p0", "p1"]).await;
        let seen = windows(&rig.past);
        assert_eq!((seen.len(), seen[0].kind, seen[0].raised), (1, kind, true));
    }
}

/// Машина перезагрузилась во время снимка: точки не будет никогда, кластер об этом молчит, нового вывода нет.
#[tokio::test]
async fn machine_rebooted_during_capture_is_raised_from_the_last_point() {
    let ready = Duration::from_millis(300);
    let soon = machine::Settings { ready, idle: Duration::MAX, ..Default::default() };
    let (mut rig, old, hosts, port) = served_once(soon).await;
    let unit = old.id.to_string();
    rig.cloud.silent.store(true, Ordering::SeqCst);
    rig.mute.store(true, Ordering::SeqCst);
    rig.fake.stop_pool();
    rig.dirty(hosts[0].as_ref().expect("хост"), &unit, "held").await;
    tokio::time::timeout(WITHIN, async {
        while rig.marked(&unit).await != [1, 2, 3] {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("Capture принят");
    rig.reboot(WORKERS[0]);
    rig.fake.start_pool();
    assert_eq!(rig.state(&unit, State::Fencing).await, "the machine rebooted: its boot_id changed");
    rig.raised_without_a_loss(&old, &port, 2, &["p0"]).await;
    assert_eq!(rig.unit().counters.expect("счётчики").windows, 0);
}

impl Rig {
    /// То, что делает человек перед `stop` (ADR-0021); `--label` заменяет все метки сразу.
    async fn switch_off(&self, machine: &str) {
        self.client.machine(machine).update().label("lazarus.protect", "off").await.expect("метка");
    }

    async fn stop(&self, machine: &str) {
        self.client.machine(machine).stop().force().wait().await.expect("остановка");
    }

    async fn delete(&self, machine: &str) {
        self.stop(machine).await;
        self.client.machine(machine).remove().await.expect("удаление");
    }

    /// Ждёт конца защиты и проверяет, что от неё ничего не осталось и failover не было. Отдаёт причину.
    async fn ended(&mut self, unit: &str) -> String {
        let why = self.state(unit, State::Unspecified).await;
        assert!(self.cloud.points(unit).await.expect("точки").is_empty(), "точки удалены");
        assert_eq!(self.fleet.journal().units(""), []);
        assert!(self.steps(2).is_empty(), "{:?}", self.steps(2));
        why
    }

    /// Машин в кластере, не считая стоянки.
    async fn machines(&self) -> Vec<String> {
        let all = self.client.machines().list().await.expect("машины");
        let users = all.into_iter().filter(|machine| !machine.labels.contains_key("lazarus"));
        users.map(|machine| machine.id.to_string()).collect()
    }

    async fn refused(&self, machine: &str) -> Status {
        let mut call = self.fleet.protect(machine, WORKERS[1]);
        call.recv().await.expect("ответ оператору").expect_err("отказ")
    }
}

#[tokio::test]
async fn machine_switched_off_by_its_label_is_stopped_and_removed_for_good() {
    let mut rig = rig(settings()).await;
    let (unit, _hosts, _port) = served(&mut rig).await;
    rig.switch_off(&unit).await;
    rig.delete(&unit).await;
    assert!(rig.ended(&unit).await.contains("lazarus.protect=off"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.machines().await, Vec::<String>::new());
}

/// Повтор для защищаемой и `Protect` заново: оба отказ.
#[tokio::test]
async fn protect_of_a_switched_off_machine_is_refused_and_ends_the_protection() {
    let (mut rig, machine, _host) = guarded().await;
    rig.switch_off(&machine).await;
    for _ in 0..2 {
        let refused = rig.refused(&machine).await;
        assert_eq!(refused.code(), Code::FailedPrecondition);
        assert!(refused.message().contains("lazarus.protect=off"), "{refused}");
        rig.fleet.journal().units("").iter().for_each(|unit| assert_ne!(unit.state(), State::Arming));
    }
    rig.state(&machine, State::Unspecified).await;
}

/// Поднимать вторым поколением на втором воркере.
fn decision(unit: &str) -> Decision {
    let [standby, to] = WORKERS.map(str::to_owned);
    Decision { term: 2, unit: unit.to_owned(), to, standby, ..Decision::default() }
}

/// Как [`served`], но события кластера контроллер дальше не видит.
async fn served_deaf() -> (Rig, String, [Option<Host>; 2]) {
    let mut rig = rig(settings()).await;
    let (unit, hosts, _port) = served(&mut rig).await;
    rig.cloud.deaf.store(true, Ordering::SeqCst);
    (rig, unit, hosts)
}

impl Rig {
    /// Метку поставили, событие о ней прошло мимо, а узел машины умер: защита кончается по метке.
    async fn ends_by_the_label_on_a_dead_node(&mut self, unit: &str) {
        self.switch_off(unit).await;
        self.fake.kill_worker(WORKERS[0]);
        self.inject(CloudEvent::NodeHealth { node: WORKERS[0].into(), alive: false }).await;
        assert!(self.ended(unit).await.contains("lazarus.protect=off"));
    }
}

/// Событие о метке прошло мимо: её видит первый шаг failover, до решения.
#[tokio::test]
async fn dead_node_of_a_switched_off_machine_is_not_failed_over() {
    let (mut rig, unit, _hosts) = served_deaf().await;
    rig.ends_by_the_label_on_a_dead_node(&unit).await;
    assert_eq!(rig.machines().await, [unit]);
}

/// Машину без метки остановили и удалили, а решения ещё нет: и по событию о ней, и по смерти узла.
#[tokio::test]
async fn machine_removed_by_a_human_before_the_verdict_is_not_raised() {
    for dead_node in [false, true] {
        let (mut rig, unit, _hosts) = served_deaf().await;
        rig.delete(&unit).await;
        rig.inject(match dead_node {
            true => CloudEvent::NodeHealth { node: WORKERS[0].into(), alive: false },
            false => CloudEvent::Machine { machine: unit.clone() },
        })
        .await;
        assert!(rig.ended(&unit).await.contains("the machine is not in the cluster"));
        assert_eq!(rig.machines().await, Vec::<String>::new());
    }
}

#[tokio::test]
async fn machine_stopped_without_the_label_is_failed_over() {
    let mut rig = rig(settings()).await;
    let (unit, _hosts, _port) = served(&mut rig).await;
    rig.stop(&unit).await;
    rig.failed_over(&unit).await;
    assert_eq!(rig.unit().term, 2);
}

#[tokio::test]
async fn label_set_after_the_verdict_does_not_stop_the_failover() {
    let (mut rig, unit, _hosts) = served_deaf().await;
    let point = rig.unit().point;
    rig.cloud.failover().decide(&point, &decision(&unit)).await.expect("решение");
    rig.switch_off(&unit).await;
    rig.inject(CloudEvent::NodeHealth { node: WORKERS[0].into(), alive: false }).await;
    rig.step(2, Step::Promoted).await;
    assert_ne!(rig.unit().machine, unit);
}

#[tokio::test]
async fn window_open_when_protection_ends_is_closed() {
    for full_every in [12, 1] {
        let (mut rig, machine, host) = brisk_guarded(pairs(full_every)).await;
        let opened = rig.stuck_window(&host).await;
        rig.switch_off(&machine).await;
        rig.stop(&machine).await;
        let closed = rig.told(|what| match what {
            What::WindowClosed(closed) => Some(closed),
            _ => None,
        });
        let closed = closed.await;
        assert_eq!((closed.kind, closed.base_epoch), (opened.kind, opened.base_epoch));
        rig.ended(&machine).await;
    }
}

/// Новый контроллер: события о метке он не видел, а `--label` стёр и `lazarus.standby`.
async fn restart(rig: &mut Rig) {
    restart_with(rig, settings());
}

fn restart_with(rig: &mut Rig, settings: Settings) {
    (rig.link, rig.fleet) = fleet_of(&rig.cloud, settings);
    rig.at = 0;
}

/// Новый контроллер взамен прежнего, даже убитого; его хосты `hosts` уходят, и к новому подключаются свои.
async fn relieve<H>(rig: &mut Rig, hosts: H) -> [Host; 2] {
    relieve_with(rig, hosts, settings()).await
}

async fn relieve_with<H>(rig: &mut Rig, hosts: H, settings: Settings) -> [Host; 2] {
    drop(hosts);
    rig.cloud.kill = Arc::default();
    restart_with(rig, settings);
    [rig.host(0).await, rig.host(1).await]
}

#[tokio::test]
async fn new_controller_drops_the_points_of_a_switched_off_machine_and_does_not_show_it() {
    let (mut rig, machine, _host) = guarded().await;
    rig.cloud.deaf.store(true, Ordering::SeqCst);
    rig.switch_off(&machine).await;
    assert!(!rig.cloud.points(&machine).await.expect("точки").is_empty());
    restart(&mut rig).await;
    rig.points_settle(&machine, 0).await;
    assert_eq!(rig.fleet.journal().units(""), []);
}

/// Решение сильнее метки (ADR-0021): новый запуск доводит failover до конца.
#[tokio::test]
async fn new_controller_finishes_the_failover_of_a_switched_off_machine_with_a_verdict() {
    let (mut rig, unit, _hosts) = served_deaf().await;
    let old = rig.record(&unit).await;
    rig.cloud.failover().decide(&rig.unit().point, &decision(&unit)).await.expect("решение");
    rig.switch_off(&unit).await;
    rig.cloud.deaf.store(false, Ordering::SeqCst);
    restart(&mut rig).await;
    rig.state(&unit, State::Protected).await;
    rig.gone(&old).await;
    assert_eq!((rig.unit().term, rig.unit().worker.as_str()), (2, WORKERS[1]));
}

/// Прошлый запуск не успел убрать старую машину, а защиту новой кончили без него.
#[tokio::test]
async fn new_controller_cleans_up_after_a_protection_that_ended_without_it() {
    let (mut rig, unit, _hosts) = served_deaf().await;
    rig.cloud.deaf.store(false, Ordering::SeqCst);
    let old = rig.record(&unit).await;
    rig.cloud.stalls.lock().unwrap().0 = Some(unit.clone());
    rig.stop(&unit).await;
    rig.failed_over(&unit).await;
    let new = rig.unit().machine;
    rig.cloud.deaf.store(true, Ordering::SeqCst);
    rig.switch_off(&new).await;
    rig.cloud.stalls = Arc::default();
    restart(&mut rig).await;
    rig.gone(&old).await;
    rig.points_settle(&new, 0).await;
    assert_eq!((rig.fleet.journal().units(""), rig.machines().await), (vec![], vec![new]));
}

/// Решения нет, записи о машине тоже: её удалил человек, пока контроллера не было.
#[tokio::test]
async fn new_controller_does_not_raise_a_machine_removed_by_a_human() {
    let (mut rig, unit, _hosts) = served_deaf().await;
    rig.delete(&unit).await;
    restart(&mut rig).await;
    rig.points_settle(&unit, 0).await;
    assert_eq!((rig.fleet.journal().units(""), rig.machines().await), (vec![], vec![]));
}

/// Метка на машине, которую не защищали: её собственные точки не наши.
#[tokio::test]
async fn new_controller_leaves_the_points_of_a_never_protected_machine() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    rig.client.machine(machine.as_str()).capture().await.expect("точка человека");
    rig.switch_off(&machine).await;
    restart(&mut rig).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.cloud.points(&machine).await.expect("точки").len(), 1);
}

#[tokio::test]
async fn first_protect_of_a_switched_off_machine_does_not_touch_it() {
    let rig = rig(settings()).await;
    let machine = rig.machine().await;
    rig.switch_off(&machine).await;
    let refused = rig.refused(&machine).await;
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(refused.message().contains("lazarus.protect=off"), "{refused}");
    let inside = rig.record(&machine).await.inside;
    assert!(inside.is_none_or(|inside| inside.services.iter().all(|used| used.service != GUEST_SERVICE)));
}

/// Защиту снимают с машины, поднятой failover, пока точки старой ещё удаляются.
#[tokio::test]
async fn protection_of_a_raised_machine_ends_with_nothing_left_of_the_old_one() {
    let mut rig = rig(settings()).await;
    let (unit, _hosts, _port) = served(&mut rig).await;
    let old = rig.record(&unit).await;
    // Уборка старой машины виснет на чтении её точек.
    rig.cloud.stalls.lock().unwrap().0 = Some(unit.clone());
    rig.stop(&unit).await;
    rig.failed_over(&unit).await;
    tokio::time::timeout(WITHIN, async {
        while !rig.cloud.stalls.lock().unwrap().1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("уборка старой машины начата");
    rig.cloud.stalls.lock().unwrap().0 = None;
    let new = rig.unit().machine;
    let labels = rig.record(&new).await.labels;
    rig.switch_off(&new).await;
    rig.refused(&new).await;
    rig.state(&unit, State::Unspecified).await;
    rig.gone(&old).await;
    assert!(rig.cloud.points(&new).await.expect("точки").is_empty());

    // Метку убрали и защищают снова: закончившая запись с тем же id машины не должна забрать её события.
    // `switch_off` заменил все метки: прежние, без `lazarus.protect`, возвращаем.
    rig.client.machine(new.as_str()).update().labels(labels).await.expect("метки");
    rig.protected(&new).await;
}

/// Когда меняют контроллер: до метки `off` или после неё.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Relieved {
    Never,
    Before,
    After,
}

const RELIEVED: [Relieved; 3] = [Relieved::Never, Relieved::Before, Relieved::After];

impl Doomed {
    /// Человек кончает защиту: метка, `stop` и, если `remove`, удаление; контроллер по дороге могут сменить на такой же с
    /// этими сроками. Ни машины, ни точки сверх того не остаётся, а сама защита уходит из `Status`.
    async fn called_off(&mut self, machine: &str, remove: bool, relieved: Relieved, settings: Settings) {
        let anew = |case: &mut Self| {
            case.hosts = [None, None];
            restart_with(&mut case.rig, settings);
        };
        if relieved == Relieved::Before {
            anew(self);
            self.rig.becomes_any(1).await;
        }
        self.rig.cloud.deaf.store(relieved == Relieved::After, Ordering::SeqCst);
        self.rig.switch_off(machine).await;
        self.rig.stop(machine).await;
        if relieved == Relieved::After {
            self.rig.cloud.deaf.store(false, Ordering::SeqCst);
            anew(self);
            // Дальше он знает о машине сам: удалённую раньше, чем он её прочёл, он поднял бы ещё раз.
            self.rig.pointless().await;
        }
        if remove {
            self.rig.client.machine(machine).remove().await.expect("удаление");
        }
        if relieved != Relieved::After {
            self.rig.state(&self.unit, State::Unspecified).await;
        }
        self.rig.becomes_any(0).await;
        self.rig.pointless().await;
        tokio::time::sleep(settings.machine.retry * 3).await;
        let left = if remove { Vec::new() } else { vec![machine.to_owned()] };
        assert_eq!(self.rig.machines().await, left, "лишних машин нет");
        assert!(self.rig.fleet.journal().units("").is_empty());
    }
}

impl Rig {
    /// Ждёт, пока в `Status` не станет столько защит.
    async fn becomes_any(&self, units: usize) {
        tokio::time::timeout(WITHIN, async {
            while self.fleet.journal().units("").len() != units {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{:?}", self.fleet.journal().units("")));
    }

    /// Ждёт, пока в кластере не останется ни одной точки.
    async fn pointless(&self) {
        tokio::time::timeout(WITHIN, async {
            while !self.client.points().list().await.expect("точки").is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("точек не осталось");
    }

    /// Диски, которые удалит уже не точка: замороженные уходят с ней.
    async fn own_disks(&self) -> usize {
        self.client.disks().list().await.expect("диски").iter().filter(|disk| !disk.frozen).count()
    }
}

/// Из `FAILED` защиту тоже снимают: точка, из которой велели поднимать руками, больше не нужна.
// Поломки: `failed()` не читает машину; новый запуск не слушает `FAILED`; `made()` не ищет машину по дискам. Проверено.
#[tokio::test]
async fn given_up_protection_ends_by_the_label_on_its_last_machine() {
    for relieved in RELIEVED {
        let mut case = doomed(settings()).await;
        let failed = case.given_up().await;
        case.called_off(&failed.machine, false, relieved, settings()).await;
        case.rig.client.machine(failed.machine.as_str()).remove().await.expect("удаление");
        let alarms = case.rig.alarms();
        assert!(relieved == Relieved::After || alarms.last().is_some_and(|alarm| !alarm.raised), "{alarms:?}");
        // Стоянка и диск машины: их удаляет тот, кто удалил её. От прочих попыток не осталось ничего.
        tokio::time::timeout(WITHIN, async { while case.rig.own_disks().await != 2 {} }).await.expect("диски попыток");
    }
}

/// `Protect` принят, а готовых точек у машины нет.
async fn never_ready() -> (Rig, String, [Option<Host>; 2]) {
    let mut rig = rig(settings()).await;
    let (unit, hosts, _port) = placed(&mut rig).await;
    rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    rig.fleet.protect(&unit, WORKERS[1]).recv().await.expect("ответ").expect("Protect");
    (rig, unit, hosts)
}

/// Точки нет, и из `FAILED` поднимать не из чего: защиту кончает и метка, и удаление машины без неё. Старый запуск её
/// бросил или новый — всё равно.
#[tokio::test]
async fn protection_failed_without_a_point_ends_with_its_machine() {
    for (label, anew) in [(true, false), (false, false), (true, true), (false, true)] {
        let (mut rig, unit, _hosts) = never_ready().await;
        rig.fake.kill_vmm(&unit).expect("VMM убит");
        rig.state(&unit, State::Failed).await;
        if anew {
            restart(&mut rig).await;
            rig.state(&unit, State::Failed).await;
        }
        if label {
            rig.switch_off(&unit).await;
        } else {
            rig.client.machine(unit.as_str()).remove().await.expect("удаление");
        }
        rig.ended(&unit).await;
    }
}

/// Метку поставили, а событие о ней прошло мимо: машину теряют раньше первой точки или пятой подряд. Это конец защиты, а не
/// `FAILED`.
#[tokio::test]
async fn machine_switched_off_before_it_is_given_up_is_not_failed() {
    let (mut rig, unit, _hosts) = never_ready().await;
    rig.cloud.deaf.store(true, Ordering::SeqCst);
    rig.ends_by_the_label_on_a_dead_node(&unit).await;

    let mut case = doomed(settings()).await;
    lose_new_machines(&mut case, 5).await;
    let Unit { machine, worker, .. } = case.rig.unit();
    case.rig.cloud.deaf.store(true, Ordering::SeqCst);
    case.rig.switch_off(&machine).await;
    case.rig.fake.kill_worker(&worker);
    case.rig.inject(CloudEvent::NodeHealth { node: worker, alive: false }).await;
    let ended = loop {
        if let Some(What::State(change)) = case.rig.next().await.what
            && matches!(change.to(), State::Failed | State::Unspecified)
        {
            break change;
        }
    };
    assert!(ended.to() == State::Unspecified && ended.why.contains("lazarus.protect=off"), "{ended:?}");
    case.rig.pointless().await;
}

/// То же, а машину человек уже удалил сам: failover начат, до копий не дошло. Её диск — человека, а не наша копия.
// Поломка: `retire` не вычитает поколение несостоявшегося failover. Проверено.
#[tokio::test]
async fn disk_of_a_machine_deleted_by_hand_outlives_a_failover_that_ends_the_protection() {
    let mut case = doomed(settings()).await;
    lose_new_machines(&mut case, 1).await;
    let Unit { machine, worker, .. } = case.rig.unit();
    let disks = case.rig.record(&machine).await.shape.blocks().map(|block| block.disk.clone()).collect::<Vec<_>>();
    case.rig.cloud.deaf.store(true, Ordering::SeqCst);
    case.rig.switch_off(&machine).await;
    case.rig.delete(&machine).await;
    case.rig.inject(CloudEvent::NodeHealth { node: worker, alive: false }).await;
    case.rig.state(&case.unit, State::Unspecified).await;
    case.rig.pointless().await;
    assert!(!disks.is_empty());
    for disk in disks {
        case.rig.client.disk(&disk).get().await.expect("диск удалённой машины цел");
    }
}

/// Агент новой машины молчит, и шаг подъёма повторяется раз в столько.
fn stubborn() -> Settings {
    Settings { arm_within: Duration::from_millis(500), ..settings() }
}

/// Защищённая машина у контроллера с этими сроками. Готовил её другой, с обычными: гость на занятой машине поднимается
/// дольше, а сменщику есть из чего поднимать, и `FAILED` ему не грозит.
async fn doomed_stubborn() -> Doomed {
    let mut case = doomed(settings()).await;
    case.hosts = relieve_with(&mut case.rig, std::mem::take(&mut case.hosts), stubborn()).await.map(Some);
    case.rig.state(&case.unit, State::Protected).await;
    case
}

/// Защиту снимают с новой машины посреди подъёма, двадцать раз подряд в каждом порядке и в разные миги шага: ни второй
/// машины на тех же дисках, ни третьей.
// Поломки: `recover` не зовёт `called_off`; `Midway.made` всегда `None`; `made()` не ищет машину по дискам. Проверено.
#[tokio::test(flavor = "multi_thread")]
async fn label_on_the_new_machine_ends_the_protection_in_the_middle_of_the_failover() {
    let cases = (0..20).flat_map(|n| RELIEVED.map(|relieved| [(n, false, relieved), (n, true, relieved)])).flatten();
    let (mut cases, mut running) = (cases, JoinSet::new());
    loop {
        while running.len() < 8
            && let Some((n, remove, relieved)) = cases.next()
        {
            running.spawn(async move {
                let mut case = doomed_stubborn().await;
                let made = case.stuck().await.id.to_string();
                tokio::time::sleep(Duration::from_millis(30 * n)).await;
                case.called_off(&made, remove, relieved, stubborn()).await;
                assert!(case.rig.steps(3).is_empty(), "{:?}", case.rig.steps(3));
            });
        }
        let Some(case) = running.join_next().await else { return };
        case.expect("случай");
    }
}

/// Новую машину остановили, не дав ей запуститься: срока её старта защита не ждёт и тревоги о нём не поднимает.
// Поломки: `running` не смотрит на `wanted`; `start` поднимает тревогу раньше, чем прочтёт запись. Проверено.
#[tokio::test]
async fn new_machine_stopped_before_it_starts_ends_the_protection_at_once() {
    let mut case = doomed(Settings { start_within: HOUR, ..settings() }).await;
    case.rig.fake.set_delays(Delays { start: HOUR, ..Delays::default() });
    case.rig.fake.kill_vmm(&case.unit).expect("VMM убит");
    let made = case.rig.step(2, Step::Ports).await;
    // Шаг уже ждёт запуска: проверку метки он прошёл до неё.
    tokio::time::sleep(Duration::from_millis(50)).await;
    case.called_off(&made, false, Relieved::Never, settings()).await;
    assert!(case.rig.alarms().is_empty(), "{:?}", case.rig.alarms());
}

/// Метки новой машины заменили своими посреди подъёма: она та же, и защита кончается на ней, а не на второй такой.
#[tokio::test]
async fn new_machine_with_erased_labels_is_still_the_one_being_raised() {
    for anew in [false, true] {
        let mut case = doomed_stubborn().await;
        let made = case.stuck().await.id.to_string();
        case.rig.erase(&made).await;
        if anew {
            case.restarted().await;
        } else {
            tokio::time::sleep(stubborn().arm_within * 2).await;
        }
        case.answers();
        case.rig.state(&case.unit, State::Protected).await;
        assert_eq!((case.rig.unit().machine, case.rig.machines().await), (made.clone(), vec![made.clone()]));
        case.rig.labels_back(&made).await;
        case.rig.gone(&case.old).await;
    }
}

/// Старт отменил кластер, и машину мы удалили сами: это не человек снял защиту, поднимаем следующую. А снятую с защиты, чей
/// старт отменён, не трогаем.
#[tokio::test]
async fn machine_removed_after_its_start_was_called_off_is_not_the_end_of_protection() {
    for off in [false, true] {
        let mut case = doomed(settings()).await;
        case.rig.fake.set_delays(Delays { start: HOUR, ..Delays::default() });
        case.rig.fake.kill_vmm(&case.unit).expect("VMM убит");
        let first = case.rig.step(2, Step::Ports).await;
        case.rig.fake.set_delays(Delays::default());
        if off {
            case.rig.switch_off(&first).await;
        }
        case.rig.fake.call_off_start(&first, "no room on the worker").expect("отмена");
        if off {
            assert!(case.rig.state(&case.unit, State::Unspecified).await.contains("lazarus.protect=off"));
            assert_eq!(case.rig.machines().await, [first]);
        } else {
            case.rig.state(&case.unit, State::Protected).await;
            let now = case.rig.unit();
            assert_eq!((now.term, case.rig.machines().await), (2, vec![now.machine.clone()]));
            assert_ne!(now.machine, first);
        }
    }
}

impl Doomed {
    /// Старую машину сменила новая, а диск старой занят: его держит чужая машина. Отдаёт её id.
    async fn busy(&mut self) -> String {
        self.stuck().await;
        let holder = self.rig.holder(&self.old.shape.blocks().next().expect("диск").disk).await;
        self.answers();
        self.rig.state(&self.unit, State::Protected).await;
        holder
    }
}

/// Сколько раз за это время пробуют удалить диск.
async fn attempts(rig: &Rig) -> usize {
    let before = rig.done("remove_disk");
    tokio::time::sleep(Duration::from_secs(1)).await;
    rig.done("remove_disk") - before
}

/// Старый диск занят: сколько бы базовых точек ни прошло, уборка у старой машины одна, а снять защиту она не мешает.
// Поломки: `clean` не помнит, кого убирают; `retire` сам ждёт старых. Проверено.
#[tokio::test]
async fn busy_disk_of_the_old_machine_is_tried_by_one_cleanup_and_does_not_hold_the_end() {
    let mut case = doomed(brisk(pairs(1000))).await;
    let holder = case.busy().await;
    let first = attempts(&case.rig).await;
    assert!(first >= 5, "уборка идёт: {first}");
    let machine = case.rig.unit().machine;
    let host = case.hosts[1].take().expect("хост");
    while closed_windows(&case.rig.unit()) < 5 {
        case.rig.dirty(&host, &machine, "p").await;
        case.rig.released(&case.unit).await;
    }
    let later = attempts(&case.rig).await;
    assert!(later <= first * 2, "{first} за секунду после failover, {later} после пяти окон");

    let asked = tokio::time::Instant::now();
    case.rig.switch_off(&machine).await;
    case.rig.delete(&machine).await;
    case.rig.state(&case.unit, State::Unspecified).await;
    assert!(asked.elapsed() < Duration::from_secs(3), "{:?}", asked.elapsed());
    assert!(case.rig.cloud.points(&machine).await.expect("точки").is_empty());
    assert_eq!(case.rig.fleet.journal().units(""), []);
    assert!(!case.rig.cloud.points(&case.unit).await.expect("точки").is_empty(), "очередь до точек старой не дошла");
    case.rig.delete(&holder).await;
    case.rig.gone(&case.old).await;
}

/// Точку с решением держит занятый диск, а дальше — рестарт: снятую защиту, чью машину уже удалили, он не поднимает.
// Поломка: `retire` не кончает решений. Проверено.
#[tokio::test]
async fn new_controller_does_not_raise_an_ended_protection_whose_old_disk_is_busy() {
    let mut case = doomed(settings()).await;
    let holder = case.busy().await;
    let machine = case.rig.unit().machine;
    case.rig.switch_off(&machine).await;
    case.rig.state(&case.unit, State::Unspecified).await;
    case.rig.delete(&machine).await;
    case.restarted().await;
    // Чей диск, решает теперь та, что его держит.
    case.rig.points_settle(&case.unit, 0).await;
    assert_eq!((case.rig.fleet.journal().units(""), case.rig.machines().await), (vec![], vec![holder]));
}

/// То же решение, а машину с тех пор сменила ещё одна: новый запуск ведёт её, а не поднимает из давней точки.
// Поломка: `midway` не смотрит на машину более позднего поколения. Проверено.
#[tokio::test]
async fn new_controller_keeps_the_last_machine_while_the_disk_of_the_first_is_busy() {
    let mut case = doomed(settings()).await;
    let holder = case.busy().await;
    let second = case.rig.unit().machine;
    let old = case.rig.record(&second).await;
    case.rig.fake.kill_vmm(&second).expect("VMM убит");
    case.rig.failed_over(&case.unit).await;
    case.rig.gone(&old).await;
    let third = case.rig.unit();
    case.restarted().await;
    case.rig.state(&case.unit, State::Protected).await;
    let now = case.rig.unit();
    assert_eq!((&now.machine, now.term), (&third.machine, 3));
    case.rig.points_settle(&case.unit, 0).await;
    assert_eq!(BTreeSet::from_iter(case.rig.machines().await), BTreeSet::from([holder, third.machine]));
}

/// `lazarus.term` стёрт (`--label` заменяет все метки), а агент помнит поколение 2 и меньшее не примет.
#[tokio::test]
async fn new_protection_starts_from_the_term_the_agent_remembers() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    rig.sealed_before(&machine, 2, 1).await;
    let _host = rig.host(0).await;
    rig.protected(&machine).await;
    assert_eq!(rig.unit().term, 2);
    assert_eq!(rig.record(&machine).await.labels["lazarus.term"], "2");
}

/// Что служба написала в свой журнал на этом потоке, пока жив сторож.
fn service_log() -> (Arc<Mutex<Vec<u8>>>, tracing::subscriber::DefaultGuard) {
    #[derive(Clone)]
    struct Into(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Into {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let written: Arc<Mutex<Vec<u8>>> = Arc::default();
    let into = Into(written.clone());
    let subscriber = tracing_subscriber::fmt().with_writer(move || into.clone()).finish();
    (written, tracing::subscriber::set_default(subscriber))
}

/// Человек поставил свою метку через `--label` и стёр наши: они возвращаются по событию о машине, и новый запуск
/// контроллера защиту находит.
#[tokio::test]
async fn erased_labels_come_back_and_the_next_controller_finds_the_machine() {
    let (log, _guard) = service_log();
    let (mut rig, machine, host) = guarded().await;
    let before = rig.record(&machine).await.labels;
    rig.client.machine(machine.as_str()).update().label("owner", "me").await.expect("метка");
    let mut expected = before.clone();
    expected.insert("owner".into(), "me".into());
    tokio::time::timeout(WITHIN, async {
        while rig.record(&machine).await.labels != expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("метки возвращены");
    assert!(["lazarus.standby", "lazarus.boot_id", "lazarus.term"].iter().all(|key| expected.contains_key(*key)));
    let line = "метки защиты были стёрты: возвращены";
    tokio::time::timeout(WITHIN, async {
        while !String::from_utf8_lossy(&log.lock().unwrap()).contains(line) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("строка в журнале службы");

    let _hosts = relieve(&mut rig, host).await;
    rig.state(&machine, State::Protected).await;
    assert_eq!(rig.unit().machine, machine);
}

/// У поднятой failover id защиты — не свой: без `lazarus.unit` новый запуск назвал бы защиту заново.
#[tokio::test]
async fn erased_labels_of_a_raised_machine_keep_its_protection_id() {
    let mut rig = rig(settings()).await;
    let (unit, hosts, _port) = served(&mut rig).await;
    rig.stop(&unit).await;
    rig.failed_over(&unit).await;
    rig.epoch(&unit).await;
    let new = rig.unit().machine;
    rig.client.machine(new.as_str()).update().label("owner", "me").await.expect("метка");
    tokio::time::timeout(WITHIN, async {
        while !rig.record(&new).await.labels.contains_key("lazarus.standby") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("метки возвращены");
    let labels = rig.record(&new).await.labels;
    assert_eq!((labels["lazarus.unit"].as_str(), labels["lazarus.term"].as_str()), (unit.as_str(), "2"));

    let _hosts = relieve(&mut rig, hosts).await;
    rig.state(&unit, State::Protected).await;
    assert_eq!((rig.unit().unit, rig.unit().machine, rig.unit().term), (unit, new, 2));
}

/// `off` тоже ставится через `--label` и стирает наши метки: тут их не возвращают, а саму не трогают.
#[tokio::test]
async fn labels_erased_by_the_off_label_stay_erased() {
    let (mut rig, machine, _host) = guarded().await;
    rig.switch_off(&machine).await;
    rig.ended(&machine).await;
    let off = BTreeMap::from([("lazarus.protect".to_owned(), "off".to_owned())]);
    assert_eq!(rig.record(&machine).await.labels, off);
    // `off` мог появиться и после записи, по которой решили возвращать: запись перечитывается.
    let marks = [("lazarus.standby", WORKERS[1].to_owned())];
    assert!(!rig.cloud.restore_marks(&machine, &marks, &|| None).await.expect("кластер"));
    assert_eq!(rig.record(&machine).await.labels, off);
}

/// Метку поставили и убрали, контроллер её не видел, а точку успел снять: поднятая из неё машина под защитой.
#[tokio::test]
async fn point_does_not_carry_the_off_label_to_the_raised_machine() {
    let mut rig = rig(settings()).await;
    let (unit, hosts, _port) = served(&mut rig).await;
    let ours = rig.record(&unit).await.labels;
    rig.cloud.deaf.store(true, Ordering::SeqCst);
    rig.switch_off(&unit).await;
    // Метка `off` на машине, наши на время снимка тоже на месте: иначе точку не отличить.
    let mut both = ours.clone();
    both.insert("lazarus.protect".into(), "off".into());
    rig.client.machine(unit.as_str()).update().labels(both).await.expect("метки");
    let before = rig.unit().epoch;
    rig.dirty(hosts[0].as_ref().expect("хост"), &unit, "while-off").await;
    tokio::time::timeout(WITHIN, async {
        while rig.unit().epoch == before {
            let points = rig.cloud.points(&unit).await.expect("точки");
            for point in points {
                let point = point.id.to_string();
                rig.inject(CloudEvent::PointReady { machine: unit.clone(), point }).await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("точка снята с меткой на машине");
    rig.client.machine(unit.as_str()).update().labels(ours).await.expect("метку убрали");
    rig.cloud.deaf.store(false, Ordering::SeqCst);

    rig.fake.kill_vmm(&unit).expect("VMM убит");
    rig.inject(CloudEvent::Machine { machine: unit.clone() }).await;
    rig.failed_over(&unit).await;
    let new = rig.unit().machine;
    rig.epoch(&unit).await;
    assert!(!rig.record(&new).await.labels.contains_key("lazarus.protect"));
    assert_eq!(rig.unit().state(), State::Protected);
}

impl Rig {
    /// Машины-стоянки, заведённые и остановленные.
    async fn parkings(&self) -> usize {
        let listed = self.client.machines().list().label("lazarus", "parking").await.expect("машины");
        listed.iter().filter(|parked| parked.wanted == virtax::Phase::Stopped).count()
    }

    async fn parked(&self) {
        tokio::time::timeout(WITHIN, async {
            while self.parkings().await == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("стоянка заведена");
    }
}

#[tokio::test]
async fn protect_makes_one_parking_for_two_ports_of_one_card() {
    let mut rig = rig(settings()).await;
    let unit = rig.machine().await;
    let ports = [published(&rig, &unit).await, published(&rig, &unit).await];
    let _hosts = [rig.host(0).await, rig.host(1).await];
    rig.protected(&unit).await;
    rig.parked().await;

    rig.fake.kill_vmm(&unit).expect("VMM убит");
    rig.failed_over(&unit).await;
    let new = rig.unit().machine;
    for port in &ports {
        assert_eq!(rig.fake.reach(port), Some(Reach::Machine(new.clone())));
        assert!(!rig.fake.reached(port).contains(&Reach::Refused));
    }
    assert_eq!(rig.parkings().await, 1);
    let alarms = rig.alarms();
    assert!(alarms.iter().all(|alarm| !alarm.text.contains("park")), "{alarms:?}");
}

#[tokio::test]
async fn parking_that_did_not_come_in_time_is_made_after_the_node_is_back() {
    // Диск готов позже срока трёх попыток: первой, той, что зовёт подтверждённая базовая точка, и той, что вызовет смерть
    // узла. Запас до готовности — около 1 с: меняешь `cloud_timeout` — считай три срока.
    let mut rig = rig(Settings { cloud_timeout: Duration::from_secs(3), ..settings() }).await;
    let unit = rig.machine().await;
    let _host = rig.host(0).await;
    published(&rig, &unit).await;
    rig.fake.set_delays(Delays { empty: Duration::from_secs(10), ..Delays::default() });
    let mut answer = rig.fleet.protect(&unit, WORKERS[1]);
    answer.recv().await.expect("ответ").expect("Protect успешен без стоянки");
    let alarm = loop {
        if let Some(What::Alarm(alarm)) = rig.next().await.what {
            break alarm;
        }
    };
    assert!(
        alarm.raised && alarm.text.contains("no parking machine, a failover will reset client connections"),
        "{alarm:?}"
    );

    rig.fake.kill_worker(WORKERS[1]);
    assert!(rig.alarm().await.text.contains(&dead_standby(WORKERS[1])), "{:?}", rig.alarms());
    let disks = rig.client.disks().list().label("lazarus", "parking").await.expect("диски");
    rig.client.disk(&disks[0].id).ready().await.expect("диск готов");
    // Лишняя попытка завела бы стоянку не сразу, а чуть позже готовности диска.
    rig.quiet().await;
    assert_eq!(rig.parkings().await, 0, "без событий узлов не повторяем");
    rig.fake.return_worker(WORKERS[1]);
    rig.parked().await;
    rig.becomes(|unit| unit.alarm.is_empty()).await;
    assert_eq!(rig.client.disks().list().label("lazarus", "parking").await.expect("диски").len(), 1);
}

#[tokio::test]
async fn port_opened_after_protect_gets_a_parking_with_the_next_base_point() {
    let mut settings = settings();
    settings.machine.generation = 2;
    settings.machine.merge = Duration::from_millis(100);
    let mut rig = rig(settings).await;
    let unit = rig.machine().await;
    let host = rig.host(0).await;
    rig.protected(&unit).await;
    published(&rig, &unit).await;
    rig.quiet().await;
    assert_eq!(rig.parkings().await, 0);
    for packet in ["one", "two"] {
        rig.dirty(&host, &unit, packet).await;
        rig.released(&unit).await;
    }
    rig.parked().await;
}

#[tokio::test]
async fn name_and_labels_of_the_disk_survive_two_failovers() {
    let mut rig = rig(settings()).await;
    let image = rig.client.disks().from_image("library/redis:8").name("pgdata").label("owner", "me");
    let boot = image.wait().await.expect("диск");
    let net = virtax::Net::new("net0", lazarus_fake_virtax::NETWORK);
    let create = rig.client.machines().create_oci(&boot.id, Size::default()).net(net);
    let arrived = tokio::time::timeout(WITHIN, create.wait()).await.expect("вовремя").expect("машина");
    let unit = arrived.machine().id.to_string();
    let _hosts = [rig.host(0).await, rig.host(1).await];
    rig.protected(&unit).await;

    for _ in 0..2 {
        let old = rig.record(&rig.unit().machine).await;
        rig.fake.kill_vmm(&rig.unit().machine).expect("VMM убит");
        rig.failed_over(&unit).await;
        rig.gone(&old).await;
    }
    let now = rig.record(&rig.unit().machine).await;
    let disk = &now.shape.blocks().next().expect("диск").disk;
    let disk = rig.client.disk(disk).get().await.expect("диск");
    assert_eq!(disk.name, "pgdata");
    assert_eq!(disk.labels["owner"], "me");
    assert_eq!(disk.labels["lazarus.term"], "3");
    let all = rig.client.disks().list().label("owner", "me").await.expect("диски");
    assert_eq!(all.iter().filter(|disk| !disk.frozen).count(), 1, "{all:?}");
}

/// Машины на разных воркерах, обе под защитой, с резервными друг у друга.
async fn apart(rig: &mut Rig) -> ([String; 2], [Host; 2]) {
    let machines =
        [common::machine_on(&rig.client, WORKERS[0]).await, common::machine_on(&rig.client, WORKERS[1]).await];
    let hosts = [rig.host(0).await, rig.host(1).await];
    for (n, machine) in machines.iter().enumerate() {
        rig.fleet.protect(machine, WORKERS[1 - n]);
        rig.state(machine, State::Protected).await;
        rig.epoch(machine).await;
    }
    (machines, hosts)
}

impl Rig {
    /// Эта защита проводит эпоху и ни разу не выходила из `PROTECTED`.
    async fn untouched(&mut self, machine: &str, host: &Host) {
        self.dirty(host, machine, "p").await;
        self.released(machine).await;
        let left = self.past.iter().any(|event| {
            let from_protected = matches!(&event.what, Some(What::State(change)) if change.from() == State::Protected);
            event.unit == machine && from_protected
        });
        assert!(!left, "{:#?}", self.past);
    }
}

// Поломка: весть об узле или heartbeat получают все машины — убраны сверка воркера и в `fleet::tell_worker`, и в
// `Runner::heard` (каждой по отдельности хватает). Проверено: с такой правкой красные этот тест и следующий.
#[tokio::test]
async fn death_of_one_node_fences_only_its_machine() {
    let mut rig = rig(settings()).await;
    let ([first, second], hosts) = apart(&mut rig).await;
    rig.inject(CloudEvent::NodeHealth { node: WORKERS[0].into(), alive: false }).await;
    assert_eq!(rig.state(&first, State::Fencing).await, format!("node {} is dead", WORKERS[0]));
    rig.untouched(&second, &hosts[1]).await;
}

#[tokio::test]
async fn lost_heartbeat_of_one_worker_suspects_only_its_machine() {
    let mut rig = rig(settings()).await;
    let ([first, second], hosts) = apart(&mut rig).await;
    rig.sharp(0);
    hosts[0].beat.abort();
    rig.state(&first, State::Suspect).await;
    rig.untouched(&second, &hosts[1]).await;
}

// Поломка: `route_cloud` о смерти узла говорит только по событию — убран `tell_worker` в `follow_nodes`. Проверено:
// с такой правкой тест красный.
#[tokio::test]
async fn dead_node_found_by_reading_the_nodes_again_fences_only_its_machine() {
    let mut rig = rig(settings()).await;
    let ([first, second], hosts) = apart(&mut rig).await;
    rig.cloud.deaf.store(true, Ordering::SeqCst);
    rig.fake.kill_worker(WORKERS[0]);
    tokio::time::timeout(WITHIN, async {
        while rig.cloud.nodes().await.expect("узлы").iter().all(|node| node.alive) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("узел мёртв");
    rig.inject(CloudEvent::Nodes).await;
    assert_eq!(rig.state(&first, State::Fencing).await, format!("node {} is dead", WORKERS[0]));
    rig.cloud.deaf.store(false, Ordering::SeqCst);
    rig.untouched(&second, &hosts[1]).await;
}

// Поломка: вернувшийся heartbeat не убирает воркера из `silent` (нет `remove` в `route_link`). Проверено: с такой
// правкой защита после возврата уходит в `SUSPECT`, тест красный.
#[tokio::test]
async fn worker_whose_heartbeat_came_back_is_not_silent_for_a_new_protection() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    let host = rig.mute_host(0).await;
    rig.beat_told(0, true).await;
    drop(host);
    let _host = rig.host(0).await;
    rig.beat_told(0, false).await;
    // Дальше молчание не проверяется.
    rig.cloud.sharp.lock().unwrap().clear();

    rig.protected(&machine).await;
    let suspected =
        rig.past.iter().any(|event| matches!(&event.what, Some(What::State(change)) if change.to() == State::Suspect));
    assert!(!suspected, "{:#?}", rig.past);
}

// Поломка: `HeartbeatBack` не доходит до исполнителя — в `route_link` нет его `tell_worker`. Проверено: с такой правкой
// машина остаётся в `SUSPECT`, тест красный.
#[tokio::test]
async fn heartbeat_back_on_the_same_stream_ends_the_suspicion() {
    // Опросов нет: они вернули бы машину и сами, по другой причине.
    let (mut rig, machine, host) = guarded_with(Settings { poll: HOUR, ..settings() }).await;
    rig.hushes(0, &host).await;
    rig.state(&machine, State::Suspect).await;
    let heartbeat = Heartbeat { worker: WORKERS[0].into(), sequence: 0 };
    host.say.send(Ok(HostSaid { said: Some(Said::Heartbeat(heartbeat)) })).unwrap();
    assert_eq!(rig.state(&machine, State::Protected).await, "heartbeat is back");
}

// Поломка: `Runner::restored` не смотрит, молчит ли воркер поднятой машины. Проверено: с такой правкой машина сразу
// `PROTECTED`, тест красный.
#[tokio::test]
async fn worker_that_fell_silent_during_the_failover_suspects_the_raised_machine() {
    let mut case = doomed(settings()).await;
    case.stuck().await;
    // Весть о молчании исполнителю ни к чему: машина для него ещё на прежнем воркере.
    case.rig.hushes(1, case.hosts[1].as_ref().expect("хост")).await;
    case.answers();
    case.rig.state(&case.unit, State::Arming).await;
    let why = case.rig.state(&case.unit, State::Suspect).await;
    assert_eq!(why, format!("heartbeat of {} is lost", WORKERS[1]));
}

// Поломка: `Runner::choose` смотрит только на открытый поток резервного, а не на его молчание. Проверено: с такой
// правкой машину поднимают на резервном, тест красный.
#[tokio::test]
async fn standby_with_an_open_but_silent_stream_is_passed_over() {
    let mut case = doomed(settings()).await;
    case.rig.hushes(1, case.hosts[1].as_ref().expect("хост")).await;
    case.rig.fake.kill_vmm(&case.unit).expect("VMM убит");
    case.rig.failed_over(&case.unit).await;
    assert!(case.rig.fleet.workers().iter().all(|worker| worker.linked), "{:?}", case.rig.fleet.workers());
    case.left_home().await;
}

// Поломка: проваленную точку пишут на каждое слово о ней — убрана проверка `trace.failed` в `Runner::point_failed`.
// Проверено: с такой правкой о точке два события, тест красный.
#[tokio::test]
async fn overdue_point_that_then_fails_is_told_once() {
    let ready = Duration::from_millis(300);
    let machine = machine::Settings { ready, idle: Duration::MAX, ..Default::default() };
    let mut rig = rig(Settings { machine, ..settings() }).await;
    let machine = rig.machine().await;
    let host = rig.host(0).await;
    rig.protected(&machine).await;
    rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    rig.dirty(&host, &machine, "p").await;
    let overdue = loop {
        if let Some(What::PointFailed(failed)) = rig.next().await.what {
            break failed;
        }
    };
    assert_eq!(overdue.why, "not ready in time");

    *rig.cloud.failed.lock().unwrap() = Some(overdue.point.clone());
    rig.inject(CloudEvent::Reread).await;
    // Проваленную точку автомат удаляет: слово кластера дошло.
    tokio::time::timeout(WITHIN, async {
        loop {
            let points = rig.cloud.points(&machine).await.expect("точки");
            if points.iter().all(|point| point.id.to_string() != overdue.point) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("проваленная удалена");

    let journal = rig.fleet.journal().read(0);
    let failures = journal.iter().filter_map(|event| match &event.what {
        Some(What::PointFailed(failed)) => Some(failed.point.as_str()),
        _ => None,
    });
    let failures: Vec<_> = failures.collect();
    assert_eq!(failures.iter().filter(|point| **point == overdue.point).count(), 1, "{failures:?}");
    // Снятая взамен тоже может не уложиться в срок: счётчик считает точки.
    let distinct: HashSet<_> = failures.iter().collect();
    assert_eq!(rig.unit().counters.expect("счётчики").points_failed, distinct.len() as u64);
}

// Поломка: событие узла посреди попытки завести стоянку забыто — в `Runner::done` `if again || past` заменено на
// `if past`. Проверено: с такой правкой стоянки нет и тревога висит, тест красный.
#[tokio::test]
async fn node_event_during_the_parking_attempt_is_not_forgotten() {
    // Пустой диск стоянки готов позже срока первой попытки, но раньше срока второй.
    let mut rig = rig(Settings { cloud_timeout: Duration::from_secs(5), ..settings() }).await;
    let unit = rig.machine().await;
    let _host = rig.host(0).await;
    published(&rig, &unit).await;
    // Базовой точки нет: сама по себе стоянку второй раз никто не проверит.
    rig.fake.set_delays(Delays { empty: Duration::from_secs(6), ready: HOUR, ..Delays::default() });
    rig.fleet.protect(&unit, WORKERS[1]).recv().await.expect("ответ").expect("Protect");
    // Первая попытка уже идёт.
    rig.inject(CloudEvent::Nodes).await;
    let alarm = rig.told(alarm).await;
    assert!(alarm.raised && alarm.text.contains("no parking machine"), "{alarm:?}");
    rig.parked().await;
    rig.becomes(|unit| unit.alarm.is_empty()).await;
}

/// Сроки тестов про молчание: `Door` спрашиваем через `door`, тревога о молчащем агенте — через `agent_silent`.
fn hushed(door: Duration) -> Settings {
    Settings { door, agent_silent: Duration::from_millis(1500), ..settings() }
}

async fn guarded_with(settings: Settings) -> (Rig, String, Host) {
    let mut rig = rig(settings).await;
    let machine = rig.machine().await;
    let host = rig.host(0).await;
    rig.protected(&machine).await;
    (rig, machine, host)
}

impl Rig {
    fn asked(&self) -> u32 {
        self.cloud.agent.asked.load(Ordering::SeqCst)
    }

    /// Ждёт следующую поднятую или снятую тревогу.
    async fn alarm(&mut self) -> Alarm {
        self.told(alarm).await
    }

    /// Сколько раз тревога с этими словами появлялась в тексте после того, как её там не было.
    fn raised(&self, words: &str) -> usize {
        let mut up = false;
        let mut times = 0;
        for alarm in self.alarms() {
            let now = alarm.raised && alarm.text.contains(words);
            times += usize::from(now && !up);
            up = now;
        }
        times
    }

    /// Тревога о молчащем агенте поднята один раз, а защита стоит в том же состоянии без failover.
    async fn agent_alarm(&mut self, state: State) {
        let alarm = self.alarm().await;
        assert!(
            alarm.raised && alarm.text.starts_with("the agent has not answered for ") && alarm.text.contains(" s: "),
            "{alarm:?}"
        );
        let called = || self.cloud.agent.calls.load(Ordering::SeqCst);
        let before = called();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(called() > before, "вызовы повторяются");
        let unit = self.unit();
        assert_eq!((unit.state(), unit.term, unit.alarm), (state, 1, alarm.text));
    }
}

#[tokio::test]
async fn silent_door_is_asked_for_output_and_raises_one_alarm_until_a_dirty() {
    let (mut rig, machine, host) = guarded_with(hushed(Duration::from_millis(300))).await;
    for packet in ["a", "b"] {
        rig.fake.packet(&machine, packet).expect("пакет");
        rig.released(&machine).await;
    }
    assert_eq!(rig.fake.sent(&machine), ["a", "b"]);
    assert_eq!(rig.raised("Door is silent"), 1, "{:?}", rig.alarms());
    assert!(rig.unit().alarm.contains("Door is silent"));
    rig.dirty(&host, &machine, "c").await;
    rig.released(&machine).await;
    assert_eq!(rig.unit().alarm, "");
    assert_eq!(rig.raised("Door is silent"), 1);
}

#[tokio::test]
async fn working_door_is_asked_at_most_once_in_two_seconds() {
    let (rig, _, _host) = guarded().await;
    let asked = rig.asked();
    tokio::time::sleep(Duration::from_millis(4500)).await;
    let probes = rig.asked() - asked;
    assert!((1..=2).contains(&probes), "{probes}");
}

#[tokio::test]
async fn door_is_not_asked_during_an_epoch_or_a_window() {
    let door = Duration::from_millis(500);
    let (mut rig, machine, host) = guarded_with(hushed(door)).await;
    rig.fake.set_delays(Delays { ready: Duration::from_millis(1500), ..Delays::default() });
    rig.dirty(&host, &machine, "slow").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let asked = rig.asked();
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(rig.asked(), asked, "эпоха идёт");
    rig.released(&machine).await;
    // Тишина считается с конца эпохи, а не с её `Dirty`.
    let asked = rig.asked();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rig.asked(), asked, "эпоха только что кончилась");

    let rig = rig_in_window(Settings { door, ..brisk(two()) }).await;
    let asked = rig.asked();
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(rig.unit().window.is_some(), "выдержка ещё идёт");
    assert_eq!(rig.asked(), asked, "окно открыто");
}

/// Машина в открытом окне поколения, уже на выдержке.
async fn rig_in_window(settings: Settings) -> Rig {
    let (mut rig, machine, host) = guarded_with(settings).await;
    let base = window_of_two(&mut rig, &host, &machine).await.base_epoch;
    rig.points_settle(&machine, 1).await;
    assert_eq!(rig.unit().epoch, base);
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig
}

#[tokio::test]
async fn late_answer_to_the_door_question_is_not_news_after_a_dirty() {
    let (mut rig, machine, host) = guarded_with(hushed(Duration::from_millis(300))).await;
    *rig.cloud.agent.lag.lock().unwrap() = Some(Duration::from_millis(600));
    // Вопрос уйдёт уже с этим пакетом в очереди, а ответ придёт после `Dirty` и посреди эпохи.
    let boot_id = rig.status(&machine).await.boot_id;
    rig.fake.packet(&machine, "p").expect("пакет");
    asked_more(&rig, 1).await;
    rig.fake.set_delays(Delays { ready: Duration::from_secs(1), ..Delays::default() });
    host.says_dirty(&machine, boot_id);
    rig.released(&machine).await;
    assert_eq!(rig.raised("Door is silent"), 0, "{:?}", rig.alarms());
}

#[tokio::test]
async fn silent_door_shows_the_reboot_of_the_machine() {
    let mut rig = rig(hushed(Duration::from_millis(300))).await;
    let (unit, _hosts, _port) = served(&mut rig).await;
    rig.reboot(WORKERS[0]);
    assert_eq!(rig.state(&unit, State::Fencing).await, "the machine rebooted: its boot_id changed");
    assert_eq!(rig.raised("Door is silent"), 0);
}

#[tokio::test]
async fn three_unanswered_polls_on_the_fallback_path_suspect_until_the_agent_answers() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    let host = rig.host(0).await;
    rig.protected(&machine).await;
    rig.sharp(0);
    drop(host);
    rig.state(&machine, State::Suspect).await;
    rig.state(&machine, State::Protected).await;

    // Два молчания и отказ самого агента сколько угодно раз состояния не меняют.
    for refusal in [(Code::Unavailable, 2), (Code::FailedPrecondition, 20), (Code::NotFound, 2)] {
        *rig.cloud.agent.refusal.lock().unwrap() = Some(refusal);
        asked_more(&rig, refusal.1 + 2).await;
        rig.quiet().await;
    }
    for code in [Code::Unavailable, Code::NotFound] {
        *rig.cloud.agent.refusal.lock().unwrap() = Some((code, 3));
        assert_eq!(rig.state(&machine, State::Suspect).await, format!("heartbeat of {} is lost", WORKERS[0]));
        rig.state(&machine, State::Protected).await;
    }
    // Срок вызова — тоже молчание; в `SUSPECT` остаётся, пока агент не ответит.
    rig.cloud.agent.mute.store(true, Ordering::SeqCst);
    rig.state(&machine, State::Suspect).await;
    rig.quiet().await;
    rig.cloud.agent.mute.store(false, Ordering::SeqCst);
    rig.state(&machine, State::Protected).await;
    rig.fake.packet(&machine, "back").expect("пакет");
    rig.released(&machine).await;
    assert_eq!(rig.fake.sent(&machine), ["back"]);

    rig.cloud.agent.mute.store(true, Ordering::SeqCst);
    rig.state(&machine, State::Suspect).await;
    rig.fake.set_delays(Delays { stop: HOUR, ..Delays::default() });
    rig.inject(CloudEvent::NodeHealth { node: WORKERS[0].into(), alive: false }).await;
    rig.state(&machine, State::Fencing).await;
}

/// Ждёт, пока `Status` позовут ещё столько раз.
async fn asked_more(rig: &Rig, times: u32) {
    let asked = rig.asked();
    tokio::time::timeout(WITHIN, async {
        while rig.asked() < asked + times {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("вопросы идут");
}

/// Так после рестарта контроллера и после подъёма на воркер, чей хост ещё не подключался: пропажи `Link` не видел.
#[tokio::test]
async fn first_stream_of_a_worker_ends_the_suspicion_raised_by_the_polls() {
    let mut rig = rig(settings()).await;
    let machine = rig.machine().await;
    rig.protected(&machine).await;
    rig.cloud.agent.mute.store(true, Ordering::SeqCst);
    rig.state(&machine, State::Suspect).await;
    let _host = rig.host(0).await;
    rig.cloud.agent.mute.store(false, Ordering::SeqCst);
    assert_eq!(rig.state(&machine, State::Protected).await, "the host stream is open");
    rig.fake.packet(&machine, "back").expect("пакет");
    rig.released(&machine).await;
    assert_eq!(rig.fake.sent(&machine), ["back"]);
}

// Поломка: `Runner::poll` вместо `Machine::silent` смотрит на состояние `SUSPECT`, а в `ARMING` молчания в нём не видно.
// Проверено: с такой правкой срок точки не идёт, тревоги о ней нет, тест красный.
#[tokio::test]
async fn first_stream_of_the_new_worker_ends_the_silence_of_arming() {
    let ready = Duration::from_secs(2);
    let machine = machine::Settings { ready, idle: Duration::MAX, ..Default::default() };
    let (mut rig, unit, host) = guarded_with(Settings { machine, ..settings() }).await;
    // Базовая точка поднятой машины готовой не станет: о ней скажет только срок.
    rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    drop(host);
    rig.fake.kill_worker(WORKERS[0]);
    rig.state(&unit, State::Arming).await;
    *rig.cloud.agent.refusal.lock().unwrap() = Some((Code::Unavailable, u32::MAX));
    // К четвёртому опросу исполнитель уже разобрал три отказа: heartbeat пропал.
    asked_more(&rig, 4).await;
    let _host = rig.host(1).await;
    // Опрос, начатый до потока, тоже получит отказ: молчание снимет не ответ агента, а сам поток.
    tokio::time::sleep(Duration::from_millis(300)).await;
    *rig.cloud.agent.refusal.lock().unwrap() = None;
    rig.becomes(|unit| unit.alarm.contains("is not ready after 2s")).await;
    assert_eq!((rig.unit().state(), rig.unit().term), (State::Arming, 2));
}

#[tokio::test]
async fn poll_that_fails_after_the_stream_is_back_does_not_suspect() {
    // Опросы редкие: третий кончается сроком раньше следующего шага, и о вернувшемся потоке знает только он сам.
    let settings = Settings { poll: Duration::from_secs(2), ..settings() };
    let mut rig = rig(settings).await;
    let machine = rig.machine().await;
    rig.protected(&machine).await;
    // Два опроса без ответа, третий висит до срока.
    *rig.cloud.agent.refusal.lock().unwrap() = Some((Code::Unavailable, 2));
    rig.cloud.agent.mute.store(true, Ordering::SeqCst);
    asked_more(&rig, 3).await;
    let _host = rig.host(0).await;
    tokio::time::sleep(settings.agent_timeout + Duration::from_millis(500)).await;
    let suspected = rig
        .fleet
        .journal()
        .read(0)
        .iter()
        .any(|event| matches!(&event.what, Some(What::State(change)) if change.to() == State::Suspect));
    assert!(!suspected);
    assert_eq!(rig.unit().state(), State::Protected);
}

#[tokio::test]
async fn answer_to_the_door_question_after_the_epoch_is_over_is_not_news() {
    let lag = Duration::from_secs(3);
    let settings = Settings { agent_timeout: lag * 2, ..hushed(Duration::from_millis(300)) };
    let (mut rig, machine, host) = guarded_with(settings).await;
    *rig.cloud.agent.lag.lock().unwrap() = Some(lag);
    let boot_id = rig.status(&machine).await.boot_id;
    rig.fake.packet(&machine, "p").expect("пакет");
    asked_more(&rig, 1).await;
    let asked = tokio::time::Instant::now();
    host.says_dirty(&machine, boot_id);
    rig.released(&machine).await;
    assert!(asked.elapsed() < lag, "эпоха кончилась раньше ответа");
    tokio::time::sleep_until(asked + lag + Duration::from_millis(500)).await;
    // Тревога висела бы до следующего `Dirty`.
    assert_eq!(rig.unit().alarm, "");
}

#[tokio::test]
async fn hung_agent_is_an_alarm_in_an_epoch_and_its_answer_ends_both() {
    let (mut rig, machine, host) = guarded_with(hushed(HOUR)).await;
    let boot_id = rig.status(&machine).await.boot_id;
    rig.cloud.agent.mute.store(true, Ordering::SeqCst);
    rig.fake.packet(&machine, "held").expect("пакет");
    host.says_dirty(&machine, boot_id);
    rig.agent_alarm(State::Protected).await;
    assert!(rig.fake.sent(&machine).is_empty());

    // Отказ самого агента — тоже ответ: тревога снята, хотя эпоха ещё не прошла.
    *rig.cloud.agent.refusal.lock().unwrap() = Some((Code::FailedPrecondition, u32::MAX));
    rig.cloud.agent.mute.store(false, Ordering::SeqCst);
    assert!(!rig.alarm().await.raised);
    *rig.cloud.agent.refusal.lock().unwrap() = None;
    rig.released(&machine).await;
    assert_eq!(rig.fake.sent(&machine), ["held"]);
    assert_eq!(rig.raised("the agent has not answered"), 1);
}

#[tokio::test]
async fn hung_agent_is_an_alarm_in_a_window() {
    let (mut rig, machine, host) = guarded_with(Settings { door: HOUR, ..brisk_hushed() }).await;
    rig.cloud.agent.mute_in_window.store(true, Ordering::SeqCst);
    window_of_two(&mut rig, &host, &machine).await;
    rig.agent_alarm(State::Compacting).await;
    rig.cloud.agent.mute_in_window.store(false, Ordering::SeqCst);
    rig.cloud.agent.mute.store(false, Ordering::SeqCst);
    assert!(!rig.alarm().await.raised);
    rig.becomes(|unit| unit.window.is_none()).await;
}

fn brisk_hushed() -> Settings {
    let machine = brisk(pairs(12)).machine;
    Settings { machine, ..hushed(HOUR) }
}

#[tokio::test]
async fn hung_agent_is_an_alarm_at_promote_and_the_failover_waits() {
    let mut rig = rig(Settings { arm_within: Duration::from_secs(2), ..hushed(HOUR) }).await;
    let (unit, _hosts, _port) = served(&mut rig).await;
    rig.cloud.agent.mute_at_promote.store(true, Ordering::SeqCst);
    rig.fake.kill_vmm(&unit).expect("VMM убит");
    let alarm = loop {
        let alarm = rig.alarm().await;
        if alarm.raised && alarm.text.contains("the agent has not answered") {
            break alarm;
        }
    };
    let now = rig.unit();
    assert_eq!((now.state(), now.term), (State::Restoring, 2), "{alarm:?}");
    rig.cloud.agent.mute_at_promote.store(false, Ordering::SeqCst);
    rig.cloud.agent.mute.store(false, Ordering::SeqCst);
    rig.state(&unit, State::Protected).await;
    assert_eq!((rig.unit().term, rig.unit().alarm), (2, String::new()));
    assert_eq!(rig.raised("the agent has not answered"), 1);
}

/// Сроки ADR-0022 короче настоящих.
fn hasty() -> Settings {
    let ms = Duration::from_millis;
    Settings { door: ms(100), agent_gone: ms(1000), remove_within: ms(400), ..settings() }
}

impl Rig {
    /// Воркер перезагрузился быстрее `dead_after`, а эта его машина застряла: числится `running`, но не запущена.
    fn strand(&self, worker: &str, machine: &str) {
        self.fake.set_delays(Delays { dead: HOUR, ..Delays::default() });
        self.fake.kill_worker(worker);
        self.fake.strand(machine).expect("машина работала");
        self.fake.return_worker(worker);
        self.fake.set_delays(Delays::default());
    }

    /// Старая машина осталась в кластере без карт, и тревога её называет; точек её уже нет.
    async fn detached(&self, old: &virtax::Machine) {
        let id = old.id.to_string();
        let left =
            |unit: &Unit| Some(unit.alarm.split_once("virtax does not remove it: ")?.1.split_once(';')?.0.to_owned());
        self.becomes(|unit| left(unit).is_some_and(|left| left.split(", ").any(|named| named == id))).await;
        self.points_settle(&id, 0).await;
        let now = self.record(&id).await;
        assert_eq!((now.phase, now.wanted), (virtax::Phase::Running, virtax::Phase::Stopped));
        assert_eq!((now.shape.nets().count(), now.shape.blocks().count()), (0, old.shape.blocks().count()));
        assert!(self.steps(self.unit().term).iter().all(|step| step.machine != id));
    }

    /// virtax отдаёт застрявшую на этом воркере машину: она удалена вместе с дисками, а тревога о ней снята.
    async fn let_go(&self, worker: usize, old: &virtax::Machine) {
        self.buried(worker, old).await;
        self.fake.return_worker(WORKERS[worker]);
        self.becomes(|unit| unit.alarm.is_empty()).await;
    }

    /// Машину на мёртвом воркере virtax отдаёт сразу.
    async fn buried(&self, worker: usize, old: &virtax::Machine) {
        self.killed(worker, |worker| !worker.alive).await;
        let id = old.id.to_string();
        tokio::time::timeout(WITHIN, async {
            while self.client.machines().get(id.as_str()).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("застрявшая машина удалена");
        self.gone(old).await;
    }
}

/// SPEC §4.6, ADR-0022: воркер упал посреди снимка и вернулся раньше `dead_after`, а машина не запустится никогда.
#[tokio::test]
async fn machine_stranded_by_a_fast_reboot_is_replaced_and_removed_once_it_can_be() {
    let mut case = doomed(hasty()).await;
    let (unit, old, epoch) = (case.unit.clone(), case.old.clone(), case.epoch);
    case.rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    case.rig.dirty(case.hosts[0].as_ref().expect("хост"), &unit, "held").await;
    tokio::time::timeout(WITHIN, async {
        while case.rig.marked(&unit).await.last() != Some(&(epoch + 1)) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("снимок начат");
    case.hosts[0] = None;
    case.rig.strand(WORKERS[0], &unit);
    // Хост возвращается не сразу: агента зовут запасным путём, и ответа нет.
    asked_more(&case.rig, 3).await;
    case.hosts[0] = Some(case.rig.host(0).await);

    let why = case.rig.state(&unit, State::Fencing).await;
    assert!(why.starts_with(&format!("no machine on {}: ", WORKERS[0])), "{why}");
    let why = case.rig.state(&unit, State::Restoring).await;
    assert_eq!(why, "virtax does not remove the old machine, so its network cards are unplugged instead");
    case.rig.state(&unit, State::Protected).await;
    let new = case.rig.replaced(&old, &case.port, 2, epoch, WORKERS[1]).await;
    assert_eq!(case.rig.fake.written(&new), ["before"]);
    case.rig.detached(&old).await;

    // Защита идёт дальше, застрявшую всё это время пробуют удалить, а тревога о ней одна.
    case.rig.dirty(case.hosts[1].as_ref().expect("хост"), &new, "after").await;
    case.rig.released(&unit).await;
    tokio::time::sleep(hasty().remove_within * 3).await;
    case.rig.detached(&old).await;
    case.rig.let_go(0, &old).await;
    case.rig.no_second_failover().await;
    while case.rig.alarms().last().is_none_or(|alarm| alarm.raised) {
        case.rig.next().await;
    }
    assert_eq!(case.rig.raised(&unit), 1, "{:?}", case.rig.alarms());
}

/// Хост, чей воркер только что перезапустили, может ещё не знать своих машин (ADR-0022).
#[tokio::test]
async fn machine_not_found_for_less_than_the_term_is_not_lost() {
    let agent_gone = Duration::from_secs(3);
    let (rig, _, _host) = guarded_with(Settings { agent_gone, ..hasty() }).await;
    let began = tokio::time::Instant::now();
    while began.elapsed() < agent_gone * 3 / 2 {
        *rig.cloud.agent.refusal.lock().unwrap() = Some((Code::NotFound, 5));
        // Шестой вопрос получает ответ: счёт начинается заново.
        asked_more(&rig, 6).await;
    }
    let unit = rig.unit();
    assert_eq!((unit.state(), unit.term, unit.alarm), (State::Protected, 1, String::new()));
}

/// Карты снимают только у той, что не остановилась в срок (ADR-0022).
#[tokio::test]
async fn machine_that_stops_in_time_is_removed_with_its_cards() {
    let mut rig = rig(Settings { remove_within: Duration::from_secs(10), ..hasty() }).await;
    let (unit, _hosts, port) = served(&mut rig).await;
    let (old, epoch) = (rig.record(&unit).await, rig.unit().epoch);
    rig.reboot(WORKERS[0]);
    rig.fake.set_delays(Delays { stop: Duration::from_millis(500), ..Delays::default() });
    assert_eq!(rig.failed_over(&unit).await, "the machine rebooted: its boot_id changed");
    rig.moved(&old, &port, 2, epoch, WORKERS[1]).await;
    let (done, _) = rig.cloud.kill.spare();
    let times = |step: &str| done.iter().filter(|(known, _)| known == step).count();
    assert!(times("remove") > 1, "останавливалась не сразу: {done:?}");
    assert_eq!(times("detach"), 0, "{done:?}");
}

/// Первую машину потеряли, новая запущена, но её агент молчит.
async fn silent_new_machine() -> (Doomed, virtax::Machine) {
    let mut case = doomed(hasty()).await;
    *case.rig.cloud.agent.refusal.lock().unwrap() = Some((Code::Unavailable, u32::MAX));
    let lost = case.stuck().await;
    (case, lost)
}

/// Новую машину теряют так же: пропала с воркера раньше, чем ответил её агент.
#[tokio::test]
async fn new_machine_stranded_before_its_agent_answers_is_raised_again() {
    let (mut case, lost) = silent_new_machine().await;
    case.rig.strand(WORKERS[1], lost.id.as_ref());
    *case.rig.cloud.agent.refusal.lock().unwrap() = None;
    case.rig.state(&case.unit, State::Fencing).await;
    case.rig.state(&case.unit, State::Protected).await;
    let new = case.rig.replaced(&case.old.clone(), &case.port, 3, case.epoch, WORKERS[0]).await;
    assert_eq!(case.rig.fake.written(&new), ["before"]);
    case.rig.gone(&case.old).await;
    case.rig.detached(&lost).await;
    case.rig.let_go(1, &lost).await;
}

/// Имена и метки копиям failover берёт у дисков старой машины, и второй подряд — у них же: до новой базовой точки её не
/// удаляют, даже когда virtax уже даёт.
#[tokio::test]
async fn detached_machine_is_kept_until_the_new_base_point() {
    let (arm_within, start_within) = (Duration::from_secs(2), Duration::from_millis(300));
    let mut case = doomed(Settings { arm_within, start_within, ..hasty() }).await;
    let (unit, old) = (case.unit.clone(), case.old.clone());
    case.rig.strand(WORKERS[0], &unit);
    // Пока старую не отделят, новой машины нет: молчать успеет она с первого же вопроса.
    case.rig.state(&unit, State::Fencing).await;
    *case.rig.cloud.agent.refusal.lock().unwrap() = Some((Code::Unavailable, u32::MAX));
    let lost = case.running(2).await;
    // Пока её воркер мёртв, virtax машину отдаёт.
    case.hosts[0] = None;
    case.rig.killed(0, buried).await;
    tokio::time::sleep(hasty().remove_within * 3).await;
    assert_eq!(case.rig.record(&unit).await.shape.blocks().count(), old.shape.blocks().count());
    for block in old.shape.blocks() {
        case.rig.client.disk(&block.disk).get().await.expect("диск старой машины цел");
    }

    *case.rig.cloud.agent.refusal.lock().unwrap() = None;
    case.rig.fake.kill_vmm(lost.id.as_ref()).expect("VMM убит");
    case.rig.state(&unit, State::Fencing).await;
    case.rig.state(&unit, State::Protected).await;
    case.rig.replaced(&old, &case.port, 3, case.epoch, WORKERS[1]).await;
    case.rig.becomes(|unit| unit.alarm == dead_standby(WORKERS[0])).await;
    case.rig.gone(&old).await;
    case.rig.gone(&lost).await;
}

fn is_detached(machine: &virtax::Machine) -> bool {
    machine.labels.get("lazarus").is_some_and(|mark| mark == "detached")
}

impl Doomed {
    /// Новый контроллер взамен прежнего, даже убитого, с хостами обоих воркеров.
    async fn succeeded(&mut self) {
        self.hosts = [None, None];
        self.rig.cloud.kill = Arc::default();
        (self.rig.link, self.rig.fleet) = fleet_of(&self.rig.cloud, hasty());
        self.rig.at = 0;
        self.hosts = [Some(self.rig.host(0).await), Some(self.rig.host(1).await)];
    }

    /// Застрявшую машину сменила новая, а сама она осталась отделённой. Отдаёт id новой.
    async fn left_behind(&mut self) -> String {
        let why = self.rig.state(&self.unit, State::Fencing).await;
        assert!(why.starts_with(&format!("no machine on {}: ", WORKERS[0])), "{why}");
        self.rig.state(&self.unit, State::Protected).await;
        let new = self.rig.replaced(&self.old, &self.port, 2, self.epoch, WORKERS[1]).await;
        self.rig.detached(&self.old).await;
        new
    }

    /// Новая машина `lost` застряла до своей базовой точки, а контроллер убит в третьем поколении между `VERDICT` и
    /// `FENCED`: она ещё не отделена. Доводит дело следующий.
    async fn succeeded_before_fenced(&mut self, lost: &virtax::Machine) {
        self.rig.strand(WORKERS[1], lost.id.as_ref());
        self.rig.cloud.kill.arm(Some(("stop".to_owned(), 1)));
        *self.rig.cloud.agent.refusal.lock().unwrap() = None;
        self.rig.controller_killed().await;
        assert!(!is_detached(&self.rig.record(lost.id.as_ref()).await), "ещё не отделена");

        self.succeeded().await;
        self.rig.state(&self.unit, State::Protected).await;
        let new = self.rig.replaced(&self.old.clone(), &self.port, 3, self.epoch, WORKERS[0]).await;
        assert_eq!(self.rig.fake.written(&new), ["before"]);
        self.rig.detached(lost).await;
    }
}

/// Диски застрявшей ещё держит она сама: точек первой машины, `E_last` тоже, они не задерживают.
#[tokio::test]
async fn new_controller_detaches_the_stranded_new_machine_and_removes_the_points_of_the_first() {
    let (mut case, lost) = silent_new_machine().await;
    case.succeeded_before_fenced(&lost).await;
    case.rig.gone(&case.old).await;
    case.rig.let_go(1, &lost).await;
}

/// Меняют последнюю машину, а не ту, что отделили поколением раньше: у последней карты ещё не сняты.
#[tokio::test]
async fn new_controller_does_not_take_the_machine_detached_before_for_the_one_being_replaced() {
    let mut case = doomed(hasty()).await;
    case.rig.strand(WORKERS[0], &case.unit);
    case.rig.state(&case.unit, State::Fencing).await;
    *case.rig.cloud.agent.refusal.lock().unwrap() = Some((Code::Unavailable, u32::MAX));
    let lost = case.running(2).await;
    assert!(is_detached(&case.rig.record(&case.unit).await), "первая уже отделена");
    case.succeeded_before_fenced(&lost).await;
    case.rig.detached(&case.old).await;
}

#[tokio::test]
async fn new_controller_finds_the_stranded_machine_and_then_keeps_trying_to_remove_it() {
    let mut case = doomed(hasty()).await;
    case.rig.strand(WORKERS[0], &case.unit);
    case.succeeded().await;
    let new = case.left_behind().await;

    // Защита — о новой машине, а не об отделённой, хотя метки защиты есть у обеих.
    case.succeeded().await;
    case.rig.state(&case.unit, State::Protected).await;
    assert_eq!((case.rig.unit().machine, case.rig.unit().term), (new, 2));
    case.rig.detached(&case.old).await;
    case.rig.let_go(0, &case.old).await;
}

/// Защита кончилась раньше, чем отделённую машину удалось удалить: сама она защитой не становится, но её всё равно удалят.
#[tokio::test]
async fn detached_machine_outlives_its_protection_and_is_not_taken_for_one() {
    let mut case = doomed(hasty()).await;
    case.rig.strand(WORKERS[0], &case.unit);
    let new = case.left_behind().await;
    case.rig.switch_off(&new).await;
    case.rig.delete(&new).await;
    case.rig.state(&case.unit, State::Unspecified).await;
    assert!(case.rig.alarms().last().is_some_and(|alarm| !alarm.raised), "{:?}", case.rig.alarms());

    case.succeeded().await;
    tokio::time::sleep(hasty().remove_within * 2).await;
    assert_eq!(case.rig.fleet.journal().units(""), []);
    case.rig.buried(0, &case.old).await;
}

/// Беда вместо смерти контроллера: умирает VMM машины, её воркер или она пишет на диск.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Blow {
    Vmm,
    Worker,
    Write,
}

/// Случай перебора: что идёт, когда контроллер убивают.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Killed {
    /// Failover.
    Failover,
    /// Failover машины, потерянной в окне поколения.
    FromWindow,
    /// Failover, у которого первую новую машину тоже теряют.
    Twice,
    /// Failover застрявшей машины: удалить её нельзя, её отделяют.
    Stranded,
    /// Эпохи и окно поколения.
    Epochs,
    /// Эпохи и два окна, между ними запись на диск: чистую копию делают и меняют.
    Copies,
    /// Эпохи, окна и плановый переезд.
    Moved(Option<Blow>),
    /// Эпохи и полное окно.
    Full,
    /// Эпохи и окно поколения, а пока контроллера нет, гибнет и машина.
    Machine,
    /// Эпохи и полное окно, а пока контроллера нет, машина перезагружается.
    Rebooted,
    /// Failover, у которого теряют все новые машины, пока не выйдут попытки.
    GivenUp,
    /// Машина потеряна в полном окне: поднимать не из чего.
    Emptied,
}

/// Контроллер убивают, новый доводит дело до конца.
struct Restarted {
    how: Killed,
    settings: Settings,
    rig: Rig,
    unit: String,
    hosts: [Option<Host>; 2],
    port: String,
    old: virtax::Machine,
    /// Пакеты по порядку.
    packets: usize,
}

impl Restarted {
    /// Каждый следующий запуск убивают после своего действия из `kills`. Отдаёт сделанное первым и сколько запусков убито:
    /// дело могло кончиться раньше. У [`Blow`] — случилась ли она.
    async fn case(how: Killed, kills: Vec<Deed>) -> (Vec<Deed>, usize) {
        let full = matches!(how, Killed::Full | Killed::Rebooted | Killed::Emptied);
        let mut settings = brisk(pairs(if full { 1 } else { 1000 }));
        if matches!(how, Killed::Twice | Killed::GivenUp) {
            // Смерть новой машины видна, когда выйдут эти сроки.
            (settings.arm_within, settings.start_within) = (Duration::from_secs(2), Duration::from_millis(300));
        }
        if how == Killed::GivenUp {
            settings.machine.attempts = 2;
        }
        if how == Killed::Copies {
            settings.machine.relocate = 80;
        }
        if let Killed::Moved(blow) = how {
            settings.machine.relocate = moving().relocate;
            // Запуска на мёртвом воркере переезд не ждёт.
            settings.start_within = if blow == Some(Blow::Worker) { HOUR } else { settings.start_within };
            settings.arm_within = if blow.is_some() { Duration::from_secs(5) } else { settings.arm_within };
        }
        if how == Killed::Stranded {
            let Settings { door, .. } = hasty();
            (settings.door, settings.agent_gone, settings.remove_within) = (door, door * 3, door * 2);
        }
        let mut rig = rig(settings).await;
        let ms = Duration::from_millis(1);
        rig.fake.set_delays(Delays { taken: ms, ready: ms, merge: ms, ..Delays::default() });
        let (unit, hosts, port) = placed(&mut rig).await;
        // Короткий срок и у первой защиты, а занятой машине его мало: отказали — просят ещё раз.
        let armed = async { while rig.fleet.protect(&unit, WORKERS[1]).recv().await.expect("ответ").is_err() {} };
        tokio::time::timeout(LOADED, armed).await.expect("первая защита");
        rig.state(&unit, State::Protected).await;
        rig.epoch(&unit).await;
        // Первая базовая точка: её копия идёт рядом с эпохами, и счёт действий от этого менялся бы.
        while settings.machine.relocate > 0 && rig.done("drop_clean") == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let old = rig.record(&unit).await;
        let mut case = Self { how, settings, rig, unit, hosts, port, old, packets: 0 };
        case.prepare().await;
        let mut kills = kills.into_iter();
        case.rig.cloud.kill.arm(kills.next());
        if let Killed::Moved(Some(blow)) = how {
            let (fake, journal) = (case.rig.fake.clone(), case.rig.fleet.journal().clone());
            *case.rig.cloud.kill.blow.lock().unwrap() = Some(Box::new(move || {
                let machine = &journal.units("")[0].machine;
                // Посреди переезда машины нет вовсе: беде случиться не с кем.
                match blow {
                    Blow::Vmm => drop(fake.kill_vmm(machine)),
                    Blow::Worker => fake.kill_worker(WORKERS[0]),
                    Blow::Write => drop(fake.write_disk(machine)),
                }
            }));
        }
        case.run().await;
        let (done, mut killed) = case.rig.cloud.kill.spare();
        // Беда случилась, если её больше нет.
        let blown = case.rig.cloud.kill.blow.lock().unwrap().take().is_none();
        let mut times = usize::from(matches!(how, Killed::Moved(Some(_))) && blown);
        while killed {
            times += 1;
            let next = kills.next();
            let last = next.is_none();
            case.succeed(next).await;
            if last {
                break;
            }
            case.settles().await;
            (_, killed) = case.rig.cloud.kill.spare();
        }
        match how {
            Killed::GivenUp | Killed::Emptied => case.stays_failed().await,
            _ => case.finish().await,
        }
        (done, times)
    }

    fn killed(&self) -> bool {
        self.rig.cloud.kill.dead.load(Ordering::SeqCst)
    }

    fn epochs(&self) -> bool {
        use Killed::{Copies, Epochs, Full, Machine, Moved, Rebooted};
        matches!(self.how, Epochs | Copies | Moved(_) | Full | Machine | Rebooted)
    }

    async fn prepare(&mut self) {
        if matches!(self.how, Killed::FromWindow | Killed::Emptied) {
            self.rig.stuck_window(self.hosts[0].as_ref().expect("хост")).await;
        } else if !self.epochs() {
            assert!(self.sends().await);
        }
        let doomed = [Killed::Twice, Killed::GivenUp].iter().position(|how| *how == self.how);
        *self.rig.cloud.doomed.lock().unwrap() = doomed.map(|more| (self.rig.fake.clone(), 1 + more as u32));
    }

    /// То, посреди чего убивают.
    async fn run(&mut self) {
        if !self.epochs() {
            match self.how {
                Killed::Stranded => self.rig.strand(WORKERS[0], &self.unit),
                _ => self.rig.fake.kill_vmm(&self.unit).expect("VMM убит"),
            }
            self.settles().await;
            return;
        }
        if matches!(self.how, Killed::Moved(_)) {
            // Остались — ещё одно окно. Беда бывает и на уборке: жива ли машина, скажет следующий пакет.
            while self.sends().await && self.rig.unit().term == 1 && self.rig.unit().epoch < 11 {}
            let _ = self.settles().await && self.sends().await && self.settles().await;
            return;
        }
        while self.sends().await && closed_windows(&self.rig.unit()) == 0 {}
        if self.how == Killed::Copies && !self.killed() {
            self.rig.fake.write_disk(&self.unit).expect("запись");
            while self.sends().await && self.rig.done("drop_clean") < 2 {}
        }
    }

    /// Машина отдаёт пакет; `false` — контроллера убили раньше, чем он вышел.
    async fn sends(&mut self) -> bool {
        let (packet, asked) = (format!("p{}", self.packets), Mutex::default());
        self.packets += 1;
        // Первый раз — до вопроса, жив ли контроллер: иначе номер занят, а пакета у машины нет.
        let sent = self.rig.passes(&self.hosts, &packet, &asked).await;
        sent || self.waits("пакет вышел", || self.rig.passes(&self.hosts, &packet, &asked)).await
    }

    /// Ждёт, пока не станет так; `false` — контроллера убили раньше.
    async fn waits<F: Future<Output = bool>>(&self, what: &str, such: impl Fn() -> F) -> bool {
        let waited = tokio::time::timeout(LOADED, async {
            while !self.killed() {
                if such().await {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        });
        if let Ok(done) = waited.await {
            return done;
        }
        let units = self.rig.fleet.journal().units("");
        let stray = self.leftovers(units.first().map_or("", |unit| &unit.machine)).await;
        panic!("не дождались, что {what}: {units:?}, лишнее {stray:?}, сделано {:?}", self.rig.cloud.kill.spare().0)
    }

    /// Ждёт, пока машина не окажется под защитой, а от прежних ничего не останется, или пока защиту не бросят.
    async fn settles(&self) -> bool {
        self.waits("всё улеглось", || async {
            let units = self.rig.fleet.journal().units("");
            let [unit] = &units[..] else { return false };
            if matches!(self.how, Killed::GivenUp | Killed::Emptied | Killed::Rebooted) && unit.state() == State::Failed
            {
                // Диска уже нет, а удаление ещё не записано: иначе в переборе его не будет.
                return self.rig.spared().await && self.rig.cloud.kill.going.load(Ordering::SeqCst) == 0;
            }
            let moved = self.epochs() || unit.machine != self.unit && self.rig.cloud.doomed.lock().unwrap().is_none();
            // Беда бывает и на последнем пакете: о смерти машины контроллер узнает позже, чем спросят здесь.
            let alive = Some(Reach::Machine(unit.machine.clone()));
            let alive = !matches!(self.how, Killed::Moved(_)) || self.rig.fake.reach(&self.port) == alive;
            unit.state() == State::Protected && moved && alive && self.leftovers(&unit.machine).await.is_empty()
        })
        .await
    }

    /// Чего в кластере быть не должно, когда под защитой эта машина.
    async fn leftovers(&self, machine: &str) -> Vec<String> {
        let Everything { points, machines, disks, .. } = self.rig.cloud.real.everything().await.expect("кластер");
        let mut stray = Vec::new();
        let users: Vec<_> = machines.iter().filter(|machine| !machine.labels.contains_key("lazarus")).collect();
        stray.extend(users.iter().filter(|user| user.id.as_ref() != machine).map(|user| user.id.to_string()));
        let window = users.iter().flat_map(|user| &user.labels).filter(|(key, _)| key.starts_with("lazarus.window"));
        stray.extend(window.map(|(key, value)| format!("метка окна {key}={value}")));
        let (own, foreign): (Vec<_>, Vec<_>) = points.iter().partition(|point| point.of.as_ref() == machine);
        stray.extend(foreign.iter().map(|point| format!("{} машины {}", point.id, point.of.as_ref())));
        // Базовая точка и последняя.
        stray.extend(own.iter().skip(2).map(|point| point.id.to_string()));
        let used: HashSet<_> = machines.iter().flat_map(|m| m.shape.blocks().map(|block| &block.disk)).collect();
        let clean = |disk: &virtax::Disk| disk.labels.get("lazarus").is_some_and(|mark| mark == "clean");
        let loose = disks.iter().filter(|disk| !disk.frozen && !used.contains(&disk.id) && !clean(disk));
        stray.extend(loose.map(|disk| disk.id.to_string()));
        stray
    }

    /// Новый запуск контроллера, его убьют после `kill`; хосты подключаются к нему заново.
    async fn succeed(&mut self, kill: Option<Deed>) {
        let told = self.rig.fleet.journal().read(self.rig.at);
        self.rig.past.extend(told);
        while self.rig.cloud.kill.going.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        self.hosts = [None, None];
        if self.how == Killed::Machine {
            self.rig.fake.kill_vmm(&self.unit).expect("VMM убит");
        } else if self.how == Killed::Rebooted {
            self.rig.reboot(WORKERS[0]);
        }
        self.rig.cloud.kill = Arc::default();
        self.rig.cloud.kill.arm(kill);
        (self.rig.link, self.rig.fleet) = fleet_of(&self.rig.cloud, self.settings);
        self.rig.at = 0;
        self.hosts = [Some(self.rig.host(0).await), Some(self.rig.host(1).await)];
    }

    /// Защиту бросили, и ни этот запуск, ни следующий ничего больше не трогает.
    async fn stays_failed(&mut self) {
        assert!(self.settles().await);
        let (unit, left) = (seen(self.rig.unit()), self.rig.left("").await);
        assert_eq!(self.rig.machines().await, std::slice::from_ref(&unit.machine));
        let port = self.rig.client.port(self.port.as_str()).get().await.expect("порт");
        assert_eq!(port.to, Some(Target::new(unit.machine.as_str(), "net0", 6379)));
        if self.how == Killed::GivenUp {
            assert!(unit.alarm.contains(&format!("by hand from point {}", unit.point)), "{unit:?}");
            assert_eq!(unit.term, 3);
            let point = self.rig.client.point(unit.point.as_str()).get().await.expect("точка E_last");
            assert_eq!(point.state, PointState::Ready);
        } else {
            assert!(unit.alarm.contains("the window cannot be closed") && unit.window.is_some(), "{unit:?}");
        }
        self.succeed(None).await;
        assert!(self.settles().await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!((seen(self.rig.unit()), self.rig.left("").await), (unit, left));
    }

    /// Всё, что должно быть правдой в конце, где бы ни убили.
    async fn finish(&mut self) {
        assert!(self.settles().await);
        let unit = self.rig.unit();
        assert_eq!(unit.unit, self.unit);
        if unit.state() == State::Failed {
            // Память пропала, когда точек не было: об этом сказано, а машину без спроса не защищают.
            assert_eq!((unit.epoch, unit.window.is_some(), unit.machine), (0, true, self.unit.clone()));
            return;
        }
        let made = self.rig.record(&unit.machine).await;
        let address = |machine: &virtax::Machine| machine.shape.nets().next().expect("карта").address.clone();
        assert_eq!(address(&made), address(&self.old), "прежний адрес");
        assert_eq!(self.rig.fake.reach(&self.port), Some(Reach::Machine(unit.machine.clone())));
        assert!(!self.rig.fake.reached(&self.port).contains(&Reach::Refused), "порт был без цели");

        if matches!(self.how, Killed::Moved(_)) {
            // Ещё один переезд посреди проверки сменил бы машину.
            self.rig.fake.write_disk(&unit.machine).expect("запись");
        }
        // Защита не только названа: пакеты выходят и дальше.
        assert!(self.sends().await && self.sends().await);
        assert!(self.settles().await);
        if self.how == Killed::Stranded {
            self.rig.detached(&self.old).await;
        }
        if self.how == Killed::Copies {
            // Лишнюю, оставленную убитым, убирает первое же окно нового запуска.
            let writes = self.rig.status(&unit.machine).await.disk_writes.expect("счёт");
            self.rig.clean_with(writes).await;
        }
        self.rig.past.extend(self.rig.fleet.journal().read(self.rig.at));
        // Проверяет сам: пары окон одного вида, в окне ничего не выпущено, `WindowOpened` второй раз нет.
        let windows = windows(&self.rig.past);
        let (sent, written) = (self.rig.fake.sent(&self.unit), self.rig.fake.written(&unit.machine));
        if unit.machine == self.unit {
            let packets: Vec<_> = (0..self.packets).map(|n| format!("p{n}")).collect();
            assert_eq!(sent, packets, "всё вышло по разу и по порядку");
        } else if !windows.iter().any(|window| window.raised) {
            assert!(sent.iter().all(|packet| written.contains(packet)), "выпущено {sent:?}, в памяти {written:?}");
        }
        // Каждый запуск говорит о шаге раз, и `E_last` у поколения одна, сколько бы запусков его ни вели.
        let mut told = HashSet::new();
        for term in 2..=unit.term {
            let steps = self.rig.steps(term);
            assert_eq!(steps.first().map(FailoverStep::step), Some(Step::Verdict), "{term}: {steps:?}");
            assert!(steps.iter().all(|step| step.epoch == steps[0].epoch), "{term}: {steps:?}");
        }
        for event in &self.rig.past {
            if let Some(What::Failover(step)) = &event.what {
                assert!(told.insert((event.run.clone(), step.term, step.step)), "дважды {step:?}: {:?}", self.rig.past);
                assert!(!self.rig.fake.wrong_disk(&step.machine), "чужое содержимое: {step:?}");
                let kept = self.rig.fake.sent(&step.machine).iter().all(|packet| written.contains(packet));
                // Эту или следующую потеряли в открытом потом окне: откат до базовой точки — цена окна (ADR-0005).
                let window = windows.iter().any(|window| window.raised && window.opened_us > event.time_us);
                let excused = window || !matches!(self.how, Killed::Moved(_));
                assert!(kept || excused, "выпущенное потеряно: {step:?}, {written:?}");
            }
        }
    }
}

/// После каких из этих действий убивать. Ожидание — одни и те же два вызова по кругу: третьего круга не перебираем.
fn tried(deeds: &[Deed]) -> Vec<usize> {
    let same = |n: usize, back: usize| n >= back && deeds[n].0 == deeds[n - back].0;
    (0..deeds.len()).filter(|n| !(same(*n, 2) && same(*n, 4))).collect()
}

/// Сначала без убийства: какие действия бывают; потом по случаю на каждое. Отдаёт, после каких действий убивали.
async fn every(how: Killed) -> BTreeSet<String> {
    let (deeds, _) = Restarted::case(how, Vec::new()).await;
    let cases = tried(&deeds).into_iter().map(|n| vec![deeds[n].clone()]).collect();
    let killed = all(how, cases).await.into_iter().filter(|(_, times)| *times > 0);
    killed.map(|(mut kills, _)| kills.remove(0).0).collect()
}

/// Все эти случаи; отдаёт их же и сколько запусков в каждом убито.
async fn all(how: Killed, cases: Vec<Vec<Deed>>) -> Vec<(Vec<Deed>, usize)> {
    let (mut cases, mut ended, mut running) = (cases.into_iter(), Vec::new(), JoinSet::new());
    loop {
        while running.len() < 8
            && let Some(kills) = cases.next()
        {
            running.spawn(async move {
                let case = tokio::spawn(Restarted::case(how, kills.clone())).await;
                let (_, times) = case.unwrap_or_else(|failed| panic!("{how:?}, убит после {kills:?}: {failed}"));
                (kills, times)
            });
        }
        let Some(case) = running.join_next().await else { return ended };
        ended.push(case.expect("случай"));
    }
}

/// Контроллер, VMM и воркер гибнут после каждого действия от базовой эпохи, из которой переезжают, до конца уборки, а пишет
/// машина после любого с самого начала. Что выпущенное цело, а содержимое — своей точки, проверяет сам случай.
#[tokio::test(flavor = "multi_thread")]
async fn planned_move_survives_any_death_and_any_write_after_any_of_its_steps() {
    let (deeds, _) = Restarted::case(Killed::Moved(None), Vec::new()).await;
    let decided = deeds.iter().position(|(step, _)| step == "decide").expect("переезд был");
    let sealed = deeds[..decided].iter().rposition(|(step, _)| step == "Seal").expect("базовая эпоха");
    for (blow, from) in
        [(None, sealed), (Some(Blow::Vmm), sealed), (Some(Blow::Worker), sealed), (Some(Blow::Write), 0)]
    {
        let cases = tried(&deeds).into_iter().filter(|n| *n >= from).map(|n| vec![deeds[n].clone()]).collect();
        let hit = all(Killed::Moved(blow), cases).await.into_iter().filter(|(_, times)| *times > 0);
        let hit: BTreeSet<_> = hit.map(|(mut kills, _)| kills.remove(0).0).collect();
        assert!(EPOCH.iter().chain(&FAILOVER).all(|step| hit.contains(*step)), "{blow:?}: {hit:?}");
    }
}

/// После каких действий обязаны были убить: пропавшее из перебора само о себе не скажет.
const EPOCH: [&str; 4] = ["Seal", "Status", "capture", "remove_point"];
const FAILOVER: [&str; 8] = ["Promote", "copy_disks", "decide", "move_port", "raise", "remove", "remove_disk", "stop"];

#[tokio::test(flavor = "multi_thread")]
async fn controller_killed_after_any_step_of_a_failover_is_replaced_without_loss() {
    for how in [Killed::Failover, Killed::FromWindow, Killed::Twice] {
        let steps = every(how).await;
        assert!([&EPOCH[..], &FAILOVER].concat().iter().all(|step| steps.contains(*step)), "{how:?}: {steps:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn controller_killed_after_any_step_of_detaching_a_machine_is_replaced_without_loss() {
    let steps = every(Killed::Stranded).await;
    // Диски застрявшей остаются с ней.
    let failover = FAILOVER.iter().filter(|step| **step != "remove_disk");
    assert!(EPOCH.iter().chain(failover).chain(&["detach"]).all(|step| steps.contains(*step)), "{steps:?}");
}

/// Убивают и второй запуск. Все пары идут минутами, поэтому выборка, каждый раз одна и та же.
#[tokio::test(flavor = "multi_thread")]
async fn two_controllers_killed_in_a_row_during_two_failovers_are_replaced_without_loss() {
    let (deeds, _) = Restarted::case(Killed::Twice, Vec::new()).await;
    let mut rng = fastrand::Rng::with_seed(763);
    let tried = tried(&deeds);
    let pairs = (0..40).map(|_| {
        let first = rng.usize(..tried.len() - 1);
        let second = tried[rng.usize(first + 1..tried.len())];
        let first = tried[first];
        // Второй запуск считает свои действия с начала.
        let step = &deeds[second].0;
        let times = deeds[first + 1..=second].iter().filter(|(known, _)| known == step).count();
        vec![deeds[first].clone(), (step.clone(), times)]
    });
    let pairs = pairs.collect();
    let twice = all(Killed::Twice, pairs).await.iter().filter(|(_, times)| *times == 2).count();
    assert!(twice >= 20, "второй запуск убит только {twice} раз");
}

#[tokio::test(flavor = "multi_thread")]
async fn controller_killed_after_any_step_towards_failed_is_replaced_and_the_protection_stays_failed() {
    let steps = every(Killed::GivenUp).await;
    assert!(FAILOVER[1..].iter().all(|step| steps.contains(*step)), "{steps:?}");
    assert!(steps.contains("end"), "{steps:?}");
    let steps = every(Killed::Emptied).await;
    assert!(steps.contains("set_failed"), "{steps:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn controller_killed_after_any_step_of_an_epoch_or_a_window_is_replaced_without_loss() {
    for how in [Killed::Epochs, Killed::Copies, Killed::Full, Killed::Machine, Killed::Rebooted] {
        let steps = every(how).await;
        let copies = ["copy_clean", "drop_clean"].iter().all(|step| steps.contains(*step));
        assert_eq!(copies, how == Killed::Copies, "{how:?}: {steps:?}");
        assert!(
            [&EPOCH[..], &["Release", "set_window"]].concat().iter().all(|step| steps.contains(*step)),
            "{how:?}: {steps:?}"
        );
    }
}

/// Кто защищает машину после прежнего запуска.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// Новый запуск продолжает защиту.
    Run,
    /// Продолжить он не смог, и `Protect` позвали заново.
    Refused,
    /// Метки стёрли, пока контроллера не было: защиту он не нашёл, и `Protect` позвали заново.
    Erased,
}

/// Номера эпох и метки после рестарта контроллера (ADR-0026).
impl Rig {
    /// Агента перезапустили: загрузка прежняя, а запечатанных эпох он не помнит.
    async fn agent_restarts(&self, machine: &str) {
        let guest = self.client.machine(machine);
        guest.remove_service(GUEST_SERVICE).await.expect("снять");
        guest.add_service(UsesService::new(GUEST_SERVICE)).await.expect("поставить");
        assert_eq!(self.status(machine).await.sealed, 0);
    }

    /// Агент машины, ещё не защищённой, уже запечатал эту эпоху.
    async fn sealed_before(&self, machine: &str, term: u64, epoch: u64) {
        self.cloud.add_guest(machine).await.expect("агент");
        self.status(machine).await;
        let seal = SealRequest { term, epoch }.encode_to_vec();
        self.cloud.real.call(machine, guard::SEAL, seal).await.expect("Seal прошлой защиты");
    }

    /// Ещё одна готовая точка машины с метками этой: её снял опоздавший повтор `Capture`.
    async fn twin(&self, machine: &str, point: &str) -> String {
        let labels = self.client.point(point).get().await.expect("точка").labels;
        let twin = self.client.machine(machine).capture();
        let twin = labels.into_iter().fold(twin, |twin, (key, value)| twin.label(key, value)).await.expect("двойник");
        self.client.point(&twin.id).ready().await.expect("готов");
        twin.id.to_string()
    }

    /// Следующий `Seal` не исполнится, пока тест не даст второй сигнал; первый — `Seal` дошёл.
    fn hold_seal(&self) -> Gate {
        let gate = Gate::default();
        *self.cloud.seal.lock().unwrap() = Some(gate.clone());
        gate
    }

    /// `Capture` эпохи с придержанным `Seal` застревает в пути. Отдаёт его метки.
    async fn capture_sticks(&self, machine: &str, (sealing, go): Gate) -> Mark {
        tokio::time::timeout(WITHIN, sealing.notified()).await.expect("Seal дошёл");
        *self.cloud.hangs.lock().unwrap() = Some(machine.to_owned());
        let before = self.status(machine).await;
        go.notify_one();
        tokio::time::timeout(WITHIN, async { while self.status(machine).await.sealed == before.sealed {} })
            .await
            .expect("эпоха запечатана");
        let StatusAnswer { sealed: epoch, boot_id, .. } = self.status(machine).await;
        Mark { term: self.unit().term, epoch, boot_id }
    }

    /// Перезапускаются и агент, и контроллер, а `Capture` прежнего запуска с метками `late` кластер исполняет, когда новый
    /// уже прочитал точки, но ещё не запечатал свою эпоху. Выпущенное новым переживает смерть машины, чужая точка удалена.
    async fn outlives_a_late_capture(&mut self, hosts: [Option<Host>; 2], late: Mark, next: Next) {
        let Unit { unit, machine, .. } = self.unit();
        self.agent_restarts(&machine).await;
        *self.cloud.hangs.lock().unwrap() = None;
        let (sealing, go) = self.hold_seal();
        if next == Next::Erased {
            self.cloud.kill.dead.store(true, Ordering::SeqCst);
            self.erase(&machine).await;
        } else if next == Next::Refused {
            *self.fault.lock().unwrap() = "the rule is not up".into();
        }
        let _hosts = relieve(self, hosts).await;
        if next == Next::Refused {
            self.state(&unit, State::Failed).await;
            self.fault.lock().unwrap().clear();
        }
        if next != Next::Run {
            self.fleet.protect(&machine, WORKERS[1]);
        }
        tokio::time::timeout(WITHIN, sealing.notified()).await.expect("Seal нового запуска");
        let point = self.cloud.capture(&machine, &late).await.expect("опоздавший Capture").id;
        self.client.point(&point).ready().await.expect("готова");
        self.fake.packet(&machine, "after").expect("пакет");
        go.notify_one();

        let base = self.epoch(&unit).await.epoch;
        let sent = self.fake.sent(&machine);
        assert!(sent.contains(&"after".to_owned()), "{sent:?}");
        if next == Next::Run {
            self.points_settle(&machine, 1).await;
            assert_eq!(self.marked(&machine).await, [base]);
        }
        self.fake.kill_vmm(&machine).expect("VMM убит");
        self.failed_over(&unit).await;
        let written = self.fake.written(&self.unit().machine);
        let lost = sent.iter().any(|packet| !written.contains(packet));
        assert!(!lost, "{next:?}, {late:?}, {base}: {sent:?}, в памяти {written:?}");
        assert!(base > late.epoch, "{base} после {late:?}");
    }

    /// Человек поставил свою метку через `--label` и стёр наши.
    async fn erase(&self, machine: &str) {
        self.client.machine(machine).update().label("owner", "me").await.expect("метка");
    }

    /// Ждёт, пока стёртые метки не вернутся, и отдаёт их.
    async fn labels_back(&self, machine: &str) -> BTreeMap<String, String> {
        tokio::time::timeout(WITHIN, async {
            loop {
                let labels = self.record(machine).await.labels;
                if labels.contains_key("lazarus.standby") {
                    return labels;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("метки возвращены")
    }
}

/// Пустая эпоха занимает номер, а точки не оставляет. Девятую подряд снимают: иначе застрявшая шла бы под номером, с
/// которого начинает новый запуск.
#[tokio::test]
async fn late_capture_of_the_former_run_is_not_taken_for_a_point_of_the_new_one() {
    for (empties, next) in [(0, Next::Run), (1, Next::Run), (8, Next::Run), (9, Next::Run), (0, Next::Erased)] {
        let mut rig = rig(settings()).await;
        let (unit, hosts, _port) = served(&mut rig).await;
        let host = hosts[0].as_ref().expect("хост");
        rig.dirty(host, &unit, "before").await;
        let known = rig.released(&unit).await.epoch;
        let boot_id = rig.status(&unit).await.boot_id;
        for n in 1..=empties {
            host.says_dirty(&unit, boot_id.clone());
            tokio::time::timeout(WITHIN, async { while rig.status(&unit).await.sealed < known + n {} })
                .await
                .expect("пустая эпоха");
        }
        let held = rig.hold_seal();
        rig.dirty(host, &unit, "held").await;
        let late = rig.capture_sticks(&unit, held).await;
        assert_eq!(late.epoch, known + empties + 1);
        rig.outlives_a_late_capture(hosts, late, next).await;
    }
}

/// Застрял снимок самой первой базовой точки: номеров не помнит ничто, и первая защита их пропускать не должна. В том числе
/// когда `Protect` записал метки, а точки прочесть не вышло: повтор видит на машине `lazarus.term`, но поставил его сам.
#[tokio::test]
async fn late_capture_of_the_first_point_is_not_taken_for_a_point_of_the_new_run() {
    for (next, repeated) in [(Next::Run, false), (Next::Refused, false), (Next::Run, true)] {
        let mut rig = rig(settings()).await;
        let (unit, hosts, _port) = placed(&mut rig).await;
        if repeated {
            let fake = rig.fake.clone();
            *rig.cloud.kill.blow.lock().unwrap() = Some(Box::new(move || fake.refuse_next()));
        }
        rig.cloud.kill.arm(repeated.then(|| ("set_standby".to_owned(), 1)));
        let held = rig.hold_seal();
        rig.fleet.protect(&unit, WORKERS[1]).recv().await.expect("ответ").expect("Protect");
        let late = rig.capture_sticks(&unit, held).await;
        let (done, _) = rig.cloud.kill.spare();
        assert_eq!(done.contains(&("set_standby".to_owned(), 2)), repeated, "{done:?}");
        assert_eq!(late.epoch, 1, "{repeated}");
        rig.outlives_a_late_capture(hosts, late, next).await;
    }
}

/// То же посреди failover: застрял снимок базовой точки новой машины, и у неё самой о номерах не помнит ничто.
#[tokio::test]
async fn late_capture_of_a_raised_machine_is_not_taken_for_a_point_of_the_new_run() {
    let mut rig = rig(settings()).await;
    let (unit, hosts, _port) = placed(&mut rig).await;
    rig.sealed_before(&unit, 1, 100).await;
    rig.protected(&unit).await;
    rig.dirty(hosts[0].as_ref().expect("хост"), &unit, "before").await;
    let known = rig.released(&unit).await.epoch;
    assert!(known > 100);
    let held = rig.hold_seal();
    rig.fake.kill_vmm(&unit).expect("VMM убит");
    rig.state(&unit, State::Restoring).await;
    rig.state(&unit, State::Arming).await;
    let machine = rig.unit().machine;
    let late = rig.capture_sticks(&machine, held).await;
    assert_eq!((late.term, late.epoch), (2, known + 1));
    rig.outlives_a_late_capture(hosts, late, Next::Run).await;
}

/// Поднятая машина перезагрузилась раньше, чем ответил агент, попытки вышли, и её защитили заново. Точек у неё нет, агент
/// ничего не запечатал: номера помнит только `lazarus.e_last`.
#[tokio::test]
async fn new_protection_of_a_raised_machine_numbers_epochs_above_the_point_it_was_raised_from() {
    let mut rig =
        rig(Settings { machine: machine::Settings { attempts: 1, ..settings().machine }, ..settings() }).await;
    let (unit, hosts, port) = placed(&mut rig).await;
    rig.sealed_before(&unit, 1, 100).await;
    rig.protected(&unit).await;
    let (epoch, old) = (rig.unit().epoch, rig.record(&unit).await);
    assert!(epoch > 100);
    let mut case = Doomed { rig, unit, hosts, port, epoch, old };
    let raised = case.stuck().await.id.to_string();
    case.rig.fake.reboot_guest(&raised).expect("перезагрузка");
    case.answers();
    case.rig.state(&case.unit, State::Failed).await;
    assert_eq!(case.rig.status(&raised).await.sealed, 0);
    assert!(case.rig.cloud.points(&raised).await.expect("точки").is_empty());

    case.rig.fleet.protect(&case.unit, WORKERS[0]);
    let base = case.rig.epoch(&case.unit).await.epoch;
    assert_eq!(case.rig.unit().machine, raised);
    assert!(base > epoch, "{base} после {epoch}");
}

/// Полное окно удалило все точки, агент и контроллер перезапустились: номера помнит только метка окна, и стёртой она
/// возвращается вместе с ним.
#[tokio::test]
async fn new_run_after_a_full_window_numbers_epochs_above_the_released_ones() {
    for erased in [false, true] {
        let mut rig = rig(brisk(pairs(1))).await;
        let machine = rig.machine().await;
        let hosts = [rig.host(0).await, rig.host(1).await];
        rig.sealed_before(&machine, 1, 100).await;
        rig.protected(&machine).await;
        assert_eq!(rig.stuck_window(&hosts[0]).await.kind(), WindowKind::Full);
        let released = rig.releases.lock().unwrap().iter().map(|release| release.epoch).max().expect("Release");
        assert!(released > 100);
        if erased {
            rig.erase(&machine).await;
            rig.labels_back(&machine).await;
        }
        // Живой контроллер успел бы запечатать эпоху и у нового агента, и номер помнила бы не только метка.
        rig.cloud.kill.dead.store(true, Ordering::SeqCst);
        rig.agent_restarts(&machine).await;
        *rig.cloud.hangs.lock().unwrap() = None;
        let hosts = relieve(&mut rig, hosts).await;
        rig.state(&machine, State::Compacting).await;
        let base = rig.epoch(&machine).await.epoch;
        assert!(base > released, "{base} после {released}");
        rig.dirty(&hosts[0], &machine, "after").await;
        rig.released(&machine).await;
        // Окно кончилось: его меток нет ни на машине, ни на точках, снятых в нём.
        let (now, points) = (rig.record(&machine).await, rig.cloud.points(&machine).await.expect("точки"));
        let labels = points.iter().map(|point| &point.labels).chain([&now.labels]);
        assert!(labels.flatten().all(|(key, _)| !key.starts_with("lazarus.window")));
    }
}

/// Решение записано на точку, снятую после перезагрузки, а вторая точка той же эпохи годная (ADR-0026).
#[tokio::test]
async fn good_twin_of_the_decided_point_is_raised_by_the_next_controller() {
    let Doomed { mut rig, unit, hosts, old, .. } = doomed(settings()).await;
    let (good, boot) = (rig.unit().point, rig.status(&unit).await.boot_id);
    rig.cloud.kill.dead.store(true, Ordering::SeqCst);
    rig.reboot(WORKERS[0]);
    tokio::time::timeout(WITHIN, async { while rig.status(&unit).await.boot_id == boot {} }).await.expect("загрузка");
    let bad = rig.twin(&unit, &good).await;
    rig.cloud.real.decide(&bad, &decision(&unit)).await.expect("решение");

    let _hosts = relieve(&mut rig, hosts).await;
    rig.state(&unit, State::Protected).await;
    let Unit { machine, term, .. } = rig.unit();
    // Из точки с решением подняли дважды: загрузка оба раза одна и та же, не та.
    assert_eq!((rig.fake.written(&machine), term), (vec!["before".to_owned()], 4));
    assert_eq!(rig.record(&machine).await.labels["lazarus.point"], good);
    rig.gone(&old).await;
}

/// Пока цела точка с решением, новый запуск узнаёт поднятую машину по `lazarus.point`: стёртая, она возвращается и у
/// продолженной защиты. Точки, снятые до этого, метку ещё несут, поэтому дальше идут окна.
#[tokio::test]
async fn erased_point_of_a_raised_machine_comes_back_while_the_decision_is_there() {
    for restarted in [false, true] {
        let mut rig = rig(brisk(pairs(1000))).await;
        let (unit, mut hosts, _port) = served(&mut rig).await;
        // Точки старой машины не удаляются.
        rig.cloud.stalls.lock().unwrap().0 = Some(unit.clone());
        rig.fake.kill_vmm(&unit).expect("VMM убит");
        rig.failed_over(&unit).await;
        if restarted {
            drop(hosts);
            // Окна те же, что у прежнего.
            (rig.link, rig.fleet) = fleet_of(&rig.cloud, brisk(pairs(1000)));
            rig.at = 0;
            hosts = [Some(rig.host(0).await), Some(rig.host(1).await)];
            rig.state(&unit, State::Protected).await;
        }
        rig.epoch(&unit).await;
        let machine = rig.unit().machine;
        rig.erase(&machine).await;
        rig.labels_back(&machine).await;
        for n in 0..8 {
            rig.dirty(hosts[1].as_ref().expect("хост"), &machine, &format!("p{n}")).await;
            rig.released(&unit).await;
        }

        let _hosts = relieve(&mut rig, hosts).await;
        rig.state(&unit, State::Protected).await;
        assert_eq!((rig.unit().machine, rig.unit().term), (machine, 2));
    }
}

/// Метки вернулись не с первого раза, а окно тем временем кончилось: его среди них нет.
#[tokio::test]
async fn window_that_closed_before_the_erased_labels_came_back_is_not_among_them() {
    let (mut rig, machine, host) = brisk_guarded(pairs(1000)).await;
    rig.cloud.agent.mute_in_window.store(true, Ordering::SeqCst);
    window_of_two(&mut rig, &host, &machine).await;
    tokio::time::timeout(WITHIN, async {
        while !rig.record(&machine).await.labels.contains_key("lazarus.window") {}
        *rig.cloud.unmarked.lock().unwrap() = Some(0);
        rig.erase(&machine).await;
        while *rig.cloud.unmarked.lock().unwrap() == Some(0) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("кластер отказал возвращать метки");
    assert!(rig.unit().window.is_some());
    rig.cloud.agent.mute_in_window.store(false, Ordering::SeqCst);
    rig.cloud.agent.mute.store(false, Ordering::SeqCst);
    rig.epoch(&machine).await;
    assert!(rig.unit().window.is_none());
    *rig.cloud.unmarked.lock().unwrap() = None;
    let labels = rig.labels_back(&machine).await;
    assert!(labels.keys().all(|key| !key.starts_with("lazarus.window")), "{labels:?}");
}

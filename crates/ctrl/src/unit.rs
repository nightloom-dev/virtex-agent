//! Исполнитель одной машины: держит автомат, шлёт ему `Tick`, выполняет действия отдельными задачами и возвращает ответы
//! событиями. Висящий вызов не задерживает приём событий.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::future::Future;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use contracts::GuardCall;
use contracts::lazarus::event::What;
use contracts::lazarus::{self as proto, ReleaseRequest, SealRequest, StatusAnswer, StatusRequest};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tonic::{Code, Status};
use virtax::{Phase, Point, PointState};

use crate::alarms::{self, Absence, Alarms, Cause};
use crate::cloud::{self, BOOT_ID, Failure, Mark, STANDBY, TERM, WORKER};
use crate::failover::{self, Clean, Decision, End, FROM, UNIT};
use crate::fleet::{Common, Place, lock};
use crate::machine::{Action, Compaction, Event, Kind, Machine, PointId, Reason, State, UNSEEN};
use crate::past::{self, Gone, Past};
use crate::recover::{Memo, Raised, Recovery};

/// Столько опросов запасным путём без ответа подряд — heartbeat пропал.
const MISSED: u32 = 3;
const REBOOTED: &str = "the machine rebooted: its boot_id changed";
/// Причина каждого состояния переезда. По-английски: по ней в отчёте видно, что машину переставили нарочно (A-47).
const MOVE: &str = "planned move to a shorter disk";

/// Куда ответить на `Protect`.
pub(crate) type Reply = mpsc::Sender<Result<(), Status>>;

/// Что разводка и `Protect` говорят исполнителю.
#[derive(Clone, Debug)]
pub(crate) enum Input {
    Dirty {
        boot_id: String,
    },
    /// Вести о воркере несут его имя: к разбору машина могла переехать.
    HeartbeatLost {
        worker: String,
    },
    HeartbeatBack {
        worker: String,
    },
    /// Точки машины могли измениться.
    Points,
    /// Сама машина могла измениться.
    Look,
    /// Узлы кластера могли измениться.
    Nodes,
    /// Прочитано место в пуле.
    Pool,
    /// Старые машины этой защиты, отделённые, но ещё не удалённые (ADR-0022).
    Detached(Vec<String>),
    NodeDead {
        worker: String,
    },
    /// Повторный `Protect`.
    Protect {
        standby: String,
        reply: Reply,
    },
}

/// Что дала подготовка.
struct Armed {
    worker: String,
    boot_id: String,
    term: u64,
    /// Выше этого номера начинать эпохи.
    epoch: u64,
    name: String,
    /// Сколько пакетов очередь агента потеряла до защиты.
    dropped: u32,
    /// Эпоха точки, из которой машину подняли, и счёт записей на её диск.
    e_last: Option<u64>,
    writes: Option<u64>,
}

/// Чем кончилась задача.
enum Done {
    Prepared(Result<Armed, Status>),
    /// Машину прошлого запуска потеряли, пока контроллера не было: почему.
    Lost(String),
    /// Годен ли проверяемый резервный воркер; первым — машина, которую читали и помечали.
    Standby(String, Result<(), Status>),
    /// Событие из ответа на `Status` и счётчик потерь оттуда же.
    Checked(Event, u32),
    Event(Event),
    Captured(u64, Box<Point>),
    Points(Vec<Point>),
    /// Прочитанная машина и её id: пока читали, она могла смениться.
    Machine(String, Option<Box<virtax::Machine>>),
    /// Машина, чья точка не готова за срок, и её агент, если ответил.
    Late(PointId, Result<Option<Box<virtax::Machine>>, Failure>, Option<StatusAnswer>),
    /// Опрос запасным путём.
    Polled(Result<StatusAnswer, Status>),
    /// Опрос при живом потоке (ADR-0019); первым — `quiet_since` на момент вопроса.
    Listened(Instant, Option<StatusAnswer>),
    /// Есть ли стоянка под порты машины.
    Parked(Result<(), Failure>),
    Restored(Box<Raised>),
    /// Точки и диски этих старых машин удалены.
    Cleaned(Vec<String>),
    /// Защиту кончили до решения о failover: почему.
    Unprotected(&'static str),
    /// Стёртые метки защиты возвращены или возвращать уже нечего.
    Marked,
}

/// Этапы текущей эпохи: когда начаты и сколько заняли.
#[derive(Default)]
struct Trace {
    epoch: u64,
    packets: u32,
    seal: Stage,
    capture: Stage,
    ready: Stage,
    confirm: Stage,
    release: Stage,
    /// Проваленные точки, о которых уже сказано.
    failed: HashSet<String>,
}

#[derive(Default)]
struct Stage {
    since: Option<Instant>,
    took: Option<u32>,
}

impl Stage {
    fn begin(&mut self) {
        self.since.get_or_insert_with(Instant::now);
    }

    /// Считается первый ответ.
    fn end(&mut self) {
        let took = self.since.map_or(0, |since| u32::try_from(since.elapsed().as_micros()).unwrap_or(u32::MAX));
        self.took.get_or_insert(took);
    }

    fn us(&self) -> u32 {
        self.took.unwrap_or_default()
    }
}

struct Runner {
    common: Arc<Common>,
    /// Id защиты: ключ журнала, при failover не меняется.
    unit: String,
    /// Машина сейчас.
    id: String,
    standby: String,
    inbox: mpsc::UnboundedReceiver<Input>,
    /// Неразобранные вызовы `Protect` в порядке прихода: ждут конца подготовки или проверки предыдущего.
    waiting: VecDeque<(String, Reply)>,
    /// `Protect`, который сейчас проверяется. Здесь, а не в задаче: оборванная задача не должна уронить ответ.
    checking: Option<(String, Reply)>,
    /// Назвали нынешний резервный у продолженной защиты: ждут только ответа агента, сменят его потом — уже не важно.
    agreed: Vec<Reply>,
    /// Счётчик потерь агента на прошлом ответе `Status`.
    dropped: u32,
    place: Arc<Mutex<Place>>,
    machine: Machine,
    began: Instant,
    /// Задача и поколение, в котором её начали.
    jobs: JoinSet<(u64, Done)>,
    alarms: Alarms,
    /// Идущий failover.
    failover: Option<Arc<Recovery>>,
    /// Машины прошлых поколений и их диски, пока не удалены вместе с точками.
    old: Vec<Gone>,
    /// Те из них, кого уже убирают.
    cleaning: HashSet<String>,
    /// Защиту начал прошлый запуск контроллера: у машины его точки, а какие, автомат не знает. До первой уборки.
    resumed: bool,
    /// Машину защищают заново после `FAILED`: что осталось от брошенной защиты, скажут метки. До первой уборки.
    again: bool,
    /// Места в пуле этому воркеру было мало, а столько, чтобы снять тревогу, ещё не стало.
    cramped: bool,
    /// На машине может быть метка открытого окна.
    marked: bool,
    /// Решение, на котором ещё написано окно, кончившееся вместе с failover.
    closing: Option<Arc<Recovery>>,
    /// Точка, из которой подняли эту машину: по решению на ней новый запуск находит остальное, удаляет её [`discard`].
    anchor: Option<String>,
    term: u64,
    /// `None` — ещё не подготовлена.
    boot_id: Option<String>,
    worker: String,
    trace: Trace,
    polling: bool,
    /// Опросов запасным путём без ответа подряд.
    missed: u32,
    /// Когда в последний раз был `Dirty`, эпоха, окно или наш вопрос о выводе.
    quiet_since: Instant,
    /// Стоянку сейчас заводят; `true` — после этого проверить ещё раз.
    parking: Option<bool>,
    /// Почему защиту пора кончить (ADR-0021).
    ended: Option<&'static str>,
    /// Почему защита кончается в `FAILED` и слова тревоги об этом: их покажут вместе с ним. Слов нет — в силе прежняя.
    giving_up: Option<(String, Option<String>)>,
}

pub(crate) async fn run(
    common: Arc<Common>,
    unit: String,
    // Без `reply` — машину подобрали по метке, оператор о ней не просил.
    (standby, reply): (String, Option<Reply>),
    past: Option<Past>,
    place: Arc<Mutex<Place>>,
    inbox: mpsc::UnboundedReceiver<Input>,
) {
    let mut runner = Runner::new(common, unit, (standby, reply), place, inbox);
    match past {
        // Показал её журнал, а выводит из `FAILED` только новый `Protect` (SPEC §3.5).
        Some(past) if past.failed.is_some() => {
            runner.term = past.term;
            runner.machine.handle(Duration::ZERO, Event::Rejected);
        }
        Some(past) => {
            runner.inherit(past);
            runner.changed(proto::State::Unspecified, "protection resumed by a new controller run");
        }
        None => runner.changed(proto::State::Unspecified, "protect"),
    }
    while runner.work().await {
        let asked = if runner.ended.is_none() { runner.failed().await } else { None };
        runner = match (asked, runner.ended) {
            (Some((standby, reply)), _) => {
                let asked = (standby, Some(reply));
                let next = Runner::new(runner.common, runner.unit, asked, runner.place, runner.inbox);
                next.changed(proto::State::Unspecified, "protect");
                Runner { term: runner.term, again: true, ..next }
            }
            (None, Some(why)) => return runner.retire(why).await,
            (None, None) => return,
        };
    }
}

/// Удаляет все точки этих машин и названные диски, повторяя, пока не выйдет. По точке с решением о failover новый запуск
/// находит остальное ([`past`]), поэтому она уходит последней: сначала новые машины, у каждой — сначала диски. Диски
/// отделённой машины уйдут вместе с ней, и ждать её незачем: за прежней записаны и копии опоздавшей машины переезда.
pub(crate) async fn discard(common: &Common, machines: &[Gone]) {
    let (cloud, limit) = (common.cloud.failover(), common.settings.cloud_timeout);
    for (machine, disks) in machines.iter().rev() {
        insist(common, machine, || async {
            let apart = if disks.is_empty() { Vec::new() } else { within(limit, cloud.detached()).await? };
            let held: HashSet<_> =
                apart.iter().flat_map(|machine| machine.shape.blocks()).map(|block| &block.disk).collect();
            for disk in disks.iter().filter(|disk| !held.contains(disk)) {
                within(limit, cloud.remove_disk(disk.as_ref())).await?;
            }
            remove_all(common, machine, None, u64::MAX).await
        })
        .await;
    }
}

/// Кончает решения о failover на точках этих машин: иначе, пока уборка не дошла до точки, новый запуск поднял бы из неё
/// машину снятой с защиты.
pub(crate) async fn conclude(common: &Common, machines: &[Gone]) {
    let limit = common.settings.cloud_timeout;
    for (machine, _) in machines {
        insist(common, machine, || async {
            for point in within(limit, common.cloud.points(machine)).await? {
                let Some(decision) = Decision::read(&point).filter(|d| d.end != Some(End::Protected)) else { continue };
                let ended = common.cloud.failover().end(point.id.as_ref(), decision.term, End::Protected);
                within(limit, ended).await?;
            }
            Ok(())
        })
        .await;
    }
}

/// Что осталось от прошлых поколений защиты, по меткам; читает, пока не выйдет.
async fn leftovers(common: &Common, unit: &str, term: u64) -> Vec<Gone> {
    loop {
        match within(common.settings.cloud_timeout, common.cloud.everything()).await {
            Ok(all) => return past::leftovers(&all, unit, term),
            Err(why) => tracing::warn!(unit, ?why, "остатки защиты не прочитаны"),
        }
        tokio::time::sleep(common.settings.machine.retry).await;
    }
}

/// Удаляет чистые копии защиты, повторяя, пока не выйдет.
pub(crate) async fn drop_clean(common: &Common, unit: &str) {
    let limit = common.settings.cloud_timeout;
    insist(common, unit, || within(limit, common.cloud.failover().drop_clean(unit, None))).await;
}

/// Повторяет удаление, пока не выйдет.
async fn insist<F>(common: &Common, machine: &str, removing: impl Fn() -> F)
where
    F: Future<Output = Result<(), Failure>>,
{
    while let Err(why) = removing().await {
        tracing::warn!(machine, ?why, "точки и диски не удалены");
        tokio::time::sleep(common.settings.machine.retry).await;
    }
}

/// Отказ или тайм-аут вызова кластера.
pub(crate) async fn within<T>(limit: Duration, call: impl Future<Output = Result<T, Failure>>) -> Result<T, Failure> {
    let late = || Err(Failure::Retry("the cluster did not answer in time".to_owned()));
    tokio::time::timeout(limit, call).await.unwrap_or_else(|_| late())
}

impl Runner {
    fn new(
        common: Arc<Common>,
        unit: String,
        (standby, reply): (String, Option<Reply>),
        place: Arc<Mutex<Place>>,
        inbox: mpsc::UnboundedReceiver<Input>,
    ) -> Self {
        let machine = Machine::new(common.settings.machine, 1);
        let alarms = Alarms::new(common.journal.clone(), unit.clone());
        let id = lock(&place).machine.clone();
        let marked = common.journal.opened(&unit).is_some();
        Self {
            common,
            unit,
            id,
            standby: standby.clone(),
            inbox,
            waiting: reply.map(|reply| (standby, reply)).into_iter().collect(),
            checking: None,
            agreed: Vec::new(),
            dropped: 0,
            place,
            machine,
            began: Instant::now(),
            jobs: JoinSet::new(),
            alarms,
            failover: None,
            old: Vec::new(),
            cleaning: HashSet::new(),
            resumed: false,
            again: false,
            cramped: false,
            marked,
            closing: None,
            anchor: None,
            term: 1,
            boot_id: None,
            worker: String::new(),
            trace: Trace::default(),
            polling: false,
            missed: 0,
            quiet_since: Instant::now(),
            parking: None,
            ended: None,
            giving_up: None,
        }
    }

    /// Ведёт защиту, пока её не кончат или она не в `FAILED`: дальше автомат событий не принимает. `false` — контроллер
    /// останавливают.
    async fn work(&mut self) -> bool {
        let mut poll = tokio::time::interval(self.common.settings.poll);
        while self.machine.state() != State::Failed && self.ended.is_none() {
            let deadline = self.machine.deadline().map(|at| self.began + at);
            tokio::select! {
                input = self.inbox.recv() => match input {
                    Some(input) => self.heard(input),
                    None => return false,
                },
                Some(done) = self.jobs.join_next() => match done {
                    Ok((term, done)) => self.done(term, done),
                    Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                    // Задачу отменяет только остановка рантайма.
                    Err(_) => return false,
                },
                () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.apply(Event::Tick, "");
                }
                _ = poll.tick() => self.poll(),
            }
        }
        true
    }

    /// Защита в `FAILED`: выводит из него следующий `Protect`, а человек может её и снять (ADR-0021). `None` — снял,
    /// контроллер останавливают или защиты нет и в `Status`: ей отказали до подготовки, и `Protect` заведёт её с начала.
    async fn failed(&mut self) -> Option<(String, Reply)> {
        self.common.journal.unit(&self.unit)?;
        // Вызовы в пути обрываются, а `Protect`, ждавшие конца, узнают о нём.
        self.jobs.shutdown().await;
        self.waiting.clear();
        self.agreed.clear();
        self.checking = None;
        self.spare();
        self.look();
        while self.ended.is_none() {
            tokio::select! {
                input = self.inbox.recv() => match input? {
                    Input::Protect { standby, reply } => return Some((standby, reply)),
                    Input::Look => self.look(),
                    _ => {}
                },
                Some(Ok((_, done))) = self.jobs.join_next() => {
                    let Done::Machine(_, now) = done else { continue };
                    // Есть точка, из которой поднимать руками: без метки удалённая машина защиту не кончает.
                    let kept = self.common.journal.unit(&self.unit).is_some_and(|unit| !unit.point.is_empty());
                    self.ended = cloud::unprotected(now.as_deref()).filter(|_| now.is_some() || !kept);
                }
            }
        }
        None
    }

    /// Попытки вышли: копии дисков всех, кроме последней, только занимают пул. Точки и последняя машина с дисками остаются
    /// человеку.
    fn spare(&mut self) {
        let (common, unit) = (self.common.clone(), self.unit.clone());
        self.spawn(async move {
            let limit = common.settings.cloud_timeout;
            insist(&common, &unit, || async {
                for disk in past::spent(&within(limit, common.cloud.everything()).await?, &unit) {
                    within(limit, common.cloud.failover().remove_disk(disk.as_ref())).await?;
                }
                Ok(())
            })
            .await;
            Done::Cleaned(Vec::new())
        });
    }

    /// Берёт защиту с того места, где её оставил прошлый запуск (ADR-0007).
    fn inherit(&mut self, past: Past) {
        let (settings, window) = (self.common.settings.machine, past.window.and_then(kind));
        self.machine = Machine::inherit(settings, past.term, past.points, past.boot_id, window);
        (self.term, self.worker, self.old, self.anchor) = (past.term, past.worker, past.old, past.from);
        self.resumed = true;
        self.last_changed(false);
        let (Some(midway), Some((epoch, point))) = (past.midway, self.machine.e_last()) else { return };
        let point = point.0.clone();
        self.machine.fail_over(midway.fenced, midway.lost);
        self.fail_over(midway.decision.to.clone(), midway.decision.standby.clone(), (epoch, point), Memo::of(midway));
    }

    fn heard(&mut self, input: Input) {
        if let Input::Protect { standby, reply } = input {
            self.waiting.push_back((standby, reply));
            self.stand_by();
            return;
        }
        if matches!(input, Input::Nodes | Input::Pool) && !self.failing_over() {
            self.check_cluster();
        }
        // Новой защите до подготовки ещё не до тревог, а список придёт снова.
        if let Input::Detached(left) = &input
            && (self.boot_id.is_some() || self.resumed)
        {
            let text = format!(
                "the old machine is still in the cluster, its network cards are unplugged, but virtax does not remove \
                 it: {}; what to do: deploy/README.md",
                left.join(", ")
            );
            self.alarms.set(Cause::Detached, (!left.is_empty()).then_some(text));
        }
        // Неподготовленной машины для событий ещё нет: что случилось за время подготовки, перечитываем после неё.
        if self.boot_id.is_none() {
            return;
        }
        match input {
            Input::Dirty { boot_id } => {
                self.quiet_since = Instant::now();
                self.alarms.set(Cause::Door, None);
                self.apply(Event::Dirty { boot_id }, "");
            }
            Input::HeartbeatLost { worker } if worker == self.worker => self.apply(Event::HeartbeatLost, ""),
            Input::HeartbeatBack { worker } if worker == self.worker => {
                self.apply(Event::HeartbeatBack, "heartbeat is back");
            }
            Input::NodeDead { worker } if worker == self.worker => {
                let why = format!("node {worker} is dead");
                self.apply(Event::NodeDead, &why);
            }
            Input::HeartbeatLost { .. } | Input::HeartbeatBack { .. } | Input::NodeDead { .. } => {}
            Input::Pool | Input::Detached(_) => {}
            Input::Points => self.read_points(),
            Input::Look => self.look(),
            Input::Nodes => self.park(),
            Input::Protect { .. } => unreachable!("разобран выше"),
        }
    }

    fn spawn(&mut self, job: impl Future<Output = Done> + Send + 'static) {
        let term = self.machine.term();
        self.jobs.spawn(async move { (term, job.await) });
    }

    fn failing_over(&self) -> bool {
        matches!(self.machine.state(), State::Fencing | State::Restoring)
    }

    fn done(&mut self, term: u64, done: Done) {
        // Прочитанное о машине прошлого поколения — о той, которой уже нет.
        let past = term != self.machine.term();
        match done {
            Done::Event(event) if self.machine.stale(term, &event) => {}
            Done::Checked(..) | Done::Captured(..) | Done::Late(..) if past => {}
            Done::Machine(..) | Done::Restored(_) if past => {}
            Done::Machine(id, _) if id != self.id => {}
            Done::Polled(_) | Done::Listened(..) if past => self.polling = false,
            Done::Parked(parked) => {
                let again = self.parking.take() == Some(true);
                // О машине прошлого поколения тревогу не трогаем, а новую проверяем заново.
                if !past {
                    self.machine.parked(parked.is_ok());
                    let text = parked.err().map(|(Failure::Retry(why) | Failure::Refused(why))| {
                        format!("no parking machine, a failover will reset client connections: {why}")
                    });
                    self.alarms.set(Cause::Parking, text);
                }
                if again || past {
                    self.park();
                }
            }
            Done::Cleaned(gone) => self.old.retain(|(id, _)| !gone.contains(id)),
            Done::Marked => {}
            Done::Unprotected(why) => self.ended = Some(why),
            Done::Restored(raised) => self.restored(*raised),
            Done::Lost(why) => {
                self.boot_id = self.machine.boot_id().cloned();
                self.apply(Event::NodeDead, &why);
                self.stand_by();
            }
            Done::Prepared(Ok(armed)) => {
                self.term = armed.term;
                self.machine.resume(armed.term, armed.epoch);
                self.boot_id = self.machine.boot_id().or(Some(&armed.boot_id)).cloned();
                self.dropped = armed.dropped;
                self.common.journal.add(&self.unit, &armed.name, armed.term);
                self.last_changed(false);
                self.alarms.set(Cause::Agent, None);
                // У продолженной тревоги свои.
                if !self.resumed {
                    self.lift();
                }
                self.common.journal.update(&self.unit, |unit, _| unit.standby.clone_from(&self.standby));
                self.settle(armed.worker);
                let Armed { boot_id, e_last, writes, .. } = armed;
                self.apply(Event::Prepared { boot_id, e_last, writes }, "");
                if self.common.silent(&self.worker) {
                    self.apply(Event::HeartbeatLost, "");
                }
                // Машина могла остановиться после того, как подготовка её прочитала: событие об этом уже отброшено.
                self.look();
                self.stand_by();
                self.park();
            }
            // Есть из чего поднимать, если машина умрёт: ждём её, а не бросаем.
            Done::Prepared(Err(refusal)) if self.machine.e_last().is_some() => {
                self.alarms.set(Cause::Agent, Some(format!("protection is not resumed: {}", refusal.message())));
                self.gather();
                self.turn_away(&refusal);
                self.apply(Event::Failed(Action::Prepare), "");
            }
            Done::Prepared(Err(refusal)) => self.refuse(&refusal),
            Done::Standby(id, fit) => {
                let Some((standby, reply)) = self.checking.take() else { return };
                // Пока проверяли, начался failover: куда поднимать, уже решено. Прошёл — метка на прежней машине.
                if self.failing_over() || id != self.id {
                    self.waiting.push_front((standby, reply));
                } else {
                    if fit.is_ok() {
                        self.standby = standby;
                        self.common.journal.update(&self.unit, |unit, _| unit.standby.clone_from(&self.standby));
                        self.check_cluster();
                    }
                    // Отказ мог быть из-за метки: тогда кончаем защиту. Подготовка прочтёт машину и сама.
                    if fit.is_err() && self.boot_id.is_some() {
                        self.look();
                    }
                    // Спросивший мог уйти.
                    let _ = reply.try_send(fit);
                }
                self.stand_by();
            }
            Done::Checked(event, dropped) => {
                self.count_drops(dropped);
                self.apply(event, "");
            }
            // Пришедшие до `FAILED` узнают о конце, а не начинают заново: виден он станет только сейчас.
            Done::Event(Event::GivenUp) => {
                self.gather();
                self.apply(Event::GivenUp, "");
            }
            Done::Event(event) => self.apply(event, ""),
            // Точка могла быть готовой или проваленной уже в ответе.
            Done::Captured(epoch, point) => {
                let id = PointId(point.id.to_string());
                self.apply(Event::Captured { epoch, point: id }, "");
                self.points(vec![*point]);
            }
            Done::Points(points) => self.points(points),
            // Во время failover читается старая машина, а пропажа — наших рук дело. Конец защиты решает первый шаг:
            // после решения её уже не кончить (ADR-0021). Показанный воркер назначает шаг CREATED, не это чтение.
            Done::Machine(..) if self.failing_over() => {}
            // Мы машину не останавливали: остановленная потеряна.
            Done::Machine(_, Some(now)) if cloud::unprotected(Some(&now)).is_none() && now.phase == Phase::Stopped => {
                let why = format!("the machine stopped on {}", self.worker);
                self.apply(Event::NodeDead, &why);
            }
            Done::Machine(_, Some(now)) if cloud::unprotected(Some(&now)).is_none() => {
                self.mark_again(&now);
                self.waiting(now.waiting.as_deref());
                if let Some(worker) = now.on {
                    self.settle(worker.to_string());
                }
            }
            // Метка `off` или записи нет.
            Done::Machine(_, now) => self.ended = cloud::unprotected(now.as_deref()),
            Done::Late(point, read, agent) => self.late(point, read, agent),
            Done::Polled(answer) => {
                self.polling = false;
                let status = match answer {
                    Ok(status) => status,
                    Err(refusal) => {
                        self.missed = if alarms::unanswered(&refusal) { self.missed.saturating_add(1) } else { 0 };
                        // Пока спрашивали, поток мог вернуться: тогда о heartbeat говорит он.
                        if self.missed >= MISSED && self.common.link.around(&self.worker) {
                            self.apply(Event::HeartbeatLost, "");
                        }
                        return;
                    }
                };
                self.missed = 0;
                self.count_drops(status.dropped);
                let same = self.boot_id.as_ref() == Some(&status.boot_id);
                if !same || status.unsealed_packets > 0 {
                    self.apply(Event::Dirty { boot_id: status.boot_id }, "");
                }
                if same {
                    self.apply(Event::HeartbeatBack, "the agent answered over the fallback path");
                }
            }
            Done::Listened(asked, status) => {
                self.polling = false;
                let Some(status) = status else { return };
                self.count_drops(status.dropped);
                if self.boot_id.as_ref() != Some(&status.boot_id) {
                    self.apply(Event::Dirty { boot_id: status.boot_id }, "");
                // Пока спрашивали, мог прийти `Dirty` или начаться эпоха: тогда этот вывод уже не новость.
                } else if status.unsealed_packets > 0 && self.machine.resting() && self.quiet_since == asked {
                    let text = "Door is silent: the agent holds output, but no Dirty came for it";
                    self.alarms.set(Cause::Door, Some(text.to_owned()));
                    self.apply(Event::Dirty { boot_id: status.boot_id }, "");
                }
            }
        }
    }

    /// Наши метки стёрли: без них новый запуск контроллера защиту не найдёт. Возвращаем всё, по чему он её продолжает.
    fn mark_again(&mut self, now: &virtax::Machine) {
        if !cloud::stripped(&now.labels) {
            return;
        }
        let Some(boot_id) = self.boot_id.clone() else { return };
        let mut marks = vec![
            (STANDBY, self.standby.clone()),
            (WORKER, self.worker.clone()),
            (BOOT_ID, boot_id),
            (TERM, self.term.to_string()),
        ];
        // Поднятая failover: id защиты у неё не свой, а из какой точки она — нужно, пока та не удалена.
        marks.extend((self.unit != self.id).then(|| (UNIT, self.unit.clone())));
        marks.extend(self.anchor.clone().map(|point| (FROM, point)));
        let (common, id) = (self.common.clone(), self.id.clone());
        // В окне номер не меньше записанного при его открытии, а кончиться оно может и раньше, чем метки запишут.
        let (unit, epoch) = (self.unit.clone(), self.machine.epoch());
        self.reread("метки защиты не возвращены", move || {
            let (common, id, marks, unit) = (common.clone(), id.clone(), marks.clone(), unit.clone());
            async move {
                let window = || common.journal.opened(&unit).map(|kind| (kind, epoch));
                if common.cloud.restore_marks(&id, &marks, &window).await? {
                    tracing::warn!(machine = id, "метки защиты были стёрты: возвращены");
                }
                Ok(Done::Marked)
            }
        });
    }

    /// Поднята новая машина: дальше защита о ней. Годится ли она, решает автомат: перезагрузившуюся или
    /// остановившуюся он поднимет заново следующим поколением.
    fn restored(&mut self, Raised { machine, disks, status, epoch }: Raised) {
        let Some(failover) = self.failover.take() else { return };
        // Переезд машину не создал: что было у старой, следующему поколению скажет он.
        self.failover = (machine == self.id).then(|| failover.clone());
        past::join(&mut self.old, [(std::mem::replace(&mut self.id, machine), disks)]);
        self.machine.resume(self.term, epoch);
        self.marked = false;
        self.closing = failover.window.is_some().then(|| failover.clone());
        self.anchor = Some(failover.point.clone());
        self.standby.clone_from(&failover.standby);
        // Тревоги были о старой машине.
        self.alarms.clear();
        self.settle(failover.to.clone());
        match status {
            Some(status) => {
                self.dropped = status.dropped;
                let why = format!("the machine is restored on {} from the last confirmed point", self.worker);
                let why = if failover.planned { MOVE } else { &why };
                self.apply(Event::Restored { boot_id: status.boot_id, writes: status.disk_writes }, why);
            }
            None => {
                let why = format!("the new machine stopped or disappeared on {}", self.worker);
                let why = if failover.planned { "planned move failed: the new machine did not start" } else { &why };
                self.apply(Event::RestoredLost, why);
            }
        }
        if self.common.silent(&self.worker) {
            self.apply(Event::HeartbeatLost, "");
        }
        // События о новой машине могли пройти, пока автомат их не слушал.
        self.look();
        self.stand_by();
    }

    /// Начинается failover: всё, что знали о машине, остаётся о старой.
    fn verdict(&mut self) {
        let Some((epoch, point)) = self.machine.e_last() else { return };
        let (e_last, term) = ((epoch, point.0.clone()), self.machine.term());
        self.term = term;
        self.trace = Trace::default();
        self.alarms.clear();
        self.missed = 0;
        self.common.journal.update(&self.unit, |unit, _| unit.term = term);
        // Переезд воркера не меняет (ADR-0023).
        let moving = self.machine.moving();
        let to = if moving.is_some() { self.worker.clone() } else { self.choose() };
        let standby = if to == self.worker { self.standby.clone() } else { self.worker.clone() };
        let boot_id = self.boot_id.clone().unwrap_or_default();
        let clean = moving.map(|writes| Clean { unit: self.unit.clone(), boot_id, writes });
        let memo = Memo::new(clean, self.failover.as_deref());
        self.fail_over(to, standby, e_last, memo);
    }

    /// Заводит failover этого поколения из точки `E_last`; `memo` — что о нём уже известно.
    fn fail_over(&mut self, to: String, standby: String, (epoch, point): (u64, String), memo: Memo) {
        // `E_last` могла отступить к точке другой загрузки.
        self.boot_id = self.machine.boot_id().cloned();
        let failover = Arc::new(Recovery {
            unit: self.unit.clone(),
            old: self.id.clone(),
            to,
            standby,
            boot_id: self.boot_id.clone().unwrap_or_default(),
            term: self.term,
            epoch,
            point,
            window: self.common.journal.opened(&self.unit),
            planned: self.machine.moving().is_some(),
            place: self.place.clone(),
            alarms: self.alarms.clone(),
            memo: Mutex::new(memo),
        });
        self.failover = Some(failover);
    }

    /// Где поднимать (ADR-0006): слышный резервный, иначе слышный воркер машины; не слышен ни один — живой по словам
    /// кластера, в том же порядке: перезагрузившийся воркер жив раньше, чем вернулся поток его хоста.
    fn choose(&self) -> String {
        let heard = |worker: &&String| self.common.link.heard(worker).0 && !self.common.silent(worker);
        let both = [&self.standby, &self.worker];
        let found = both.into_iter().find(heard).or_else(|| both.into_iter().find(|w| self.common.alive(w)));
        if found.is_none() {
            let (standby, worker) = (&self.standby, &self.worker);
            let text = format!("workers {standby} and {worker} are dead: waiting for standby {standby}");
            self.alarms.set(Cause::Workers, Some(text));
        }
        found.unwrap_or(&self.standby).clone()
    }

    /// Потери новых машин подряд: со второй — тревога до подтверждённой базовой точки. Защита брошена — что делать
    /// человеку.
    fn attempts(&self) {
        let lost = self.machine.lost();
        match &self.giving_up {
            Some((_, words)) if self.machine.state() == State::Failed => {
                words.iter().for_each(|words| self.alarms.last(words.clone()));
            }
            _ => {
                let repeated = (lost >= 2).then(|| format!("the new machine is lost again and again: {lost}"));
                self.alarms.set(Cause::Attempts, repeated);
            }
        }
    }

    /// Слова, с которыми защиту бросают.
    fn last_words(&self, why: &str) -> String {
        match self.machine.e_last() {
            Some((epoch, point)) => format!(
                "the new machine is lost again and again: {}; giving up: restore it by hand from point {} (epoch {epoch})",
                self.machine.lost(),
                point.0
            ),
            // Окно закроет базовая точка следующей защиты.
            None if self.machine.compaction().is_some() => {
                "the window cannot be closed: the machine was lost in it with no points left; protect it again"
                    .to_owned()
            }
            None => format!("the machine was lost before its first point: {why}; protect it again"),
        }
    }

    /// Удаляет все точки и диски старых машин и точки прошлого запуска: новая базовая подтверждена, поднимать из них больше
    /// нечего.
    fn clean(&mut self) {
        // Из `self.old` они уходят только удалёнными: конец защиты обрывает эту задачу. Диск кластер может не отдавать долго:
        // вторую уборку той же машины следующие базовые точки не заводят.
        let old: Vec<_> = self.old.iter().filter(|(id, _)| self.cleaning.insert(id.clone())).cloned().collect();
        let base = self.machine.e_last().map(|(epoch, point)| (epoch, point.clone()));
        let again = std::mem::take(&mut self.again);
        let littered = base.filter(|_| std::mem::take(&mut self.resumed) || again);
        if old.is_empty() && littered.is_none() {
            return;
        }
        let (common, id, unit, term) = (self.common.clone(), self.id.clone(), self.unit.clone(), self.term);
        self.spawn(async move {
            discard(&common, &old).await;
            if again {
                discard(&common, &leftovers(&common, &unit, term).await).await;
            }
            if let Some((epoch, base)) = littered {
                insist(&common, &id, || remove_all(&common, &id, Some(&base), epoch)).await;
            }
            Done::Cleaned(old.into_iter().map(|(id, _)| id).collect())
        });
    }

    /// Защита окончена (ADR-0021): точки машины удаляются, открытое окно закрывается, из `Status` машина пропадает. Агенту
    /// ничего не говорим: вывод остаётся запертым. Старые машины доделает разводка: их кластер может долго не отдавать.
    async fn retire(mut self, why: &'static str) {
        // Сначала оборвать вызовы в пути: запоздавший `Capture` оставил бы точку.
        self.jobs.shutdown().await;
        let mut term = self.term;
        if let Some(failover) = self.failover.take() {
            match failover.made() {
                // Защищали уже новую машину.
                Some(made) => past::join(&mut self.old, [(std::mem::replace(&mut self.id, made), Vec::new())]),
                // Поколение новой, а диски — у той, что теряли.
                None => term -= 1,
            }
        }
        let mut old = std::mem::take(&mut self.old);
        past::join(&mut old, leftovers(&self.common, &self.unit, term).await);
        conclude(&self.common, &old).await;
        discard(&self.common, &[(self.id.clone(), Vec::new())]).await;
        if self.common.settings.machine.relocate > 0 {
            drop_clean(&self.common, &self.unit).await;
        }
        // Приём закрыт до записи в журнал, чтобы новый `Protect` начал заново.
        self.inbox.close();
        self.gather();
        if let Some(kind) = self.common.journal.opened(&self.unit) {
            let base_epoch = self.machine.e_last().map_or(0, |(epoch, _)| epoch);
            self.tell(What::WindowClosed(proto::WindowClosed { kind: kind.into(), base_epoch }));
        }
        self.alarms.set(Cause::Attempts, None);
        self.alarms.set(Cause::Detached, None);
        self.alarms.clear();
        self.lift();
        let (from, to) = (self.state(), proto::State::Unspecified);
        tracing::info!(unit = self.unit, machine = self.id, ?from, why, "защита окончена");
        self.tell(What::State(proto::StateChanged { from: from.into(), to: to.into(), why: why.to_owned() }));
        self.common.journal.forget(&self.unit);
        self.turn_away(&Status::failed_precondition(format!("protection ended: {why}")));
        // Разводки нет — нет и контроллера: доделает следующий.
        let _ = self.common.left.send(old);
    }

    /// Снимает тревогу, оставшуюся от прежнего исполнителя или запуска: она о защите, которой уже нет.
    fn lift(&self) {
        if let Some(text) = self.common.journal.alarm(&self.unit) {
            self.tell(What::Alarm(proto::Alarm { text, raised: false }));
        }
    }

    /// Собирает пришедшие `Protect`; прочее пришедшее пропадает.
    fn gather(&mut self) {
        while let Ok(input) = self.inbox.try_recv() {
            if let Input::Protect { standby, reply } = input {
                self.waiting.push_back((standby, reply));
            }
        }
    }

    /// Отвечает отказом всем ждущим `Protect`.
    fn turn_away(&mut self, refusal: &Status) {
        let asked = self.checking.take().into_iter().chain(self.waiting.drain(..)).map(|(_, reply)| reply);
        for reply in asked.chain(self.agreed.drain(..)) {
            let _ = reply.try_send(Err(refusal.clone()));
        }
    }

    fn settle(&mut self, worker: String) {
        lock(&self.place).worker = Some(worker.clone());
        self.common.journal.update(&self.unit, |unit, _| unit.worker.clone_from(&worker));
        self.cramped &= worker == self.worker;
        self.worker = worker;
        self.check_cluster();
    }

    /// Защиту не начать: отвечаем всем, кто спросил до записи в журнал; повтор после неё начнёт заново. Приём остаётся
    /// открыт, только если защита видна в `Status`: её ещё могут снять.
    fn refuse(&mut self, refusal: &Status) {
        if self.common.journal.unit(&self.unit).is_none() {
            self.inbox.close();
        }
        self.gather();
        let why = refusal.message();
        // Тревога прежнего `FAILED` говорит, откуда поднимать руками; новый отказ узнает тот, кто звал.
        let words = (!self.again).then(|| format!("protection did not start: {why}"));
        self.giving_up = Some((why.to_owned(), words));
        self.apply(Event::Rejected, "");
        self.turn_away(refusal);
    }

    /// Разбирает ждущие `Protect` по одному: действует последний пришедший. Новый резервный воркер должен быть в кластере.
    /// Новая защита отвечает после подготовки, продолженная меняет резервный и до неё: прежний мог пропасть, а агент —
    /// молчать. Пока защиту бросают, `Protect` ждут: следующий за концом начнёт заново.
    fn stand_by(&mut self) {
        while self.checking.is_none() && !self.machine.giving_up() {
            if self.boot_id.is_some() {
                for reply in self.agreed.drain(..).rev() {
                    self.waiting.push_front((self.standby.clone(), reply));
                }
            } else if !self.resumed {
                return;
            }
            let Some((standby, reply)) = self.waiting.pop_front() else { return };
            let same = standby == self.standby;
            if same && self.boot_id.is_none() {
                self.agreed.push(reply);
                continue;
            }
            // Прошлому поколению выпускать нечего, а поднимают уже на выбранном (ADR-0006). Сверяем с показанным в
            // `Status`: с шага CREATED это уже будущий резервный.
            if self.failing_over() {
                let shown = self.common.journal.unit(&self.unit).is_some_and(|unit| unit.standby == standby);
                let refusal =
                    Status::failed_precondition("failover in progress: too late to change the standby worker");
                let _ = reply.try_send(if shown { Ok(()) } else { Err(refusal) });
                continue;
            }
            self.checking = Some((standby.clone(), reply));
            let (common, id) = (self.common.clone(), self.id.clone());
            self.spawn(async move {
                let limit = common.settings.cloud_timeout;
                let marked = async {
                    // О метке события может и не быть: повтор Protect читает запись сам (ADR-0021).
                    if let Some(why) = cloud::unprotected(common.cloud.machine(&id).await?.as_ref()) {
                        return Err(Failure::Refused(why.to_owned()));
                    }
                    if same {
                        return Ok(());
                    }
                    known_worker(&common, &standby).await?;
                    common.cloud.set_standby(&id, &standby, None).await
                };
                let fit = within(limit, marked).await.map_err(|why| match why {
                    Failure::Refused(why) => Status::failed_precondition(why),
                    Failure::Retry(why) => Status::unavailable(format!("the standby worker is not saved: {why}")),
                });
                Done::Standby(id, fit)
            });
        }
    }

    /// Тревоги о том, что вокруг машины: резервный воркер мёртв или тот же, где она, и её воркеру мало места в пуле.
    fn check_cluster(&mut self) {
        // До подготовки новой защиты в журнале может не быть.
        if self.boot_id.is_none() && !self.resumed {
            return;
        }
        let standby = &self.standby;
        let text = if *standby == self.worker {
            Some(format!("standby worker {standby} is where the machine runs: protected only from a VMM crash"))
        } else {
            self.common
                .gone(standby)
                .then(|| format!("standby worker {standby} is dead: nowhere to restore the machine"))
        };
        self.alarms.set(Cause::Standby, text);

        let (room, size) = {
            let pool = lock(&self.common.pool);
            (pool.room(&self.worker), pool.size)
        };
        let settings = &self.common.settings;
        let (low, enough) = (size / settings.pool_low, size / settings.pool_enough);
        self.cramped = room < low || self.cramped && room <= enough;
        // Сколько осталось сейчас, в тексте нет: каждое новое число было бы новой тревогой.
        let text = self.cramped.then(|| {
            format!(
                "the pool is running out of space: worker {} had less than {} GiB above the reserve, the alarm clears \
                 above {} GiB; at the reserve, disk writes stop, and the machine with them",
                self.worker,
                low >> 30,
                enough >> 30
            )
        });
        self.alarms.set(Cause::Pool, text);
    }

    /// Агент считает потери с запуска; меньше прежнего — это новый запуск.
    fn count_drops(&mut self, total: u32) {
        let new = total.checked_sub(self.dropped).unwrap_or(total);
        self.dropped = total;
        self.common.journal.update(&self.unit, |_, counters| counters.packets_dropped += u64::from(new));
    }

    /// Отдаёт автомату событие, пишет наблюдения и запускает действия.
    fn apply(&mut self, event: Event, why: &str) {
        self.time(&event);
        if matches!(event, Event::Failed(Action::Capture { .. })) {
            self.common.journal.update(&self.unit, |_, counters| counters.captures_refused += 1);
        }
        let rebooted = match &event {
            Event::Dirty { boot_id }
            | Event::Sealed { boot_id, .. }
            | Event::Status { boot_id, .. }
            | Event::Probed { boot_id, .. }
            | Event::Recounted { boot_id, .. }
            | Event::Prepared { boot_id, .. }
            | Event::Restored { boot_id, .. } => self.boot_id.as_ref() != Some(boot_id),
            _ => false,
        };
        let released = matches!(event, Event::Released { epoch } if epoch == self.trace.epoch);
        let closed = matches!(event, Event::Released { .. } | Event::ReleaseRefused { .. });
        let sealed = matches!(event, Event::Sealed { .. });
        let state = self.state();
        let status = matches!(event, Event::Status { .. });
        let confirmed = self.machine.e_last().map(|(epoch, _)| epoch);
        let window = self.machine.compaction();
        let busy = !self.machine.resting();
        let moving = self.machine.moving().is_some();
        let actions = self.machine.handle(self.began.elapsed(), event);
        // Тишина считается с конца эпохи или окна.
        if busy || !self.machine.resting() {
            self.quiet_since = Instant::now();
        }
        if self.machine.e_last().map(|(epoch, _)| epoch) != confirmed {
            self.last_changed(status);
            // Порт могли открыть уже после `Protect`.
            if status && self.machine.chain() == 0 {
                self.park();
            }
        }
        // Второй ответ на повторённый Release эпоху не закрывает: `since` уже снят.
        if released && self.trace.release.since.take().is_some() {
            self.epoch_done();
        }
        self.marked &= !closed;
        self.closing.take_if(|_| sealed);
        // Базовая точка новой машины выпущена.
        if closed && self.machine.chain() == 0 && self.state() != proto::State::Arming {
            self.clean();
        }
        self.windows(window);
        if self.machine.giving_up() && self.giving_up.is_none() {
            let why = if rebooted { REBOOTED } else { why };
            self.giving_up = Some((why.to_owned(), Some(self.last_words(why))));
        }
        self.attempts();
        if self.state() != state {
            let why = match why {
                _ if self.state() == proto::State::Failed && self.giving_up.is_some() => {
                    self.giving_up.take().map(|(why, _)| why).unwrap_or_default()
                }
                // В SUSPECT ведёт только пропавший heartbeat, какое бы событие ни застало машину с ним.
                _ if self.state() == proto::State::Suspect => format!("heartbeat of {} is lost", self.worker),
                "" if self.machine.moving().is_some() || moving && self.state() == proto::State::Protected => {
                    MOVE.to_owned()
                }
                _ if self.state() == proto::State::Restoring => match &self.failover {
                    Some(failover) if failover.detached() => {
                        "virtax does not remove the old machine, so its network cards are unplugged instead".to_owned()
                    }
                    _ => "the old machine is removed".to_owned(),
                },
                _ if self.state() == proto::State::Compacting && why.is_empty() => "compaction window".to_owned(),
                _ if rebooted => REBOOTED.to_owned(),
                "" => "base point confirmed".to_owned(),
                why => why.to_owned(),
            };
            self.changed(state, &why);
            if self.state() == proto::State::Fencing {
                self.verdict();
            }
        }
        for action in actions {
            self.act(action);
        }
    }

    /// E_last сменилась: подтверждена новая (`confirmed`) или отступила вместе с удалением точек.
    fn last_changed(&self, confirmed: bool) {
        let e_last = self.machine.e_last().map(|(epoch, point)| (epoch, point.0.clone()));
        if confirmed {
            self.alarms.set(Cause::Capture, None);
            self.alarms.set(Cause::Full, None);
        }
        self.common.journal.update(&self.unit, |unit, counters| {
            (unit.epoch, unit.point) = e_last.unwrap_or_default();
            unit.chain = self.machine.chain();
            counters.epochs += u64::from(confirmed);
        });
    }

    /// Пишет начало и конец окна (ADR-0014): открытие — до удаления первой точки, закрытие — когда гарантия вернулась:
    /// подтверждена новая базовая или из E_last поднята новая машина. `before` — окно до события.
    fn windows(&mut self, before: Option<Compaction>) {
        let e_last = self.machine.e_last().map(|(epoch, _)| epoch);
        let base = self.machine.base().unwrap_or_default();
        let opened = |window: Compaction| {
            let reason = match window.reason {
                Reason::Epochs => proto::WindowReason::Epochs,
                Reason::Idle => proto::WindowReason::Idle,
            };
            let base_epoch = if window.kind == Kind::Generation { base } else { 0 };
            What::WindowOpened(proto::WindowOpened {
                kind: wire(window.kind).into(),
                reason: reason.into(),
                base_epoch,
            })
        };
        match (self.machine.compaction(), self.common.journal.opened(&self.unit), e_last) {
            (Some(window), None, _) => self.tell(opened(window)),
            // Гарантия не вернулась, а стало хуже. Одно окно на оба вида в журнале не показать: потерю в полном прощают, а
            // откат дальше базовой точки в окне поколения — нет. Поэтому прежнее кончается, и тут же открыто полное.
            (Some(now), Some(kind), _) if before.is_some_and(|before| before.kind != now.kind) => {
                self.tell(What::WindowClosed(proto::WindowClosed { kind: kind.into(), base_epoch: base }));
                self.tell(opened(now));
                let generations = self.machine.generations();
                self.common.journal.update(&self.unit, |unit, _| unit.generation = generations);
                let text = "the generation window became a full compaction: a failure now loses memory".to_owned();
                self.alarms.set(Cause::Full, Some(text));
            }
            (None, Some(kind), Some(base_epoch)) => {
                self.tell(What::WindowClosed(proto::WindowClosed { kind: kind.into(), base_epoch }));
                let generations = self.machine.generations();
                self.common.journal.update(&self.unit, |unit, _| unit.generation = generations);
            }
            _ => {}
        }
    }

    /// Точка не готова за срок (A-36): раз на точку — в журнал, почему — в тревогу. Окно автомат откроет, только если
    /// причина — слои (ADR-0005).
    fn late(
        &mut self,
        point: PointId,
        read: Result<Option<Box<virtax::Machine>>, Failure>,
        agent: Option<StatusAnswer>,
    ) {
        if let Some(agent) = agent {
            self.count_drops(agent.dropped);
            // Точки перезагрузившейся машины может не быть никогда, а `Dirty` она пришлёт только с новым выводом.
            if self.boot_id.as_ref() != Some(&agent.boot_id) {
                return self.apply(Event::Dirty { boot_id: agent.boot_id }, "");
            }
        }
        let (why, event) = match read {
            Err(Failure::Retry(why) | Failure::Refused(why)) => {
                (Some(why), Event::Failed(Action::Explain { point: point.clone() }))
            }
            Ok(now) => {
                let waiting = now.as_ref().and_then(|now| now.waiting.clone()).filter(|why| why.contains(&point.0));
                self.done(self.machine.term(), Done::Machine(self.id.clone(), now));
                let layers = waiting.as_ref().is_some_and(|why| why.contains(cloud::LAYERS));
                let why = waiting.is_none().then(|| "the cluster does not say why".to_owned());
                (why, Event::Explained { point: point.clone(), layers })
            }
        };
        // Машину могли потерять или снять с защиты.
        if self.ended.is_some() || self.machine.awaited() != Some(&point) {
            return;
        }
        self.point_failed(self.trace.epoch, &point, "not ready in time".to_owned());
        // Названное кластером уже в тревоге.
        if let Some(why) = why {
            let ready = self.common.settings.machine.ready;
            self.alarms.set(Cause::Capture, Some(format!("point {} is not ready after {ready:?}: {why}", point.0)));
        }
        self.apply(event, "");
    }

    /// Кластер говорит, почему ждёт: текст о нашей точке — в тревогу. Решает всё равно срок (A-36).
    fn waiting(&self, waiting: Option<&str>) {
        let Some(point) = self.machine.awaited() else { return };
        if let Some(why) = waiting.filter(|why| why.contains(&point.0)) {
            self.alarms.set(Cause::Capture, Some(why.to_owned()));
        }
    }

    fn time(&mut self, event: &Event) {
        let trace = &mut self.trace;
        match *event {
            Event::Sealed { epoch, held, .. } if epoch == trace.epoch => {
                trace.packets = held;
                trace.seal.end();
            }
            Event::Captured { epoch, .. } if epoch == trace.epoch => {
                trace.capture.end();
                trace.ready.begin();
            }
            Event::PointReady { epoch, .. } if epoch == trace.epoch => trace.ready.end(),
            Event::Status { epoch, .. } if epoch == trace.epoch => trace.confirm.end(),
            Event::Released { epoch } if epoch == trace.epoch => trace.release.end(),
            _ => {}
        }
    }

    fn state(&self) -> proto::State {
        match self.machine.state() {
            State::Arming => proto::State::Arming,
            State::Protected => proto::State::Protected,
            State::Compacting => proto::State::Compacting,
            State::Suspect => proto::State::Suspect,
            State::Fencing => proto::State::Fencing,
            State::Restoring => proto::State::Restoring,
            State::Failed => proto::State::Failed,
        }
    }

    fn tell(&self, what: What) {
        self.common.journal.record(&self.unit, what);
    }

    fn changed(&self, from: proto::State, why: &str) {
        let to = self.state();
        tracing::info!(unit = self.unit, machine = self.id, ?from, ?to, why, "состояние");
        self.tell(What::State(proto::StateChanged { from: from.into(), to: to.into(), why: why.to_owned() }));
    }

    fn epoch_done(&self) {
        let (trace, chain) = (&self.trace, self.machine.chain());
        self.tell(What::Epoch(proto::EpochDone {
            term: self.term,
            epoch: trace.epoch,
            packets: trace.packets,
            seal_us: trace.seal.us(),
            capture_us: trace.capture.us(),
            ready_us: trace.ready.us(),
            confirm_us: trace.confirm.us(),
            release_us: trace.release.us(),
            chain,
            base: chain == 0,
        }));
    }

    /// События по каждой точке этого поколения с меткой эпохи: лишние автомат пропустит.
    fn points(&mut self, points: Vec<Point>) {
        for point in points {
            let Some(mark) = Mark::read(&point.labels).filter(|mark| mark.term == self.term) else { continue };
            let (epoch, id) = (mark.epoch, PointId(point.id.to_string()));
            match point.state {
                PointState::Ready => self.apply(Event::PointReady { epoch, point: id }, ""),
                PointState::Failed { why } => {
                    self.point_failed(epoch, &id, why);
                    self.apply(Event::PointFailed { epoch, point: id }, "");
                }
                _ => {}
            }
        }
    }

    /// Пишет проваленную точку текущей эпохи — один раз, от кластера она или по сроку.
    fn point_failed(&mut self, epoch: u64, point: &PointId, why: String) {
        if epoch == self.trace.epoch && self.trace.failed.insert(point.0.clone()) {
            self.tell(What::PointFailed(proto::PointFailed { epoch, point: point.0.clone(), why }));
        }
    }

    fn read_points(&mut self) {
        let (common, id) = (self.common.clone(), self.id.clone());
        self.reread("точки не прочитаны", move || {
            let (common, id) = (common.clone(), id.clone());
            async move { common.cloud.points(&id).await.map(Done::Points) }
        });
    }

    fn look(&mut self) {
        let (common, id) = (self.common.clone(), self.id.clone());
        self.reread("машина не прочитана", move || {
            let (common, id) = (common.clone(), id.clone());
            async move {
                let now = common.cloud.machine(&id).await?;
                Ok(Done::Machine(id, now.map(Box::new)))
            }
        });
    }

    /// Пропустить прочитанное нельзя: повторяем, пока не выйдет.
    fn reread<F>(&mut self, what: &'static str, read: impl Fn() -> F + Send + 'static)
    where
        F: Future<Output = Result<Done, Failure>> + Send,
    {
        let (settings, id) = (self.common.settings, self.id.clone());
        self.spawn(async move {
            loop {
                match within(settings.cloud_timeout, read()).await {
                    Ok(done) => return done,
                    Err(why) => tracing::warn!(machine = id, ?why, what),
                }
                tokio::time::sleep(settings.machine.retry).await;
            }
        });
    }

    /// Стоянку заводим заранее, а не посреди failover (ADR-0017): там её только ищут.
    fn park(&mut self) {
        if self.failing_over() {
            return;
        }
        if let Some(again) = &mut self.parking {
            *again = true;
            return;
        }
        self.parking = Some(false);
        let (common, id) = (self.common.clone(), self.id.clone());
        self.spawn(async move { Done::Parked(parking(&common, &id).await) });
    }

    /// Пока вместо потока хоста запасной путь, `OutputDirty` никто не скажет: спрашиваем агента сами (ADR-0013). При
    /// живом потоке спрашиваем редко и только в тишине: `Door` может молчать (ADR-0019).
    fn poll(&mut self) {
        if self.boot_id.is_none() || self.failing_over() {
            return;
        }
        let settings = self.common.settings;
        if let Some(why) = self.alarms.absent(&self.worker, settings.agent_gone) {
            return self.apply(Event::NodeDead, &why);
        }
        let around = self.common.link.around(&self.worker);
        if !around {
            self.missed = 0;
            // Пропажу, найденную опросом, `Link` не видел и возврата не пришлёт: первый поток воркера пропажи не знал.
            if self.machine.silent() && !self.common.silent(&self.worker) {
                self.apply(Event::HeartbeatBack, "the host stream is open");
            }
        }
        let quiet = self.machine.resting() && self.quiet_since.elapsed() >= settings.door;
        // Молчащего агента спрашиваем и посреди эпохи: о пропавшей машине больше никто не скажет (ADR-0022).
        let due = around || quiet || self.alarms.unheard(settings.door);
        if self.polling || !due {
            return;
        }
        self.polling = true;
        let asked = (!around).then(|| {
            self.quiet_since = Instant::now();
            self.quiet_since
        });
        let (common, alarms) = (self.common.clone(), self.alarms.clone());
        let (id, worker) = (self.id.clone(), self.worker.clone());
        self.spawn(async move {
            let answer = ask(&common, &alarms, &worker, &id, &StatusRequest {}).await;
            match asked {
                Some(asked) => Done::Listened(asked, answer.ok()),
                None => Done::Polled(answer),
            }
        });
    }

    fn act(&mut self, action: Action) {
        if matches!(&action, Action::RemovePoint(point) if Some(&point.0) == self.anchor.as_ref()) {
            return;
        }
        if let Action::Stay(why) = action {
            tracing::info!(unit = self.unit, why, "переезд на короткий диск отложен");
            return;
        }
        let trace = &mut self.trace;
        match &action {
            Action::Seal { epoch, .. } => {
                if trace.epoch != *epoch {
                    *trace = Trace { epoch: *epoch, ..Trace::default() };
                }
                trace.seal.begin();
            }
            Action::Capture { .. } => trace.capture.begin(),
            Action::Status { .. } => trace.confirm.begin(),
            Action::Release { .. } => trace.release.begin(),
            // Метка окна встаёт до удаления первой точки, а снимается раньше всего, что делают после окна.
            Action::Probe { .. } => self.marked = true,
            Action::Prepare
            | Action::RemovePoint(_)
            | Action::Explain { .. }
            | Action::Compact { .. }
            | Action::Recount { .. }
            | Action::Copy { .. }
            | Action::Stay(_)
            | Action::Fence { .. }
            | Action::Restore { .. }
            | Action::GiveUp => {}
        }
        let (common, id, worker) = (self.common.clone(), self.id.clone(), self.worker.clone());
        let unit = self.unit.clone();
        let boot_id = self.boot_id.clone().unwrap_or_default();
        let standby = self.standby.clone();
        let failover = self.failover.clone();
        let alarms = self.alarms.clone();
        let resumed = self.resumed;
        // Попытки кончаются решением на точке, а без неё потеряна сама машина.
        let decided = self.anchor.clone().filter(|_| self.machine.e_last().is_some()).map(|point| (point, self.term));
        let words = self.giving_up.as_ref().and_then(|(_, words)| words.clone()).unwrap_or_default();
        let opened = self.common.journal.opened(&self.unit);
        let (marked, closing) = (self.marked, self.closing.clone());
        self.spawn(async move {
            let marking = async {
                match (&action, closing) {
                    (Action::Probe { upto }, _) => common.cloud.set_window(&id, opened.map(|kind| (kind, *upto))).await,
                    (Action::Release { .. } | Action::RemovePoint(_), _) if marked && opened.is_none() => {
                        common.cloud.set_window(&id, None).await
                    }
                    (Action::Seal { .. }, Some(failover)) => failover.close_window(&common).await,
                    _ => Ok(()),
                }
            };
            if let Err(why) = within(common.settings.cloud_timeout, marking).await {
                tracing::warn!(machine = id, ?why, "метка окна не записана");
                return Done::Event(Event::Failed(action));
            }
            match (action, failover) {
                (Action::Prepare, _) => prepare(&common, &id, &standby, resumed).await,
                (Action::Copy { point, writes }, _) => copy(&common, point, Clean { unit, boot_id, writes }).await,
                (Action::GiveUp, failover) => {
                    // Переезд новую машину не создал, а прежнюю удалили мы: её записи нет не из-за человека.
                    let removed = failover.is_some();
                    give_up(&common, &alarms, &id, removed, decided, words).await
                }
                (action @ (Action::Fence { .. } | Action::Restore { .. }), Some(failover)) => {
                    recover(&common, &failover, action).await
                }
                (action, _) => perform(&common, &alarms, (&id, &worker), boot_id, action).await,
            }
        });
    }
}

/// Шаг failover; отказ — `Failed`, повторит автомат.
async fn recover(common: &Common, failover: &Recovery, action: Action) -> Done {
    let step = async {
        if matches!(action, Action::Fence { .. }) {
            return Ok(failover.fence(common).await?.map_or(Done::Event(Event::Fenced), Done::Unprotected));
        }
        if let Some(why) = failover.called_off(common).await? {
            return Ok(Done::Unprotected(why));
        }
        failover.restore(common).await.map(|raised| Done::Restored(Box::new(raised)))
    };
    let done = step.await;
    failover.settle(common, &done);
    done.unwrap_or_else(|why| {
        tracing::warn!(unit = failover.unit, ?action, ?why, "шаг failover не вышел");
        Done::Event(Event::Failed(action))
    })
}

/// Чистая копия дисков точки вместо прежних (ADR-0023). Срок — на всё: следующее окно ждёт конца.
async fn copy(common: &Common, point: PointId, clean: Clean) -> Done {
    let cloud = common.cloud.failover();
    let copying = async {
        let taken = cloud.copy_clean(&point.0, &clean).await?;
        cloud.drop_clean(&clean.unit, Some(&clean)).await.map(|()| taken)
    };
    match within(common.settings.cloud_timeout, copying).await {
        Ok((term, epoch)) => Done::Event(Event::Copied { point, term, epoch }),
        Err(why) => {
            tracing::warn!(unit = clean.unit, point = point.0, ?why, "чистая копия диска не сделана");
            Done::Event(Event::Failed(Action::Copy { point, writes: clean.writes }))
        }
    }
}

/// Пишет, что защита брошена, — на точку с решением `decided` или на саму машину. Показывают это после: пока не записано,
/// человек ничего не знает и руками ничего не поднял. Снятую с защиты не бросают, а кончают (ADR-0021).
async fn give_up(
    common: &Common,
    alarms: &Alarms,
    id: &str,
    removed: bool,
    decided: Option<(String, u64)>,
    words: String,
) -> Done {
    let limit = common.settings.cloud_timeout;
    let written = async {
        if !removed && let Some(why) = cloud::unprotected(within(limit, common.cloud.machine(id)).await?.as_ref()) {
            return Ok(Done::Unprotected(why));
        }
        match decided {
            Some((point, term)) => within(limit, common.cloud.failover().end(&point, term, End::Failed(words))).await?,
            None => within(limit, common.cloud.set_failed(id, &words)).await?,
        }
        Ok(Done::Event(Event::GivenUp))
    };
    let why = match written.await {
        Ok(done) => return done,
        Err(Failure::Retry(why) | Failure::Refused(why)) => why,
    };
    tracing::warn!(machine = id, why, "конец защиты не записан");
    alarms.set(Cause::Failover, Some(format!("the end of protection is not saved: {why}")));
    Done::Event(Event::Failed(Action::GiveUp))
}

/// Вызов агента; молчание идёт в общий отсчёт.
pub(crate) async fn ask<C: GuardCall>(
    common: &Common,
    alarms: &Alarms,
    worker: &str,
    machine: &str,
    request: &C,
) -> Result<C::Answer, Status> {
    let began = Instant::now();
    let answer = common.link.call(worker, machine, request, common.settings.agent_timeout).await;
    alarms.heard(began, answer.as_ref().err(), common.settings.agent_silent);
    answer
}

/// Один вызов действия; отказ — `Failed`, повторит автомат.
async fn perform(
    common: &Common,
    alarms: &Alarms,
    (id, worker): (&str, &str),
    boot_id: String,
    action: Action,
) -> Done {
    let cloud = &common.cloud;
    let limit = common.settings.cloud_timeout;
    let status = || ask(common, alarms, worker, id, &StatusRequest {});
    let counted = async |event: &(dyn Fn(String, Option<u64>) -> Event + Sync)| {
        let now = status().await.map_err(said)?;
        Ok(Done::Checked(event(now.boot_id, now.disk_writes), now.dropped))
    };
    let done = match &action {
        Action::Seal { term, epoch } => {
            let asked = SealRequest { term: *term, epoch: *epoch };
            ask(common, alarms, worker, id, &asked).await.map_err(said).map(|answer| {
                let proto::SealAnswer { held, boot_id, run } = answer;
                Done::Event(Event::Sealed { epoch: *epoch, held, boot_id, run })
            })
        }
        Action::Capture { term, epoch } => {
            let mark = Mark { term: *term, epoch: *epoch, boot_id };
            let taken = within(limit, cloud.capture(id, &mark)).await;
            taken.map(|point| Done::Captured(*epoch, Box::new(point)))
        }
        Action::Status { epoch } => counted(&|boot_id, writes| Event::Status { epoch: *epoch, boot_id, writes }).await,
        Action::Probe { upto } => counted(&|boot_id, writes| Event::Probed { upto: *upto, boot_id, writes }).await,
        Action::Recount { point, .. } => {
            counted(&|boot_id, writes| Event::Recounted { point: point.clone(), boot_id, writes }).await
        }
        Action::Explain { point } => {
            let (read, agent) = tokio::join!(within(limit, cloud.machine(id)), status());
            Ok(Done::Late(point.clone(), read.map(|now| now.map(Box::new)), agent.ok()))
        }
        Action::Release { term, epoch, run } => {
            let asked = ReleaseRequest { term: *term, epoch: *epoch, run: run.clone() };
            match ask(common, alarms, worker, id, &asked).await {
                Ok(_) => Ok(Done::Event(Event::Released { epoch: *epoch })),
                Err(status) if status.code() == Code::FailedPrecondition => {
                    Ok(Done::Event(Event::ReleaseRefused { epoch: *epoch }))
                }
                Err(status) => Err(said(status)),
            }
        }
        Action::RemovePoint(point) => {
            let removed = within(limit, cloud.remove_point(&point.0)).await;
            // Удачное удаление автомату не нужно: `Tick` ничего не меняет раньше срока.
            removed.map(|()| Done::Event(Event::Tick))
        }
        Action::Compact { keep, upto } => {
            let removed = remove_all(common, id, keep.as_ref(), *upto).await;
            removed.map(|()| Done::Event(Event::Compacted { epoch: *upto }))
        }
        Action::Prepare | Action::Copy { .. } | Action::Fence { .. } | Action::Restore { .. } | Action::GiveUp => {
            unreachable!("не отдельный вызов")
        }
        Action::Stay(_) => unreachable!("не вызов"),
    };
    done.unwrap_or_else(|why| {
        tracing::warn!(machine = id, ?action, ?why, "действие не вышло");
        Done::Event(Event::Failed(action))
    })
}

/// Заводит стоянку с картами под все порты машины; без портов она не нужна. Срок — на весь вызов: пустой диск делает один
/// воркер, и пока он мёртв, диск готов не станет.
async fn parking(common: &Common, id: &str) -> Result<(), Failure> {
    let (cloud, limit) = (common.cloud.failover(), common.settings.cloud_timeout);
    let ports = within(limit, cloud.ports(id)).await?;
    // Два порта бывают на одной карте, а двух карт с одним именем у машины не бывает.
    let nets: BTreeSet<_> = ports.into_iter().filter_map(|port| port.to).map(|to| to.net).collect();
    if nets.is_empty() {
        return Ok(());
    }
    let nets: Vec<_> = nets.into_iter().collect();
    within(limit, cloud.parking(&nets)).await.map(drop)
}

/// Все точки машины, кроме `keep` и снятых после эпохи `upto`.
async fn remove_all(common: &Common, id: &str, keep: Option<&PointId>, upto: u64) -> Result<(), Failure> {
    let limit = common.settings.cloud_timeout;
    let mut points = within(limit, common.cloud.points(id)).await?;
    points.sort_by_key(|point| failover::decided(&point.labels));
    for point in points {
        let kept = keep.is_some_and(|keep| keep.0 == point.id.to_string());
        if !kept && Mark::read(&point.labels).is_none_or(|mark| mark.epoch <= upto) {
            within(limit, common.cloud.remove_point(point.id.as_ref())).await?;
        }
    }
    Ok(())
}

fn wire(kind: Kind) -> proto::WindowKind {
    match kind {
        Kind::Generation => proto::WindowKind::Generation,
        Kind::Full => proto::WindowKind::Full,
    }
}

pub(crate) fn kind(wire: proto::WindowKind) -> Option<Kind> {
    [Kind::Generation, Kind::Full].into_iter().find(|kind| self::wire(*kind) == wire)
}

fn said(status: Status) -> Failure {
    Failure::Retry(status.to_string())
}

/// Проверяет машину и резервный воркер, даёт ей агента и дожидается его ответа. Отказ — словами для человека. `resumed` —
/// защиту начал прошлый запуск: тогда ищем, не потеряна ли машина, а метки и резервный не трогаем — негодный только тревога.
async fn prepare(common: &Common, id: &str, standby: &str, resumed: bool) -> Done {
    let refused = |why: String| Done::Prepared(Err(Status::failed_precondition(why)));
    let mut last = "the cluster did not answer".to_owned();
    let (mut absence, mut led) = (Absence::default(), None);
    let trying = async {
        loop {
            match attempt(common, id, standby, resumed, &mut absence, &mut led).await {
                Ok(done) => return done,
                Err(Failure::Refused(why)) => return refused(why),
                Err(Failure::Retry(why)) => last = why,
            }
            tokio::time::sleep(common.settings.machine.retry).await;
        }
    };
    let limit = common.settings.arm_within;
    let done = tokio::time::timeout(limit, trying).await;
    done.unwrap_or_else(|_| refused(format!("the machine is not ready after {limit:?}: {last}")))
}

/// Резервным может быть только воркер кластера.
async fn known_worker(common: &Common, name: &str) -> Result<(), Failure> {
    if common.read_nodes().await?.iter().any(|node| node.name == name) {
        return Ok(());
    }
    Err(Failure::Refused(format!("no such standby worker: {name}")))
}

/// Одна попытка подготовки. `led` — вели ли машину раньше. Решает первая попытка, до своей метки, а прочие помнят: они
/// видят уже её.
async fn attempt(
    common: &Common,
    id: &str,
    standby: &str,
    resumed: bool,
    absence: &mut Absence,
    led: &mut Option<bool>,
) -> Result<Done, Failure> {
    let refused = |why: String| Err(Failure::Refused(why));
    let cloud = &common.cloud;
    let machine = cloud.machine(id).await?;
    if let Some(why) = cloud::unprotected(machine.as_ref()).filter(|_| resumed) {
        return Ok(Done::Unprotected(why));
    }
    let Some(machine) = machine else {
        return Ok(Done::Prepared(Err(Status::not_found(format!("no such machine: {id}")))));
    };
    let led = *led.get_or_insert_with(|| resumed || machine.labels.contains_key(TERM));
    if resumed {
        common.read_nodes().await?;
        if machine.phase == Phase::Stopped {
            return Ok(Done::Lost("the machine stopped while no controller was running".to_owned()));
        }
        if let Some(worker) = machine.on.as_ref().filter(|on| !common.alive(on.as_ref())) {
            return Ok(Done::Lost(format!("node {worker} is dead")));
        }
    }
    if let Some(why) = cloud::unprotected(Some(&machine)) {
        return refused(format!("{why}: protection of this machine has ended"));
    }
    if machine.shape.kind != virtax::Kind::Oci {
        return refused("not an oci machine: the agent cannot run in it".to_owned());
    }
    let (Phase::Running, Some(worker)) = (machine.phase, &machine.on) else {
        return refused("the machine is not running".to_owned());
    };
    let worker = worker.to_string();
    if !resumed {
        known_worker(common, standby).await?;
        nameable(common, &machine).await?;
    }
    cloud.add_guest(id).await?;
    let began = Instant::now();
    let asked = common.link.call(&worker, id, &StatusRequest {}, common.settings.agent_timeout).await;
    absence.heard(began, asked.as_ref().err());
    if let Some(why) = absence.lost(&worker, common.settings.agent_gone).filter(|_| resumed) {
        return Ok(Done::Lost(why));
    }
    let status = asked.map_err(|e| Failure::Retry(format!("the agent does not answer: {}", e.message())))?;
    if !status.fault.is_empty() {
        return refused(format!("the agent does not hold output: {}", status.fault));
    }
    let marked = cloud::term(&machine.labels);
    // Метку новой защиты могли стереть, а агент прежний `term` помнит и меньший не примет.
    let term = if resumed { marked } else { marked.max(status.term) };
    if !resumed {
        cloud.set_standby(id, standby, Some((&status.boot_id, term))).await?;
        // Машину, на которой вышли попытки, защищают заново: брошенный failover кончен.
        if let Some(point) = machine.labels.get(FROM) {
            cloud.failover().end(point, marked, End::Protected).await?;
        }
    }
    let e_last = machine.labels.get(failover::E_LAST).and_then(|epoch| epoch.parse().ok());
    let known = taken(&cloud.points(id).await?, &status, cloud::window_epoch(&machine.labels)).max(e_last.unwrap_or(0));
    // Без следов прежней защиты пропускать нечего, а следующий запуск начал бы с того же номера.
    let epoch = known + if led || known > 0 { UNSEEN } else { 0 };
    let (boot_id, dropped, writes, name) = (status.boot_id, status.dropped, status.disk_writes, machine.name);
    Ok(Done::Prepared(Ok(Armed { worker, boot_id, term, epoch, name, dropped, e_last, writes })))
}

/// Failover создаёт машину с теми же адресами, а первый, второй и последний в своём блоке сети virtax раздаёт сам, но
/// назвать при `Create` не даёт (A-44): защита такой машины была бы ложной.
async fn nameable(common: &Common, machine: &virtax::Machine) -> Result<(), Failure> {
    for device in &machine.shape.devices {
        let virtax::Device::Net(net) = device else { continue };
        let Some(range) = common.cloud.range(net.network.as_ref()).await? else { continue };
        if let Some(address) = net.address.as_deref().filter(|address| reserved(&range, address)) {
            return Err(Failure::Refused(format!(
                "address {address} of card {} is the first, second or last one in network {range}: virtax does not let \
                 Create name it, so a failover could not restore the machine. Create the machine with an explicit \
                 address or use a network without a range",
                net.name
            )));
        }
    }
    Ok(())
}

/// Первый, второй или последний адрес блока `a.b.c.d/n`.
fn reserved(range: &str, address: &str) -> bool {
    let parsed = || {
        let (base, prefix) = range.split_once('/')?;
        let host = u32::MAX.checked_shr(prefix.parse().ok()?).unwrap_or(0);
        let first = u32::from(base.parse::<Ipv4Addr>().ok()?) & !host;
        Some([first, first.saturating_add(1), first | host].contains(&address.parse::<Ipv4Addr>().ok()?.into()))
    };
    parsed().unwrap_or(false)
}

/// Последний известный номер эпохи (ADR-0026): для неё есть точка, её запечатал агент или это `noted` — из метки окна, а у
/// поднятой машины `E_last`.
pub(crate) fn taken(points: &[Point], status: &StatusAnswer, noted: u64) -> u64 {
    let marks = points.iter().filter_map(|point| Mark::read(&point.labels));
    marks.map(|mark| mark.epoch).fold(status.sealed.max(noted), u64::max)
}

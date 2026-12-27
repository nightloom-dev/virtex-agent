//! Все защищаемые машины и разводка событий: что пришло от хостов и кластера, отдаётся исполнителю своей машины.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use contracts::lazarus::{self as proto, State, Worker};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tonic::Status;
use virtax::Machine;

use crate::access::Workers;
use crate::cloud::{Cloud, CloudEvent, Failure, Node, Pool};
use crate::journal::Journal;
use crate::link::{Link, LinkEvent};
use crate::machine;
use crate::past::{self, Gone, Past};
use crate::unit::{self, Input, Reply, within};

/// Сроки исполнителя. Значения по умолчанию — догадки, не замеры.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub machine: machine::Settings,
    /// Вызов кластера, дольше которого не ждём.
    pub cloud_timeout: Duration,
    /// Вызов агента.
    pub agent_timeout: Duration,
    /// Сколько при защите и после failover ждать, пока агент ответит.
    pub arm_within: Duration,
    /// Сколько ждать `running` новой машины до тревоги.
    pub start_within: Duration,
    /// Как часто звать `Status`, пока вместо потока хоста запасной путь (ADR-0013).
    pub poll: Duration,
    /// Сколько `PROTECTED` без `Dirty` и эпохи, пока не спросим `Status` и при живом потоке (ADR-0019).
    pub door: Duration,
    /// Сколько вызовы агента не проходят подряд до тревоги (A-46).
    pub agent_silent: Duration,
    /// Сколько хост живого воркера подряд отвечает, что машины на нём нет, пока она не потеряна (ADR-0022).
    pub agent_gone: Duration,
    /// Сколько после `Stop` старую машину не удалить, пока у неё не снимут карты. Раз в столько же её потом пробуют
    /// удалить снова (ADR-0022).
    pub remove_within: Duration,
    /// Как часто читать место в пуле.
    pub pool_every: Duration,
    /// Тревога, когда воркеру машины доступно меньше такой доли пула сверх запаса: 8 — восьмой (A-37).
    pub pool_low: u64,
    /// Тревога снята, когда стало больше такой доли: 4 — четверти.
    pub pool_enough: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            machine: machine::Settings::default(),
            cloud_timeout: Duration::from_secs(10),
            agent_timeout: Duration::from_secs(1),
            arm_within: Duration::from_secs(30),
            start_within: Duration::from_secs(30),
            poll: Duration::from_millis(100),
            door: Duration::from_secs(2),
            agent_silent: Duration::from_secs(10),
            agent_gone: Duration::from_secs(10),
            remove_within: Duration::from_secs(5),
            pool_every: Duration::from_secs(10),
            pool_low: 8,
            pool_enough: 4,
        }
    }
}

/// Что исполнители и разводка знают вместе.
pub(crate) struct Common {
    pub(crate) cloud: Arc<dyn Cloud>,
    pub(crate) link: Link,
    pub(crate) settings: Settings,
    pub(crate) journal: Arc<Journal>,
    /// Воркеры, как их последний раз назвал кластер.
    nodes: Mutex<Vec<Node>>,
    /// Воркеры, чей heartbeat сейчас пропал.
    silent: Mutex<HashSet<String>>,
    /// Место в пуле, как его прочитали в последний раз; пока не прочли — пустой.
    pub(crate) pool: Mutex<Pool>,
    /// Отделили ещё одну старую машину.
    pub(crate) detached: Notify,
    /// Сюда — старые машины законченных защит: чего кластер не дал удалить сразу, доделают без исполнителя.
    pub(crate) left: mpsc::UnboundedSender<Vec<Gone>>,
}

impl Common {
    pub(crate) fn silent(&self, worker: &str) -> bool {
        lock(&self.silent).contains(worker)
    }

    /// Жив ли воркер по последним словам кластера.
    pub(crate) fn alive(&self, worker: &str) -> bool {
        lock(&self.nodes).iter().any(|node| node.name == worker && node.alive)
    }

    /// Кластер не числит этого воркера среди живых; пока узлов не прочли — неизвестно, и ответ «нет».
    pub(crate) fn gone(&self, worker: &str) -> bool {
        !lock(&self.nodes).is_empty() && !self.alive(worker)
    }

    pub(crate) async fn read_nodes(&self) -> Result<Vec<Node>, Failure> {
        let nodes = self.cloud.nodes().await?;
        lock(&self.nodes).clone_from(&nodes);
        Ok(nodes)
    }
}

/// Где защита сейчас: по этому ей отдают события. Пишет исполнитель.
pub(crate) struct Place {
    /// Текущая машина; после failover — не та, чьим id названа защита.
    pub(crate) machine: String,
    /// Пока не подготовлена — пусто.
    pub(crate) worker: Option<String>,
}

struct Unit {
    inbox: mpsc::UnboundedSender<Input>,
    place: Arc<Mutex<Place>>,
}

type Units = Arc<Mutex<HashMap<String, Unit>>>;

/// `Protect`, пришедшие раньше, чем прочитаны защиты прошлого запуска: такой начал бы заново то, что надо продолжить.
/// `None` — уже прочитаны.
type Early = Arc<Mutex<Option<Vec<(String, String, Reply)>>>>;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Защищаемые машины одного контроллера. Уронили — всё останавливается.
pub struct Fleet {
    common: Arc<Common>,
    units: Units,
    early: Early,
    /// Разводка; гаснет вместе с ручкой.
    _routing: JoinSet<()>,
}

impl Fleet {
    /// `heard` — канал того же `link`; `table` — `LAZARUS_WORKER_ADDRS` для [`Workers::new`]. Защиты прошлого запуска
    /// продолжаются с того места, где он их оставил, и видны в журнале при любом исходе.
    pub fn start(
        cloud: Arc<dyn Cloud>,
        link: Link,
        heard: mpsc::UnboundedReceiver<LinkEvent>,
        table: String,
        settings: Settings,
    ) -> Self {
        let (journal, nodes, silent, pool, detached) = Default::default();
        let (left, leaving) = mpsc::unbounded_channel();
        let common = Arc::new(Common { cloud, link, settings, journal, nodes, silent, pool, detached, left });
        let units = Units::default();
        let stale = Arc::new(Notify::new());
        let mut routing = JoinSet::new();
        routing.spawn(route_link(common.clone(), units.clone(), heard));
        routing.spawn(route_cloud(common.clone(), common.cloud.events(), units.clone(), stale.clone()));
        routing.spawn(follow_nodes(common.clone(), units.clone(), stale, table));
        routing.spawn(follow_pool(common.clone(), units.clone()));
        routing.spawn(clean_up(common.clone(), leaving));
        let early: Early = Arc::new(Mutex::new(Some(Vec::new())));
        routing.spawn(restore(common.clone(), units.clone(), early.clone()));
        Self { common, units, early, _routing: routing }
    }

    /// Начать защиту. В канал придёт ответ, когда агент в машине ответил и держит вывод, или отказ; базовая точка
    /// готовится дальше, конец виден в журнале. `machine` — id защиты или текущей машины. Повтор для защищаемой машины
    /// меняет резервный воркер, после `FAILED` начинает заново под прежним id защиты. Во время failover резервному,
    /// который показан в `Status`, — успех, другому — отказ (ADR-0006).
    pub fn protect(&self, machine: &str, standby: &str) -> mpsc::Receiver<Result<(), Status>> {
        let (reply, answered): (Reply, _) = mpsc::channel(1);
        match lock(&self.early).as_mut() {
            Some(early) => early.push((machine.to_owned(), standby.to_owned(), reply)),
            None => protect(&self.common, &self.units, machine, standby.to_owned(), reply),
        }
        answered
    }

    /// События и состояние защищаемых машин.
    pub fn journal(&self) -> &Arc<Journal> {
        &self.common.journal
    }

    /// Воркеры кластера: жив ли по словам virtax и слышен ли его хост.
    pub fn workers(&self) -> Vec<Worker> {
        let nodes = lock(&self.common.nodes).clone();
        let worker = |node: Node| {
            let (linked, silent) = self.common.link.heard(&node.name);
            let silent_ms = u32::try_from(silent.as_millis()).unwrap_or(u32::MAX);
            Worker { name: node.name, alive: node.alive, linked, silent_ms }
        };
        nodes.into_iter().map(worker).collect()
    }
}

fn protect(common: &Arc<Common>, units: &Units, machine: &str, standby: String, reply: Reply) {
    let mut units = lock(units);
    let found = units.iter().find(|(id, unit)| *id == machine || lock(&unit.place).machine == machine);
    if let Some((_, unit)) = found.filter(|(_, unit)| !unit.inbox.is_closed()) {
        // Исполнитель, не успевший прочитать, уронит `reply`: спросивший это увидит.
        let _ = unit.inbox.send(Input::Protect { standby, reply });
    } else {
        begin(common, &mut units, machine.to_owned(), machine.to_owned(), (standby, Some(reply)), None);
    }
}

/// Заводит исполнителя машины на место прежнего. `id` — защиты.
fn begin(
    common: &Arc<Common>,
    units: &mut HashMap<String, Unit>,
    id: String,
    machine: String,
    asked: (String, Option<Reply>),
    past: Option<Past>,
) {
    // Закончившая запись держит id своей последней машины и перехватила бы события новой.
    units.retain(|_, unit| !unit.inbox.is_closed());
    let (inbox, received) = mpsc::unbounded_channel();
    let place = Arc::new(Mutex::new(Place { machine, worker: None }));
    units.insert(id.clone(), Unit { inbox, place: place.clone() });
    tokio::spawn(unit::run(common.clone(), id, asked, past, place, received));
}

/// Продолжает защиты прошлого запуска (ADR-0007), потом разбирает `Protect`, пришедшие раньше.
async fn restore(common: Arc<Common>, units: Units, early: Early) {
    let began = Instant::now();
    let all = loop {
        match within(common.settings.cloud_timeout, common.cloud.everything()).await {
            Ok(all) => break all,
            Err(why) => tracing::warn!(?why, "защиты прошлого запуска не прочитаны"),
        }
        if began.elapsed() >= common.settings.arm_within {
            for (_, _, reply) in lock(&early).iter_mut().flat_map(|early| early.drain(..)) {
                let _ = reply.try_send(Err(Status::unavailable("the cluster does not answer")));
            }
        }
        tokio::time::sleep(common.settings.machine.retry).await;
    };
    let (pasts, ended) = past::read(&all);
    let copied = if common.settings.machine.relocate > 0 { &pasts[..] } else { &[] };
    let stray = past::stray_copies(&all, copied);
    for past in pasts {
        common.journal.expect(&past);
        let (id, machine, standby) = (past.unit.clone(), past.machine.clone(), past.standby.clone());
        begin(&common, &mut lock(&units), id, machine, (standby, None), Some(past));
    }
    for (machine, standby, reply) in lock(&early).take().into_iter().flatten() {
        protect(&common, &units, &machine, standby, reply);
    }
    let copies = async {
        for unit in &stray {
            unit::drop_clean(&common, unit).await;
        }
    };
    let discarded = async {
        unit::conclude(&common, &ended).await;
        unit::discard(&common, &ended).await;
    };
    // Не раньше: диски отделённой машины нужны failover, который прошлый запуск не довёл.
    tokio::join!(discarded, copies, bury(&common, &units));
}

/// Доделывает уборку законченных защит, каждую отдельно. Не кончается.
async fn clean_up(common: Arc<Common>, mut leaving: mpsc::UnboundedReceiver<Vec<Gone>>) {
    let mut jobs = JoinSet::new();
    while let Some(gone) = leaving.recv().await {
        let common = common.clone();
        jobs.spawn(async move { unit::discard(&common, &gone).await });
        while jobs.try_join_next().is_some() {}
    }
}

/// Удаляет отделённые машины вместе с дисками, как только virtax даст, и говорит защитам, какие ещё остались (ADR-0022).
/// Не кончается.
async fn bury(common: &Common, units: &Units) {
    // Прочитанное помнится: у машины, удалённой только что, могли остаться диски.
    let mut left: BTreeMap<String, Machine> = BTreeMap::new();
    loop {
        let read = within(common.settings.cloud_timeout, common.cloud.failover().detached()).await;
        let unread = read.is_err();
        match read {
            Ok(read) => left.extend(read.into_iter().map(|machine| (machine.id.to_string(), machine))),
            Err(why) => tracing::warn!(?why, "отделённые машины не прочитаны"),
        }
        for (id, machine) in std::mem::take(&mut left) {
            let buried = remove_detached(common, &machine).await;
            if let Err(why) = &buried {
                tracing::warn!(id, ?why, "отделённая машина не удалена");
            }
            if buried != Ok(true) {
                left.insert(id, machine);
            }
        }
        for (unit, to) in lock(units).iter() {
            let own = left.iter().filter(|(_, machine)| past::unit(machine) == *unit);
            let _ = to.inbox.send(Input::Detached(own.map(|(id, _)| id.clone()).collect()));
        }
        tokio::select! {
            () = common.detached.notified() => {}
            () = tokio::time::sleep(common.settings.remove_within), if unread || !left.is_empty() => {}
        }
    }
}

/// `false` — ещё рано.
async fn remove_detached(common: &Common, machine: &Machine) -> Result<bool, Failure> {
    let (cloud, limit) = (common.cloud.failover(), common.settings.cloud_timeout);
    // Имена и метки копиям failover берёт у дисков старой машины, пока новая базовая точка не подтверждена.
    let unit = common.journal.unit(&past::unit(machine));
    let needed = |unit: proto::Unit| matches!(unit.state(), State::Arming | State::Fencing | State::Restoring);
    if unit.is_some_and(needed) || !within(limit, cloud.remove(machine.id.as_ref())).await? {
        return Ok(false);
    }
    for block in machine.shape.blocks() {
        within(limit, cloud.remove_disk(block.disk.as_ref())).await?;
    }
    Ok(true)
}

/// Всем машинам этого воркера.
fn tell_worker(units: &Units, worker: &str, input: &Input) {
    for unit in lock(units).values() {
        if lock(&unit.place).worker.as_deref() == Some(worker) {
            // Исполнитель, закончивший работу, событий не ждёт.
            let _ = unit.inbox.send(input.clone());
        }
    }
}

fn tell_machine(units: &Units, machine: &str, input: Input) {
    if let Some(unit) = lock(units).values().find(|unit| lock(&unit.place).machine == machine) {
        let _ = unit.inbox.send(input);
    }
}

fn tell_all(units: &Units, input: &Input) {
    for unit in lock(units).values() {
        let _ = unit.inbox.send(input.clone());
    }
}

async fn route_link(common: Arc<Common>, units: Units, mut heard: mpsc::UnboundedReceiver<LinkEvent>) {
    while let Some(event) = heard.recv().await {
        match event {
            // О машине говорит только хост её воркера.
            LinkEvent::Dirty { worker, dirty } => {
                let units = lock(&units);
                let found = units.values().find(|unit| {
                    let place = lock(&unit.place);
                    place.machine == dirty.machine && place.worker.as_deref() == Some(worker.as_str())
                });
                if let Some(unit) = found {
                    let _ = unit.inbox.send(Input::Dirty { boot_id: dirty.boot_id });
                }
            }
            LinkEvent::HeartbeatLost { worker } => {
                lock(&common.silent).insert(worker.clone());
                tell_worker(&units, &worker, &Input::HeartbeatLost { worker: worker.clone() });
            }
            LinkEvent::HeartbeatBack { worker } => {
                lock(&common.silent).remove(&worker);
                tell_worker(&units, &worker, &Input::HeartbeatBack { worker: worker.clone() });
            }
        }
    }
}

async fn route_cloud(common: Arc<Common>, mut events: mpsc::Receiver<CloudEvent>, units: Units, stale: Arc<Notify>) {
    while let Some(event) = events.recv().await {
        match event {
            CloudEvent::Reread => {
                tell_all(&units, &Input::Points);
                tell_all(&units, &Input::Look);
                stale.notify_one();
            }
            CloudEvent::PointReady { machine, .. } | CloudEvent::PointFailed { machine, .. } => {
                tell_machine(&units, &machine, Input::Points);
            }
            CloudEvent::Machine { machine } => tell_machine(&units, &machine, Input::Look),
            CloudEvent::NodeHealth { node, alive } => {
                if !alive {
                    // Узлы перечитают позже, а воркер исполнитель выбирает уже сейчас.
                    lock(&common.nodes)
                        .iter_mut()
                        .filter(|known| known.name == node)
                        .for_each(|known| known.alive = false);
                    tell_worker(&units, &node, &Input::NodeDead { worker: node.clone() });
                }
                stale.notify_one();
            }
            CloudEvent::Nodes => stale.notify_one(),
        }
    }
}

/// Перечитывает узлы, когда они могли измениться: список для `Link` и смерти, прошедшие мимо потока событий.
async fn follow_nodes(common: Arc<Common>, units: Units, stale: Arc<Notify>, table: String) {
    loop {
        stale.notified().await;
        let nodes = loop {
            match tokio::time::timeout(common.settings.cloud_timeout, common.cloud.nodes()).await {
                Ok(Ok(nodes)) => break nodes,
                failed => tracing::warn!(?failed, "узлы не прочитаны"),
            }
            tokio::time::sleep(common.settings.machine.retry).await;
        };
        let listed: Vec<_> = nodes.iter().map(|node| (node.name.clone(), node.at.clone())).collect();
        match Workers::new(&table, &listed) {
            Ok(workers) => common.link.set_workers(workers),
            Err(why) => tracing::error!(why, "список воркеров не принят"),
        }
        // Раньше вестей о смерти: по этому списку исполнитель выбирает воркер.
        lock(&common.nodes).clone_from(&nodes);
        for node in nodes.iter().filter(|node| !node.alive) {
            tell_worker(&units, &node.name, &Input::NodeDead { worker: node.name.clone() });
        }
        tell_all(&units, &Input::Nodes);
    }
}

/// Читает место в пуле. Не прочитали — в силе прошлый ответ: ни поднять тревогу, ни снять её не из-за чего.
async fn follow_pool(common: Arc<Common>, units: Units) {
    loop {
        match within(common.settings.cloud_timeout, common.cloud.pool()).await {
            Ok(pool) => {
                *lock(&common.pool) = pool;
                tell_all(&units, &Input::Pool);
            }
            Err(why) => tracing::warn!(?why, "место в пуле не прочитано"),
        }
        tokio::time::sleep(common.settings.pool_every).await;
    }
}

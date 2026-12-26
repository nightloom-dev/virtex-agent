//! Все защищаемые машины и разводка событий: что пришло от хостов и кластера, отдаётся исполнителю своей машины.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use contracts::lazarus::Worker;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use tonic::Status;

use crate::access::Workers;
use crate::cloud::{self, Cloud, CloudEvent, Mark, Node, STANDBY};
use crate::failover;
use crate::journal::Journal;
use crate::link::{Link, LinkEvent};
use crate::machine;
use crate::unit::{self, Input, Reply};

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
}

impl Common {
    pub(crate) fn silent(&self, worker: &str) -> bool {
        lock(&self.silent).contains(worker)
    }

    /// Жив ли воркер по последним словам кластера.
    pub(crate) fn alive(&self, worker: &str) -> bool {
        lock(&self.nodes).iter().any(|node| node.name == worker && node.alive)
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

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Защищаемые машины одного контроллера. Уронили — всё останавливается.
pub struct Fleet {
    common: Arc<Common>,
    units: Units,
    /// Разводка; гаснет вместе с ручкой.
    _routing: JoinSet<()>,
}

impl Fleet {
    /// `heard` — канал того же `link`; `table` — `LAZARUS_WORKER_ADDRS` для [`Workers::new`]. Машины, защищённые прошлым
    /// запуском, берутся под защиту снова и видны в журнале при любом исходе; перезагрузившиеся без контроллера — `FAILED`.
    pub fn start(
        cloud: Arc<dyn Cloud>,
        link: Link,
        heard: mpsc::UnboundedReceiver<LinkEvent>,
        table: String,
        settings: Settings,
    ) -> Self {
        let (journal, nodes, silent) = Default::default();
        let common = Arc::new(Common { cloud, link, settings, journal, nodes, silent });
        let units = Units::default();
        let stale = Arc::new(Notify::new());
        let mut routing = JoinSet::new();
        routing.spawn(route_link(common.clone(), units.clone(), heard));
        routing.spawn(route_cloud(common.clone(), common.cloud.events(), units.clone(), stale.clone()));
        routing.spawn(follow_nodes(common.clone(), units.clone(), stale, table));
        routing.spawn(restore(common.clone(), units.clone()));
        Self { common, units, _routing: routing }
    }

    /// Начать защиту. В канал придёт ответ, когда агент в машине ответил и держит вывод, или отказ; базовая точка
    /// готовится дальше, конец виден в журнале. `machine` — id защиты или текущей машины. Повтор для защищаемой машины
    /// меняет резервный воркер, после `FAILED` начинает заново под прежним id защиты. Во время failover резервному,
    /// который показан в `Status`, — успех, другому — отказ (ADR-0006).
    pub fn protect(&self, machine: &str, standby: &str) -> mpsc::Receiver<Result<(), Status>> {
        let (reply, answered): (Reply, _) = mpsc::channel(1);
        let mut units = lock(&self.units);
        let standby = standby.to_owned();
        let found = units.iter().find(|(id, unit)| *id == machine || lock(&unit.place).machine == machine);
        if let Some((_, unit)) = found.filter(|(_, unit)| !unit.inbox.is_closed()) {
            // Исполнитель, не успевший прочитать, уронит `reply`: спросивший это увидит.
            let _ = unit.inbox.send(Input::Protect { standby, reply });
        } else {
            // Окно, в котором машину потеряли, закроет только та же защита. На пустой id журнал отдал бы всех.
            let known = self.common.journal.units(machine).into_iter().find(|_| !machine.is_empty());
            let (unit, machine) = known.map_or((machine.to_owned(), machine.to_owned()), |u| (u.unit, u.machine));
            begin(&self.common, &mut units, unit, machine, standby, Some(reply));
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

/// Заводит исполнителя машины на место прежнего. `id` — защиты.
fn begin(
    common: &Arc<Common>,
    units: &mut HashMap<String, Unit>,
    id: String,
    machine: String,
    standby: String,
    reply: Option<Reply>,
) {
    // Закончившая запись держит id своей последней машины и перехватила бы события новой.
    units.retain(|_, unit| !unit.inbox.is_closed());
    let (inbox, received) = mpsc::unbounded_channel();
    let place = Arc::new(Mutex::new(Place { machine, worker: None }));
    units.insert(id.clone(), Unit { inbox, place: place.clone() });
    tokio::spawn(unit::run(common.clone(), id, (standby, reply), place, received));
}

/// Защищает помеченные машины. Успевший раньше `protect` оператора главнее метки.
async fn restore(common: Arc<Common>, units: Units) {
    let machines = loop {
        match tokio::time::timeout(common.settings.cloud_timeout, common.cloud.protected()).await {
            Ok(Ok(machines)) => break machines,
            failed => tracing::warn!(?failed, "защищаемые машины не прочитаны"),
        }
        tokio::time::sleep(common.settings.machine.retry).await;
    };
    let mut ended = JoinSet::new();
    for machine in machines {
        let id = machine.id.to_string();
        // Защиту кончили без нас или не доделали: остались только точки. Метка `lazarus.standby` могла уже пропасть.
        if cloud::unprotected(Some(&machine)).is_some() {
            ended.spawn(discard_undecided(common.clone(), id));
            continue;
        }
        let Some(standby) = machine.labels.get(STANDBY).cloned() else { continue };
        // Сначала журнал, потом приём: помеченная видна в `Status`, чем бы ни кончилась уже идущая подготовка. Знакомую
        // журналу подготовил `protect` оператора.
        let new = common.journal.expect(&id, &machine.name, cloud::term(&machine.labels), &standby);
        let mut units = lock(&units);
        if new && units.get(&id).is_none_or(|unit| unit.inbox.is_closed()) {
            begin(&common, &mut units, id.clone(), id, standby, None);
        }
    }
    while ended.join_next().await.is_some() {}
}

async fn discard_undecided(common: Arc<Common>, id: String) {
    let points = loop {
        match unit::within(common.settings.cloud_timeout, common.cloud.points(&id)).await {
            Ok(points) => break points,
            Err(why) => tracing::warn!(machine = id, ?why, "точки не прочитаны"),
        }
        tokio::time::sleep(common.settings.machine.retry).await;
    };
    // Метку могли поставить и на машину, которую мы не защищали: там наших точек нет, чужие не трогаем. С решением на
    // точке failover не окончен.
    let ours = points.iter().any(|point| Mark::read(&point.labels).is_some());
    if ours && points.iter().all(|point| failover::decided(&point.labels).is_none()) {
        unit::discard(&common, &[(id, Vec::new())]).await;
    }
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
                for unit in lock(&units).values() {
                    let _ = unit.inbox.send(Input::Points);
                    let _ = unit.inbox.send(Input::Look);
                }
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
        for unit in lock(&units).values() {
            let _ = unit.inbox.send(Input::Nodes);
        }
    }
}

//! Все защищаемые машины и разводка событий: что пришло от хостов и кластера, отдаётся исполнителю своей машины.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use contracts::lazarus::event::What;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;

use crate::access::Workers;
use crate::cloud::{Cloud, CloudEvent};
use crate::link::{Link, LinkEvent};
use crate::machine;
use crate::unit::{self, Input};

/// Сроки исполнителя. Значения по умолчанию — догадки, не замеры.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub machine: machine::Settings,
    /// Вызов кластера, дольше которого не ждём.
    pub cloud_timeout: Duration,
    /// Вызов агента.
    pub agent_timeout: Duration,
    /// Сколько при защите ждать, пока агент ответит.
    pub arm_within: Duration,
    /// Как часто звать `Status`, пока вместо потока хоста запасной путь (ADR-0013).
    pub poll: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            machine: machine::Settings::default(),
            cloud_timeout: Duration::from_secs(10),
            agent_timeout: Duration::from_secs(1),
            arm_within: Duration::from_secs(30),
            poll: Duration::from_millis(100),
        }
    }
}

/// Наблюдение для журнала: `State`, `Epoch` или `PointFailed` из контракта оператора.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    /// Id защищаемой машины.
    pub unit: String,
    pub what: What,
}

/// Что исполнители и разводка знают вместе.
pub(crate) struct Common {
    pub(crate) cloud: Arc<dyn Cloud>,
    pub(crate) link: Link,
    pub(crate) settings: Settings,
    pub(crate) seen: mpsc::UnboundedSender<Seen>,
    /// Воркеры, чей heartbeat сейчас пропал.
    silent: Mutex<HashSet<String>>,
}

impl Common {
    pub(crate) fn silent(&self, worker: &str) -> bool {
        lock(&self.silent).contains(worker)
    }
}

/// Воркер машины; пишет исполнитель, пока не подготовил — пусто.
pub(crate) type Place = Arc<Mutex<Option<String>>>;

struct Unit {
    inbox: mpsc::UnboundedSender<Input>,
    worker: Place,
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
    /// `heard` — канал того же `link`; `table` — `LAZARUS_WORKER_ADDRS` для [`Workers::new`].
    pub fn start(
        cloud: Arc<dyn Cloud>,
        link: Link,
        heard: mpsc::UnboundedReceiver<LinkEvent>,
        table: String,
        settings: Settings,
    ) -> (Self, mpsc::UnboundedReceiver<Seen>) {
        let (seen, observed) = mpsc::unbounded_channel();
        let common = Arc::new(Common { cloud, link, settings, seen, silent: Mutex::default() });
        let units = Units::default();
        let stale = Arc::new(Notify::new());
        let mut routing = JoinSet::new();
        routing.spawn(route_link(common.clone(), units.clone(), heard));
        routing.spawn(route_cloud(common.cloud.events(), units.clone(), stale.clone()));
        routing.spawn(follow_nodes(common.clone(), units.clone(), stale, table));
        (Self { common, units, _routing: routing }, observed)
    }

    /// Начать защиту. Чем кончилась подготовка, скажут наблюдения. Повтор для защищаемой машины ничего не меняет; после
    /// отказа начинает заново.
    pub fn protect(&self, machine: &str, standby: &str) {
        let mut units = lock(&self.units);
        if units.get(machine).is_some_and(|unit| !unit.inbox.is_closed()) {
            return;
        }
        let (inbox, received) = mpsc::unbounded_channel();
        let worker = Place::default();
        units.insert(machine.to_owned(), Unit { inbox, worker: worker.clone() });
        tokio::spawn(unit::run(self.common.clone(), machine.to_owned(), standby.to_owned(), worker, received));
    }
}

/// Всем машинам этого воркера.
fn tell_worker(units: &Units, worker: &str, input: &Input) {
    for unit in lock(units).values() {
        if lock(&unit.worker).as_deref() == Some(worker) {
            // Исполнитель, закончивший работу, событий не ждёт.
            let _ = unit.inbox.send(input.clone());
        }
    }
}

fn tell_machine(units: &Units, machine: &str, input: Input) {
    if let Some(unit) = lock(units).get(machine) {
        let _ = unit.inbox.send(input);
    }
}

async fn route_link(common: Arc<Common>, units: Units, mut heard: mpsc::UnboundedReceiver<LinkEvent>) {
    while let Some(event) = heard.recv().await {
        match event {
            // О машине говорит только хост её воркера.
            LinkEvent::Dirty { worker, dirty } => {
                if let Some(unit) = lock(&units).get(&dirty.machine)
                    && lock(&unit.worker).as_deref() == Some(worker.as_str())
                {
                    let _ = unit.inbox.send(Input::Dirty { boot_id: dirty.boot_id });
                }
            }
            LinkEvent::HeartbeatLost { worker } => {
                lock(&common.silent).insert(worker.clone());
                tell_worker(&units, &worker, &Input::HeartbeatLost);
            }
            LinkEvent::HeartbeatBack { worker } => {
                lock(&common.silent).remove(&worker);
                tell_worker(&units, &worker, &Input::HeartbeatBack);
            }
        }
    }
}

async fn route_cloud(mut events: mpsc::Receiver<CloudEvent>, units: Units, stale: Arc<Notify>) {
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
                    tell_worker(&units, &node, &Input::NodeDead);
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
        for node in nodes.iter().filter(|node| !node.alive) {
            tell_worker(&units, &node.name, &Input::NodeDead);
        }
    }
}

//! Подделка virtax 0.1.18 для тестов `ctrl` и `host` (ADR-0015). Назначение и правила — docs/modules/fake.md.

mod cluster;
mod machine;
mod refusal;
mod storage;

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use prost_types::Timestamp;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::Status;
use tonic::transport::Server;
use virtax_cluster_proto::Placed;
use virtax_control_api::cluster::{Event, cluster_server::ClusterServer, event::What};
use virtax_control_api::disk::disk_server::DiskServer;
use virtax_control_api::inside::inside_server::InsideServer;
use virtax_control_api::machine::machine_server::MachineServer;
use virtax_control_api::point::point_server::PointServer;
use virtax_machine::proto::{Described, Disk, Labels, Matching, Point, Tags};

/// Единственная сеть подделки: вызовов Network у неё нет.
pub const NETWORK: &str = "default";
/// Воркеры подделки; машина без `on` встаёт на первый.
pub const WORKERS: [&str; 2] = ["worker-1", "worker-2"];

/// Сколько длятся шаги `Capture`. По умолчанию нисколько.
#[derive(Clone, Copy, Debug, Default)]
pub struct Delays {
    /// От вызова до снимка: столько `Capture` не отвечает.
    pub taken: Duration,
    /// От снимка до `Ready` точки и её дисков.
    pub ready: Duration,
}

/// Запущенная подделка. Уронили ручку — сервер больше не слушает.
pub struct Fake {
    world: Arc<World>,
    server: JoinHandle<()>,
}

impl Fake {
    /// Control API на `ip:7400`: другой порт SDK у голого адреса не знает.
    pub async fn start(ip: IpAddr) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind(SocketAddr::new(ip, virtax_control_api::PORT)).await?;
        let world = Arc::new(World { at: ip.to_string(), state: Mutex::default(), changed: watch::Sender::new(()) });
        let api = Api(world.clone());
        let router = Server::builder()
            .add_service(ClusterServer::new(api.clone()))
            .add_service(MachineServer::new(api.clone()))
            .add_service(DiskServer::new(api.clone()))
            .add_service(PointServer::new(api.clone()))
            .add_service(InsideServer::new(api));
        let server = tokio::spawn(async move {
            if let Err(error) = router.serve_with_incoming(TcpListenerStream::new(listener)).await {
                panic!("подделка virtax перестала слушать: {error}");
            }
        });
        Ok(Self { world, server })
    }

    /// Действует на следующие `Capture`.
    pub fn set_delays(&self, delays: Delays) {
        self.world.lock().delays = delays;
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct World {
    at: String,
    state: Mutex<State>,
    /// Будит ждущих `Ready` и потоки событий.
    changed: watch::Sender<()>,
}

impl World {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Изменить состояние и разбудить ждущих.
    fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let answer = change(&mut self.lock());
        self.changed.send_replace(());
        answer
    }

    /// Ждёт, пока `check` не даст ответ.
    async fn wait<T>(&self, check: impl Fn(&State) -> Result<Option<T>, Status>) -> Result<T, Status> {
        let mut changed = self.changed.subscribe();
        loop {
            if let Some(answer) = check(&self.lock())? {
                return Ok(answer);
            }
            changed.changed().await.map_err(|_| Status::unavailable("подделка остановлена"))?;
        }
    }
}

/// Один тип на все серверные трейты.
#[derive(Clone)]
struct Api(Arc<World>);

#[derive(Default)]
struct State {
    delays: Delays,
    ids: u64,
    machines: BTreeMap<String, Placed>,
    disks: BTreeMap<String, Disk>,
    points: BTreeMap<String, Point>,
    events: Vec<Event>,
}

impl State {
    fn new_id(&mut self, kind: &str) -> String {
        self.ids += 1;
        format!("{kind}-{}", self.ids)
    }

    /// Номера растут с пропусками, как у virtax: на соседние полагаться нельзя.
    fn happen(&mut self, what: What) {
        let at = self.events.last().map_or(0, |event| event.at) + 2;
        self.events.push(Event { at, time: now(), what: Some(what) });
    }
}

fn now() -> Option<Timestamp> {
    Some(SystemTime::now().into())
}

/// Заданное в `Described` заменяет прежнее целиком, незаданное остаётся.
fn describe(
    name: &mut String,
    labels: &mut std::collections::HashMap<String, String>,
    tags: &mut Vec<String>,
    given: Option<Described>,
) {
    let Described { name: new_name, labels: new_labels, tags: new_tags } = given.unwrap_or_default();
    if let Some(new) = new_name {
        *name = new;
    }
    if let Some(Labels { labels: new }) = new_labels {
        *labels = new;
    }
    if let Some(Tags { tags: new }) = new_tags {
        *tags = new;
    }
}

fn matches(
    matching: Option<&Matching>,
    name: &str,
    labels: &std::collections::HashMap<String, String>,
    tags: &[String],
) -> bool {
    matching.is_none_or(|wanted| {
        wanted.name.as_ref().is_none_or(|wanted| wanted == name)
            && wanted.labels.iter().all(|(key, value)| labels.get(key) == Some(value))
            && wanted.tags.iter().all(|tag| tags.contains(tag))
    })
}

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
/// Имя единственного control-узла.
const CONTROL: &str = "control-1";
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

/// Запущенная подделка. Уронили ручку — сервер гаснет и рвёт соединения клиентов, а мир пропадает вместе с ним.
pub struct Fake {
    world: Arc<World>,
    server: JoinHandle<()>,
}

impl Fake {
    /// Control API на `ip:7400`: другой порт SDK у голого адреса не знает.
    pub async fn start(ip: IpAddr) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind(SocketAddr::new(ip, virtax_control_api::PORT)).await?;
        let world = Arc::new(World {
            at: ip.to_string(),
            state: Mutex::default(),
            changed: watch::Sender::new(()),
            stopped: watch::Sender::new(false),
        });
        let api = Api(world.clone());
        let router = Server::builder()
            .add_service(ClusterServer::new(api.clone()))
            .add_service(MachineServer::new(api.clone()))
            .add_service(DiskServer::new(api.clone()))
            .add_service(PointServer::new(api.clone()))
            .add_service(InsideServer::new(api));
        let stopping = world.clone();
        let server = tokio::spawn(async move {
            let incoming = TcpListenerStream::new(listener);
            if let Err(error) = router.serve_with_incoming_shutdown(incoming, stopping.stopped()).await {
                panic!("подделка virtax перестала слушать: {error}");
            }
        });
        Ok(Self { world, server })
    }

    /// Действует на следующие `Capture`.
    pub fn set_delays(&self, delays: Delays) {
        self.world.lock().delays = delays;
    }

    /// Гасит сервер и ждёт, пока закроются все соединения. После этого адрес свободен для новой подделки.
    pub async fn stop(mut self) {
        self.world.stopped.send_replace(true);
        (&mut self.server).await.expect("сервер подделки упал");
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        // Ждать здесь нельзя: сервер закроется, когда рантайм до него дойдёт.
        self.world.stopped.send_replace(true);
    }
}

struct World {
    at: String,
    state: Mutex<State>,
    /// Будит ждущих `Ready` и потоки событий.
    changed: watch::Sender<()>,
    /// Подделку гасят: всё, что ждёт, должно закончиться, иначе соединения не закроются.
    stopped: watch::Sender<bool>,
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

    /// Ждёт, пока подделку не начнут гасить.
    async fn stopped(self: Arc<Self>) {
        // Ошибки не бывает: отправитель живёт в самом `self`.
        let _ = self.stopped.subscribe().wait_for(|stopped| *stopped).await;
    }

    /// Ждёт, пока `check` не даст ответ.
    async fn wait<T>(self: Arc<Self>, check: impl Fn(&State) -> Result<Option<T>, Status>) -> Result<T, Status> {
        let mut changed = self.changed.subscribe();
        loop {
            if let Some(answer) = check(&self.lock())? {
                return Ok(answer);
            }
            tokio::select! {
                _ = changed.changed() => {}
                () = self.clone().stopped() => return Err(gone()),
            }
        }
    }
}

fn gone() -> Status {
    Status::unavailable("подделка остановлена")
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

    fn happen(&mut self, what: What) {
        self.happen_together([what]);
    }

    /// События одного коммита делят номер `at`. Номера растут с пропусками: на соседние полагаться нельзя.
    fn happen_together(&mut self, all: impl IntoIterator<Item = What>) {
        let at = self.events.last().map_or(0, |event| event.at) + 2;
        let time = now();
        self.events.extend(all.into_iter().map(|what| Event { at, time, what: Some(what) }));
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

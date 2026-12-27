//! Подделка virtax 0.1.18 для тестов `ctrl` и `host` (ADR-0015). Назначение и правила — docs/modules/fake.md.

mod cluster;
mod guest;
mod hosted;
mod machine;
mod net;
mod refusal;
mod storage;
mod worker;

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::net::{IpAddr, Shutdown, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use prost_types::Timestamp;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;
use tonic::{Request, Status};
use virtax_cluster_proto::{Placed, PublicPort};
use virtax_control_api::cluster::{Event, PoolHandedTo, cluster_server::ClusterServer, event::What};
use virtax_control_api::disk::disk_server::DiskServer;
use virtax_control_api::inside::inside_server::InsideServer;
use virtax_control_api::machine::machine_server::MachineServer;
use virtax_control_api::network::network_server::NetworkServer;
use virtax_control_api::point::point_server::PointServer;
use virtax_control_api::port::port_server::PortServer;
use virtax_machine::proto::{Described, Disk, Labels, Matching, Network, Point, Tags};

pub use net::Reach;

/// Сеть, которая есть с самого начала; другие создают через `Network/Create`.
pub const NETWORK: &str = "default";
/// Имя единственного control-узла.
const CONTROL: &str = "control-1";
/// Воркеры подделки; машина без `on` встаёт на первый.
pub const WORKERS: [&str; 2] = ["worker-1", "worker-2"];

/// Сколько идёт то, что на virtax не делается за время ответа. Ни одна такая задержка по умолчанию не ноль: вызвавший,
/// который не ждёт, должен получить отказ. Ноль только у `copy`: на virtax копия готова уже в ответе.
#[derive(Clone, Copy, Debug)]
pub struct Delays {
    /// От ответа `Capture` до снимка.
    pub taken: Duration,
    /// От снимка до `Ready` точки и её дисков.
    pub ready: Duration,
    /// От ответа `Disk/Create` до `Ready` пустого диска.
    pub empty: Duration,
    /// От ответа `Disk/FromImage` до `Ready` диска.
    pub image: Duration,
    /// От ответа `Disk/Copy` до `Ready` копии; ноль — она готова в самом ответе.
    pub copy: Duration,
    /// От ответа `Stop` до фазы `stopped`.
    pub stop: Duration,
    /// От ответа `Create` до фазы `running`.
    pub start: Duration,
    /// От запуска guest-сервиса до того, как он слушает сокет.
    pub guest: Duration,
    /// `dead_after`: от потери воркера до `dead`.
    pub dead: Duration,
    /// Сколько идёт слияние слоёв памяти после удаления точек.
    pub merge: Duration,
}

impl Default for Delays {
    fn default() -> Self {
        let small = Duration::from_millis(20);
        Self {
            taken: small,
            ready: small,
            empty: small,
            image: small,
            copy: Duration::ZERO,
            stop: small,
            start: small,
            guest: small,
            dead: small,
            merge: small,
        }
    }
}

/// Запущенная подделка. Уронили ручку — сервер гаснет и рвёт соединения клиентов, а мир пропадает вместе с ним.
pub struct Fake {
    world: Arc<World>,
    server: JoinHandle<()>,
}

impl Fake {
    /// Control API на `ip:7400`: другой порт SDK у голого адреса не знает.
    pub async fn start(ip: IpAddr) -> io::Result<Self> {
        let listener = tokio::net::TcpListener::bind(SocketAddr::new(ip, virtax_control_api::PORT)).await?;
        let world = Arc::new(World {
            at: ip,
            state: Mutex::default(),
            sockets: Mutex::default(),
            changed: watch::Sender::new(()),
            stopped: watch::Sender::new(false),
        });
        let default = Network { id: NETWORK.to_owned(), name: NETWORK.to_owned(), ..Network::default() };
        world.lock().networks.insert(default.id.clone(), default);
        let api = Api(world.clone());
        let refusing = world.clone();
        let refuse = move |request: Request<()>| {
            if std::mem::take(&mut refusing.lock().refuse) {
                return Err(Status::internal("подделка отклонила вызов"));
            }
            Ok(request)
        };
        let router = Server::builder()
            .add_service(ClusterServer::new(api.clone()))
            .add_service(MachineServer::with_interceptor(api.clone(), refuse.clone()))
            .add_service(DiskServer::with_interceptor(api.clone(), refuse.clone()))
            .add_service(PointServer::with_interceptor(api.clone(), refuse.clone()))
            .add_service(PortServer::with_interceptor(api.clone(), refuse.clone()))
            .add_service(NetworkServer::with_interceptor(api.clone(), refuse.clone()))
            .add_service(InsideServer::with_interceptor(api, refuse));
        let stopping = world.clone();
        let keeper = world.clone();
        let server = tokio::spawn(async move {
            let incoming = TcpListenerStream::new(listener).map(move |accepted| keeper.keep_socket(accepted?));
            if let Err(error) = router.serve_with_incoming_shutdown(incoming, stopping.stopped()).await {
                panic!("подделка virtax перестала слушать: {error}");
            }
        });
        Ok(Self { world, server })
    }

    /// Подделка на свободном адресе из 127.0.0.0/8, какой достался — скажет [`Fake::ip`]. Для тестов, которые идут
    /// на одной машине разом.
    pub async fn start_free() -> io::Result<Self> {
        let mut tries = 0;
        loop {
            let [a, b, c, ..] = RandomState::new().hash_one(()).to_le_bytes();
            // Второй байт не ноль: на 127.0.x.y обычно слушают чужие.
            match Self::start(IpAddr::from([127, 1 + a % 254, b, 1 + c % 254])).await {
                Err(error) if error.kind() == io::ErrorKind::AddrInUse && tries < 64 => tries += 1,
                started => return started,
            }
        }
    }

    pub fn ip(&self) -> IpAddr {
        self.world.at
    }

    /// Рвёт соединения клиентов. Мир остаётся, новые соединения принимаются.
    pub fn cut(&self) {
        for socket in self.world.sockets().drain(..) {
            // Ошибка значит, что соединение уже закрыто.
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    /// Действует на следующие вызовы.
    pub fn set_delays(&self, delays: Delays) {
        self.world.lock().delays = delays;
    }

    /// Сколько пула роздано воркерам и занято ими: `(воркер, роздано, занято)` в байтах. `Cluster/Pool` отдаёт это в
    /// `by`, а `handed` и `used` тома — их суммы. Пустой список — как без вызова: занято то, что держат слои.
    pub fn set_pool(&self, shares: &[(&str, u64, u64)]) {
        let shares = shares.iter().map(|&(node, handed, used)| PoolHandedTo { node: node.to_owned(), handed, used });
        self.world.lock().shares = shares.collect();
    }

    /// Дальше guest-сервис каждой машины отвечает настоящий агент на этом unix-сокете. Его память подделка не снимает.
    pub fn guest_socket(&self, socket: impl Into<PathBuf>) {
        self.world.lock().agent_socket = Some(socket.into());
    }

    /// Приложение машины отдаёт пакет наружу: агент в памяти держит его до `Release` или `Promote`.
    ///
    /// # Errors
    ///
    /// Машины нет, она не работает или за неё отвечает настоящий агент.
    pub fn packet(&self, machine: &str, packet: &str) -> Result<(), Status> {
        self.world.lock().packet(machine, packet.to_owned())
    }

    /// Машина пишет на диск: растёт счёт, который называет агент (`StatusAnswer.disk_writes`), и меняется содержимое
    /// всех её дисков. Счёт настоящего агента подделка не меняет.
    ///
    /// # Errors
    ///
    /// Машины нет или она не работает.
    pub fn write_disk(&self, machine: &str) -> Result<(), Status> {
        self.world.lock().write_disk(machine)
    }

    /// Подняли ли машину из точки хоть на одном диске не с тем содержимым, что у диска точки. Помнится и после `Remove`.
    pub fn wrong_disk(&self, machine: &str) -> bool {
        self.world.lock().wrong_disks.contains(machine)
    }

    /// Не готовый ещё диск не станет готовым никогда: `failed` с этой причиной. События об этом нет.
    ///
    /// # Errors
    ///
    /// Диска нет или он уже готов.
    pub fn fail_disk(&self, disk: &str, why: &str) -> Result<(), Status> {
        self.world.change(|state| state.fail_disk(disk, why))
    }

    /// Пакеты машины, ушедшие наружу, по порядку. Переживают машину.
    pub fn sent(&self, machine: &str) -> Vec<String> {
        self.world.lock().sent.get(machine).cloned().unwrap_or_default()
    }

    /// Все пакеты, что помнит память машины: ушедшее наружу и не попавшее сюда — потерянные данные.
    pub fn written(&self, machine: &str) -> Vec<String> {
        self.world.lock().memory.get(machine).map(|memory| memory.written.clone()).unwrap_or_default()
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
    at: IpAddr,
    state: Mutex<State>,
    /// Вторые ручки принятых соединений: по ним их рвёт `cut`.
    sockets: Mutex<Vec<std::net::TcpStream>>,
    /// Будит ждущих `Ready` и потоки событий.
    changed: watch::Sender<()>,
    /// Подделку гасят: всё, что ждёт, должно закончиться, иначе соединения не закроются.
    stopped: watch::Sender<bool>,
}

impl World {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sockets(&self) -> MutexGuard<'_, Vec<std::net::TcpStream>> {
        self.sockets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn keep_socket(&self, accepted: TcpStream) -> io::Result<TcpStream> {
        let socket = accepted.into_std()?;
        // Как у сервера tonic. Без этого каждый ответ ждёт ACK клиента около 40 мс.
        socket.set_nodelay(true)?;
        let mut sockets = self.sockets();
        // Вторая ручка держит дескриптор и после ухода клиента: закрытые соединения выбрасываются.
        sockets.retain(is_open);
        sockets.push(socket.try_clone()?);
        drop(sockets);
        TcpStream::from_std(socket)
    }

    /// Изменить состояние через `after`, если подделку к тому времени не погасили.
    fn later(self: &Arc<Self>, after: Duration, change: impl FnOnce(&mut State) + Send + 'static) {
        // Таймер заводится здесь, а не в задаче: срок отсчитывается от вызова.
        let timer = tokio::time::sleep(after);
        let world = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = timer => world.change(change),
                () = world.clone().stopped() => {}
            }
        });
    }

    /// Изменить состояние и разбудить ждущих.
    fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.lock();
        let answer = change(&mut state);
        state.note_reach();
        drop(state);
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

/// Соединение, которое клиент ещё не закрыл. Сокет неблокирующий: `peek` не ждёт.
fn is_open(socket: &std::net::TcpStream) -> bool {
    match socket.peek(&mut [0]) {
        Ok(read) => read > 0,
        Err(error) => error.kind() == io::ErrorKind::WouldBlock,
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
    /// Память работающих машин.
    memory: BTreeMap<String, guest::Memory>,
    /// Память, снятая с точкой.
    snapshots: BTreeMap<String, guest::Memory>,
    /// Память точки у машин, которые из неё ещё не запустились: процесса у них нет.
    unstarted: BTreeMap<String, guest::Memory>,
    /// Что ушло наружу, по машинам.
    sent: BTreeMap<String, Vec<String>>,
    agent_socket: Option<PathBuf>,
    /// Последнее слово init каждой машине: следующее ждёт его.
    words: BTreeMap<String, JoinHandle<()>>,
    faults: worker::Faults,
    /// Следующий вызов получает отказ.
    refuse: bool,
    ports: BTreeMap<String, PublicPort>,
    /// Что видели клиенты портов.
    reached: BTreeMap<String, Vec<Reach>>,
    networks: BTreeMap<String, Network>,
    /// Слои каждого диска в пуле.
    layers: BTreeMap<String, Vec<u64>>,
    /// Что названо в `set_pool`.
    shares: Vec<PoolHandedTo>,
    /// Номер содержимого каждого диска: у копии и снимка тот же.
    contents: BTreeMap<String, u64>,
    /// Машины, поднятые из точки на диске с другим содержимым.
    wrong_disks: BTreeSet<String>,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Ждёт, пока подделка держит ровно столько соединений.
    async fn holds(fake: &Fake, count: usize) {
        let held = async {
            while fake.world.sockets().len() != count {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), held).await.expect("вовремя");
    }

    #[tokio::test]
    async fn closed_connections_are_not_kept() {
        let fake = Fake::start_free().await.expect("свободный адрес");
        let at = SocketAddr::new(fake.ip(), virtax_control_api::PORT);
        let mut clients = Vec::new();
        for _ in 0..20 {
            clients.push(TcpStream::connect(at).await.expect("соединение"));
        }
        holds(&fake, 20).await;
        drop(clients);
        let _last = TcpStream::connect(at).await.expect("соединение");
        holds(&fake, 1).await;
    }
}

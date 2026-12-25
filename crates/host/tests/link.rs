//! Настоящий бинарь `lazarus-host`: сокет воркера подделки, гость и тестовый контроллер с TLS по настоящему TCP.
//! Время настоящее: по ту сторону отдельный процесс.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use contracts::lazarus::door_client::DoorClient;
use contracts::lazarus::guard_server::{Guard, GuardServer};
use contracts::lazarus::host_said::Said;
use contracts::lazarus::link_server::{self, LinkServer};
use contracts::lazarus::{
    Answered, CtrlSaid, DirtyRequest, HostSaid, OutputDirty, PromoteAnswer, PromoteRequest, ReleaseAnswer,
    ReleaseRequest, SealAnswer, SealRequest, StatusAnswer, StatusRequest,
};
use contracts::{CTRL_NAME, DOOR_PORT, GUEST_SERVICE, GuardCall};
use lazarus_fake_virtax::{Delays, Fake, NETWORK};
use prost::Message;
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::{UnboundedReceiverStream, UnixListenerStream};
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Endpoint, Identity, Server, ServerTlsConfig};
use tonic::{Code, Request, Response, Status, Streaming};
use virtax::{Arrival, Client, Net, Size, UsesService};

const TOKEN: &str = "host-secret-7d1f";
/// Предел ожидания того, что должно случиться скоро.
const SOON: Duration = Duration::from_secs(20);
/// Тайм-аут вызова, в который нагруженная машина разработки всё же укладывается.
const AMPLE_MS: u32 = 10_000;

struct Cert {
    pem: String,
    key: String,
}

impl Cert {
    fn new() -> Self {
        let made = rcgen::generate_simple_self_signed(vec![CTRL_NAME.to_string()]).expect("сертификат");
        Self { pem: made.cert.pem(), key: made.signing_key.serialize_pem() }
    }
}

/// Один `Attach`, каким его видит контроллер.
struct Attached {
    say: mpsc::UnboundedSender<Result<CtrlSaid, Status>>,
    heard: Streaming<HostSaid>,
}

impl Attached {
    async fn said(&mut self) -> Said {
        let next = tokio::time::timeout(SOON, self.heard.message()).await.expect("вовремя");
        next.expect("поток цел").expect("поток открыт").said.expect("сообщение")
    }

    async fn answer(&mut self) -> Answered {
        loop {
            if let Said::Answered(answered) = self.said().await {
                return answered;
            }
        }
    }

    /// Ждёт, пока хост не отдаст поток в `Door`: `Attach` доходит до контроллера раньше, чем ответ на него — до хоста.
    /// Первый heartbeat уходит вместе с запросом, а второй — уже после того, как поток отдан.
    async fn opened(&mut self) {
        for _ in 0..2 {
            let said = self.said().await;
            assert!(matches!(said, Said::Heartbeat(_)), "до команд пришло {said:?}");
        }
    }

    /// Следующий `OutputDirty`, мимо heartbeat.
    async fn dirty(&mut self) -> OutputDirty {
        loop {
            match self.said().await {
                Said::Dirty(dirty) => return dirty,
                Said::Heartbeat(_) => {}
                other @ Said::Answered(_) => panic!("вместо OutputDirty пришло {other:?}"),
            }
        }
    }

    fn command<Q: GuardCall>(&self, call: u64, machine: &str, request: Q, timeout_ms: u32) {
        let said = CtrlSaid {
            call,
            machine: machine.into(),
            method: Q::METHOD.into(),
            request: request.encode_to_vec(),
            timeout_ms,
        };
        self.say.send(Ok(said)).expect("поток открыт");
    }

    /// `Status` машины, пока агент не начнёт слушать.
    async fn status(&mut self, call: &mut u64, machine: &str) -> StatusAnswer {
        let asked = Instant::now();
        loop {
            *call += 1;
            self.command(*call, machine, StatusRequest {}, AMPLE_MS);
            let answered = self.answer().await;
            assert_eq!(answered.call, *call);
            if answered.code == 0 {
                return StatusAnswer::decode(&answered.answer[..]).expect("ответ агента");
            }
            assert!(asked.elapsed() < SOON, "агент не слушает: {}", answered.error);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Скольким следующим `Attach` контроллер откажет и на сколько не ответит вовсе.
#[derive(Default)]
struct Manners {
    refuse: AtomicUsize,
    mute: AtomicUsize,
}

fn one_of(left: &AtomicUsize) -> bool {
    left.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1)).is_ok()
}

#[derive(Clone)]
struct Accept(mpsc::UnboundedSender<Attached>, Arc<Manners>);

#[tonic::async_trait]
impl link_server::Link for Accept {
    type AttachStream = UnboundedReceiverStream<Result<CtrlSaid, Status>>;

    async fn attach(&self, request: Request<Streaming<HostSaid>>) -> Result<Response<Self::AttachStream>, Status> {
        let authorization = request.metadata().get("authorization").and_then(|v| v.to_str().ok());
        if authorization != Some(&format!("Bearer {TOKEN}")) {
            return Err(Status::unauthenticated("нет токена"));
        }
        if one_of(&self.1.refuse) {
            return Err(Status::unavailable("занят"));
        }
        if one_of(&self.1.mute) {
            std::future::pending::<()>().await;
        }
        let (say, commands) = mpsc::unbounded_channel();
        let _ = self.0.send(Attached { say, heard: request.into_inner() });
        Ok(Response::new(UnboundedReceiverStream::new(commands)))
    }
}

/// Контроллер на своём рантайме: его остановка рвёт соединения, как перезапуск процесса.
struct Controller {
    at: SocketAddr,
    attached: mpsc::UnboundedReceiver<Attached>,
    manners: Arc<Manners>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Controller {
    fn start(at: SocketAddr, cert: &Cert) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build();
        let runtime = runtime.expect("рантайм контроллера");
        let (accepted, attached) = mpsc::unbounded_channel();
        let manners = Arc::new(Manners::default());
        let accept = Accept(accepted, manners.clone());
        let tls = ServerTlsConfig::new().identity(Identity::from_pem(&cert.pem, &cert.key));
        let at = {
            let _inside = runtime.enter();
            let incoming = TcpIncoming::bind(at).expect("порт контроллера");
            let at = incoming.local_addr().expect("адрес");
            let mut server = Server::builder().tls_config(tls).expect("TLS");
            runtime.spawn(server.add_service(LinkServer::new(accept)).serve_with_incoming(incoming));
            at
        };
        Self { at, attached, manners, runtime: Some(runtime) }
    }

    async fn attached(&mut self) -> Attached {
        tokio::time::timeout(SOON, self.attached.recv()).await.expect("вовремя").expect("контроллер жив")
    }

    /// Ждёт, пока рантайм не закроет порт и соединения.
    async fn stop(&mut self) {
        let runtime = self.runtime.take().expect("контроллер запущен");
        let stopped = tokio::task::spawn_blocking(move || runtime.shutdown_timeout(SOON));
        stopped.await.expect("остановка контроллера");
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

fn any_port() -> SocketAddr {
    "127.0.0.1:0".parse().expect("адрес")
}

/// Каталог теста: сокеты, конфиг и журнал хоста.
struct Dir(PathBuf);

impl Dir {
    fn new(fake: &Fake) -> Self {
        let path = std::env::temp_dir().join(format!("lazarus-host-{}-{}", std::process::id(), fake.ip()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).expect("каталог");
        Self(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct HostService {
    child: Child,
    log: PathBuf,
}

impl HostService {
    /// Так, как его запускает virtax на `worker-1`.
    fn start(dir: &Path, listen: IpAddr, controller: SocketAddr, ca: &str) -> Self {
        let (config, log) = (dir.join("config.json"), dir.join("host.log"));
        // Как в шаблоне cluster.toml: одной строкой, без BEGIN и END.
        let ca: String = ca.lines().filter(|line| !line.starts_with("-----")).collect();
        let json = serde_json::json!({ "ctrl": format!("https://{controller}"), "ca": ca });
        std::fs::write(&config, json.to_string()).expect("конфиг");
        let child = Command::new(env!("CARGO_BIN_EXE_lazarus-host"))
            .arg(format!("--listen={listen}"))
            .arg(format!("--config={}", config.display()))
            .arg(format!("--worker={}", dir.join("worker.sock").display()))
            .env_clear()
            .env("LAZARUS_TOKEN", TOKEN)
            .stderr(Stdio::from(std::fs::File::create(&log).expect("журнал")))
            .spawn()
            .expect("lazarus-host");
        Self { child, log }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).expect("журнал")
    }

    async fn logged(&self, what: &str) {
        let asked = Instant::now();
        while !self.log().contains(what) {
            assert!(asked.elapsed() < SOON, "в журнале нет «{what}»: {}", self.log());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Строки о запертом выводе этой машины: сколько пакетов и сколько секунд без контроллера.
    fn locked(&self, machine: &str) -> Vec<(u32, u64)> {
        let head = format!("output locked: machine {machine}, ");
        let log = self.log();
        let lines = log.lines().filter_map(|line| line.split_once(&head));
        lines
            .map(|(_, tail)| {
                let (held, gone) = tail.split_once(" packets held, no controller for ").expect("строка журнала");
                let gone = gone.strip_suffix(" s").expect("секунды");
                (held.parse().expect("число пакетов"), gone.parse().expect("число секунд"))
            })
            .collect()
    }
}

impl Drop for HostService {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Stand {
    host: HostService,
    controller: Controller,
    cert: Cert,
    client: Client,
    fake: Fake,
    dir: Dir,
}

impl Stand {
    async fn new() -> Self {
        let fake = Fake::start_free().await.expect("свободный адрес");
        // Подделка принимает любой ключ.
        let key: virtax::ApiKey = "secret".parse().expect("ключ");
        let client = Client::connect(&fake.ip().to_string().parse().expect("адрес API"), key).await.expect("клиент");
        let dir = Dir::new(&fake);
        fake.serve_worker("worker-1", &dir.0.join("worker.sock")).expect("сокет воркера");
        let cert = Cert::new();
        let controller = Controller::start(any_port(), &cert);
        let host = HostService::start(&dir.0, fake.ip(), controller.at, &cert.pem);
        Self { host, controller, cert, client, fake, dir }
    }

    /// Машина с агентом на этом воркере.
    async fn machine(&self, worker: &str) -> String {
        let machine = self.bare_machine(worker).await;
        let added = self.client.machine(&*machine).add_service(UsesService::new(GUEST_SERVICE)).await;
        added.expect("сервис");
        machine
    }

    /// Машина с адресом из 127.0.0.0/8: с него тест может звонить в `Door` как она.
    async fn addressed_machine(&self, worker: &str, address: &str) -> String {
        self.create(worker, Net::new("net0", NETWORK).address(address)).await
    }

    /// `Door.Dirty` с этого адреса. Отказ соединения — не ответ `Door`, тест на нём падает.
    async fn dirty(&self, from: &str, held: u32) -> Result<(), Status> {
        let door = Endpoint::from_shared(format!("http://{}", SocketAddr::new(self.fake.ip(), DOOR_PORT)));
        let door = door.expect("адрес Door").local_address(Some(from.parse().expect("адрес машины")));
        let mut door = DoorClient::new(door.connect().await.expect("Door слушает"));
        door.dirty(DirtyRequest { held, boot_id: "boot-1".into() }).await.map(drop)
    }

    /// Машина без гостевого сервиса.
    async fn bare_machine(&self, worker: &str) -> String {
        self.create(worker, Net::new("net0", NETWORK)).await
    }

    async fn create(&self, worker: &str, net: Net) -> String {
        let boot = self.client.disks().from_image("library/redis:8").wait().await.expect("диск");
        let arriving = self.client.machines().create_oci(&boot.id, Size::default()).net(net).on(worker).wait();
        let Arrival::Arrived(machine) = arriving.await.expect("машина") else {
            panic!("машина не дошла")
        };
        machine.id.to_string()
    }

    /// Машина создана на воркере, но так и не запускается.
    async fn starting_machine(&self, worker: &str) -> String {
        let boot = self.client.disks().from_image("library/redis:8").wait().await.expect("диск");
        self.fake.set_delays(Delays { start: Duration::from_secs(3600), ..Delays::default() });
        let creating = self.client.machines().create_oci(&boot.id, Size::default());
        creating.net(Net::new("net0", NETWORK)).on(worker).await.expect("машина").id.to_string()
    }
}

/// Агент, у которого `Seal` не отвечает никогда: так выглядит зависший гость.
#[derive(Clone)]
struct Stuck(Arc<mpsc::Sender<()>>);

#[tonic::async_trait]
impl Guard for Stuck {
    async fn seal(&self, _: Request<SealRequest>) -> Result<Response<SealAnswer>, Status> {
        let _ = self.0.send(()).await;
        std::future::pending().await
    }
    async fn release(&self, _: Request<ReleaseRequest>) -> Result<Response<ReleaseAnswer>, Status> {
        Err(Status::failed_precondition("эпоха не запечатана"))
    }
    async fn promote(&self, _: Request<PromoteRequest>) -> Result<Response<PromoteAnswer>, Status> {
        Err(Status::unimplemented("не нужен"))
    }
    async fn status(&self, _: Request<StatusRequest>) -> Result<Response<StatusAnswer>, Status> {
        Ok(Response::new(StatusAnswer::default()))
    }
}

/// Все машины подделки отвечают этим агентом; приёмник слышит каждый начатый `Seal`.
fn stuck_guest(stand: &Stand) -> mpsc::Receiver<()> {
    let socket = stand.dir.0.join("guest.sock");
    let incoming = UnixListenerStream::new(UnixListener::bind(&socket).expect("сокет агента"));
    let (sealing, sealed) = mpsc::channel(8);
    let guard = GuardServer::new(Stuck(Arc::new(sealing)));
    tokio::spawn(Server::builder().add_service(guard).serve_with_incoming(incoming));
    stand.fake.guest_socket(&socket);
    sealed
}

#[tokio::test]
async fn commands_reach_the_guest_and_answers_come_back() {
    let started = Instant::now();
    let mut stand = Stand::new().await;
    let machine = stand.machine("worker-1").await;
    let elsewhere = stand.machine("worker-2").await;
    let mut link = stand.controller.attached().await;

    // Первым — heartbeat, дальше подряд, раз в 100 мс: не чаще и без больших пропусков.
    let reading = Instant::now();
    let mut sequences = Vec::new();
    while sequences.len() < 20 {
        match link.said().await {
            Said::Heartbeat(beat) => sequences.push(beat.sequence),
            other => panic!("до команд пришло {other:?}"),
        }
    }
    assert_eq!(sequences, (1..=20).collect::<Vec<u64>>());
    assert!(started.elapsed() >= Duration::from_millis(1900));
    assert!(reading.elapsed() <= Duration::from_secs(5), "heartbeat реже: {:?}", reading.elapsed());

    let mut call = 0;
    link.status(&mut call, &machine).await;
    link.command(100, &machine, SealRequest { term: 3, epoch: 1 }, 0);
    let sealed = link.answer().await;
    assert_eq!((sealed.call, sealed.code), (100, 0), "{}", sealed.error);
    let status = link.status(&mut call, &machine).await;
    assert_eq!((status.term, status.sealed), (3, 1));

    link.command(101, &machine, SealRequest { term: 2, epoch: 2 }, AMPLE_MS);
    let stale = link.answer().await;
    assert_eq!((stale.call, stale.code), (101, 10), "ABORTED от агента: {}", stale.error);
    assert!(!stale.error.is_empty());
    link.command(102, &elsewhere, StatusRequest {}, AMPLE_MS);
    let foreign = link.answer().await;
    assert_eq!((foreign.call, foreign.code), (102, 5), "машина другого воркера: {}", foreign.error);

    // Свои отказы virtax: 9 и 5 остаются за агентом и пропажей машины.
    let bare = stand.bare_machine("worker-1").await;
    link.command(103, &bare, StatusRequest {}, AMPLE_MS);
    let unserved = link.answer().await;
    assert_eq!((unserved.call, unserved.code), (103, 14), "нет сервиса: {}", unserved.error);
    stand.fake.guest_socket(stand.dir.0.join("nobody.sock"));
    link.command(104, &machine, StatusRequest {}, AMPLE_MS);
    let deaf = link.answer().await;
    assert_eq!((deaf.call, deaf.code), (104, 14), "агент не слушает: {}", deaf.error);
    let starting = stand.starting_machine("worker-1").await;
    link.command(105, &starting, StatusRequest {}, AMPLE_MS);
    let early = link.answer().await;
    assert_eq!((early.call, early.code), (105, 14), "машина ещё не запущена: {}", early.error);

    assert!(!stand.host.log().contains(TOKEN), "токен в журнале");
}

#[tokio::test]
async fn dirty_reaches_the_controller_only_under_the_name_who_is_gave() {
    let mut stand = Stand::new().await;
    let machine = stand.addressed_machine("worker-1", "127.0.0.2").await;
    let neighbour = stand.addressed_machine("worker-1", "127.0.0.3").await;
    stand.addressed_machine("worker-2", "127.0.0.4").await;
    let mut link = stand.controller.attached().await;
    link.opened().await;

    stand.dirty("127.0.0.2", 7).await.expect("своя машина");
    let said = link.dirty().await;
    assert_eq!((said.machine.as_str(), said.held, said.boot_id.as_str()), (machine.as_str(), 7, "boot-1"));

    // Машина другого воркера и адрес без машины: отказ, и до контроллера ничего не доходит — следующим придёт соседнее.
    for foreign in ["127.0.0.4", "127.0.0.9"] {
        let refused = stand.dirty(foreign, 1).await.expect_err("чужой адрес");
        assert_eq!(refused.code(), Code::PermissionDenied, "{foreign}: {refused}");
    }
    stand.dirty("127.0.0.3", 2).await.expect("своя машина");
    assert_eq!(link.dirty().await.machine, neighbour);

    // Адрес перешёл другой машине: прежний ответ `WhoIs` не помнят.
    let stopped = stand.client.machine(&*machine).stop().force().wait().await.expect("остановка");
    assert!(matches!(stopped, Arrival::Arrived(_)), "машина не остановилась");
    stand.client.machine(&*machine).remove().await.expect("удаление");
    let heir = stand.addressed_machine("worker-1", "127.0.0.2").await;
    stand.dirty("127.0.0.2", 3).await.expect("новая машина");
    assert_eq!(link.dirty().await.machine, heir);
}

#[tokio::test]
async fn dirty_is_refused_while_there_is_no_stream() {
    let mut stand = Stand::new().await;
    let machine = stand.addressed_machine("worker-1", "127.0.0.2").await;
    let mut link = stand.controller.attached().await;
    link.opened().await;
    stand.dirty("127.0.0.2", 1).await.expect("поток есть");

    let at = stand.controller.at;
    stand.controller.stop().await;
    drop(link);
    let asked = Instant::now();
    let refused = loop {
        // Обрыв хост замечает не мгновенно.
        if let Err(refused) = stand.dirty("127.0.0.2", 2).await {
            break refused;
        }
        assert!(asked.elapsed() < SOON, "Door принимает без потока");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(refused.code(), Code::Unavailable, "{refused}");

    // Отказанное не откладывается: в новый поток приходит только новый вызов.
    stand.controller = Controller::start(at, &stand.cert);
    let mut link = stand.controller.attached().await;
    let asked = Instant::now();
    while let Err(refused) = stand.dirty("127.0.0.2", 3).await {
        assert!(asked.elapsed() < SOON, "Door не видит новый поток: {refused}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let said = link.dirty().await;
    assert_eq!((said.machine, said.held), (machine, 3));
}

#[tokio::test]
async fn a_hung_guest_times_out_without_holding_other_machines() {
    let mut stand = Stand::new().await;
    let (hung, other) = (stand.machine("worker-1").await, stand.machine("worker-1").await);
    let mut sealing = stuck_guest(&stand);
    let mut link = stand.controller.attached().await;
    let mut call = 0;
    link.status(&mut call, &hung).await;
    link.status(&mut call, &other).await;

    let asked = Instant::now();
    link.command(100, &hung, SealRequest { term: 1, epoch: 1 }, 2000);
    // Той же машине — после `Seal`; другой — не дожидаясь его.
    link.command(101, &hung, StatusRequest {}, AMPLE_MS);
    link.command(102, &other, StatusRequest {}, AMPLE_MS);
    let first = link.answer().await;
    assert_eq!((first.call, first.code), (102, 0), "{}", first.error);
    let second = link.answer().await;
    assert_eq!((second.call, second.code), (100, 4), "{}", second.error);
    assert!(asked.elapsed() >= Duration::from_secs(2));
    let third = link.answer().await;
    assert_eq!((third.call, third.code), (101, 0), "{}", third.error);
    sealing.recv().await.expect("Seal дошёл до гостя");

    // Команда, не дождавшаяся очереди, тоже отвечает тайм-аутом, и следующая её не обгоняет.
    link.command(103, &hung, SealRequest { term: 1, epoch: 2 }, 2000);
    link.command(104, &hung, StatusRequest {}, 100);
    link.command(105, &hung, StatusRequest {}, AMPLE_MS);
    let mut order = Vec::new();
    for _ in 0..3 {
        let answered = link.answer().await;
        order.push((answered.call, answered.code));
    }
    assert_eq!(order, [(104, 4), (103, 4), (105, 0)]);
}

#[tokio::test]
async fn the_stream_comes_back_after_the_controller_restarts() {
    let mut stand = Stand::new().await;
    let machine = stand.machine("worker-1").await;
    let mut sealing = stuck_guest(&stand);
    let mut link = stand.controller.attached().await;
    let mut call = 0;
    link.status(&mut call, &machine).await;
    link.command(100, &machine, SealRequest { term: 1, epoch: 1 }, 2000);
    tokio::time::timeout(SOON, sealing.recv()).await.expect("вовремя").expect("Seal дошёл до гостя");

    let at = stand.controller.at;
    stand.controller.stop().await;
    stand.controller = Controller::start(at, &stand.cert);
    let mut link = stand.controller.attached().await;
    assert!(matches!(link.said().await, Said::Heartbeat(_)), "первым — heartbeat");

    // Зависший вызов прошлого потока новых команд не держит, и ответа на него здесь не будет.
    link.command(200, &machine, StatusRequest {}, AMPLE_MS);
    let answered = link.answer().await;
    assert_eq!((answered.call, answered.code), (200, 0), "{}", answered.error);
    let quiet = Instant::now();
    while quiet.elapsed() < Duration::from_millis(2500) {
        let said = link.said().await;
        assert!(matches!(said, Said::Heartbeat(_)), "ответ прошлого потока: {said:?}");
    }

    // Контроллер закрыл поток сам — хост открывает новый.
    drop(link);
    let mut link = stand.controller.attached().await;
    assert!(matches!(link.said().await, Said::Heartbeat(_)));
}

#[tokio::test]
async fn a_controller_with_a_foreign_certificate_is_refused() {
    let fake = Fake::start_free().await.expect("свободный адрес");
    let dir = Dir::new(&fake);
    let mut controller = Controller::start(any_port(), &Cert::new());
    let started = Instant::now();
    let host = HostService::start(&dir.0, fake.ip(), controller.at, &Cert::new().pem);

    let refused = async {
        while host.log().matches("нет потока к контроллеру").count() < 5 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(SOON, refused).await.expect("отказы в журнале");
    // Паузы растут: 0,1 + 0,2 + 0,4 + 0,8 с до пятого отказа.
    assert!(started.elapsed() >= Duration::from_millis(1400), "пауза не растёт: {:?}", started.elapsed());
    assert!(controller.attached.try_recv().is_err(), "поток открылся");
    assert!(host.log().contains("invalid peer certificate"), "{}", host.log());
    assert!(!host.log().contains(TOKEN), "токен в журнале");
}

#[tokio::test]
async fn a_controller_silent_in_the_tls_handshake_is_dropped_and_the_pause_keeps_growing() {
    let fake = Fake::start_free().await.expect("свободный адрес");
    let dir = Dir::new(&fake);
    let cert = Cert::new();
    let listener = tokio::net::TcpListener::bind(any_port()).await.expect("порт");
    let at = listener.local_addr().expect("адрес");
    let _host = HostService::start(&dir.0, fake.ip(), at, &cert.pem);

    // TCP принят, а `ServerHello` не будет: хост обязан бросить попытку сам.
    let (mut held, mut accepted) = (Vec::new(), Vec::new());
    while held.len() < 5 {
        let next = tokio::time::timeout(SOON, listener.accept()).await.expect("новая попытка");
        held.push(next.expect("соединение").0);
        accepted.push(Instant::now());
    }
    // Попытка длиннее наибольшей паузы, но потока не было: пауза растёт. Срок 3 с и пауза 0,8 с.
    let last = accepted[4] - accepted[3];
    assert!(last >= Duration::from_millis(3500), "пауза не растёт: {last:?}");

    drop(listener);
    let mut controller = Controller::start(at, &cert);
    let mut link = controller.attached().await;
    assert!(matches!(link.said().await, Said::Heartbeat(_)));
}

#[tokio::test]
async fn locked_output_is_logged_once_a_second_while_there_is_no_controller() {
    let mut stand = Stand::new().await;
    let first = stand.addressed_machine("worker-1", "127.0.0.2").await;
    let second = stand.addressed_machine("worker-1", "127.0.0.3").await;
    let mut link = stand.controller.attached().await;
    link.opened().await;
    stand.dirty("127.0.0.2", 1).await.expect("поток есть");
    assert!(!stand.host.log().contains("output locked"), "поток есть: {}", stand.host.log());
    assert!(!stand.host.log().contains("controller is back"), "первый поток — не возвращение");

    let at = stand.controller.at;
    stand.controller.stop().await;
    drop(link);
    stand.host.logged("нет потока к контроллеру").await;
    let cut = Instant::now();
    let mut held = 0;
    while cut.elapsed() < Duration::from_millis(2600) {
        held += 1;
        for (address, held) in [("127.0.0.2", held), ("127.0.0.3", held + 1000)] {
            let refused = stand.dirty(address, held).await.expect_err("потока нет");
            assert_eq!(refused.code(), Code::Unavailable, "{refused}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let most = cut.elapsed().as_secs() as usize + 1;
    for (machine, base) in [(&first, 0), (&second, 1000)] {
        let lines = stand.host.locked(machine);
        assert!((2..=most).contains(&lines.len()), "не раз в секунду: {lines:?}");
        assert_eq!(lines[0].0, base + 1, "{lines:?}");
        assert!(lines.windows(2).all(|pair| pair[0].0 < pair[1].0), "число не растёт: {lines:?}");
        assert!(lines.last().expect("строки").1 >= 1, "секунды не идут: {lines:?}");
    }
    // Чужой адрес `WhoIs` не называет — и строки о нём нет.
    let lines = stand.host.log().matches("output locked").count();
    stand.dirty("127.0.0.9", 1).await.expect_err("чужой адрес");
    assert_eq!(stand.host.log().matches("output locked").count(), lines);

    stand.controller = Controller::start(at, &stand.cert);
    let mut link = stand.controller.attached().await;
    link.opened().await;
    let lines = stand.host.log().matches("output locked").count();
    stand.dirty("127.0.0.2", 5).await.expect("поток вернулся");
    assert_eq!(stand.host.log().matches("output locked").count(), lines);
    assert_eq!(stand.host.log().matches("controller is back").count(), 1, "{}", stand.host.log());

    // Следующий обрыв — отсчёт заново.
    let before = stand.host.locked(&first).len();
    stand.controller.stop().await;
    drop(link);
    let asked = Instant::now();
    while stand.host.locked(&first).len() == before {
        assert!(asked.elapsed() < SOON, "нет строки после второго обрыва");
        let _ = stand.dirty("127.0.0.2", 6).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(stand.host.locked(&first).last(), Some(&(6, 0)));
}

/// Сервис перезапустился на уже отрезанном узле: первый поток процесса — тоже возвращение.
#[tokio::test]
async fn a_host_started_without_a_controller_logs_its_return() {
    let mut stand = Stand::new().await;
    let machine = stand.addressed_machine("worker-1", "127.0.0.2").await;
    let at = stand.controller.at;
    stand.controller.stop().await;
    stand.host.child.kill().expect("прежний сервис");
    stand.host.child.wait().expect("прежний сервис");
    stand.host = HostService::start(&stand.dir.0, stand.fake.ip(), at, &stand.cert.pem);
    stand.host.logged("нет потока к контроллеру").await;
    stand.dirty("127.0.0.2", 4).await.expect_err("потока нет");
    assert!(matches!(stand.host.locked(&machine)[..], [(4, _)]), "{}", stand.host.log());

    stand.controller = Controller::start(at, &stand.cert);
    stand.controller.attached().await.opened().await;
    assert_eq!(stand.host.log().matches("controller is back").count(), 1, "{}", stand.host.log());
}

/// Всё для хоста, кроме него самого: машин этим тестам не нужно, а контроллер настраивают до его запуска.
async fn unstarted() -> (Fake, Dir, Cert, Controller) {
    let fake = Fake::start_free().await.expect("свободный адрес");
    let dir = Dir::new(&fake);
    let cert = Cert::new();
    let controller = Controller::start(any_port(), &cert);
    (fake, dir, cert, controller)
}

/// TCP между хостом и контроллером, который можно оборвать без FIN: байты перестают ходить, соединения остаются.
async fn wire(to: SocketAddr) -> (SocketAddr, watch::Sender<bool>, mpsc::UnboundedReceiver<()>) {
    let listener = TcpListener::bind(any_port()).await.expect("порт");
    let at = listener.local_addr().expect("адрес");
    let (cut, is_cut) = watch::channel(false);
    let (accepted, connections) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut near, _) = listener.accept().await.expect("соединение");
            let _ = accepted.send(());
            let mut is_cut = is_cut.clone();
            tokio::spawn(async move {
                let mut far = TcpStream::connect(to).await.expect("контроллер");
                tokio::select! {
                    biased;
                    _ = is_cut.wait_for(|cut| *cut) => {}
                    _ = tokio::io::copy_bidirectional(&mut near, &mut far) => return,
                }
                std::future::pending::<()>().await;
            });
        }
    });
    (at, cut, connections)
}

#[tokio::test]
async fn a_controller_gone_without_fin_is_noticed_by_keepalive() {
    let (fake, dir, cert, mut controller) = unstarted().await;
    let (at, cut, mut connections) = wire(controller.at).await;
    let _host = HostService::start(&dir.0, fake.ip(), at, &cert.pem);
    let mut link = controller.attached().await;
    link.opened().await;
    connections.recv().await.expect("первое соединение");

    cut.send_replace(true);
    // Ping через 1 с и 2 с на ответ, потом новое соединение; без срока на ответ hyper ждал бы 20 с.
    let again = tokio::time::timeout(Duration::from_secs(10), connections.recv()).await;
    again.expect("хост не заметил пропажу").expect("провод цел");
}

#[tokio::test]
async fn an_attach_without_an_answer_is_dropped() {
    let (fake, dir, cert, mut controller) = unstarted().await;
    controller.manners.mute.store(1, Ordering::SeqCst);
    let host = HostService::start(&dir.0, fake.ip(), controller.at, &cert.pem);
    // TLS прошёл, ping отвечают: кроме срока на `Attach` бросить эту попытку некому.
    let mut link = controller.attached().await;
    assert!(matches!(link.said().await, Said::Heartbeat(_)));
    assert!(host.log().contains("Attach без ответа"), "{}", host.log());
}

#[tokio::test]
async fn a_stream_that_lived_long_resets_the_pause() {
    let (fake, dir, cert, mut controller) = unstarted().await;
    // Пять отказов доводят паузу до наибольшей, 2 с.
    controller.manners.refuse.store(5, Ordering::SeqCst);
    let _host = HostService::start(&dir.0, fake.ip(), controller.at, &cert.pem);
    let link = controller.attached().await;
    tokio::time::sleep(Duration::from_millis(2500)).await;

    let closed = Instant::now();
    drop(link);
    controller.attached().await;
    assert!(closed.elapsed() < Duration::from_millis(1500), "пауза не сброшена: {:?}", closed.elapsed());
}

//! Путь команд до гостя: `Hosted` и `Inside/Call`, память гостя в точке, настоящий агент на unix-сокете.

use std::path::PathBuf;
use std::time::Duration;

use contracts::lazarus::{
    PromoteRequest, ReleaseRequest, SealAnswer, SealRequest, StatusAnswer, StatusRequest, guard_server,
};
use contracts::virtax_init::{self as init, guest_server};
use contracts::{GUEST_SERVICE, GuardCall, lazarus as l};
use lazarus_fake_virtax::{Delays, Fake, NETWORK, Reach};
use prost::Message;
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::{Endpoint, Server};
use tonic::{Code, Request, Response, Status};
use virtax::{
    Arrival, Client, Conflict, Error, MachineId, Missing, Net, Phase, PointId, PointState, Size, UsesService,
};
use virtax_cluster_proto::hosted_client::HostedClient;
use virtax_cluster_proto::{
    HostedCallRequest, HostedCallStart, HostedChunk, WhoIsRequest, hosted_call_request as hosted,
};
use virtax_control_api::cluster::{EventsRequest, changed::Of, event::What};

const WITHIN: Duration = Duration::from_secs(20);
const HOUR: Duration = Duration::from_secs(3600);

fn path(fake: &Fake, name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("fake-{}-{}-{name}.sock", std::process::id(), fake.ip()));
    let _ = std::fs::remove_file(&path);
    path
}

async fn start() -> (Fake, Client) {
    let fake = Fake::start_free().await.expect("свободный адрес");
    let api = fake.ip().to_string().parse().expect("адрес API");
    let client = Client::connect(&api, "secret".parse::<virtax::ApiKey>().expect("ключ")).await.expect("клиент");
    (fake, client)
}

async fn machine(client: &Client) -> (MachineId, String) {
    let boot = client.disks().from_image("library/redis:8").wait().await.expect("диск");
    let net = Net::new("net0", NETWORK);
    let arriving = client.machines().create_oci(&boot.id, Size::default()).net(net).wait();
    let Arrival::Arrived(machine) = arriving.await.expect("машина") else {
        panic!("машина не дошла")
    };
    let address = machine.shape.nets().next().and_then(|net| net.address.clone()).expect("адрес");
    (machine.id.clone(), address)
}

async fn guarded(client: &Client) -> (MachineId, String) {
    let (id, address) = machine(client).await;
    client.machine(&id).add_service(UsesService::new(GUEST_SERVICE)).await.expect("сервис");
    listening(client, &id).await;
    (id, address)
}

/// Ждёт агента, как его ждёт контроллер: сервис стартует не сразу.
async fn listening(client: &Client, id: &MachineId) {
    let up = async {
        while let Err(refused) = ask(client, id, StatusRequest {}).await {
            assert!(matches!(refused, Error::Missing(Missing::NothingListens)), "{refused:?}");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(WITHIN, up).await.expect("агент");
}

/// Проматывает часы: всё, что отложено не дольше, случается.
async fn pass(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
}

async fn worker(fake: &Fake, name: &str) -> HostedClient<tonic::transport::Channel> {
    let socket = path(fake, name);
    fake.serve_worker(name, &socket).expect("сокет воркера");
    let endpoint = Endpoint::from_shared(format!("unix://{}", socket.display())).expect("путь");
    let channel = endpoint.connect().await.expect("соединение");
    // Соединение уже есть: файл сокета больше не нужен.
    std::fs::remove_file(socket).expect("уборка");
    HostedClient::new(channel)
}

async fn hosted_call(
    host: &mut HostedClient<tonic::transport::Channel>,
    id: &MachineId,
    method: &str,
    said: Vec<u8>,
) -> Result<Vec<u8>, Status> {
    let start = HostedCallStart { machine: id.to_string(), service: GUEST_SERVICE.into(), method: method.into() };
    let requests = [hosted::Request::Start(start), hosted::Request::Chunk(HostedChunk { bytes: said })];
    let requests = requests.map(|request| HostedCallRequest { request: Some(request) });
    let mut answers = host.call(tokio_stream::iter(requests)).await?.into_inner();
    Ok(answers.message().await?.expect("ответ").bytes)
}

async fn inside_call(client: &Client, id: &MachineId, method: &str, said: Vec<u8>) -> Result<Vec<u8>, Error> {
    let answers = client.machine(id).call(GUEST_SERVICE, method, tokio_stream::once(said)).await?;
    let mut answers = std::pin::pin!(answers);
    answers.next().await.expect("ответ")
}

async fn ask<Q: GuardCall>(client: &Client, id: &MachineId, question: Q) -> Result<Q::Answer, Error> {
    let answer = inside_call(client, id, Q::METHOD, question.encode_to_vec()).await?;
    Ok(Q::Answer::decode(&answer[..]).expect("ответ агента"))
}

async fn status(client: &Client, id: &MachineId) -> StatusAnswer {
    ask(client, id, StatusRequest {}).await.expect("Status")
}

async fn seal(client: &Client, id: &MachineId, epoch: u64) -> SealAnswer {
    ask(client, id, SealRequest { term: 1, epoch }).await.expect("Seal")
}

async fn restore(client: &Client, point: &PointId, old: &MachineId, address: &str) -> MachineId {
    let kept = client.point(point).get().await.expect("точка");
    let boot = client.disk(kept.disk("boot").expect("диск точки")).copy().wait().await.expect("копия");
    client.machine(old).stop().force().wait().await.expect("остановка");
    client.machine(old).remove().await.expect("удаление");
    let net = Net::new("net0", NETWORK).address(address);
    let arriving = client.machines().create_from_point(point, &boot.id).net(net).on("worker-2").wait();
    let Arrival::Arrived(machine) = arriving.await.expect("машина") else {
        panic!("машина не дошла")
    };
    machine.id.clone()
}

#[tokio::test]
async fn hosted_and_inside_reach_the_same_guest() {
    let (fake, client) = start().await;
    let (id, address) = guarded(&client).await;
    fake.packet(id.as_ref(), "ответ 1").expect("пакет");
    let mut host = worker(&fake, "worker-1").await;
    let mut other = worker(&fake, "worker-2").await;

    let through_host = hosted_call(&mut host, &id, StatusRequest::METHOD, Vec::new()).await.expect("Status");
    let through_api = inside_call(&client, &id, StatusRequest::METHOD, Vec::new()).await.expect("Status");
    assert_eq!(through_host, through_api);
    assert_eq!(StatusAnswer::decode(&through_host[..]).expect("ответ").unsealed_packets, 1);

    let who = host.who_is(WhoIsRequest { address: address.clone() }).await.expect("WhoIs").into_inner();
    assert_eq!(who.id, id.to_string());
    let refused = host.who_is(WhoIsRequest { address: "10.232.0.250".into() }).await.expect_err("чужой адрес");
    assert_eq!(refused.code(), Code::NotFound);
    let refused = other.who_is(WhoIsRequest { address }).await.expect_err("машина другого воркера");
    assert_eq!(refused.code(), Code::NotFound);
    let refused = hosted_call(&mut other, &id, StatusRequest::METHOD, Vec::new()).await.expect_err("чужая машина");
    assert_eq!(refused.code(), Code::NotFound);

    let (bare, _) = machine(&client).await;
    let refused = ask(&client, &bare, StatusRequest {}).await;
    assert!(matches!(refused, Err(Error::Missing(Missing::NoSuchService { .. }))), "{refused:?}");
    fake.packet(bare.as_ref(), "без агента").expect("пакет");
    assert_eq!(fake.sent(bare.as_ref()), ["без агента"]);
}

#[tokio::test]
async fn the_guest_holds_output_until_its_epoch_is_released() {
    let (fake, client) = start().await;
    let (id, _) = guarded(&client).await;
    fake.packet(id.as_ref(), "a").expect("пакет");
    let sealed = seal(&client, &id, 1).await;
    assert_eq!(sealed.held, 1);
    fake.packet(id.as_ref(), "b").expect("пакет");
    assert!(fake.sent(id.as_ref()).is_empty());

    let release = ReleaseRequest { term: 1, epoch: 1, run: sealed.run.clone() };
    let refused = ask(&client, &id, ReleaseRequest { run: "чужой".into(), ..release.clone() }).await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(ask(&client, &id, release.clone()).await.expect("Release").released, 1);
    assert_eq!(ask(&client, &id, release).await.expect("повтор").released, 0);
    assert_eq!(fake.sent(id.as_ref()), ["a"]);
    let after = status(&client, &id).await;
    assert_eq!((after.sealed, after.released, after.held_packets, after.unsealed_packets), (1, 1, 1, 1));

    let mut host = worker(&fake, "worker-1").await;
    let stale = SealRequest { term: 0, epoch: 2 }.encode_to_vec();
    let refused = hosted_call(&mut host, &id, SealRequest::METHOD, stale).await.expect_err("старый term");
    assert_eq!(refused.code(), Code::Aborted);
}

#[tokio::test]
async fn memory_comes_back_from_a_point_and_is_lost_on_a_cold_start() {
    let (fake, client) = start().await;
    let (old, address) = guarded(&client).await;
    fake.packet(old.as_ref(), "в точке").expect("пакет");
    let sealed = seal(&client, &old, 7).await;
    let point = client.machine(&old).capture().wait().await.expect("точка");
    fake.packet(old.as_ref(), "после точки").expect("пакет");
    seal(&client, &old, 8).await;

    let new = restore(&client, &point.id, &old, &address).await;
    let back = status(&client, &new).await;
    assert_eq!((back.sealed, back.held_packets, back.boot_id.as_str()), (7, 1, sealed.boot_id.as_str()));
    assert_eq!(fake.written(new.as_ref()), ["в точке"]);
    ask(&client, &new, PromoteRequest { term: 2, epoch: 7 }).await.expect("Promote");
    assert_eq!(fake.sent(new.as_ref()), ["в точке"]);
    assert!(fake.sent(old.as_ref()).is_empty());

    let (cold, _) = guarded(&client).await;
    let fresh = status(&client, &cold).await;
    assert_eq!((fresh.sealed, fresh.held_packets), (0, 0));
    assert_ne!(fresh.boot_id, sealed.boot_id);
    assert!(fake.written(cold.as_ref()).is_empty());
    let refused = ask(&client, &cold, l::PromoteRequest { term: 2, epoch: 7 }).await;
    assert!(refused.is_err(), "{refused:?}");
}

/// Агент на unix-сокете: отвечает на `Status` своим `term` и записывает, что ему сказал init.
#[derive(Clone)]
struct Agent(mpsc::UnboundedSender<String>);

#[tonic::async_trait]
impl guard_server::Guard for Agent {
    async fn seal(&self, _: Request<SealRequest>) -> Result<Response<SealAnswer>, Status> {
        Err(Status::unavailable("правило не встало"))
    }

    async fn release(&self, _: Request<ReleaseRequest>) -> Result<Response<l::ReleaseAnswer>, Status> {
        Err(Status::unimplemented("не нужно"))
    }

    async fn promote(&self, _: Request<PromoteRequest>) -> Result<Response<l::PromoteAnswer>, Status> {
        Err(Status::unimplemented("не нужно"))
    }

    async fn status(&self, _: Request<StatusRequest>) -> Result<Response<StatusAnswer>, Status> {
        Ok(Response::new(StatusAnswer { term: 42, ..StatusAnswer::default() }))
    }
}

#[tonic::async_trait]
impl guest_server::Guest for Agent {
    async fn configure(
        &self,
        asked: Request<init::ConfigureRequest>,
    ) -> Result<Response<init::ConfigureAnswer>, Status> {
        let asked = asked.into_inner();
        let _ = self.0.send(format!("configure {} {} {}", asked.machine, asked.config, asked.why));
        Ok(Response::new(init::ConfigureAnswer { configured: true }))
    }

    async fn hook(&self, asked: Request<init::HookRequest>) -> Result<Response<init::HookAnswer>, Status> {
        let _ = self.0.send(format!("hook {}", asked.into_inner().moment));
        Ok(Response::new(init::HookAnswer { done: true }))
    }
}

/// Настоящий агент на unix-сокете: дальше за всех гостей подделки отвечает он. Отдаёт то, что ему сказал init.
fn real_agent(fake: &Fake) -> Heard {
    let socket = path(fake, "agent");
    let (told, heard) = mpsc::unbounded_channel();
    let incoming = UnixListenerStream::new(UnixListener::bind(&socket).expect("сокет агента"));
    let router = Server::builder()
        .add_service(guard_server::GuardServer::new(Agent(told.clone())))
        .add_service(guest_server::GuestServer::new(Agent(told)));
    tokio::spawn(router.serve_with_incoming(incoming));
    fake.guest_socket(&socket);
    Heard { heard, socket }
}

struct Heard {
    heard: mpsc::UnboundedReceiver<String>,
    socket: PathBuf,
}

impl Heard {
    async fn next(&mut self) -> String {
        tokio::time::timeout(WITHIN, self.heard.recv()).await.expect("вовремя").expect("агент")
    }
}

impl Drop for Heard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

async fn configured(client: &Client, id: &MachineId, config: &str) {
    let service = UsesService::new(GUEST_SERVICE).config(config);
    client.machine(id).add_service(service).await.expect("конфиг");
}

#[tokio::test]
async fn a_real_agent_is_configured_hooked_and_asked() {
    let (fake, client) = start().await;
    let mut agent = real_agent(&fake);

    let (id, address) = machine(&client).await;
    // Конфиг сменился, пока агент не слушал: первым словом он получает уже новый.
    fake.set_delays(Delays { guest: HOUR, ..Delays::default() });
    client.machine(&id).add_service(UsesService::new(GUEST_SERVICE).config("ноль")).await.expect("сервис");
    client.machine(&id).add_service(UsesService::new(GUEST_SERVICE).config("раз")).await.expect("конфиг");
    pass(HOUR).await;
    assert_eq!(agent.next().await, format!("configure {id} раз 0"));
    client.machine(&id).add_service(UsesService::new(GUEST_SERVICE).config("два")).await.expect("конфиг");
    assert_eq!(agent.next().await, format!("configure {id} два 1"));

    listening(&client, &id).await;
    assert_eq!(status(&client, &id).await.term, 42);
    let mut host = worker(&fake, "worker-1").await;
    let refused = hosted_call(&mut host, &id, SealRequest::METHOD, Vec::new()).await.expect_err("отказ агента");
    assert_eq!((refused.code(), refused.message()), (Code::Unavailable, "правило не встало"));
    assert!(fake.packet(id.as_ref(), "пакет").is_err());

    let point = client.machine(&id).capture().wait().await.expect("точка");
    restore(&client, &point.id, &id, &address).await;
    assert_eq!(agent.next().await, "hook 1");
}

#[tokio::test]
async fn the_binary_serves_the_api_and_the_worker_sockets() {
    // Свободный адрес берётся у подделки и тут же отдаётся бинарю.
    let free = Fake::start_free().await.expect("свободный адрес");
    let ip = free.ip();
    let dir = std::env::temp_dir().join(format!("fake-bin-{}-{ip}", std::process::id()));
    free.stop().await;
    std::fs::create_dir_all(&dir).expect("каталог");
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_lazarus-fake-virtax"));
    command.arg(ip.to_string()).arg(&dir).stdout(std::process::Stdio::piped()).kill_on_drop(true);
    let mut child = command.spawn().expect("бинарь");
    let mut out = child.stdout.take().expect("вывод");
    let mut ready = [0; 6];
    let read = tokio::io::AsyncReadExt::read_exact(&mut out, &mut ready);
    tokio::time::timeout(WITHIN, read).await.expect("вовремя").expect("строка");
    assert_eq!(&ready, b"ready\n");
    tokio::net::TcpStream::connect((ip, 7400)).await.expect("Control API");
    tokio::net::UnixStream::connect(dir.join("worker-2.sock")).await.expect("сокет воркера");
    child.kill().await.expect("остановка");
    std::fs::remove_dir_all(dir).expect("уборка");
}

#[tokio::test]
async fn the_guest_keeps_the_guard_rules() {
    let (fake, client) = start().await;
    let (id, _) = guarded(&client).await;
    let mut host = worker(&fake, "worker-1").await;
    let code = |refused: Result<Vec<u8>, Status>| refused.map_err(|status| status.code());
    let mut call = async |method: &str, said: Vec<u8>| code(hosted_call(&mut host, &id, method, said).await);
    fake.packet(id.as_ref(), "a").expect("пакет");
    let sealed = seal(&client, &id, 5).await;
    // Повтор Seal границу не двигает.
    fake.packet(id.as_ref(), "b").expect("пакет");
    assert_eq!(seal(&client, &id, 5).await.held, 1);
    let behind = SealRequest { term: 1, epoch: 4 }.encode_to_vec();
    assert_eq!(call(SealRequest::METHOD, behind).await, Err(Code::FailedPrecondition));
    let release = |term, epoch| ReleaseRequest { term, epoch, run: sealed.run.clone() }.encode_to_vec();
    assert_eq!(call(ReleaseRequest::METHOD, release(1, 6)).await, Err(Code::FailedPrecondition));
    assert_eq!(call(ReleaseRequest::METHOD, release(2, 5)).await, Err(Code::FailedPrecondition));
    let promote = PromoteRequest { term: 3, epoch: 5 };
    assert_eq!(ask(&client, &id, promote).await.expect("Promote").released, 1);
    assert_eq!(ask(&client, &id, promote).await.expect("повтор").released, 0);
    assert_eq!(call(ReleaseRequest::METHOD, release(1, 5)).await, Err(Code::Aborted));
    assert_eq!(fake.sent(id.as_ref()), ["a"]);
    let after = status(&client, &id).await;
    assert_eq!((after.term, after.unsealed_packets), (3, 1));
}

#[tokio::test]
async fn a_restarted_agent_forgets_epochs_but_not_the_boot() {
    let (_fake, client) = start().await;
    let (id, _) = guarded(&client).await;
    let sealed = seal(&client, &id, 3).await;
    client.machine(&id).remove_service(GUEST_SERVICE).await.expect("снять");
    client.machine(&id).add_service(UsesService::new(GUEST_SERVICE)).await.expect("вернуть");
    listening(&client, &id).await;
    let after = status(&client, &id).await;
    assert_eq!((after.sealed, &after.boot_id), (0, &sealed.boot_id));
    assert_ne!(seal(&client, &id, 4).await.run, sealed.run);
}

#[tokio::test]
async fn the_snapshot_is_taken_after_the_answer_and_the_agent_starts_after_the_service() {
    let (fake, client) = start().await;
    let (id, address) = machine(&client).await;
    fake.set_delays(Delays { guest: HOUR, taken: HOUR, ..Delays::default() });
    client.machine(&id).add_service(UsesService::new(GUEST_SERVICE)).await.expect("сервис");
    let early = ask(&client, &id, StatusRequest {}).await;
    assert!(matches!(early, Err(Error::Missing(Missing::NothingListens))), "{early:?}");
    pass(HOUR).await;
    listening(&client, &id).await;

    let point = client.machine(&id).capture().await.expect("снимок принят");
    fake.packet(id.as_ref(), "до снимка").expect("пакет");
    pass(HOUR).await;
    client.point(&point.id).ready().await.expect("точка");
    fake.packet(id.as_ref(), "после").expect("пакет");
    let new = restore(&client, &point.id, &id, &address).await;
    assert!(fake.written(id.as_ref()).is_empty());
    assert_eq!(fake.written(new.as_ref()), ["до снимка"]);

    client.machine(&new).stop().force().wait().await.expect("остановка");
    let stopped = ask(&client, &new, StatusRequest {}).await;
    assert!(matches!(stopped, Err(Error::Conflict(virtax::Conflict::WrongPhase { .. }))), "{stopped:?}");
    // Память стирает сама остановка: машина ещё не удалена.
    assert!(fake.written(new.as_ref()).is_empty());
    let boot = client.disks().from_image("library/debian:13").wait().await.expect("диск");
    let Arrival::Arrived(efi) = client.machines().create_efi(&boot.id, Size::default()).wait().await.expect("efi")
    else {
        panic!("не дошла")
    };
    let refused = ask(&client, &efi.id, StatusRequest {}).await;
    assert!(matches!(refused, Err(Error::Conflict(virtax::Conflict::NoInit { .. }))), "{refused:?}");
}

#[tokio::test]
async fn a_rebooted_worker_boots_the_guest_anew_and_a_dead_one_answers_nothing() {
    let (fake, client) = start().await;
    let (id, address) = guarded(&client).await;
    let before = ask(&client, &id, StatusRequest {}).await.expect("агент");
    let mut host = worker(&fake, "worker-1").await;

    fake.set_delays(Delays { dead: HOUR, ..Delays::default() });
    fake.kill_worker("worker-1");
    let asked = WhoIsRequest { address: address.clone() };
    let refused = host.who_is(asked.clone()).await.expect_err("воркер без питания");
    assert_eq!(refused.code(), Code::Unavailable);
    let refused = ask(&client, &id, StatusRequest {}).await;
    assert!(matches!(refused, Err(Error::Unavailable(_) | Error::Transport(_))), "{refused:?}");

    fake.return_worker("worker-1");
    listening(&client, &id).await;
    let after = ask(&client, &id, StatusRequest {}).await.expect("агент");
    assert_ne!(after.boot_id, before.boot_id);
    assert_eq!(host.who_is(asked).await.expect("машина").into_inner().id, id.to_string());
}

#[tokio::test]
async fn what_the_agent_releases_on_a_cut_off_worker_is_lost() {
    let (fake, client) = start().await;
    let (id, _) = guarded(&client).await;
    let mut host = worker(&fake, "worker-1").await;
    fake.packet(id.as_ref(), "в обрыве").expect("пакет");
    let sealed = seal(&client, &id, 1).await;
    fake.set_delays(Delays { dead: HOUR, ..Delays::default() });
    fake.isolate_worker("worker-1");
    let release = ReleaseRequest { term: 1, epoch: 1, run: sealed.run }.encode_to_vec();
    hosted_call(&mut host, &id, ReleaseRequest::METHOD, release).await.expect("агент отвечает host-сервису");
    fake.return_worker("worker-1");
    assert_eq!(status(&client, &id).await.released, 1);
    assert!(fake.sent(id.as_ref()).is_empty());
}

/// События после `after`: номер и что случилось.
async fn events_after(client: &Client, after: u64) -> Vec<(u64, Option<What>)> {
    let request = EventsRequest { after: Some(after), follow: Some(false), machine: None, node: None };
    let mut told = client.services().cluster.clone().events(request).await.expect("события").into_inner();
    let mut events = Vec::new();
    while let Some(event) = told.message().await.expect("поток событий") {
        events.push((event.at, event.what));
    }
    events
}

fn no_caller(refused: Result<Vec<u8>, Error>) {
    assert!(
        matches!(refused, Err(Error::Missing(Missing::Other { ref name, .. })) if name == "virtax.cluster.NoSuchCaller"),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_stranded_machine_is_replaced_once_its_net_is_unplugged() {
    let (fake, client) = start().await;
    let mut host = worker(&fake, "worker-1").await;
    let (id, address) = guarded(&client).await;
    let kept = client.machine(&id).capture().await.expect("снимок");
    client.point(&kept).ready().await.expect("точка");
    let target = |id: &MachineId| virtax::Target::new(id.clone(), "net0", 6379);
    let allocating = client.ports().allocate("public", virtax::PortProtocol::Tcp).to(target(&id));
    let public = allocating.await.expect("порт").id.to_string();
    fake.set_delays(Delays { ready: HOUR, dead: HOUR, ..Delays::default() });
    let lost = client.machine(&id).capture().await.expect("снимок");
    // Память снята, слой диска ещё в пути.
    pass(Duration::from_secs(1)).await;
    let before = events_after(&client, 0).await.last().expect("события были").0;
    assert!(fake.strand(id.as_ref()).is_err(), "воркер с питанием");

    fake.kill_worker("worker-1");
    fake.strand(id.as_ref()).expect("застрянет");
    fake.return_worker("worker-1");
    pass(HOUR * 2).await;

    let stuck = client.machine(&id).get().await.expect("машина");
    assert_eq!((stuck.phase, stuck.wanted), (Phase::Running, Phase::Running));
    assert_eq!(stuck.on.as_ref().map(ToString::to_string).as_deref(), Some("worker-1"));
    let waiting = stuck.waiting.expect("почему не запускается");
    assert!(waiting.contains("is not whole in the pool") && waiting.contains(&lost.id.to_string()), "{waiting}");
    assert!(!fake.alive(id.as_ref()));
    assert!(events_after(&client, before).await.is_empty(), "ни о машине, ни об узле событий нет");
    assert_eq!(fake.reach(&public), Some(Reach::Silent));
    let named = host.who_is(WhoIsRequest { address: address.clone() }).await.expect("WhoIs");
    assert_eq!(named.into_inner().id, id.to_string());
    let refused = hosted_call(&mut host, &id, StatusRequest::METHOD, Vec::new()).await.expect_err("нет машины");
    assert_eq!((refused.code(), refused.message()), (Code::NotFound, "no machine on this worker has this address"));
    no_caller(inside_call(&client, &id, StatusRequest::METHOD, Vec::new()).await);

    let taken = client.machine(&id).capture().await.expect("принят");
    pass(HOUR * 2).await;
    for point in [&lost.id, &taken.id] {
        assert_eq!(client.point(point).get().await.expect("точка").state, PointState::Keeping);
    }

    client.machine(&id).stop().force().await.expect("принят");
    for wait in [Duration::from_secs(1), Duration::from_secs(60)] {
        pass(wait).await;
        let refused = client.machine(&id).remove().await;
        assert!(
            matches!(refused, Err(Error::Conflict(Conflict::WrongPhase { phase: Phase::Running, .. }))),
            "{refused:?}"
        );
    }
    assert_eq!(client.machine(&id).get().await.expect("машина").wanted, Phase::Stopped);

    let before = events_after(&client, 0).await.last().expect("события были").0;
    let bare = client.machine(&id).unplug("net0").await.expect("карта снята");
    assert!(bare.shape.nets().next().is_none());
    let told = events_after(&client, before).await;
    assert!(
        matches!(&told[..], [(_, Some(What::Changed(c)))] if c.of() == Of::Machine && c.id == id.to_string()),
        "{told:?}"
    );
    host.who_is(WhoIsRequest { address: address.clone() }).await.expect_err("адрес свободен");
    let disk = client.point(&kept.id).get().await.expect("точка").disk("boot").expect("диск точки").clone();
    let copy = client.disk(&disk).copy().await.expect("копия");
    let net = Net::new("net0", NETWORK).address(address.clone());
    let arriving = client.machines().create_from_point(&kept.id, &copy.id).net(net).on("worker-2").wait();
    let Arrival::Arrived(new) = arriving.await.expect("машина") else { panic!("машина не дошла") };
    assert_eq!(new.shape.nets().next().and_then(|net| net.address.clone()), Some(address));
    assert!(fake.alive(new.id.as_ref()));
    client.port(public.as_str()).point(Some(target(&new.id))).await.expect("порт уводится");
    assert_eq!(fake.reach(&public), Some(Reach::Machine(new.id.to_string())));

    // Воркер стал dead — старая удаляется, как любая.
    fake.kill_worker("worker-1");
    pass(HOUR * 2).await;
    client.machine(&id).remove().await.expect("удаление");
    let gone = inside_call(&client, &id, StatusRequest::METHOD, Vec::new()).await;
    assert!(matches!(gone, Err(Error::Missing(Missing::NoSuchMachine { .. }))), "{gone:?}");
}

#[tokio::test]
async fn a_machine_from_a_point_goes_on_counting_its_disk_writes() {
    let (fake, client) = start().await;
    let (id, address) = guarded(&client).await;
    assert_eq!(status(&client, &id).await.disk_writes, Some(0));
    fake.write_disk(id.as_ref()).expect("запись");
    fake.write_disk(id.as_ref()).expect("запись");
    let point = client.machine(&id).capture().wait().await.expect("точка").id;
    fake.write_disk(id.as_ref()).expect("запись");
    assert_eq!(status(&client, &id).await.disk_writes, Some(3));

    let restored = restore(&client, &point, &id, &address).await;
    listening(&client, &restored).await;
    assert_eq!(status(&client, &restored).await.disk_writes, Some(2));
    assert!(!fake.wrong_disk(restored.as_ref()), "диск — копия диска точки");
    fake.write_disk(restored.as_ref()).expect("запись");
    assert_eq!(status(&client, &restored).await.disk_writes, Some(3));
}

/// Поднимает из точки на копии этого диска и говорит, пометила ли подделка машину. Машину убирает.
async fn wrong_on_a_copy_of(fake: &Fake, client: &Client, point: &PointId, disk: &virtax::DiskId) -> bool {
    let copy = client.disk(disk).copy().wait().await.expect("копия");
    let net = Net::new("net0", NETWORK);
    let arriving = client.machines().create_from_point(point, &copy.id).net(net).wait();
    let Arrival::Arrived(machine) = arriving.await.expect("машина") else {
        panic!("машина не дошла")
    };
    let wrong = fake.wrong_disk(machine.id.as_ref());
    client.machine(&machine.id).stop().force().wait().await.expect("остановка");
    client.machine(&machine.id).remove().await.expect("удаление");
    wrong
}

#[tokio::test]
async fn a_machine_raised_on_a_disk_with_other_contents_is_marked() {
    let (fake, client) = start().await;
    let (id, _) = machine(&client).await;
    let capture = async || client.machine(&id).capture().wait().await.expect("точка").id;
    let disk_of = async |point: &PointId| {
        let point = client.point(point).get().await.expect("точка");
        point.disk("boot").expect("диск точки").clone()
    };
    let first = capture().await;
    let unchanged = capture().await;
    fake.write_disk(id.as_ref()).expect("запись");
    let changed = capture().await;

    let same = disk_of(&unchanged).await;
    assert!(!wrong_on_a_copy_of(&fake, &client, &first, &same).await, "между точками не писали");
    let other = disk_of(&changed).await;
    assert!(wrong_on_a_copy_of(&fake, &client, &first, &other).await, "диск новее точки");
    let old = disk_of(&first).await;
    assert!(wrong_on_a_copy_of(&fake, &client, &changed, &old).await, "диск старее точки");
}

#[tokio::test]
async fn a_write_before_the_snapshot_is_taken_is_on_the_points_disk() {
    let (fake, client) = start().await;
    let (id, _) = machine(&client).await;
    let earlier = client.machine(&id).capture().wait().await.expect("точка").id;
    fake.set_delays(Delays { taken: HOUR, ..Delays::default() });
    let later = client.machine(&id).capture().await.expect("точка").id;
    fake.write_disk(id.as_ref()).expect("запись");
    pass(HOUR * 2).await;
    client.point(&later).ready().await.expect("готова");
    fake.set_delays(Delays::default());

    let old = client.point(&earlier).get().await.expect("точка").disk("boot").expect("диск точки").clone();
    assert!(wrong_on_a_copy_of(&fake, &client, &later, &old).await);
}

#[tokio::test]
async fn a_guest_without_a_process_cannot_reboot() {
    let (fake, client) = start().await;
    let (id, _) = guarded(&client).await;
    fake.kill_worker("worker-1");
    assert!(fake.reboot_guest(id.as_ref()).is_err(), "воркер без питания");
    fake.strand(id.as_ref()).expect("застрянет");
    fake.return_worker("worker-1");
    assert!(fake.reboot_guest(id.as_ref()).is_err(), "застрявшая");
    assert!(!fake.alive(id.as_ref()));
}

#[tokio::test]
async fn a_guest_that_reboots_mid_capture_loses_the_point_in_silence() {
    let (fake, client) = start().await;
    let (id, _) = guarded(&client).await;
    let before = status(&client, &id).await;
    fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    let point = client.machine(&id).capture().await.expect("снимок").id;

    fake.reboot_guest(id.as_ref()).expect("перезагрузка");
    pass(HOUR * 2).await;
    listening(&client, &id).await;

    assert_ne!(status(&client, &id).await.boot_id, before.boot_id);
    assert_eq!(client.point(&point).get().await.expect("точка").state, PointState::Keeping);
    let now = client.machine(&id).get().await.expect("машина");
    assert_eq!((now.phase, now.waiting), (Phase::Running, None));
    // Следующая точка новой загрузки готовится как обычно.
    fake.set_delays(Delays::default());
    let next = client.machine(&id).capture().await.expect("снимок").id;
    let next = tokio::time::timeout(WITHIN, client.point(&next).ready()).await.expect("вовремя").expect("точка");
    assert_eq!(next.state, PointState::Ready);
}

/// У бинаря рантайм многопоточный: слова подряд не должны обгонять друг друга.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_changes_reach_the_agent_in_order() {
    let (fake, client) = start().await;
    let mut agent = real_agent(&fake);
    let (id, _) = machine(&client).await;
    configured(&client, &id, "0").await;
    assert_eq!(agent.next().await, format!("configure {id} 0 0"));
    for change in 1..=500 {
        configured(&client, &id, &change.to_string()).await;
    }
    for change in 1..=500 {
        assert_eq!(agent.next().await, format!("configure {id} {change} 1"));
    }
}

#[tokio::test]
async fn the_same_config_is_not_told_twice() {
    let (fake, client) = start().await;
    let mut agent = real_agent(&fake);
    let (id, _) = machine(&client).await;
    configured(&client, &id, "раз").await;
    assert_eq!(agent.next().await, format!("configure {id} раз 0"));
    configured(&client, &id, "раз").await;
    configured(&client, &id, "два").await;
    assert_eq!(agent.next().await, format!("configure {id} два 1"));
}

#[tokio::test]
async fn a_service_added_before_running_to_a_machine_from_a_point_is_configured_once() {
    for guest in [HOUR / 2, HOUR] {
        let (fake, client) = start().await;
        let mut agent = real_agent(&fake);
        let (id, _) = machine(&client).await;
        let point = client.machine(&id).capture().wait().await.expect("точка").id;
        let disk = client.point(&point).get().await.expect("точка").disk("boot").expect("диск точки").clone();
        let copy = client.disk(&disk).copy().await.expect("копия");
        fake.set_delays(Delays { start: HOUR, guest, ..Delays::default() });
        let net = Net::new("net0", NETWORK);
        let new = client.machines().create_from_point(&point, &copy.id).net(net).await.expect("машина").id;
        configured(&client, &new, "раз").await;
        pass(HOUR).await;
        // Сначала машина доходит до running: срок агента считается оттуда.
        let phase = client.machine(&new).get().await.expect("машина").phase;
        assert_eq!(phase, Phase::Running);
        pass(HOUR).await;
        assert_eq!(agent.next().await, format!("configure {new} раз 0"), "guest {guest:?}");
        // Второго приветствия за первым нет.
        configured(&client, &new, "два").await;
        assert_eq!(agent.next().await, format!("configure {new} два 1"), "guest {guest:?}");
    }
}

#[tokio::test]
async fn a_point_taken_before_the_agent_listens_is_configured_not_hooked() {
    let (fake, client) = start().await;
    let mut agent = real_agent(&fake);
    let (id, address) = machine(&client).await;
    fake.set_delays(Delays { guest: HOUR, ..Delays::default() });
    configured(&client, &id, "раз").await;
    let point = client.machine(&id).capture().wait().await.expect("точка").id;
    let new = restore(&client, &point, &id, &address).await;
    pass(HOUR).await;
    assert_eq!(agent.next().await, format!("configure {new} раз 0"));
}

#[tokio::test]
async fn a_returned_service_listens_only_after_its_own_delay() {
    let (fake, client) = start().await;
    let (id, _) = guarded(&client).await;
    fake.set_delays(Delays { guest: HOUR, ..Delays::default() });
    client.machine(&id).remove_service(GUEST_SERVICE).await.expect("снять");
    client.machine(&id).add_service(UsesService::new(GUEST_SERVICE)).await.expect("вернуть");
    let early = ask(&client, &id, StatusRequest {}).await;
    assert!(matches!(early, Err(Error::Missing(Missing::NothingListens))), "{early:?}");

    // Таймер этого агента снимается вместе с ним и следующего не будит.
    pass(HOUR / 2).await;
    client.machine(&id).remove_service(GUEST_SERVICE).await.expect("снять");
    client.machine(&id).add_service(UsesService::new(GUEST_SERVICE)).await.expect("вернуть");
    pass(HOUR / 2).await;
    let early = ask(&client, &id, StatusRequest {}).await;
    assert!(matches!(early, Err(Error::Missing(Missing::NothingListens))), "{early:?}");
    pass(HOUR / 2).await;
    listening(&client, &id).await;
}

#[tokio::test]
async fn promote_of_an_epoch_behind_the_sealed_one_is_refused() {
    let (fake, client) = start().await;
    let (id, _) = guarded(&client).await;
    fake.packet(id.as_ref(), "a").expect("пакет");
    seal(&client, &id, 4).await;
    seal(&client, &id, 5).await;
    let mut host = worker(&fake, "worker-1").await;
    let behind = PromoteRequest { term: 1, epoch: 4 }.encode_to_vec();
    let refused = hosted_call(&mut host, &id, PromoteRequest::METHOD, behind).await.expect_err("эпоха позади");
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(fake.sent(id.as_ref()).is_empty());
}

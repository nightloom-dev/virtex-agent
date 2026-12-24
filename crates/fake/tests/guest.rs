//! Путь команд до гостя: `Hosted` и `Inside/Call`, память гостя в точке, настоящий агент на unix-сокете.

use std::path::PathBuf;
use std::time::Duration;

use contracts::lazarus::{
    PromoteRequest, ReleaseRequest, SealAnswer, SealRequest, StatusAnswer, StatusRequest, guard_server,
};
use contracts::virtax_init::{self as init, guest_server};
use contracts::{GUEST_SERVICE, GuardCall, lazarus as l};
use lazarus_fake_virtax::{Fake, NETWORK};
use prost::Message;
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::{Endpoint, Server};
use tonic::{Code, Request, Response, Status};
use virtax::{Arrival, Client, Error, MachineId, Missing, Net, PointId, Size, UsesService};
use virtax_cluster_proto::hosted_client::HostedClient;
use virtax_cluster_proto::{
    HostedCallRequest, HostedCallStart, HostedChunk, WhoIsRequest, hosted_call_request as hosted,
};

const WITHIN: Duration = Duration::from_secs(20);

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
    (id, address)
}

async fn worker(fake: &Fake, name: &str) -> HostedClient<tonic::transport::Channel> {
    let socket = path(fake, name);
    fake.serve_worker(name, &socket).expect("сокет воркера");
    let endpoint = Endpoint::from_shared(format!("unix://{}", socket.display())).expect("путь");
    HostedClient::new(endpoint.connect().await.expect("соединение"))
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

#[tokio::test]
async fn a_real_agent_is_configured_hooked_and_asked() {
    let (fake, client) = start().await;
    let socket = path(&fake, "agent");
    let (told, mut heard) = mpsc::unbounded_channel();
    let incoming = UnixListenerStream::new(UnixListener::bind(&socket).expect("сокет агента"));
    let router = Server::builder()
        .add_service(guard_server::GuardServer::new(Agent(told.clone())))
        .add_service(guest_server::GuestServer::new(Agent(told)));
    tokio::spawn(router.serve_with_incoming(incoming));
    fake.guest_socket(&socket);
    let mut next = async || tokio::time::timeout(WITHIN, heard.recv()).await.expect("вовремя").expect("агент");

    let (id, address) = machine(&client).await;
    client.machine(&id).add_service(UsesService::new(GUEST_SERVICE).config("раз")).await.expect("сервис");
    assert_eq!(next().await, format!("configure {id} раз 0"));
    client.machine(&id).add_service(UsesService::new(GUEST_SERVICE).config("два")).await.expect("конфиг");
    assert_eq!(next().await, format!("configure {id} два 1"));

    assert_eq!(status(&client, &id).await.term, 42);
    let mut host = worker(&fake, "worker-1").await;
    let refused = hosted_call(&mut host, &id, SealRequest::METHOD, Vec::new()).await.expect_err("отказ агента");
    assert_eq!((refused.code(), refused.message()), (Code::Unavailable, "правило не встало"));
    assert!(fake.packet(id.as_ref(), "пакет").is_err());

    let point = client.machine(&id).capture().wait().await.expect("точка");
    restore(&client, &point.id, &id, &address).await;
    assert_eq!(next().await, "hook 1");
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

//! Поток `Link`: доступ — по настоящим TLS и TCP, время — фейковое на потоках в памяти.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use contracts::lazarus::host_said::Said;
use contracts::lazarus::link_client::LinkClient;
use contracts::lazarus::{Answered, CtrlSaid, Heartbeat, HostSaid, OutputDirty, StatusAnswer, StatusRequest};
use lazarus_ctrl::access::{Token, Workers, server_tls};
use lazarus_ctrl::link::{Commands, Inside, Link, LinkEvent};
use prost::Message;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::{ReceiverStream, UnboundedReceiverStream};
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Server};
use tonic::{Code, Request, Status};

const LOCAL: &str = "127.0.0.1";
/// Предел ожидания того, что должно случиться сразу.
const SOON: Duration = Duration::from_secs(10);

/// Запасной путь, который считает вызовы.
#[derive(Clone, Default)]
struct Around(Arc<AtomicUsize>);

#[tonic::async_trait]
impl Inside for Around {
    async fn call(&self, _: &str, _: &str, _: Vec<u8>) -> Result<Vec<u8>, Status> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(StatusAnswer { sealed: 99, ..Default::default() }.encode_to_vec())
    }
}

fn nodes(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(name, at)| (name.to_string(), at.to_string())).collect()
}

fn link(at: &str) -> (Link, mpsc::UnboundedReceiver<LinkEvent>, Around) {
    let around = Around::default();
    let (link, events) = Link::new(Token::new("host-secret").unwrap(), around.clone());
    link.set_workers(Workers::new("", &nodes(&[("worker-0", at)])).unwrap());
    (link, events, around)
}

fn heartbeat() -> HostSaid {
    let heartbeat = Heartbeat { worker: "чужое имя".into(), sequence: 1 };
    HostSaid { said: Some(Said::Heartbeat(heartbeat)) }
}

fn answered(call: u64, code: u32, sealed: u64) -> HostSaid {
    let answer = StatusAnswer { sealed, ..Default::default() }.encode_to_vec();
    let error = if code == 0 { String::new() } else { "отказ агента".into() };
    HostSaid { said: Some(Said::Answered(Answered { call, answer, error, code })) }
}

/// Хост без сети: что он говорит и что слышит.
struct Host {
    say: mpsc::UnboundedSender<Result<HostSaid, Status>>,
    heard: Commands,
}

impl Host {
    fn open(link: &Link) -> Self {
        Self::open_from(link, LOCAL)
    }

    fn open_from(link: &Link, address: &str) -> Self {
        let (say, said) = mpsc::unbounded_channel();
        let peer: IpAddr = address.parse().unwrap();
        let heard = link.open(peer, UnboundedReceiverStream::new(said)).unwrap();
        Self { say, heard }
    }

    fn say(&self, said: HostSaid) {
        self.say.send(Ok(said)).unwrap();
    }

    async fn command(&mut self) -> CtrlSaid {
        let heard = tokio::time::timeout(SOON, self.heard.next()).await;
        heard.expect("команда в этот поток").expect("поток открыт").expect("без отказа")
    }
}

type Call = tokio::task::JoinHandle<Result<StatusAnswer, Status>>;

fn status(link: &Link, timeout: Duration) -> Call {
    status_of(link, "worker-0", timeout)
}

fn status_of(link: &Link, worker: &'static str, timeout: Duration) -> Call {
    let link = link.clone();
    tokio::spawn(async move { link.call(worker, "mch_1", &StatusRequest {}, timeout).await })
}

#[tokio::test(start_paused = true)]
async fn call_gets_its_answer_or_error() {
    let (link, _events, _) = link(LOCAL);
    let mut host = Host::open(&link);
    let first = status(&link, Duration::ZERO);
    let one = host.command().await;
    let second = status(&link, Duration::from_millis(250));
    let two = host.command().await;
    assert_eq!((one.machine.as_str(), one.method.as_str()), ("mch_1", "/lazarus.v1.Guard/Status"));
    assert_eq!((one.timeout_ms, two.timeout_ms), (1000, 250));
    assert_ne!(one.call, two.call);
    // Ответы в обратном порядке и чужой номер между ними.
    host.say(answered(two.call, 5, 0));
    host.say(answered(two.call + 100, 0, 1));
    host.say(answered(one.call, 0, 4));
    assert_eq!(first.await.unwrap().unwrap().sealed, 4);
    let refused = second.await.unwrap().unwrap_err();
    assert_eq!((refused.code(), refused.message()), (Code::NotFound, "отказ агента"));
}

#[tokio::test(start_paused = true)]
async fn late_answer_to_the_previous_run_does_not_finish_a_new_call() {
    let (before, _events, _) = link(LOCAL);
    let mut host = Host::open(&before);
    let _unanswered = status(&before, Duration::ZERO);
    let old = host.command().await;

    // Номера идут от настоящих часов, фейковое время их не двигает; перезапуск занимает не меньше миллисекунды.
    std::thread::sleep(Duration::from_millis(1));
    let (after, _events, _) = link(LOCAL);
    let mut host = Host::open(&after);
    let call = status(&after, Duration::ZERO);
    let new = host.command().await;
    assert!(new.call > old.call, "{} после {}", new.call, old.call);
    host.say(answered(old.call, 0, 1));
    host.say(answered(new.call, 0, 2));
    assert_eq!(call.await.unwrap().unwrap().sealed, 2);
}

/// Пока `first` бьётся полсекунды, пропажа приходит одна — о `worker-1`.
async fn only_second_is_lost(first: &Host, events: &mut mpsc::UnboundedReceiver<LinkEvent>) {
    for _ in 0..5 {
        first.say(heartbeat());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(events.try_recv(), Ok(LinkEvent::HeartbeatLost { worker: "worker-1".into() }));
    assert!(events.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn two_workers_do_not_mix_up() {
    let (link, mut events, _) = link(LOCAL);
    let cluster = nodes(&[("worker-0", LOCAL), ("worker-1", "127.0.0.2")]);
    link.set_workers(Workers::new("", &cluster).unwrap());
    let mut first = Host::open(&link);
    let mut second = Host::open_from(&link, "127.0.0.2");

    // Команда приходит в поток названного воркера.
    let to_first = status_of(&link, "worker-0", Duration::from_secs(60));
    let asked_first = first.command().await;
    let to_second = status_of(&link, "worker-1", Duration::from_secs(60));
    second.command().await;

    // Сосед отвечает чужим номером.
    second.say(answered(asked_first.call, 0, 7));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!to_first.is_finished());

    // Сосед замолчал: пропажа только о нём.
    second.say(heartbeat());
    only_second_is_lost(&first, &mut events).await;
    second.say(heartbeat());
    assert_eq!(events.recv().await, Some(LinkEvent::HeartbeatBack { worker: "worker-1".into() }));

    // Сосед оборвался: его вызов завершён, вызов первого ждёт дальше.
    drop(second);
    assert_eq!(to_second.await.unwrap().unwrap_err().code(), Code::Unavailable);
    only_second_is_lost(&first, &mut events).await;
    assert!(!to_first.is_finished());
    first.say(answered(asked_first.call, 0, 4));
    assert_eq!(to_first.await.unwrap().unwrap().sealed, 4);
}

#[tokio::test(start_paused = true)]
async fn silent_host_times_the_call_out() {
    let (link, _events, around) = link(LOCAL);
    let mut host = Host::open(&link);
    let began = Instant::now();
    let call = status(&link, Duration::from_millis(700));
    let asked = host.command().await;
    assert_eq!(call.await.unwrap().unwrap_err().code(), Code::DeadlineExceeded);
    assert_eq!(began.elapsed(), Duration::from_millis(700));
    // Опоздавший ответ никому не мешает; поток есть — запасной путь не нужен.
    host.say(answered(asked.call, 0, 1));
    let next = status(&link, Duration::ZERO);
    let asked = host.command().await;
    host.say(answered(asked.call, 0, 2));
    assert_eq!(next.await.unwrap().unwrap().sealed, 2);
    assert_eq!(around.0.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn new_stream_evicts_the_old_one() {
    let (link, mut events, _) = link(LOCAL);
    let mut old = Host::open(&link);
    let call = status(&link, Duration::ZERO);
    old.command().await;
    let began = Instant::now();
    let mut new = Host::open(&link);
    assert_eq!(call.await.unwrap().unwrap_err().code(), Code::Unavailable);
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert_eq!(old.heard.next().await.unwrap().unwrap_err().code(), Code::Aborted);
    assert!(old.heard.next().await.is_none());
    // Старый поток больше не слушают, а его конец не закрывает новый.
    let _ = old.say.send(Ok(HostSaid { said: Some(Said::Dirty(OutputDirty::default())) }));
    drop(old);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(events.try_recv().is_err());
    let call = status(&link, Duration::ZERO);
    let asked = new.command().await;
    new.say(answered(asked.call, 0, 3));
    assert_eq!(call.await.unwrap().unwrap().sealed, 3);
}

#[tokio::test(start_paused = true)]
async fn three_missed_heartbeats_are_reported_once() {
    let (link, mut events, _) = link(LOCAL);
    let host = Host::open(&link);
    for _ in 0..5 {
        host.say(heartbeat());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let dirty = OutputDirty { machine: "mch_1".into(), held: 2, boot_id: "boot".into() };
    host.say(HostSaid { said: Some(Said::Dirty(dirty.clone())) });
    let worker = || "worker-0".to_string();
    assert_eq!(events.recv().await, Some(LinkEvent::Dirty { worker: worker(), dirty }));
    // Последний heartbeat был 100 мс назад; OutputDirty счёт не сбивает.
    let waited = Instant::now();
    assert_eq!(events.recv().await, Some(LinkEvent::HeartbeatLost { worker: worker() }));
    assert_eq!(waited.elapsed(), Duration::from_millis(200));
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(events.try_recv().is_err());
    // Обрыв и новый поток без heartbeat — та же тишина.
    drop(host);
    let host = Host::open(&link);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(events.try_recv().is_err());
    host.say(heartbeat());
    assert_eq!(events.recv().await, Some(LinkEvent::HeartbeatBack { worker: worker() }));
}

#[tokio::test(start_paused = true)]
async fn without_a_stream_for_a_second_calls_go_around() {
    let (link, _events, around) = link(LOCAL);
    let refused = status(&link, Duration::ZERO).await.unwrap().unwrap_err();
    assert_eq!(refused.code(), Code::Unavailable);
    tokio::time::sleep(Duration::from_millis(1001)).await;
    assert_eq!(status(&link, Duration::ZERO).await.unwrap().unwrap().sealed, 99);

    // Был поток и оборвался: секунда считается от обрыва.
    let host = Host::open(&link);
    tokio::time::sleep(Duration::from_secs(5)).await;
    drop(host);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(status(&link, Duration::ZERO).await.unwrap().unwrap_err().code(), Code::Unavailable);
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(status(&link, Duration::ZERO).await.unwrap().unwrap().sealed, 99);
    assert_eq!(around.0.load(Ordering::SeqCst), 2);
}

/// Сервер с сертификатом из файлов и канал клиента, который ему доверяет.
async fn serve(link: &Link) -> Channel {
    let made = rcgen::generate_simple_self_signed(vec![contracts::CTRL_NAME.to_string()]).unwrap();
    let dir = std::env::temp_dir().join(format!("lazarus-link-{}-{}", std::process::id(), fastrand::u64(..)));
    std::fs::create_dir(&dir).unwrap();
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::write(&cert, made.cert.pem()).unwrap();
    std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
    let tls = server_tls(&cert, &key).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = incoming.local_addr().unwrap();
    let server = Server::builder().tls_config(tls).unwrap().add_service(link.service());
    tokio::spawn(server.serve_with_incoming(incoming));
    let trust =
        ClientTlsConfig::new().ca_certificate(Certificate::from_pem(made.cert.pem())).domain_name(contracts::CTRL_NAME);
    Channel::from_shared(format!("https://{address}")).unwrap().tls_config(trust).unwrap().connect().await.unwrap()
}

/// `Attach` с таким заголовком `authorization`.
async fn attach(
    channel: &Channel,
    authorization: Option<&str>,
) -> Result<(mpsc::Sender<HostSaid>, tonic::Streaming<CtrlSaid>), Status> {
    let (say, said) = mpsc::channel(8);
    let mut request = Request::new(ReceiverStream::new(said));
    if let Some(value) = authorization {
        request.metadata_mut().insert("authorization", value.parse().unwrap());
    }
    let heard = LinkClient::new(channel.clone()).attach(request).await?;
    Ok((say, heard.into_inner()))
}

#[tokio::test]
async fn only_the_host_token_from_a_listed_address_attaches() {
    let (link, _events, _) = link(LOCAL);
    let channel = serve(&link).await;
    for wrong in [None, Some("Bearer operator-secret"), Some("Bearer host-secre"), Some("Bearer host-secret1")] {
        let refused = attach(&channel, wrong).await.unwrap_err();
        assert_eq!(refused.code(), Code::Unauthenticated, "{wrong:?}");
    }
    assert_eq!(attach(&channel, Some("host-secret")).await.unwrap_err().code(), Code::Unauthenticated);
    attach(&channel, Some("Bearer host-secret")).await.unwrap();

    link.set_workers(Workers::new("", &nodes(&[("worker-0", "10.0.0.20")])).unwrap());
    let refused = attach(&channel, Some("Bearer host-secret")).await.unwrap_err();
    assert_eq!(refused.code(), Code::PermissionDenied);
}

#[tokio::test]
async fn broken_stream_fails_its_calls_at_once() {
    let (link, _events, _) = link(LOCAL);
    let channel = serve(&link).await;
    let (say, mut heard) = attach(&channel, Some("Bearer host-secret")).await.unwrap();
    say.send(heartbeat()).await.unwrap();
    let call = status(&link, Duration::from_secs(600));
    let asked = tokio::time::timeout(SOON, heard.message()).await.unwrap().unwrap().unwrap();
    assert_eq!(asked.machine, "mch_1");
    drop((say, heard));
    let broken = tokio::time::timeout(SOON, call).await.expect("сразу, а не по тайм-ауту").unwrap();
    assert_eq!(broken.unwrap_err().code(), Code::Unavailable);
}

#[test]
fn table_replaces_the_node_address() {
    let cluster = nodes(&[("worker-0", "10.255.255.1"), ("worker-1", "10.0.0.21")]);
    let workers = Workers::new(" worker-0=10.0.0.20 ,", &cluster).unwrap();
    let at = |address: &str| workers.at(address.parse().unwrap()).map(str::to_owned);
    assert_eq!(at("10.0.0.20").as_deref(), Some("worker-0"));
    assert_eq!(at("::ffff:10.0.0.21").as_deref(), Some("worker-1"));
    assert_eq!(at("10.255.255.1"), None);
    for (table, why) in [
        ("worker-7=10.0.0.20", "запись 1: такого воркера"),
        ("worker-0=10.0.0.300", "не IP-адрес"),
        ("worker-0=10.0.0.20:7600", "не IP-адрес"),
        ("worker-0", "имя=адрес"),
        ("worker-0=10.0.0.21", "чей поток"),
        ("worker-0=10.0.0.20,worker-0=10.0.0.22", "worker-0 записан дважды"),
    ] {
        let refused = Workers::new(table, &cluster).unwrap_err();
        assert!(refused.contains(why), "{table}: {refused}");
        assert!(!refused.contains("10.0.0.300") && !refused.contains("worker-7"), "значение в отказе: {refused}");
    }
    assert!(Workers::new("", &nodes(&[("worker-0", "не адрес")])).is_err());
    assert!(Token::new("").is_none());
}

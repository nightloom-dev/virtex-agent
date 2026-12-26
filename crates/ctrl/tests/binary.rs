//! Настоящий процесс `lazarus-ctrl` против процесса подделки: окружение, TLS, токены, `kill -9` и SIGTERM. Порт 7600 у
//! контроллера один, поэтому всё в одном тесте.

mod common;

use std::hash::{BuildHasher, RandomState};
use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::{WITHIN, machine, signed};
use contracts::lazarus::host_said::Said;
use contracts::lazarus::link_client::LinkClient;
use contracts::lazarus::operator_client::OperatorClient;
use contracts::lazarus::{Heartbeat, HostSaid, ProtectRequest, State, Unit, UnitsRequest};
use contracts::{CTRL_NAME, CTRL_PORT};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Code;
use tonic::transport::{Certificate, Channel, ClientTlsConfig};
use virtax::Client;

const HOST: &str = "host-token-7c1e";
const OPERATOR: &str = "operator-token-9a4f";
const API_KEY: &str = "api-key-52bd";
/// Ключ, по ошибке записанный в `VIRTAX_API`: адресом он не разбирается.
const MISPLACED: &str = "api_key_8d03";
const STANDBY: &str = "worker-2";

/// Процесс, которого не переживёт ни один провал теста, и всё, что он напечатал.
struct Process {
    child: Child,
    said: Arc<Mutex<String>>,
    reading: Vec<JoinHandle<()>>,
}

impl Process {
    fn start(mut command: Command) -> Self {
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap_or_else(|e| panic!("{command:?} не запустить: {e}"));
        let said = Arc::new(Mutex::new(String::new()));
        let out: Box<dyn Read + Send> = Box::new(child.stdout.take().unwrap());
        let err: Box<dyn Read + Send> = Box::new(child.stderr.take().unwrap());
        let reading = [out, err].map(|pipe| {
            let said = said.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    said.lock().unwrap().extend([line.as_str(), "\n"]);
                }
            })
        });
        Self { child, said, reading: reading.into() }
    }

    fn said(&self) -> String {
        self.said.lock().unwrap().clone()
    }

    /// Ждёт конца процесса и отдаёт всё напечатанное.
    fn end(&mut self) -> (ExitStatus, String) {
        let until = Instant::now() + WITHIN;
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("состояние процесса") {
                break status;
            }
            assert!(Instant::now() < until, "процесс не кончился: {}", self.said());
            std::thread::sleep(Duration::from_millis(10));
        };
        self.reading.drain(..).for_each(|reading| reading.join().expect("чтение вывода"));
        (status, self.said())
    }

    /// `kill -9`.
    fn kill(&mut self) -> String {
        self.child.kill().expect("kill");
        self.end().1
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Уже кончившийся убивать нечем.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn fake(dir: &Path) -> (Process, String) {
    let binary = Path::new(env!("CARGO_BIN_EXE_lazarus-ctrl")).with_file_name("lazarus-fake-virtax");
    assert!(binary.is_file(), "нет {}: cargo build -p lazarus-fake-virtax", binary.display());
    for _ in 0..16 {
        let [a, b, c, ..] = RandomState::new().hash_one(()).to_le_bytes();
        let ip = format!("127.{}.{b}.{}", 1 + a % 254, 1 + c % 254);
        let mut command = Command::new(&binary);
        command.args([ip.as_str(), dir.to_str().expect("путь")]);
        let mut process = Process::start(command);
        let until = Instant::now() + WITHIN;
        while process.child.try_wait().expect("состояние подделки").is_none() {
            if process.said().contains("ready") {
                return (process, ip);
            }
            assert!(Instant::now() < until, "подделка не готова: {}", process.said());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    panic!("подделка не нашла свободного адреса");
}

fn environment(dir: &Path, api: &str) -> Vec<(&'static str, String)> {
    let file = |name: &str| dir.join(name).to_str().expect("путь").to_owned();
    vec![
        ("LAZARUS_TLS_CERT", file("ctrl.pem")),
        ("LAZARUS_TLS_KEY", file("ctrl.key")),
        ("LAZARUS_HOST_TOKEN", HOST.into()),
        ("LAZARUS_OPERATOR_TOKEN", OPERATOR.into()),
        ("VIRTAX_API", api.into()),
        ("VIRTAX_API_KEY", API_KEY.into()),
        ("LAZARUS_WORKER_ADDRS", "worker-1=127.0.0.1,worker-2=127.0.0.2".into()),
    ]
}

fn ctrl(environment: &[(&str, String)]) -> Process {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lazarus-ctrl"));
    command.env_clear().envs(environment.iter().map(|(name, value)| (name, value)));
    Process::start(command)
}

async fn connect(process: &Process, ca: &str) -> Channel {
    connect_to(process, ca, CTRL_PORT).await
}

async fn connect_to(process: &Process, ca: &str, port: u16) -> Channel {
    let trust = ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)).domain_name(CTRL_NAME);
    let endpoint =
        Channel::from_shared(format!("https://127.0.0.1:{port}")).expect("адрес").tls_config(trust).expect("TLS");
    let until = Instant::now() + WITHIN;
    loop {
        match endpoint.connect().await {
            Ok(channel) => return channel,
            Err(e) => assert!(Instant::now() < until, "не слушает: {e}; {}", process.said()),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Код отказа `Attach` с этим токеном; `None` — поток принят.
async fn attach(channel: &Channel, token: &str) -> Option<Code> {
    let heartbeat = Heartbeat { worker: "worker-1".into(), sequence: 1 };
    let said = tokio_stream::iter([HostSaid { said: Some(Said::Heartbeat(heartbeat)) }]);
    LinkClient::new(channel.clone()).attach(signed(said, token)).await.err().map(|e| e.code())
}

/// Посредник до контроллера на свободном порту. С поднятым флагом не читает и не пишет, но соединение держит: так
/// выглядит хост, замерший без FIN и RST.
async fn relay(frozen: Arc<AtomicBool>) -> (u16, JoinSet<()>) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.expect("порт");
    let port = listener.local_addr().expect("адрес").port();
    let mut serving = JoinSet::new();
    serving.spawn(async move {
        let (host, _) = listener.accept().await.expect("соединение");
        let ctrl = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, CTRL_PORT)).await.expect("контроллер");
        let (host, ctrl) = (host.into_split(), ctrl.into_split());
        let pump = async |mut from: tokio::net::tcp::OwnedReadHalf, mut to: tokio::net::tcp::OwnedWriteHalf| {
            let mut bytes = [0; 4096];
            loop {
                let read = from.read(&mut bytes).await.unwrap_or_default();
                if frozen.load(Ordering::SeqCst) || read == 0 {
                    break;
                }
                if to.write_all(&bytes[..read]).await.is_err() {
                    break;
                }
            }
            // Половины соединения не роняем: это закрыло бы его.
            std::future::pending::<()>().await;
        };
        tokio::join!(pump(host.0, ctrl.1), pump(ctrl.0, host.1));
    });
    (port, serving)
}

async fn linked(channel: &Channel) -> bool {
    let asked = signed(UnitsRequest::default(), OPERATOR);
    let answer = OperatorClient::new(channel.clone()).status(asked).await.expect("Status").into_inner();
    answer.workers.iter().find(|worker| worker.name == "worker-1").expect("воркер").linked
}

/// Хост с открытым потоком замирает: контроллер замечает это пингами HTTP/2.
// Поломка: в `main.rs` нет обеих строк `http2_keepalive`. Проверено: без них поток замершего хоста открыт и через 10 с.
async fn frozen_host_loses_its_stream(channel: &Channel, process: &Process, ca: &str) {
    let frozen = Arc::new(AtomicBool::new(false));
    let (port, _relay) = relay(frozen.clone()).await;
    let through = connect_to(process, ca, port).await;
    let (say, said) = mpsc::channel(1);
    let request = signed(ReceiverStream::new(said), HOST);
    let _commands = LinkClient::new(through).attach(request).await.expect("поток хоста");
    assert!(linked(channel).await);
    frozen.store(true, Ordering::SeqCst);
    // Ждём не дольше 10 с: без срока ответа на пинг (20 с по умолчанию) тоже красно.
    let until = Instant::now() + Duration::from_secs(10);
    while linked(channel).await {
        assert!(Instant::now() < until, "поток замершего хоста открыт: {}", process.said());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(say);
}

async fn status(channel: &Channel) -> Vec<Unit> {
    let asked = signed(UnitsRequest::default(), OPERATOR);
    OperatorClient::new(channel.clone()).status(asked).await.expect("Status").into_inner().units
}

/// Ждёт, пока единственная машина в `Status` не окажется такой.
async fn unit(channel: &Channel, process: &Process, what: impl Fn(&Unit) -> bool) -> Unit {
    let until = Instant::now() + WITHIN;
    loop {
        let units = status(channel).await;
        if let [unit] = &units[..]
            && what(unit)
        {
            return unit.clone();
        }
        assert!(Instant::now() < until, "в Status {units:?}; {}", process.said());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn process_starts_from_the_environment_and_protects_again_after_a_kill() {
    let dir = Dir(std::env::temp_dir().join(format!("lazarus-ctrl-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).expect("папка");
    let cert = rcgen::generate_simple_self_signed(vec![CTRL_NAME.into()]).expect("сертификат");
    let (ca, key) = (cert.cert.pem(), cert.signing_key.serialize_pem());
    std::fs::write(dir.0.join("ctrl.pem"), &ca).expect("сертификат");
    std::fs::write(dir.0.join("ctrl.key"), &key).expect("ключ");
    let (_fake, api) = fake(&dir.0).await;
    let good = environment(&dir.0, &api);
    let secrets = [HOST, OPERATOR, API_KEY, MISPLACED, key.lines().nth(1).expect("тело ключа")];
    let mut outputs = Vec::new();

    // Порт занят тестом: отказ по окружению должен случиться раньше, чем процесс до него дойдёт.
    let taken = TcpListener::bind((Ipv4Addr::UNSPECIFIED, CTRL_PORT)).expect("порт 7600 нужен тесту свободным");
    let without = |name: &str| good.iter().filter(|(set, _)| *set != name).cloned().collect::<Vec<_>>();
    let with = |name: &'static str, value: &str| {
        let mut changed = without(name);
        changed.push((name, value.to_owned()));
        changed
    };
    let mut refused: Vec<_> = good[..6].iter().map(|(name, _)| (without(name), *name)).collect();
    refused.push((with("LAZARUS_OPERATOR_TOKEN", HOST), "одинаковы"));
    refused.push((with("VIRTAX_API", MISPLACED), "без порта"));
    refused.push((with("LAZARUS_TLS_KEY", "/нет/такого"), "/нет/такого"));
    refused.push((with("LAZARUS_TLS_CERT", &good[1].1), "TLS"));
    for (environment, why) in refused {
        let (exit, said) = ctrl(&environment).end();
        assert!(!exit.success() && said.contains(why), "ждали «{why}», а вышло {exit}: {said}");
        outputs.push(said);
    }
    let (exit, said) = ctrl(&good).end();
    assert!(!exit.success() && said.contains("порт 0.0.0.0:7600"), "{exit}: {said}");
    drop(taken);

    let key_of_api = API_KEY.parse::<virtax::ApiKey>().expect("ключ");
    let client = Client::connect(&api.parse().expect("адрес API"), key_of_api).await.expect("клиент");
    let id = machine(&client).await;

    let mut first = ctrl(&good);
    let channel = connect(&first, &ca).await;
    // Хоста пускают, когда прочитаны узлы.
    let until = Instant::now() + WITHIN;
    while let Some(code) = attach(&channel, HOST).await {
        assert!(code == Code::PermissionDenied && Instant::now() < until, "{code}; {}", first.said());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for token in [OPERATOR, "stranger"] {
        assert_eq!(attach(&channel, token).await, Some(Code::Unauthenticated));
    }
    for token in [HOST, "stranger"] {
        let asked = signed(UnitsRequest::default(), token);
        let refused = OperatorClient::new(channel.clone()).status(asked).await.expect_err("чужой токен");
        assert_eq!(refused.code(), Code::Unauthenticated);
    }
    assert!(status(&channel).await.is_empty());
    frozen_host_loses_its_stream(&channel, &first, &ca).await;
    // Второй `Protect` меняет резервный воркер: после перезапуска действует он.
    for standby in [STANDBY, "worker-1"] {
        let protect = ProtectRequest { machine: id.clone(), standby: standby.into() };
        OperatorClient::new(channel.clone()).protect(signed(protect, OPERATOR)).await.expect("Protect");
    }
    unit(&channel, &first, |unit| unit.state() == State::Protected).await;
    outputs.push(first.kill());

    // Без `Protect` оператора.
    let mut second = ctrl(&good);
    let channel = connect(&second, &ca).await;
    let again = unit(&channel, &second, |unit| unit.state() == State::Protected).await;
    assert_eq!((again.machine.as_str(), again.standby.as_str()), (id.as_str(), "worker-1"));
    outputs.push(second.kill());

    // Машина умерла, пока контроллера не было: новый запуск поднимает её сам.
    client.machine(id.as_str()).stop().force().wait().await.expect("остановка");
    let mut third = ctrl(&good);
    let channel = connect(&third, &ca).await;
    let raised = unit(&channel, &third, |unit| unit.state() == State::Protected && unit.term == 2).await;
    assert!(raised.unit == id && raised.machine != id, "{raised:?}");

    // SIGTERM посреди работы: хост открыл поток и не отвечает, так что вызовы агента у восьми машин висят.
    let (_silent, said) = mpsc::channel(1);
    let request = signed(ReceiverStream::new(said), HOST);
    let _commands = LinkClient::new(channel.clone()).attach(request).await.expect("поток хоста");
    let mut protecting = JoinSet::new();
    for _ in 0..8 {
        let protect = ProtectRequest { machine: machine(&client).await, standby: STANDBY.into() };
        let mut operator = OperatorClient::new(channel.clone());
        protecting.spawn(async move { operator.protect(signed(protect, OPERATOR)).await.map(drop) });
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let pid = third.child.id().to_string();
    assert!(Command::new("kill").args(["-TERM", &pid]).status().expect("нужна программа kill").success());
    let (exit, said) = third.end();
    assert!(exit.success() && !said.contains("panic"), "{exit}: {said}");
    outputs.push(said);

    for said in outputs {
        assert!(secrets.iter().all(|secret| !said.contains(secret)), "секрет в выводе: {said}");
    }
}

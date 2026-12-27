//! Настоящий процесс `lazarus-ctrl` против процесса подделки: окружение, TLS, токены, `kill -9` и SIGTERM. Порт 7600 у
//! контроллера один, поэтому всё в одном тесте, а прогоны в соседних worktree ждут друг друга.

mod common;

use std::error::Error;
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::{WITHIN, english, machine, signed};
use contracts::lazarus::host_said::Said;
use contracts::lazarus::link_client::LinkClient;
use contracts::lazarus::operator_client::OperatorClient;
use contracts::lazarus::{
    Answered, CtrlSaid, Heartbeat, HostSaid, OutputDirty, ProtectRequest, ReleaseAnswer, SealAnswer, State,
    StatusAnswer, Unit, UnitsAnswer, UnitsRequest,
};
use contracts::{CTRL_NAME, CTRL_PORT};
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Certificate, Channel, ClientTlsConfig};
use tonic::{Code, Response, Status, Streaming};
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

/// Порт 7600 на машине один, а прогонов бывает несколько разом: ждём, пока чужой не кончится. Замок держится, пока открыт
/// файл: у убитого прогона его снимет ядро, но порт останется за осиротевшим `lazarus-ctrl`. Папка — не `temp_dir()`:
/// `TMPDIR` у прогонов может быть разный.
fn turn() -> File {
    let path = format!("/tmp/lazarus-ctrl-{CTRL_PORT}.lock");
    let file = File::options().create(true).append(true).open(&path);
    let file = file.unwrap_or_else(|e| panic!("замок {path}: {e}"));
    file.lock().unwrap_or_else(|e| panic!("замок {path}: {e}"));
    file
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

/// Не отказ контроллера, а обрыв соединения: он рвёт его сам, когда клиент 500 мс не отвечает на пинг HTTP/2. На занятой
/// машине столько молчит и живой тест.
fn cut(status: &Status) -> bool {
    status.source().is_some()
}

/// Ответ на вызов; оборванный повторяется — `Channel` соединяется заново сам.
async fn answer<T>(call: impl AsyncFn() -> Result<Response<T>, Status>) -> Result<T, Status> {
    let until = Instant::now() + WITHIN;
    loop {
        match call().await {
            Err(e) if cut(&e) && Instant::now() < until => tokio::time::sleep(Duration::from_millis(20)).await,
            answer => return answer.map(Response::into_inner),
        }
    }
}

/// Код отказа `Attach` с этим токеном; `None` — поток принят.
async fn attach(channel: &Channel, token: &str) -> Option<Code> {
    let heartbeat = Heartbeat { worker: "worker-1".into(), sequence: 1 };
    let heartbeat = HostSaid { said: Some(Said::Heartbeat(heartbeat)) };
    let said = || signed(tokio_stream::iter([heartbeat.clone()]), token);
    answer(async || LinkClient::new(channel.clone()).attach(said()).await).await.err().map(|e| e.code())
}

async fn units(channel: &Channel, token: &str) -> Result<UnitsAnswer, Status> {
    answer(async || OperatorClient::new(channel.clone()).status(signed(UnitsRequest::default(), token)).await).await
}

async fn protect(channel: &Channel, machine: &str, standby: &str) {
    let asked = || signed(ProtectRequest { machine: machine.into(), standby: standby.into() }, OPERATOR);
    answer(async || OperatorClient::new(channel.clone()).protect(asked()).await).await.expect("Protect");
}

/// Поток хоста: пускают только после того, как прочитаны узлы, а настоящий хост повторяет сам.
async fn host_stream(channel: &Channel, process: &Process) -> (mpsc::Sender<HostSaid>, Streaming<CtrlSaid>) {
    let until = Instant::now() + WITHIN;
    loop {
        let (say, said) = mpsc::channel(16);
        match LinkClient::new(channel.clone()).attach(signed(ReceiverStream::new(said), HOST)).await {
            Ok(commands) => return (say, commands.into_inner()),
            Err(e) => {
                let again = cut(&e) || e.code() == Code::PermissionDenied;
                assert!(again && Instant::now() < until, "{e}; {}", process.said());
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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
    let answer = units(channel, OPERATOR).await.expect("Status");
    answer.workers.iter().find(|worker| worker.name == "worker-1").expect("воркер").linked
}

/// Хост с открытым потоком замирает: контроллер замечает это пингами HTTP/2.
// Поломка: в `main.rs` нет обеих строк `http2_keepalive`. Проверено: без них поток замершего хоста открыт и через 10 с.
async fn frozen_host_loses_its_stream(channel: &Channel, process: &Process, ca: &str) {
    let frozen = Arc::new(AtomicBool::new(false));
    let (port, _relay) = relay(frozen.clone()).await;
    let through = connect_to(process, ca, port).await;
    let (say, _commands) = host_stream(&through, process).await;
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
    units(channel, OPERATOR).await.expect("Status").units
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

/// Ответ агента на вызов контроллера: очередь пуста, так что после базовой точки эпоха кончается на `Seal`.
fn agent(command: &CtrlSaid) -> Vec<u8> {
    let boot_id = || "boot-1".to_owned();
    match command.method.rsplit('/').next() {
        Some("Status") => StatusAnswer { boot_id: boot_id(), ..Default::default() }.encode_to_vec(),
        Some("Seal") => SealAnswer { held: 0, boot_id: boot_id(), run: "run-1".into() }.encode_to_vec(),
        Some("Release") => ReleaseAnswer::default().encode_to_vec(),
        _ => panic!("неожиданный вызов {}", command.method),
    }
}

/// Свой процесс контроллера и своя подделка, хост и агент — сам тест. Отдаёт, сколько раз за разом прошло от
/// `OutputDirty` до `Seal`, и всё напечатанное процессом. `windows` — `LAZARUS_WINDOW_MS` и `LAZARUS_MERGE_MS`.
async fn dirty_to_seal(dir: &Path, ca: &str, windows: Option<(&str, &str)>) -> (Vec<Duration>, String) {
    let sockets = dir.join(windows.map_or("default", |(window, _)| window));
    std::fs::create_dir_all(&sockets).expect("папка");
    let (_fake, api) = fake(&sockets).await;
    let client =
        Client::connect(&api.parse().expect("адрес API"), API_KEY.parse::<virtax::ApiKey>().expect("ключ")).await;
    let id = machine(&client.expect("клиент")).await;
    let mut environment = environment(dir, &api);
    if let Some((window, merge)) = windows {
        environment.extend([("LAZARUS_WINDOW_MS", window.into()), ("LAZARUS_MERGE_MS", merge.into())]);
    }
    let mut process = ctrl(&environment);
    let channel = connect(&process, ca).await;

    let (say, mut commands) = host_stream(&channel, &process).await;
    let heartbeat = Heartbeat { worker: "worker-1".into(), sequence: 1 };
    let heartbeat = HostSaid { said: Some(Said::Heartbeat(heartbeat)) };
    say.send(heartbeat.clone()).await.expect("поток хоста");
    let mut serving = JoinSet::new();
    let beating = say.clone();
    serving.spawn(async move {
        while beating.send(heartbeat.clone()).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let (sealed, mut seals) = mpsc::unbounded_channel();
    let answering = say.clone();
    serving.spawn(async move {
        while let Ok(Some(command)) = commands.message().await {
            if command.method.ends_with("/Seal") {
                sealed.send(Instant::now()).expect("тест ждёт");
            }
            let answered = Answered { call: command.call, answer: agent(&command), ..Default::default() };
            if answering.send(HostSaid { said: Some(Said::Answered(answered)) }).await.is_err() {
                break;
            }
        }
    });

    protect(&channel, &id, STANDBY).await;
    unit(&channel, &process, |unit| unit.state() == State::Protected).await;
    seals.recv().await.expect("Seal базовой эпохи");
    let mut waits = Vec::new();
    // Окно по умолчанию судят по самому быстрому разу, а на занятой машине дольше 250 мс бывают и три раза подряд.
    for _ in 0..windows.map_or(20, |_| 3) {
        let dirty = OutputDirty { machine: id.clone(), held: 1, boot_id: "boot-1".into() };
        let asked = Instant::now();
        say.send(HostSaid { said: Some(Said::Dirty(dirty)) }).await.expect("поток хоста");
        let seal = tokio::time::timeout(WITHIN, seals.recv()).await.expect("Seal вовремя").expect("поток");
        waits.push(seal - asked);
    }
    (waits, process.kill())
}

#[tokio::test(flavor = "multi_thread")]
async fn process_starts_from_the_environment_and_protects_again_after_a_kill() {
    // Первым: роняется последним, когда процессов этого прогона уже нет.
    let _turn = turn();
    let dir = Dir(std::env::temp_dir().join(format!("lazarus-ctrl-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).expect("папка");
    let cert = rcgen::generate_simple_self_signed(vec![CTRL_NAME.into()]).expect("сертификат");
    let (ca, key) = (cert.cert.pem(), cert.signing_key.serialize_pem());
    std::fs::write(dir.0.join("ctrl.pem"), &ca).expect("сертификат");
    std::fs::write(dir.0.join("ctrl.key"), &key).expect("ключ");
    let (_fake, api) = fake(&dir.0).await;
    let good = environment(&dir.0, &api);
    let body = |pem: &str| pem.lines().nth(1).expect("тело PEM").to_owned();
    let (key_body, ca_body) = (body(&key), body(&ca));
    let secrets = [HOST, OPERATOR, API_KEY, MISPLACED, &key_body, &ca_body];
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
    refused.push((with("LAZARUS_TLS_KEY", "/нет/такого"), "LAZARUS_TLS_KEY: файл не читается"));
    // Сам PEM вместо пути и токен вместо таблицы: названы переменная и причина, значения нет (проверка `secrets`).
    refused.push((with("LAZARUS_TLS_KEY", &key), "LAZARUS_TLS_KEY: файл не читается"));
    refused.push((with("LAZARUS_TLS_CERT", &ca), "LAZARUS_TLS_CERT: файл не читается"));
    refused.push((with("LAZARUS_WORKER_ADDRS", HOST), "LAZARUS_WORKER_ADDRS, запись 1: нужно имя=адрес"));
    let token_as_address = format!("worker-1={HOST}");
    refused.push((with("LAZARUS_WORKER_ADDRS", &token_as_address), "LAZARUS_WORKER_ADDRS, запись 1: после «=»"));
    for value in ["abc", "0", "1001"] {
        refused
            .push((with("LAZARUS_WINDOW_MS", value), "LAZARUS_WINDOW_MS: нужно целое число миллисекунд от 1 до 1000"));
    }
    for value in ["abc", "10001"] {
        refused
            .push((with("LAZARUS_MERGE_MS", value), "LAZARUS_MERGE_MS: нужно целое число миллисекунд от 0 до 10000"));
    }
    let relocate = "LAZARUS_RELOCATE_EPOCHS: нужно целое число эпох от 0 до 1000000";
    refused.push((with("LAZARUS_RELOCATE_EPOCHS", "abc"), relocate));
    refused.push((with("LAZARUS_TLS_CERT", &good[1].1), "TLS"));
    for (environment, why) in refused {
        let (exit, said) = ctrl(&environment).end();
        assert!(!exit.success() && said.contains(why), "ждали «{why}», а вышло {exit}: {said}");
        outputs.push(said);
    }
    let (exit, said) = ctrl(&good).end();
    assert!(!exit.success() && said.contains("порт 0.0.0.0:7600"), "{exit}: {said}");
    drop(taken);

    // Окно коалесцинга у настоящего процесса. Без переменной — прежние 20 мс: сверху граница с запасом на занятую машину.
    let (waits, said) = dirty_to_seal(&dir.0, &ca, None).await;
    assert!(said.contains("LAZARUS_WINDOW_MS=20 LAZARUS_MERGE_MS=2000 LAZARUS_RELOCATE_EPOCHS=0"), "{said}");
    let shortest = waits.iter().min().expect("замеры");
    assert!((Duration::from_millis(20)..Duration::from_millis(250)).contains(shortest), "{waits:?}");
    outputs.push(said);
    let (waits, said) = dirty_to_seal(&dir.0, &ca, Some(("250", "0"))).await;
    assert!(said.contains("LAZARUS_WINDOW_MS=250 LAZARUS_MERGE_MS=0"), "{said}");
    assert!(waits.iter().all(|wait| *wait >= Duration::from_millis(250)), "{waits:?}");
    outputs.push(said);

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
        let refused = units(&channel, token).await.expect_err("чужой токен");
        assert_eq!(refused.code(), Code::Unauthenticated);
        english(refused.message());
    }
    assert!(status(&channel).await.is_empty());
    frozen_host_loses_its_stream(&channel, &first, &ca).await;
    // Второй `Protect` меняет резервный воркер: после перезапуска действует он.
    for standby in [STANDBY, "worker-1"] {
        protect(&channel, &id, standby).await;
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
    let (_silent, _commands) = host_stream(&channel, &third).await;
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

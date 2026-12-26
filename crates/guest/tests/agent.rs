//! Бинарь агента на настоящем ядре машины разработки (не гостевом ядре virtax): два сетевых namespace и veth. В одном —
//! агент и TCP-сервер под ним, из другого приходит клиент, там же подделка `Door` и перехват всех пакетов с veth.
//! Нужны права root и программы `ip`, `iptables-legacy`, `unshare`, `mount`, `sh`. Отбрасывание IPv6 здесь не проверено:
//! ядро машины разработки загружено с `ipv6.disable=1`. Ожидания настоящие: пакеты и таймеры TCP — в ядре.

use std::fs::File;
use std::io::{ErrorKind, Read as _, Write as _};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use contracts::lazarus::door_server::{Door, DoorServer};
use contracts::lazarus::guard_client::GuardClient;
use contracts::lazarus::{DirtyAnswer, DirtyRequest, PromoteRequest, ReleaseRequest, SealRequest, StatusRequest};
use contracts::virtax_init::guest_client::GuestClient;
use contracts::virtax_init::{ConfigureRequest, Hook, HookRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UnixStream};
use tokio::time::{sleep, timeout};
use tonic::transport::{Channel, Endpoint, Server};
use tonic::{Code, Request, Response, Status};

const SERVER: [u8; 4] = [10, 9, 0, 1];
const DOOR: &str = "10.9.0.2:7601";

fn run(command: &str) -> String {
    let mut words = command.split(' ');
    let program = words.next().unwrap();
    let out = Command::new(program)
        .args(words)
        .env("XTABLES_LOCKFILE", lockfile())
        .output()
        .unwrap_or_else(|e| panic!("тесту нужна программа {program}: {e}"));
    assert!(out.status.success(), "{command}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

fn lockfile() -> PathBuf {
    std::env::temp_dir().join(format!("lazarus-agent-{}.lock", std::process::id()))
}

fn socket_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("lazarus-agent-{}-{name}.sock", std::process::id()))
}

fn netns() -> File {
    File::open("/proc/thread-self/ns/net").unwrap()
}

fn new_netns() -> File {
    // SAFETY: unshare без указателей, меняет namespace только этого потока и запущенных из него программ.
    let rc = unsafe { libc::unshare(libc::CLONE_NEWNET) };
    let why = std::io::Error::last_os_error();
    assert_eq!(rc, 0, "нет прав на сетевой namespace ({why}): запусти тест от root");
    netns()
}

fn enter(ns: &File) {
    // SAFETY: дескриптор открыт, меняется namespace только этого потока.
    assert_eq!(unsafe { libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNET) }, 0);
}

struct Net {
    server: File,
    client: File,
    sniffer: OwnedFd,
}

impl Net {
    fn new() -> Self {
        let client = new_netns();
        let server = new_netns();
        run("ip link set lo up");
        run("ip link add srv type veth peer name cli");
        run(&format!("ip link set cli netns /proc/{}/fd/{}", std::process::id(), client.as_raw_fd()));
        run("ip addr add 10.9.0.1/24 dev srv");
        run("ip link set srv up");
        enter(&client);
        run("ip link set lo up");
        run("ip addr add 10.9.0.2/24 dev cli");
        run("ip link set cli up");
        // SAFETY: socket без указателей; дескриптор сразу получает единственного владельца.
        let sniffer = unsafe {
            let kind = libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
            let fd = libc::socket(libc::AF_PACKET, kind, i32::from((libc::ETH_P_IP as u16).to_be()));
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            OwnedFd::from_raw_fd(fd)
        };
        enter(&server);
        // `srv` подняли раньше пары: его очередь ядро включает отдельной работой, а до неё молча отбрасывает всё. Потерянный
        // ответ ARP — это секунда до повтора SYN, и тест видит пустую очередь.
        let up = (0..10_000).any(|_| {
            std::thread::sleep(Duration::from_millis(1));
            run("ip link show dev srv").contains("state UP")
        });
        assert!(up, "srv не поднялся");
        Self { server, client, sniffer }
    }

    fn in_client<T>(&self, make: impl FnOnce() -> T) -> T {
        enter(&self.client);
        let made = make();
        enter(&self.server);
        made
    }

    /// Пакеты IP от сервера, дошедшие до клиента, кроме идущих в `Door`.
    fn leaked(&self) -> usize {
        let mut count = 0;
        let mut packet = [0u8; 2048];
        loop {
            // SAFETY: sockaddr_ll заполняет ядро, длины соответствуют буферам.
            let (got, from) = unsafe {
                let mut from: libc::sockaddr_ll = std::mem::zeroed();
                let mut len = size_of::<libc::sockaddr_ll>() as libc::socklen_t;
                let got = libc::recvfrom(
                    self.sniffer.as_raw_fd(),
                    packet.as_mut_ptr().cast(),
                    packet.len(),
                    0,
                    (&raw mut from).cast(),
                    &raw mut len,
                );
                (got, from)
            };
            if got < 0 {
                assert_eq!(std::io::Error::last_os_error().kind(), ErrorKind::WouldBlock);
                return count;
            }
            assert_eq!(from.sll_protocol, (libc::ETH_P_IP as u16).to_be());
            let ihl = usize::from(packet[0] & 0x0f) * 4;
            let to_door = packet[9] == 6 && packet[ihl + 2..ihl + 4] == 7601u16.to_be_bytes();
            if packet[12..16] == SERVER && !to_door {
                count += 1;
            }
        }
    }
}

#[derive(Clone, Default)]
struct FakeDoor(Arc<AtomicUsize>);

#[tonic::async_trait]
impl Door for FakeDoor {
    async fn dirty(&self, request: Request<DirtyRequest>) -> Result<Response<DirtyAnswer>, Status> {
        let ask = request.into_inner();
        assert!(ask.held > 0 && !ask.boot_id.is_empty());
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Response::new(DirtyAnswer {}))
    }
}

/// Запущенный бинарь и клиенты к его сокету.
struct Agent {
    child: Child,
    guard: GuardClient<Channel>,
    guest: GuestClient<Channel>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        // Уже умерший агент — не ошибка уборки.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn start(socket: &Path, path: &str) -> Agent {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lazarus-guest"));
    command.arg(socket).env("PATH", path);
    launch(command, socket).await
}

async fn launch(mut command: Command, socket: &Path) -> Agent {
    let _ = std::fs::remove_file(socket);
    let child = command.env("XTABLES_LOCKFILE", lockfile()).spawn().unwrap();
    let began = Instant::now();
    while UnixStream::connect(socket).await.is_err() {
        assert!(began.elapsed() < Duration::from_secs(10), "агент не открыл сокет");
        sleep(Duration::from_millis(10)).await;
    }
    let at = socket.to_path_buf();
    let channel = Endpoint::from_static("http://localhost")
        .connect_with_connector(tower::service_fn(move |_| {
            let at = at.clone();
            async move { UnixStream::connect(at).await.map(hyper_util::rt::TokioIo::new) }
        }))
        .await
        .unwrap();
    Agent { child, guard: GuardClient::new(channel.clone()), guest: GuestClient::new(channel) }
}

impl Agent {
    async fn configure(&mut self) {
        self.configure_with(&format!("{{\"door\":\"{DOOR}\"}}")).await;
    }

    async fn configure_with(&mut self, config: &str) {
        let ask = ConfigureRequest { config: config.into(), ..Default::default() };
        assert!(self.guest.configure(ask).await.unwrap().into_inner().configured);
    }

    /// Ждёт, пока `work` закончится, выпуская эпоху за эпохой.
    async fn release_until<T>(&mut self, epoch: &mut u64, work: impl Future<Output = T>) -> T {
        let pump = async {
            loop {
                sleep(Duration::from_millis(10)).await;
                *epoch += 1;
                let run = self.guard.seal(SealRequest { term: 1, epoch: *epoch }).await.unwrap().into_inner().run;
                let ask = ReleaseRequest { term: 1, epoch: *epoch, run };
                self.guard.release(ask).await.unwrap();
            }
        };
        tokio::select! {
            done = work => done,
            () = pump => unreachable!(),
            () = sleep(Duration::from_secs(60)) => panic!("не дождались за 60 с выпуска эпох"),
        }
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: kill без указателей; процесс — наш ещё не собранный потомок.
        assert_eq!(unsafe { libc::kill(self.child.id() as libc::pid_t, signal) }, 0);
    }

    /// Шлёт запрос остановленному агенту и только потом будит его.
    async fn resume_with<T>(&self, call: impl Future<Output = T>) -> T {
        let wake = async {
            sleep(Duration::from_millis(100)).await;
            self.signal(libc::SIGCONT);
        };
        tokio::join!(call, wake).0
    }

    async fn disk_writes(&mut self) -> Option<u64> {
        self.guard.status(StatusRequest {}).await.unwrap().into_inner().disk_writes
    }

    async fn held(&mut self) -> u32 {
        self.guard.status(StatusRequest {}).await.unwrap().into_inner().held_packets
    }
}

fn rto_max(stream: &TcpStream) -> u32 {
    let mut value: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: указатель и длина локального c_int. 44 — TCP_RTO_MAX_MS, в libc его нет.
    let rc =
        unsafe { libc::getsockopt(stream.as_raw_fd(), libc::IPPROTO_TCP, 44, (&raw mut value).cast(), &raw mut len) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    value as u32
}

/// Правила IPv4 в том наборе таблиц, который пишет агент: из `PATH` он берёт legacy раньше nft.
fn rules() -> String {
    run("iptables-legacy -t mangle -S POSTROUTING")
}

#[tokio::test]
async fn output_waits_for_release_and_survives_kill_of_the_agent() {
    let net = Net::new();
    let socket = socket_path("main");
    let path = std::env::var("PATH").unwrap();
    let door = FakeDoor::default();
    let listener = net.in_client(|| std::net::TcpListener::bind(DOOR).unwrap());
    listener.set_nonblocking(true).unwrap();
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(TcpListener::from_std(listener).unwrap());
    tokio::spawn(Server::builder().add_service(DoorServer::new(door.clone())).serve_with_incoming(incoming));

    let mut agent = start(&socket, &path).await;
    agent.configure().await;
    for (name, value) in [("tcp_rto_max_ms", "1000"), ("tcp_retries2", "255"), ("tcp_min_tso_segs", "64")] {
        assert_eq!(std::fs::read_to_string(format!("/proc/sys/net/ipv4/{name}")).unwrap().trim(), value);
    }
    let installed = rules();
    assert_eq!(installed.matches("-j NFQUEUE").count(), 1, "{installed}");
    assert!(!installed.contains("10.64.255.201"), "{installed}");

    // SYN-ACK лежит в очереди, клиент не получил ни байта; хосту сказано и повторено.
    let app = TcpListener::bind("10.9.0.1:80").await.unwrap();
    let socket_of_client = net.in_client(|| TcpSocket::new_v4().unwrap());
    let to: SocketAddr = "10.9.0.1:80".parse().unwrap();
    let mut connecting = tokio::spawn(socket_of_client.connect(to));
    assert!(timeout(Duration::from_millis(700), &mut connecting).await.is_err());
    assert_eq!(net.leaked(), 0);
    assert!(agent.held().await > 0);
    assert!(door.0.load(Ordering::SeqCst) >= 3, "Dirty раз в 200 мс, пока не запечатано");
    let hook = HookRequest { moment: Hook::AfterStartFromPoint.into() };
    assert!(agent.guest.hook(hook).await.unwrap().into_inner().done);

    // Запечатано, но не выпущено — всё ещё ничего.
    let sealed = agent.guard.seal(SealRequest { term: 1, epoch: 1 }).await.unwrap().into_inner();
    assert!(sealed.held > 0);
    sleep(Duration::from_millis(100)).await;
    assert_eq!(net.leaked(), 0);
    let mut epoch = 1;
    let release = ReleaseRequest { term: 1, epoch, run: sealed.run.clone() };
    assert!(agent.guard.release(release).await.unwrap().into_inner().released > 0);
    let connect = async { connecting.await.unwrap().unwrap() };
    let mut client = agent.release_until(&mut epoch, connect).await;
    assert!(net.leaked() > 0);
    let (mut served, _) = app.accept().await.unwrap();
    assert_eq!(rto_max(&served), 1000);

    // Нагрузка в обе стороны: сервер шлёт счётчик, клиент шлёт своё, ядро сервера отвечает ACK.
    let load = tokio::spawn(async move {
        let mut sink = [0; 4096];
        for n in 0..2000u32 {
            served.write_all(&n.to_be_bytes()).await.unwrap();
            let _ = served.try_read(&mut sink);
            sleep(Duration::from_millis(1)).await;
        }
        served
    });
    let mut got = vec![0; 400];
    agent.release_until(&mut epoch, client.read_exact(&mut got)).await.unwrap();
    client.write_all(b"ping").await.unwrap();

    // Эпоха запечатана старым запуском; агент умирает под нагрузкой — наружу не выходит ничего.
    epoch += 1;
    let old = agent.guard.seal(SealRequest { term: 1, epoch }).await.unwrap().into_inner();
    sleep(Duration::from_millis(100)).await;
    net.leaked();
    agent.child.kill().unwrap();
    agent.child.wait().unwrap();
    client.write_all(b"ping").await.unwrap();
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(net.leaked(), 0);

    // Перезапуск: правило не задвоено, старый run не выпускает и опоздавший Seal той же эпохи.
    let mut agent = start(&socket, &path).await;
    agent.configure().await;
    assert_eq!(rules(), installed);
    let late = agent.guard.seal(SealRequest { term: 1, epoch }).await.unwrap().into_inner();
    assert_eq!(late.boot_id, old.boot_id);
    assert_ne!(late.run, old.run);
    for run in [old.run, String::new()] {
        let refused = agent.guard.release(ReleaseRequest { term: 1, epoch, run }).await.unwrap_err();
        assert_eq!(refused.code(), Code::FailedPrecondition);
    }
    sleep(Duration::from_millis(1200)).await;
    assert_eq!(net.leaked(), 0);
    let promote = PromoteRequest { term: 1, epoch };
    agent.guard.promote(promote).await.unwrap();

    // То же соединение: весь счётчик доходит по порядку, обратно тоже работает.
    let mut rest = vec![0; 2000 * 4 - got.len()];
    agent.release_until(&mut epoch, client.read_exact(&mut rest)).await.unwrap();
    got.extend(rest);
    assert!(got.chunks(4).map(|c| u32::from_be_bytes(c.try_into().unwrap())).eq(0..2000));
    let mut served = load.await.unwrap();
    client.write_all(b"last").await.unwrap();
    let mut heard = Vec::new();
    let hear = async {
        let mut chunk = [0; 64];
        while !heard.ends_with(b"last") {
            let n = served.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            heard.extend_from_slice(&chunk[..n]);
        }
    };
    agent.release_until(&mut epoch, hear).await;
    drop(agent);

    // Правило поставить нечем: агент называет причину, отказывает и выходит.
    std::fs::remove_file(&socket).unwrap();
    let mut broken = start(&socket, "/nonexistent").await;
    let status = broken.guard.status(StatusRequest {}).await.unwrap().into_inner();
    assert!(status.fault.contains("iptables"), "{}", status.fault);
    let refused = broken.guard.seal(SealRequest { term: 1, epoch: 1 }).await.unwrap_err();
    assert_eq!(refused.code(), Code::Unavailable);
    let began = Instant::now();
    while broken.child.try_wait().unwrap().is_none() {
        assert!(began.elapsed() < Duration::from_secs(10), "агент без правила не вышел");
        sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(rules(), installed);
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(lockfile());
}

#[tokio::test]
async fn null_config_is_the_default_and_loopback_needs_no_release() {
    let net = Net::new();
    let socket = socket_path("null");
    let mut agent = start(&socket, &std::env::var("PATH").unwrap()).await;
    agent.configure().await;
    agent.configure_with("null").await;
    let installed = rules();
    assert!(installed.contains("-d 10.64.255.201/32") && !installed.contains("10.9.0.2"), "{installed}");

    // И `127.0.0.1`, и свой адрес идут через `lo`: байты ходят в обе стороны без единого Seal и Release.
    for at in ["127.0.0.1:81", "10.9.0.1:81"] {
        let app = TcpListener::bind(at).await.unwrap();
        let talk = async {
            let mut client = TcpStream::connect(at).await.unwrap();
            let (mut served, _) = app.accept().await.unwrap();
            let mut got = [0; 4];
            client.write_all(b"ping").await.unwrap();
            served.read_exact(&mut got).await.unwrap();
            served.write_all(b"pong").await.unwrap();
            client.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"pong");
        };
        timeout(Duration::from_secs(5), talk).await.expect("трафик через lo удержан");
    }
    assert_eq!(agent.held().await, 0);
    assert_eq!(net.leaked(), 0);
    let _ = std::fs::remove_file(&socket);
}

#[tokio::test]
async fn seal_and_status_count_packets_queued_while_the_agent_was_stopped() {
    let net = Net::new();
    let socket = socket_path("stop");
    let agent = start(&socket, &std::env::var("PATH").unwrap()).await;
    let _app = TcpListener::bind("10.9.0.1:80").await.unwrap();
    let to: SocketAddr = "10.9.0.1:80".parse().unwrap();
    // Каждое новое соединение — SYN-ACK в очереди.
    let connect = || tokio::spawn(net.in_client(|| TcpSocket::new_v4().unwrap()).connect(to));

    agent.signal(libc::SIGSTOP);
    let _first: Vec<_> = (0..5).map(|_| connect()).collect();
    sleep(Duration::from_millis(200)).await;
    let mut guard = agent.guard.clone();
    let status = agent.resume_with(guard.status(StatusRequest {})).await.unwrap().into_inner();
    assert!(status.held_packets >= 5, "{status:?}");
    assert_eq!(status.unsealed_packets, status.held_packets);

    agent.signal(libc::SIGSTOP);
    let _second: Vec<_> = (0..5).map(|_| connect()).collect();
    sleep(Duration::from_millis(200)).await;
    let sealed = agent.resume_with(guard.seal(SealRequest { term: 1, epoch: 1 })).await.unwrap().into_inner();
    assert!(sealed.held >= 10, "{sealed:?}");
    assert_eq!(net.leaked(), 0);
    let _ = std::fs::remove_file(&socket);
}

#[tokio::test]
async fn silent_door_does_not_pile_up_connections() {
    let net = Net::new();
    let socket = socket_path("silent");
    // Адрес с готовой записью соседа, за которой никого нет: SYN уходят, ответа не будет.
    run("ip neigh add 10.9.0.3 lladdr 02:00:00:00:00:01 dev srv");
    let mut agent = start(&socket, &std::env::var("PATH").unwrap()).await;
    agent.configure_with(r#"{"door":"10.9.0.3:7601"}"#).await;
    let _app = TcpListener::bind("10.9.0.1:80").await.unwrap();
    let to: SocketAddr = "10.9.0.1:80".parse().unwrap();
    let _connecting = tokio::spawn(net.in_client(|| TcpSocket::new_v4().unwrap()).connect(to));
    sleep(Duration::from_secs(3)).await;

    let mut seen = 0;
    for _ in 0..100 {
        // Колонки: номер, свой адрес, чужой (порт 7601 = 1DB1), состояние (02 — SYN_SENT).
        let table = std::fs::read_to_string("/proc/thread-self/net/tcp").unwrap();
        let pending = table.lines().filter(|line| {
            let mut columns = line.split_whitespace().skip(2);
            columns.next().is_some_and(|to| to.ends_with(":1DB1")) && columns.next() == Some("02")
        });
        let pending = pending.count();
        assert!(pending <= 2, "{table}");
        seen = seen.max(pending);
        sleep(Duration::from_millis(10)).await;
    }
    assert!(seen > 0, "агент не пробует соединиться");
    let _ = std::fs::remove_file(&socket);
}

#[tokio::test]
async fn large_response_takes_few_epochs() {
    const SIZE: usize = 300_000;
    let net = Net::new();
    let socket = socket_path("large");
    let mut agent = start(&socket, &std::env::var("PATH").unwrap()).await;
    // У BBR свой наименьший буфер, `tcp_min_tso_segs` он не читает (ADR-0020), а на машине разработки он по умолчанию.
    std::fs::write("/proc/sys/net/ipv4/tcp_congestion_control", "reno").unwrap();
    let app = TcpListener::bind("10.9.0.1:80").await.unwrap();
    let to: SocketAddr = "10.9.0.1:80".parse().unwrap();
    let mut epoch = 0;
    let connecting = net.in_client(|| TcpSocket::new_v4().unwrap()).connect(to);
    let mut client = agent.release_until(&mut epoch, connecting).await.unwrap();
    let (mut served, _) = agent.release_until(&mut epoch, app.accept()).await.unwrap();

    let before = epoch;
    let (response, mut got) = (vec![7; SIZE], vec![0; SIZE]);
    let answer = async { tokio::join!(served.write_all(&response), client.read_exact(&mut got)) };
    let (wrote, read) = agent.release_until(&mut epoch, answer).await;
    wrote.unwrap();
    read.unwrap();
    assert_eq!(got, response);
    assert!(epoch - before < 20, "ответ шёл {} эпох", epoch - before);
    let _ = std::fs::remove_file(&socket);
}

/// `/sys/block` агента подменён своим каталогом в его mount namespace.
#[tokio::test]
async fn broken_disk_counter_is_unknown_and_epochs_go_on() {
    let _net = Net::new();
    let socket = socket_path("disks");
    let sys = std::env::temp_dir().join(format!("lazarus-agent-{}-sys", std::process::id()));
    std::fs::create_dir_all(sys.join("vda")).unwrap();
    std::fs::write(sys.join("vda/inflight"), "0 1").unwrap();
    std::fs::write(sys.join("vda/stat"), "мусор").unwrap();
    let over = r#"mount --bind "$2" /sys/block && exec "$0" "$1""#;
    let mut command = Command::new("unshare");
    command.args(["-m", "sh", "-c", over, env!("CARGO_BIN_EXE_lazarus-guest")]).arg(&socket).arg(&sys);
    command.stderr(std::process::Stdio::piped());
    let mut agent = launch(command, &socket).await;

    // Счётчики, которые меняются при каждом чтении, — не поломка: в журнал это не идёт.
    let (stat, inflight) = (sys.join("vda/stat"), sys.join("vda/inflight"));
    std::fs::remove_file(&stat).unwrap();
    std::fs::remove_file(&inflight).unwrap();
    let made = Command::new("mkfifo").args([&stat, &inflight]).status().expect("тесту нужна программа mkfifo");
    assert!(made.success());
    let fifos = (stat.clone(), inflight.clone());
    std::thread::spawn(move || {
        for writes in 1..=8 {
            std::fs::write(&fifos.1, "0 0").unwrap();
            std::fs::write(&fifos.0, format!("0 0 0 0 {writes} 0 0 0 0 0 0 0")).unwrap();
        }
    });
    assert_eq!(timeout(Duration::from_secs(10), agent.disk_writes()).await.expect("агент ждёт чтения"), None);
    std::fs::remove_file(&stat).unwrap();
    std::fs::remove_file(&inflight).unwrap();
    std::fs::write(&inflight, "0 1").unwrap();
    std::fs::write(&stat, "мусор").unwrap();

    for epoch in 1..=2 {
        assert_eq!(agent.disk_writes().await, None);
        let run = agent.guard.seal(SealRequest { term: 1, epoch }).await.unwrap().into_inner().run;
        agent.guard.release(ReleaseRequest { term: 1, epoch, run }).await.unwrap();
    }
    // Счёт читается на каждый `Status`.
    for (writes, sum) in [(2, 3), (5, 6)] {
        std::fs::write(sys.join("vda/stat"), format!("0 0 0 0 {writes} 0 0 0 0 0 0 0")).unwrap();
        assert_eq!(agent.disk_writes().await, Some(sum));
    }
    std::fs::write(sys.join("vda/stat"), "мусор").unwrap();
    assert_eq!(agent.disk_writes().await, None);

    agent.child.kill().unwrap();
    let mut log = String::new();
    agent.child.stderr.take().unwrap().read_to_string(&mut log).unwrap();
    assert_eq!(log.matches("счёт записей неизвестен").count(), 1, "{log}");
    assert!(log.contains("не разобрана строка"), "{log}");
    std::fs::remove_dir_all(&sys).unwrap();
    let _ = std::fs::remove_file(&socket);
}

#[tokio::test]
async fn disk_writes_of_the_real_sys_do_not_fall_after_a_write() {
    let _net = Net::new();
    let socket = socket_path("real");
    let mut agent = start(&socket, &std::env::var("PATH").unwrap()).await;
    // Под записями соседних тестов счёта может не быть: спрашиваем, пока он не сойдётся.
    let count = async |agent: &mut Agent| {
        let settled = async {
            loop {
                if let Some(writes) = agent.disk_writes().await {
                    return writes;
                }
            }
        };
        timeout(Duration::from_secs(30), settled).await.expect("тесту нужен диск vd* в /sys/block")
    };
    let before = count(&mut agent).await;
    let written = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("lazarus-agent-{}-write", std::process::id()));
    let mut file = File::create(&written).unwrap();
    file.write_all(&[7; 1 << 20]).unwrap();
    file.sync_all().unwrap();
    let after = count(&mut agent).await;
    assert!(after >= before, "{before} -> {after}");
    std::fs::remove_file(&written).unwrap();
    let _ = std::fs::remove_file(&socket);
}

#[tokio::test]
async fn unreadable_boot_id_ends_the_agent_with_output_locked() {
    let _net = Net::new();
    let socket = socket_path("boot");
    // Свой mount namespace с пустым каталогом поверх `/proc/sys/kernel/random`: читать `boot_id` нечего.
    let hide = r#"mount -t tmpfs none /proc/sys/kernel/random && exec "$0" "$1""#;
    let mut child = Command::new("unshare")
        .args(["-m", "sh", "-c", hide, env!("CARGO_BIN_EXE_lazarus-guest")])
        .arg(&socket)
        .env("XTABLES_LOCKFILE", lockfile())
        .spawn()
        .expect("тесту нужна программа unshare");
    let began = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if began.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            panic!("агент без boot_id не вышел");
        }
        sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(status.code(), Some(1));
    let installed = rules();
    assert_eq!(installed.matches("-j NFQUEUE").count(), 1, "{installed}");
}

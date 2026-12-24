//! Исполнитель и разводка на подделке: настоящий SDK и настоящий `Link`, гость в памяти, хост — поток `Link::open`, который
//! передаёт команды агенту через `Inside/Call`.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use contracts::lazarus::event::What;
use contracts::lazarus::host_said::Said;
use contracts::lazarus::{
    Answered, CtrlSaid, EpochDone, Heartbeat, HostSaid, OutputDirty, ReleaseRequest, State, StatusAnswer, StatusRequest,
};
use contracts::{GUEST_SERVICE, GuardCall, guard};
use lazarus_ctrl::access::Token;
use lazarus_ctrl::cloud::{Cloud, CloudEvent, Failure, Mark, Node, Virtax};
use lazarus_ctrl::fleet::{Fleet, Seen, Settings};
use lazarus_ctrl::link::{Inside, Link};
use lazarus_fake_virtax::{Delays, Fake, NETWORK, WORKERS};
use prost::Message;
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinSet};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::Status;
use virtax::{Client, Net, Point, PointState, Size, UsesService};

const WITHIN: Duration = Duration::from_secs(20);
const HOUR: Duration = Duration::from_secs(3600);
const HOSTS: [&str; 2] = ["127.0.0.1", "127.0.0.2"];

/// Настоящий `Virtax`, у которого тест может подвесить `Capture` одной машины и добавить событие кластера.
#[derive(Clone)]
struct Wrapped {
    real: Virtax,
    hangs: Arc<Mutex<Option<String>>>,
    /// Следующий `Capture` ответит проваленной точкой.
    breaks: Arc<AtomicBool>,
    inject: Arc<Mutex<Option<mpsc::Sender<CloudEvent>>>>,
    /// События настоящего кластера проходят мимо.
    deaf: Arc<AtomicBool>,
    /// Эту машину остановить, когда подготовка читает её точки: саму машину она уже прочитала.
    stops: Arc<Mutex<Option<(Client, String)>>>,
}

#[tonic::async_trait]
impl Inside for Wrapped {
    async fn call(&self, machine: &str, method: &str, request: Vec<u8>) -> Result<Vec<u8>, Status> {
        self.real.call(machine, method, request).await
    }
}

#[tonic::async_trait]
impl Cloud for Wrapped {
    async fn machine(&self, machine: &str) -> Result<Option<virtax::Machine>, Failure> {
        self.real.machine(machine).await
    }

    async fn points(&self, machine: &str) -> Result<Vec<Point>, Failure> {
        let stops = self.stops.lock().unwrap().take_if(|(_, stopped)| stopped == machine);
        if let Some((client, stopped)) = stops {
            client.machine(stopped.as_str()).stop().force().wait().await.expect("остановка");
            // Событие об остановке успевает прийти, пока машина не подготовлена.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.real.points(machine).await
    }

    async fn capture(&self, machine: &str, mark: &Mark) -> Result<Point, Failure> {
        if self.hangs.lock().unwrap().as_deref() == Some(machine) {
            std::future::pending::<()>().await;
        }
        let mut point = self.real.capture(machine, mark).await?;
        if self.breaks.swap(false, Ordering::SeqCst) {
            point.state = PointState::Failed { why: "пул полон".into() };
        }
        Ok(point)
    }

    async fn remove_point(&self, point: &str) -> Result<(), Failure> {
        self.real.remove_point(point).await
    }

    async fn add_guest(&self, machine: &str) -> Result<(), Failure> {
        self.real.add_guest(machine).await
    }

    async fn nodes(&self) -> Result<Vec<Node>, Failure> {
        self.real.nodes().await
    }

    fn events(&self) -> mpsc::Receiver<CloudEvent> {
        let mut real = self.real.events();
        let (tell, told) = mpsc::channel(64);
        *self.inject.lock().unwrap() = Some(tell.clone());
        let deaf = self.deaf.clone();
        tokio::spawn(async move {
            while let Some(event) = real.recv().await {
                if !deaf.load(Ordering::SeqCst) && tell.send(event).await.is_err() {
                    return;
                }
            }
        });
        told
    }
}

/// Что видел хост в момент `Release`.
#[derive(Clone, Debug)]
struct Release {
    machine: String,
    epoch: u64,
    /// Точка этой эпохи уже готова.
    ready: bool,
    /// Сколько пакетов машины успело уйти.
    sent: usize,
}

struct Host {
    say: mpsc::UnboundedSender<Result<HostSaid, Status>>,
    /// Задача heartbeat: без неё поток открыт и команды идут, а хост молчит.
    beat: AbortHandle,
    _tasks: JoinSet<()>,
}

struct Rig {
    fake: Arc<Fake>,
    client: Client,
    cloud: Wrapped,
    link: Link,
    fleet: Fleet,
    seen: mpsc::UnboundedReceiver<Seen>,
    past: Vec<Seen>,
    releases: Arc<Mutex<Vec<Release>>>,
    /// Что агент «говорит» в `StatusAnswer.fault`.
    fault: Arc<Mutex<String>>,
}

fn fleet_of(cloud: &Wrapped, settings: Settings) -> (Link, Fleet, mpsc::UnboundedReceiver<Seen>) {
    let (link, heard) = Link::new(Token::new("host").unwrap(), cloud.clone());
    let table = format!("{}={},{}={}", WORKERS[0], HOSTS[0], WORKERS[1], HOSTS[1]);
    let (fleet, seen) = Fleet::start(Arc::new(cloud.clone()), link.clone(), heard, table, settings);
    (link, fleet, seen)
}

async fn rig(settings: Settings) -> Rig {
    let fake = Fake::start_free().await.expect("свободный адрес");
    let key = "secret".parse::<virtax::ApiKey>().expect("ключ");
    let client = Client::connect(&fake.ip().to_string().parse().expect("адрес API"), key).await.expect("клиент");
    let cloud = Wrapped {
        real: Virtax::new(client.clone()),
        hangs: Arc::default(),
        breaks: Arc::default(),
        inject: Arc::default(),
        deaf: Arc::default(),
        stops: Arc::default(),
    };
    let (link, fleet, seen) = fleet_of(&cloud, settings);
    let (releases, fault, past) = Default::default();
    Rig { fake: Arc::new(fake), client, cloud, link, fleet, seen, past, releases, fault }
}

impl Rig {
    async fn machine(&self) -> String {
        let boot = self.client.disks().from_image("library/redis:8").wait().await.expect("диск");
        let net = Net::new("net0", NETWORK);
        let create = self.client.machines().create_oci(&boot.id, Size::default()).net(net);
        match tokio::time::timeout(WITHIN, create.wait()).await.expect("вовремя").expect("машина") {
            virtax::Arrival::Arrived(machine) => machine.id.to_string(),
            other => panic!("машина не дошла: {other:?}"),
        }
    }

    /// Хост воркера `n`: heartbeat каждые 100 мс и передача команд агенту.
    async fn host(&self, n: usize) -> Host {
        let peer: IpAddr = HOSTS[n].parse().unwrap();
        let (say, mut heard) = tokio::time::timeout(WITHIN, async {
            loop {
                let (say, said) = mpsc::unbounded_channel();
                // Пускают только после того, как прочитаны узлы.
                if let Ok(heard) = self.link.open(peer, UnboundedReceiverStream::new(said)) {
                    return (say, heard);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("поток принят");
        let mut tasks = JoinSet::new();
        let beat = say.clone();
        let beating = tasks.spawn(async move {
            for sequence in 0..=u64::MAX {
                let heartbeat = Heartbeat { worker: WORKERS[n].into(), sequence };
                let _ = beat.send(Ok(HostSaid { said: Some(Said::Heartbeat(heartbeat)) }));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        let relay = Relay {
            fake: self.fake.clone(),
            cloud: self.cloud.clone(),
            say: say.clone(),
            releases: self.releases.clone(),
            fault: self.fault.clone(),
        };
        tasks.spawn(async move {
            let mut calls = JoinSet::new();
            while let Some(Ok(command)) = heard.next().await {
                calls.spawn(relay.clone().forward(command));
            }
        });
        Host { say, beat: beating, _tasks: tasks }
    }

    async fn quiet(&mut self) {
        let seen = tokio::time::timeout(Duration::from_millis(300), self.seen.recv()).await;
        assert!(seen.is_err(), "{seen:?}");
    }

    /// Событие кластера мимо настоящего потока.
    async fn inject(&self, event: CloudEvent) {
        let inject = self.cloud.inject.lock().unwrap().clone().expect("подписка");
        inject.send(event).await.expect("разводка жива");
    }

    /// Приложение отдаёт пакет, хост говорит `OutputDirty`.
    async fn dirty(&self, host: &Host, machine: &str, packet: &str) {
        let status = self.status(machine).await;
        self.fake.packet(machine, packet).expect("пакет");
        let dirty = OutputDirty { machine: machine.into(), held: 1, boot_id: status.boot_id };
        host.say.send(Ok(HostSaid { said: Some(Said::Dirty(dirty)) })).unwrap();
    }

    async fn status(&self, machine: &str) -> StatusAnswer {
        let answer = tokio::time::timeout(WITHIN, async {
            loop {
                let asked = self.cloud.call(machine, guard::STATUS, StatusRequest {}.encode_to_vec()).await;
                if let Ok(answer) = asked {
                    return answer;
                }
            }
        });
        StatusAnswer::decode(answer.await.expect("агент").as_slice()).unwrap()
    }

    async fn next(&mut self) -> Seen {
        let seen = tokio::time::timeout(WITHIN, self.seen.recv()).await;
        let seen = seen.unwrap_or_else(|_| panic!("тишина после {:#?}", self.past)).expect("канал жив");
        self.past.push(seen.clone());
        seen
    }

    /// Следующая смена состояния этой машины в `to`; отдаёт причину.
    async fn state(&mut self, machine: &str, to: State) -> String {
        loop {
            let seen = self.next().await;
            if let What::State(change) = seen.what
                && seen.unit == machine
                && change.to == i32::from(to)
            {
                return change.why;
            }
        }
    }

    async fn epoch(&mut self, machine: &str) -> EpochDone {
        loop {
            let seen = self.next().await;
            if let What::Epoch(done) = seen.what
                && seen.unit == machine
            {
                return done;
            }
        }
    }

    /// Эпоха, выпустившая пакеты.
    async fn released(&mut self, machine: &str) -> EpochDone {
        loop {
            let done = self.epoch(machine).await;
            if done.packets > 0 {
                return done;
            }
        }
    }

    async fn protected(&mut self, machine: &str) {
        self.fleet.protect(machine, WORKERS[1]);
        self.state(machine, State::Protected).await;
        self.epoch(machine).await;
    }

    async fn points_settle(&self, machine: &str, at_most: usize) {
        tokio::time::timeout(WITHIN, async {
            while self.cloud.points(machine).await.map_or(usize::MAX, |points| points.len()) > at_most {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("старые точки удалены");
    }
}

/// Машина на первом воркере под защитой и его хост.
async fn guarded() -> (Rig, String, Host) {
    let mut rig = rig(Settings::default()).await;
    let machine = rig.machine().await;
    let host = rig.host(0).await;
    rig.protected(&machine).await;
    (rig, machine, host)
}

#[derive(Clone)]
struct Relay {
    fake: Arc<Fake>,
    cloud: Wrapped,
    say: mpsc::UnboundedSender<Result<HostSaid, Status>>,
    releases: Arc<Mutex<Vec<Release>>>,
    fault: Arc<Mutex<String>>,
}

impl Relay {
    async fn forward(self, command: CtrlSaid) {
        let CtrlSaid { call, machine, method, request, .. } = command;
        if method == ReleaseRequest::METHOD {
            let epoch = ReleaseRequest::decode(request.as_slice()).unwrap().epoch;
            let points = self.cloud.points(&machine).await.unwrap_or_default();
            let ready = points.iter().any(|point| {
                point.state == PointState::Ready && Mark::read(&point.labels).is_some_and(|mark| mark.epoch == epoch)
            });
            let sent = self.fake.sent(&machine).len();
            self.releases.lock().unwrap().push(Release { machine: machine.clone(), epoch, ready, sent });
        }
        let mut answered = Answered { call, ..Default::default() };
        match self.cloud.call(&machine, &method, request).await {
            Ok(answer) => answered.answer = answer,
            Err(status) => (answered.code, answered.error) = (status.code() as u32, status.message().to_owned()),
        }
        let fault = self.fault.lock().unwrap().clone();
        if method == StatusRequest::METHOD && !fault.is_empty() && answered.code == 0 {
            let status = StatusAnswer::decode(answered.answer.as_slice()).unwrap();
            answered.answer = StatusAnswer { fault, ..status }.encode_to_vec();
        }
        let _ = self.say.send(Ok(HostSaid { said: Some(Said::Answered(answered)) }));
    }
}

#[tokio::test]
async fn forty_epochs_release_only_after_their_point_is_ready() {
    let (mut rig, machine, host) = guarded().await;
    let mut packets = Vec::new();
    let mut last = 1;
    for n in 0..40 {
        let packet = format!("p{n}");
        if n == 20 {
            // Обрыв посреди эпохи: точка снята, но ещё не готова.
            rig.fake.set_delays(Delays { ready: Duration::from_millis(300), ..Delays::default() });
        }
        rig.dirty(&host, &machine, &packet).await;
        packets.push(packet);
        if n == 20 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(rig.fake.sent(&machine).len(), n, "эпоха ещё идёт");
            rig.fake.cut();
            rig.fake.set_delays(Delays::default());
        }
        let done = rig.released(&machine).await;
        assert!(done.epoch > last && !done.base, "{done:?}");
        last = done.epoch;
        assert_eq!((done.packets, done.chain), (1, n as u32 + 1));
        assert!(done.seal_us > 0 && done.confirm_us > 0 && done.release_us > 0, "{done:?}");
        assert_eq!(rig.fake.sent(&machine), packets);
        let releases = rig.releases.lock().unwrap().clone();
        let release = releases.iter().find(|r| r.epoch == done.epoch && r.machine == machine).expect("Release");
        assert_eq!(release.sent, n, "до Release пакет не уходил");
        rig.points_settle(&machine, 2).await;
    }
    let releases = rig.releases.lock().unwrap();
    assert!(releases.iter().all(|release| release.ready), "{releases:?}");
}

#[tokio::test]
async fn hanging_capture_holds_neither_events_nor_the_neighbour() {
    let mut rig = rig(Settings::default()).await;
    let (stuck, other) = (rig.machine().await, rig.machine().await);
    let host = rig.host(0).await;
    rig.protected(&stuck).await;
    rig.protected(&other).await;
    *rig.cloud.hangs.lock().unwrap() = Some(stuck.clone());
    rig.dirty(&host, &stuck, "held").await;
    for n in 0..3 {
        rig.dirty(&host, &other, &format!("p{n}")).await;
        rig.released(&other).await;
    }
    assert!(rig.fake.sent(&stuck).is_empty());
    // Остановка в обход контроллера доходит и до машины с висящим вызовом.
    rig.client.machine(stuck.as_str()).stop().force().await.expect("остановка");
    let why = rig.state(&stuck, State::Fencing).await;
    assert_eq!(why, format!("машина остановилась на {}", WORKERS[0]));
}

#[tokio::test]
async fn failed_point_is_told_and_the_epoch_is_captured_again() {
    let (mut rig, machine, host) = guarded().await;
    rig.cloud.breaks.store(true, Ordering::SeqCst);
    rig.dirty(&host, &machine, "p").await;
    let failed = loop {
        if let What::PointFailed(failed) = rig.next().await.what {
            break failed;
        }
    };
    assert_eq!(failed.why, "пул полон");
    assert_eq!(rig.released(&machine).await.epoch, failed.epoch);
    assert_eq!(rig.fake.sent(&machine), ["p"]);
}

#[tokio::test]
async fn lost_stream_suspects_then_goes_around_and_dead_node_fences() {
    let mut rig = rig(Settings::default()).await;
    let machine = rig.machine().await;
    let (host, stranger) = (rig.host(0).await, rig.host(1).await);
    rig.protected(&machine).await;

    // Чужой воркер о машине не говорит: принятый чужой boot_id увёл бы её в FENCING.
    let dirty = OutputDirty { machine: machine.clone(), held: 1, boot_id: "чужой".into() };
    stranger.say.send(Ok(HostSaid { said: Some(Said::Dirty(dirty)) })).unwrap();
    rig.quiet().await;

    drop(host);
    rig.state(&machine, State::Suspect).await;
    assert_eq!(rig.state(&machine, State::Protected).await, "агент ответил по запасному пути");
    // OutputDirty сказать некому: вывод находит опрос Status.
    rig.fake.packet(&machine, "quiet").expect("пакет");
    rig.released(&machine).await;
    assert_eq!(rig.fake.sent(&machine), ["quiet"]);

    rig.inject(CloudEvent::NodeHealth { node: WORKERS[0].into(), alive: false }).await;
    assert_eq!(rig.state(&machine, State::Fencing).await, format!("узел {} мёртв", WORKERS[0]));
}

#[tokio::test]
async fn unfit_machines_are_refused_with_a_reason() {
    let mut rig = rig(Settings { arm_within: Duration::from_secs(2), ..Settings::default() }).await;
    let _host = rig.host(0).await;
    let boot = rig.client.disks().from_image("library/redis:8").wait().await.expect("диск");
    let efi = rig.client.machines().create_efi(&boot.id, Size::default()).await.expect("efi").id.to_string();
    let stopped = rig.machine().await;
    rig.client.machine(stopped.as_str()).stop().force().wait().await.expect("остановка");
    let good = rig.machine().await;

    for (machine, standby, expected) in [
        ("mch-none", WORKERS[1], "машины mch-none нет"),
        (efi.as_str(), WORKERS[1], "не oci"),
        (stopped.as_str(), WORKERS[1], "не работает"),
        (good.as_str(), "worker-9", "резервного воркера worker-9 нет"),
    ] {
        rig.fleet.protect(machine, standby);
        let why = rig.state(machine, State::Failed).await;
        assert!(why.contains(expected), "{why}");
    }

    *rig.fault.lock().unwrap() = "правило не встало".into();
    rig.fleet.protect(&good, WORKERS[1]);
    let why = rig.state(&good, State::Failed).await;
    assert!(why.contains("правило не встало"), "{why}");
    rig.fault.lock().unwrap().clear();
    // После отказа защиту можно начать заново.
    rig.protected(&good).await;

    rig.fake.set_delays(Delays { guest: HOUR, ..Delays::default() });
    let mute = rig.machine().await;
    rig.fleet.protect(&mute, WORKERS[1]);
    let why = rig.state(&mute, State::Failed).await;
    assert!(why.contains("агент молчит"), "{why}");
}

#[tokio::test]
async fn new_run_of_the_controller_numbers_epochs_above_the_old_ones() {
    let (mut rig, machine, host) = guarded().await;
    rig.dirty(&host, &machine, "before").await;
    let before = rig.released(&machine).await.epoch;

    (rig.link, rig.fleet, rig.seen) = fleet_of(&rig.cloud, Settings::default());
    drop(host);
    let host = rig.host(0).await;
    rig.fleet.protect(&machine, WORKERS[1]);
    let base = rig.epoch(&machine).await;
    assert!(base.base && base.epoch > before, "{base:?} после {before}");
    rig.dirty(&host, &machine, "after").await;
    rig.released(&machine).await;
    assert_eq!(rig.fake.sent(&machine), ["before", "after"]);
}

#[tokio::test]
async fn heartbeat_lost_before_the_base_point_is_the_reason_of_suspect() {
    let mut rig = rig(Settings::default()).await;
    let machine = rig.machine().await;
    let host = rig.host(0).await;
    host.beat.abort();
    // Heartbeat пропадает через 300 мс молчания.
    tokio::time::sleep(Duration::from_millis(500)).await;
    rig.fleet.protect(&machine, WORKERS[1]);
    let why = rig.state(&machine, State::Suspect).await;
    assert_eq!(why, format!("heartbeat {} пропал", WORKERS[0]));
}

#[tokio::test]
async fn machine_stopped_during_preparation_is_noticed() {
    let mut rig = rig(Settings::default()).await;
    let machine = rig.machine().await;
    let _host = rig.host(0).await;
    *rig.cloud.stops.lock().unwrap() = Some((rig.client.clone(), machine.clone()));
    rig.fleet.protect(&machine, WORKERS[1]);
    let why = rig.state(&machine, State::Failed).await;
    assert_eq!(why, format!("машина остановилась на {}", WORKERS[0]));
}

#[tokio::test]
async fn restarted_agent_refuses_release_and_the_next_epoch_opens_the_output() {
    let (mut rig, machine, host) = guarded().await;
    rig.fake.set_delays(Delays { ready: Duration::from_millis(400), ..Delays::default() });
    rig.dirty(&host, &machine, "old").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let guest = rig.client.machine(machine.as_str());
    guest.remove_service(GUEST_SERVICE).await.expect("снять");
    guest.add_service(UsesService::new(GUEST_SERVICE)).await.expect("поставить");
    rig.fake.set_delays(Delays::default());
    rig.status(&machine).await;
    rig.dirty(&host, &machine, "new").await;
    rig.released(&machine).await;
    // Очередь убитого агента пропала вместе с ним.
    assert_eq!(rig.fake.sent(&machine), ["new"]);
}

#[tokio::test]
async fn reread_catches_up_with_events_that_passed_by() {
    let (mut rig, machine, host) = guarded().await;
    rig.cloud.deaf.store(true, Ordering::SeqCst);
    rig.fake.set_delays(Delays { ready: Duration::from_millis(200), ..Delays::default() });
    rig.dirty(&host, &machine, "p").await;
    // Точка давно готова, но сказать об этом некому.
    tokio::time::sleep(Duration::from_millis(400)).await;
    rig.quiet().await;
    assert!(rig.fake.sent(&machine).is_empty());
    rig.inject(CloudEvent::Reread).await;
    rig.released(&machine).await;
    assert_eq!(rig.fake.sent(&machine), ["p"]);

    rig.client.machine(machine.as_str()).stop().force().wait().await.expect("остановка");
    rig.quiet().await;
    rig.inject(CloudEvent::Reread).await;
    rig.state(&machine, State::Fencing).await;
}

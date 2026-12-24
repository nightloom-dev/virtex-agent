//! Исполнитель и разводка на подделке: настоящий SDK и настоящий `Link`, гость в памяти, хост — поток `Link::open`, который
//! передаёт команды агенту через `Inside/Call`.

mod common;

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::signed;
use contracts::lazarus::event::What;
use contracts::lazarus::host_said::Said;
use contracts::lazarus::operator_client::OperatorClient;
use contracts::lazarus::{
    Answered, CtrlSaid, EpochDone, Event, EventsRequest, Heartbeat, HostSaid, OutputDirty, ProtectRequest,
    ReleaseRequest, State, StatusAnswer, StatusRequest, UnitsAnswer, UnitsRequest,
};
use contracts::{GUEST_SERVICE, GuardCall, guard};
use lazarus_ctrl::access::Token;
use lazarus_ctrl::cloud::{Cloud, CloudEvent, Failure, Mark, Node, Virtax};
use lazarus_ctrl::fleet::{Fleet, Settings};
use lazarus_ctrl::link::{Inside, Link};
use lazarus_ctrl::operator::Operator;
use lazarus_fake_virtax::{Delays, Fake, WORKERS};
use prost::Message;
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinSet};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Server};
use tonic::{Code, Request, Status};
use virtax::{Client, Point, PointState, Size, UsesService};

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
    /// Следующий `Capture` кластер отклонит.
    refuses: Arc<AtomicBool>,
    /// Что агент «говорит» в `StatusAnswer.dropped`.
    dropped: Arc<AtomicU32>,
    inject: Arc<Mutex<Option<mpsc::Sender<CloudEvent>>>>,
    /// События настоящего кластера проходят мимо.
    deaf: Arc<AtomicBool>,
    /// Эту машину остановить, когда подготовка читает её точки: саму машину она уже прочитала.
    stops: Arc<Mutex<Option<(Client, String)>>>,
    /// Следующее чтение узлов столько ждёт.
    slow_nodes: Arc<Mutex<Option<Duration>>>,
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
        if self.refuses.swap(false, Ordering::SeqCst) {
            return Err(Failure::Retry("пул полон".into()));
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

    async fn protected(&self) -> Result<Vec<virtax::Machine>, Failure> {
        self.real.protected().await
    }

    async fn set_standby(&self, machine: &str, standby: &str) -> Result<(), Failure> {
        self.real.set_standby(machine, standby).await
    }

    async fn nodes(&self) -> Result<Vec<Node>, Failure> {
        let slow = self.slow_nodes.lock().unwrap().take();
        if let Some(slow) = slow {
            tokio::time::sleep(slow).await;
        }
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
    fleet: Arc<Fleet>,
    /// Место последнего прочитанного события.
    at: u64,
    past: Vec<Event>,
    releases: Arc<Mutex<Vec<Release>>>,
    /// Что агент «говорит» в `StatusAnswer.fault`.
    fault: Arc<Mutex<String>>,
}

fn fleet_of(cloud: &Wrapped, settings: Settings) -> (Link, Arc<Fleet>) {
    let (link, heard) = Link::new(Token::new("host").unwrap(), cloud.clone());
    let table = format!("{}={},{}={}", WORKERS[0], HOSTS[0], WORKERS[1], HOSTS[1]);
    let fleet = Fleet::start(Arc::new(cloud.clone()), link.clone(), heard, table, settings);
    (link, Arc::new(fleet))
}

async fn rig(settings: Settings) -> Rig {
    let fake = Fake::start_free().await.expect("свободный адрес");
    let key = "secret".parse::<virtax::ApiKey>().expect("ключ");
    let client = Client::connect(&fake.ip().to_string().parse().expect("адрес API"), key).await.expect("клиент");
    let cloud = Wrapped {
        real: Virtax::new(client.clone()),
        hangs: Arc::default(),
        breaks: Arc::default(),
        refuses: Arc::default(),
        dropped: Arc::default(),
        inject: Arc::default(),
        deaf: Arc::default(),
        stops: Arc::default(),
        slow_nodes: Arc::default(),
    };
    let (link, fleet) = fleet_of(&cloud, settings);
    let (releases, fault, past) = Default::default();
    Rig { fake: Arc::new(fake), client, cloud, link, fleet, at: 0, past, releases, fault }
}

impl Rig {
    async fn machine(&self) -> String {
        common::machine(&self.client).await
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
        let seen = tokio::time::timeout(Duration::from_millis(300), self.next()).await;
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

    async fn next(&mut self) -> Event {
        let journal = self.fleet.journal();
        let mut grown = journal.grown();
        let read = tokio::time::timeout(WITHIN, async {
            loop {
                if let Some(event) = journal.read(self.at).into_iter().next() {
                    return event;
                }
                grown.changed().await.expect("журнал жив");
            }
        });
        let seen = read.await.unwrap_or_else(|_| panic!("тишина после {:#?}", self.past));
        self.at = seen.at;
        self.past.push(seen.clone());
        seen
    }

    /// Следующая смена состояния этой машины в `to`; отдаёт причину.
    async fn state(&mut self, machine: &str, to: State) -> String {
        loop {
            let seen = self.next().await;
            if let Some(What::State(change)) = seen.what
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
            if let Some(What::Epoch(done)) = seen.what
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
        if method == StatusRequest::METHOD && answered.code == 0 {
            let status = StatusAnswer::decode(answered.answer.as_slice()).unwrap();
            let dropped = self.cloud.dropped.load(Ordering::SeqCst);
            answered.answer = StatusAnswer { fault, dropped, ..status }.encode_to_vec();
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
        if let Some(What::PointFailed(failed)) = rig.next().await.what {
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
    // Повтор после FENCING защиту заново не заводит: прошлому поколению выпускать нечего. Сменить резервный воркер
    // уже нельзя.
    for (standby, expected) in
        [(WORKERS[1], Ok(())), (WORKERS[0], Err(Code::FailedPrecondition)), ("worker-9", Err(Code::FailedPrecondition))]
    {
        let answer = rig.fleet.protect(&machine, standby).recv().await.expect("ответ");
        assert_eq!(answer.map_err(|e| e.code()), expected, "{standby}");
    }
    rig.quiet().await;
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

    // Отказ получают все, кто ждал подготовки.
    let twice = [(); 2].map(|()| rig.fleet.protect(&good, "worker-9"));
    for mut call in twice {
        let refused = call.recv().await.expect("ответ").expect_err("отказ");
        assert_eq!(refused.code(), Code::FailedPrecondition);
    }
    rig.state(&good, State::Failed).await;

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

    (rig.link, rig.fleet) = fleet_of(&rig.cloud, Settings::default());
    rig.at = 0;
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

/// Помечает машину, как прошлый запуск, и заводит новый контроллер.
async fn restart_over_a_marked_machine(rig: &mut Rig, machine: &str, settings: Settings) {
    rig.cloud.set_standby(machine, WORKERS[1]).await.expect("метка");
    (rig.link, rig.fleet) = fleet_of(&rig.cloud, settings);
    rig.at = 0;
}

#[tokio::test]
async fn marked_machine_is_shown_even_if_the_operator_came_before_the_list() {
    let mut rig = rig(Settings::default()).await;
    let machine = rig.machine().await;
    rig.fake.set_delays(Delays { guest: HOUR, ..Delays::default() });
    let settings = Settings { arm_within: Duration::from_secs(2), ..Settings::default() };
    restart_over_a_marked_machine(&mut rig, &machine, settings).await;
    // Без ожиданий между запуском и вызовом: список помеченных ещё не прочитан.
    let mut call = rig.fleet.protect(&machine, WORKERS[1]);
    let refused = call.recv().await.expect("ответ оператору").expect_err("агент молчит");
    assert_eq!(refused.code(), Code::FailedPrecondition);
    let units = rig.fleet.journal().units("");
    let [unit] = &units[..] else { panic!("{units:?}") };
    assert_eq!(unit.state(), State::Failed);
    assert!(unit.alarm.contains("агент молчит"), "{unit:?}");
}

#[tokio::test]
async fn failed_marked_machine_is_protected_again_with_a_fresh_alarm() {
    let mut rig = rig(Settings::default()).await;
    let machine = rig.machine().await;
    *rig.fault.lock().unwrap() = "правило не встало".into();
    restart_over_a_marked_machine(&mut rig, &machine, Settings::default()).await;
    let _host = rig.host(0).await;
    rig.state(&machine, State::Failed).await;
    let failed = rig.fleet.journal().units("").remove(0);
    assert!(failed.alarm.contains("правило не встало"), "{failed:?}");

    rig.fault.lock().unwrap().clear();
    rig.fleet.protect(&machine, WORKERS[0]).recv().await.expect("ответ").expect("Protect");
    rig.state(&machine, State::Protected).await;
    let again = rig.fleet.journal().units("").remove(0);
    assert!(again.alarm.contains("только от смерти VMM"), "{again:?}");
}

#[tokio::test]
async fn machine_rebooted_without_the_controller_stays_shut_until_the_operator_says() {
    let (mut rig, machine, host) = guarded().await;
    rig.dirty(&host, &machine, "before").await;
    rig.released(&machine).await;
    // Последняя готовая точка — другой загрузки, чем та, в которой агент сейчас: машину перезагрузили.
    let mark = Mark { term: 1, epoch: 1000, boot_id: "прежняя загрузка".into() };
    let point = rig.cloud.capture(&machine, &mark).await.expect("снимок").id.to_string();
    rig.client.point(point.as_str()).ready().await.expect("готова");
    let released = rig.releases.lock().unwrap().len();

    (rig.link, rig.fleet) = fleet_of(&rig.cloud, Settings::default());
    rig.at = 0;
    drop(host);
    let _host = rig.host(0).await;
    let why = rig.state(&machine, State::Failed).await;
    assert!(why.contains("перезагрузилась без контроллера"), "{why}");
    assert!(matches!(rig.next().await.what, Some(What::Alarm(alarm)) if alarm.raised));
    rig.status(&machine).await;
    rig.fake.packet(&machine, "after").expect("пакет");
    rig.quiet().await;
    assert_eq!(rig.fake.sent(&machine), ["before"]);
    assert_eq!(rig.releases.lock().unwrap().len(), released);

    rig.fleet.protect(&machine, WORKERS[1]).recv().await.expect("ответ").expect("Protect");
    rig.state(&machine, State::Protected).await;
}

const SECRET: &str = "operator";

type Asker = OperatorClient<Channel>;

/// `Operator` этой защиты на настоящем порту.
async fn operator(rig: &Rig) -> (Asker, JoinSet<()>) {
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).expect("порт");
    let address = incoming.local_addr().expect("адрес");
    let operator = Operator::new(Token::new(SECRET).unwrap(), rig.fleet.clone()).service();
    let mut server = JoinSet::new();
    server.spawn(async move { Server::builder().add_service(operator).serve_with_incoming(incoming).await.unwrap() });
    let client = OperatorClient::connect(format!("http://{address}")).await.expect("соединение");
    (client, server)
}

fn protect(machine: &str, standby: &str) -> Request<ProtectRequest> {
    signed(ProtectRequest { machine: machine.into(), standby: standby.into() }, SECRET)
}

async fn units(operator: &mut Asker) -> UnitsAnswer {
    operator.status(signed(UnitsRequest::default(), SECRET)).await.expect("Status").into_inner()
}

/// Всё, что журнал помнит после `after`.
async fn journal(operator: &mut Asker, run: &str, after: u64) -> Vec<Event> {
    let asked = EventsRequest { after, follow: false, run: run.into() };
    let events = operator.events(signed(asked, SECRET)).await.expect("Events").into_inner();
    events.map(|event| event.expect("событие")).collect().await
}

#[tokio::test]
async fn operator_protects_and_reports_and_the_journal_resumes_from_a_place() {
    let mut rig = rig(Settings::default()).await;
    let machine = rig.machine().await;
    let host = rig.host(0).await;
    let (mut operator, _server) = operator(&rig).await;
    let follow = EventsRequest { follow: true, ..Default::default() };
    let mut live = operator.events(signed(follow, SECRET)).await.expect("Events").into_inner();

    let unit = operator.protect(protect(&machine, WORKERS[1])).await.expect("Protect").into_inner().unit;
    let unit = unit.expect("машина");
    assert_eq!((unit.machine.as_str(), unit.standby.as_str(), unit.term), (machine.as_str(), WORKERS[1], 1));
    assert!(matches!(unit.state(), State::Arming | State::Protected), "{unit:?}");
    rig.state(&machine, State::Protected).await;
    rig.cloud.breaks.store(true, Ordering::SeqCst);
    rig.cloud.refuses.store(true, Ordering::SeqCst);
    rig.cloud.dropped.store(3, Ordering::SeqCst);
    rig.dirty(&host, &machine, "p").await;
    let done = rig.released(&machine).await;

    let status = units(&mut operator).await;
    let [unit] = &status.units[..] else { panic!("{status:?}") };
    assert_eq!((unit.state(), unit.epoch, unit.chain), (State::Protected, done.epoch, 1));
    assert!(!unit.point.is_empty() && unit.alarm.is_empty() && status.now_us > 0);
    let counters = unit.counters.expect("счётчики");
    assert_eq!((counters.epochs, counters.packets_released, counters.points_failed), (2, 1, 1));
    assert_eq!((counters.captures_refused, counters.packets_dropped), (1, 3));
    let worker = status.workers.iter().find(|worker| worker.name == WORKERS[0]).expect("воркер");
    assert!(worker.alive && worker.linked && worker.silent_ms < 300, "{worker:?}");
    // У второго воркера хоста нет: потока нет, молчит с запуска.
    let idle = status.workers.iter().find(|worker| worker.name == WORKERS[1]).expect("второй воркер");
    assert!(!idle.linked && idle.silent_ms > 0, "{idle:?}");
    for (asked, found) in [(machine.as_str(), 1), ("mch-none", 0)] {
        let request = signed(UnitsRequest { unit: asked.into() }, SECRET);
        let answer = operator.status(request).await.expect("Status").into_inner();
        assert_eq!(answer.units.len(), found, "{asked}");
    }

    // Счётчик агента растёт с запуска: прибавляется только прирост.
    rig.cloud.dropped.store(5, Ordering::SeqCst);
    rig.dirty(&host, &machine, "q").await;
    rig.released(&machine).await;
    assert_eq!(units(&mut operator).await.units[0].counters.expect("счётчики").packets_dropped, 5);

    // Повтор — успех; новый резервный воркер должен быть в кластере. Свой воркер годится, но с тревогой.
    operator.protect(protect(&machine, WORKERS[1])).await.expect("повтор");
    let unfit = operator.protect(protect(&machine, "worker-9")).await.expect_err("нет такого");
    assert_eq!(unfit.code(), Code::FailedPrecondition);
    let same = operator.protect(protect(&machine, WORKERS[0])).await.expect("свой воркер").into_inner();
    let same = same.unit.expect("машина");
    assert_eq!(same.standby, WORKERS[0]);
    assert!(same.alarm.contains("только от смерти VMM"), "{same:?}");
    let moved = operator.protect(protect(&machine, WORKERS[1])).await.expect("обратно").into_inner();
    let moved = moved.unit.expect("машина");
    assert_eq!(moved.standby, WORKERS[1]);
    assert!(moved.alarm.is_empty(), "{moved:?}");

    let all = journal(&mut operator, "", 0).await;
    assert_eq!(all.iter().map(|event| event.at).collect::<Vec<_>>(), (1..=all.len() as u64).collect::<Vec<_>>());
    assert!(all.iter().all(|event| event.run == status.run && event.unit == machine));
    assert_eq!(journal(&mut operator, &status.run, 3).await, all[3..]);
    // Место чужого запуска не в счёт.
    assert_eq!(journal(&mut operator, "прошлый", 3).await, all);
    for expected in &all {
        let event = tokio::time::timeout(WITHIN, live.next()).await.expect("вовремя").expect("поток");
        assert_eq!(&event.expect("событие"), expected);
    }
}

#[tokio::test]
async fn operator_refuses_with_a_reason_and_without_its_token() {
    let rig = rig(Settings { arm_within: Duration::from_secs(2), ..Settings::default() }).await;
    let _host = rig.host(0).await;
    let machine = rig.machine().await;
    let (mut operator, _server) = operator(&rig).await;

    let none = operator.protect(protect("mch-none", WORKERS[1])).await.expect_err("нет машины");
    assert_eq!((none.code(), none.message()), (Code::NotFound, "машины mch-none нет"));
    let unfit = operator.protect(protect(&machine, "worker-9")).await.expect_err("нет воркера");
    assert_eq!((unfit.code(), unfit.message()), (Code::FailedPrecondition, "резервного воркера worker-9 нет"));
    assert!(units(&mut operator).await.units.is_empty());
    // Отказ не мешает начать заново.
    operator.protect(protect(&machine, WORKERS[1])).await.expect("Protect");

    for token in ["host", ""] {
        let asked = ProtectRequest { machine: machine.clone(), standby: WORKERS[1].into() };
        let codes = [
            operator.protect(signed(asked, token)).await.map(drop),
            operator.status(signed(UnitsRequest::default(), token)).await.map(drop),
            operator.events(signed(EventsRequest::default(), token)).await.map(drop),
        ];
        assert!(codes.iter().all(|answer| answer.as_ref().is_err_and(|e| e.code() == Code::Unauthenticated)));
    }
    let bare = operator.status(UnitsRequest::default()).await.expect_err("без токена");
    assert_eq!(bare.code(), Code::Unauthenticated);
}

#[tokio::test]
async fn restarted_controller_has_another_run() {
    let mut rig = rig(Settings::default()).await;
    let (mut first, _server) = operator(&rig).await;
    let before = units(&mut first).await.run;
    (rig.link, rig.fleet) = fleet_of(&rig.cloud, Settings::default());
    let (mut second, _server) = operator(&rig).await;
    assert_ne!(units(&mut second).await.run, before);
}

#[tokio::test]
async fn last_standby_wins_even_if_an_earlier_caller_left() {
    let (rig, machine, _host) = guarded().await;
    let (mut operator, _server) = operator(&rig).await;
    *rig.cloud.slow_nodes.lock().unwrap() = Some(Duration::from_millis(600));
    let abandoned =
        tokio::time::timeout(Duration::from_millis(200), operator.protect(protect(&machine, WORKERS[0]))).await;
    assert!(abandoned.is_err());
    let last = operator.protect(protect(&machine, WORKERS[1])).await.expect("второй").into_inner().unit.unwrap();
    assert_eq!(last.standby, WORKERS[1]);
    // Дольше медленного чтения узлов: ранний запрос не должен перебить поздний.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let now = units(&mut operator).await.units.remove(0);
    assert_eq!((now.standby.as_str(), now.alarm.as_str()), (WORKERS[1], ""));
}

#[tokio::test]
async fn protects_during_preparation_are_answered_and_the_last_standby_wins() {
    let mut rig = rig(Settings::default()).await;
    let machine = rig.machine().await;
    let _host = rig.host(0).await;
    rig.fake.set_delays(Delays { guest: Duration::from_millis(500), ..Delays::default() });
    let calls = [WORKERS[1], WORKERS[0], WORKERS[1]].map(|standby| rig.fleet.protect(&machine, standby));
    for mut call in calls {
        assert!(call.recv().await.expect("ответ").is_ok());
    }
    rig.state(&machine, State::Protected).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(rig.fleet.journal().units("")[0].standby, WORKERS[1]);
}

#[tokio::test]
async fn protect_answers_before_the_base_point() {
    let rig = rig(Settings::default()).await;
    let machine = rig.machine().await;
    let _host = rig.host(0).await;
    let (mut operator, _server) = operator(&rig).await;
    rig.fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    let answered = tokio::time::timeout(WITHIN, operator.protect(protect(&machine, WORKERS[1]))).await;
    let unit = answered.expect("ответ не ждёт базовой точки").expect("Protect").into_inner().unit.unwrap();
    assert_eq!(unit.state(), State::Arming);
}

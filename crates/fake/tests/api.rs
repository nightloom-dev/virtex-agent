//! Подделка через настоящий SDK. Задержки, которые тест не должен пережидать, он ставит в час и проматывает часы.

use std::time::Duration;

use lazarus_fake_virtax::{Delays, Fake, NETWORK, Reach, WORKERS};
use virtax::{
    Arrival, Arriving, Block, Client, Conflict, Disk, DiskState, Egress, EnvValue, Error, Machine, MachineId, Missing,
    Net, Phase, Point, PointId, PointState, Size, Unavailable, UsesService,
};
use virtax_control_api::cluster::{EventsRequest, event::What};

const WITHIN: Duration = Duration::from_secs(20);

type Events = tonic::Streaming<virtax_control_api::cluster::Event>;

const HOUR: Duration = Duration::from_secs(3600);

async fn start() -> (Fake, Client) {
    let fake = Fake::start_free().await.expect("свободный адрес");
    let client = connect(&fake).await;
    (fake, client)
}

async fn connect(fake: &Fake) -> Client {
    let api = fake.ip().to_string().parse().expect("адрес API");
    Client::connect(&api, "secret".parse::<virtax::ApiKey>().expect("ключ")).await.expect("клиент")
}

async fn pass(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
}

/// Проматывает час с лишним, не пережидая его.
async fn an_hour_later() {
    pass(HOUR + Duration::from_secs(1)).await;
}

/// Проматывает секунду: всё, чему не назначен час, к этому времени случилось.
async fn a_second_later() {
    pass(Duration::from_secs(1)).await;
}

async fn arrived(arriving: Arriving) -> Machine {
    match tokio::time::timeout(WITHIN, arriving).await.expect("вовремя").expect("машина") {
        Arrival::Arrived(machine) => machine,
        other => panic!("машина не дошла: {other:?}"),
    }
}

async fn disk(client: &Client) -> Disk {
    client.disks().from_image("library/redis:8").wait().await.expect("диск из образа")
}

async fn machine(client: &Client) -> Machine {
    let boot = disk(client).await;
    let net = Net::new("net0", NETWORK);
    arrived(client.machines().create_oci(&boot.id, Size::default()).net(net).label("app", "redis").wait()).await
}

fn boot_disk(machine: &Machine) -> virtax::DiskId {
    let boot = machine.shape.devices.iter().find_map(|device| match device {
        virtax::Device::Block(block) => Some(block.disk.clone()),
        virtax::Device::Net(_) => None,
    });
    boot.expect("загрузочный диск")
}

fn address(machine: &Machine) -> String {
    machine.shape.nets().next().and_then(|net| net.address.clone()).expect("у машины есть адрес")
}

/// Машина, которой до запуска ещё час.
async fn unstarted(fake: &Fake, client: &Client) -> Machine {
    let boot = disk(client).await;
    fake.set_delays(Delays { start: HOUR, ..Delays::default() });
    client.machines().create_oci(&boot.id, Size::default()).await.expect("машина")
}

/// Машина и её точка, которой до готовности ещё час.
async fn keeping(fake: &Fake, client: &Client) -> (Machine, Point) {
    let running = machine(client).await;
    fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    let point = client.machine(&running.id).capture().await.expect("снимок");
    (running, point)
}

async fn refused_as_stopped(client: &Client, id: &MachineId) {
    let refused = client.machine(id).capture().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::WrongPhase { phase: Phase::Stopped, .. }))), "{refused:?}");
}

/// Точка, когда она готова или провалена.
async fn settled(client: &Client, point: &PointId) -> Point {
    tokio::time::timeout(WITHIN, client.point(point).ready()).await.expect("вовремя").expect("точка")
}

/// Поток, который ждёт новых событий.
async fn follow(client: &Client, after: Option<u64>) -> Events {
    let request = EventsRequest { after, follow: Some(true), machine: None, node: None };
    client.services().cluster.clone().events(request).await.expect("события").into_inner()
}

/// История событий с места `after`: номер и краткая запись.
async fn events(client: &Client, after: u64, of: Option<&MachineId>) -> Vec<(u64, String)> {
    let machine = of.map(ToString::to_string);
    listed(client, EventsRequest { after: Some(after), follow: Some(false), machine, node: None }).await
}

async fn listed(client: &Client, request: EventsRequest) -> Vec<(u64, String)> {
    let mut stream = client.services().cluster.clone().events(request).await.expect("события").into_inner();
    let mut seen = Vec::new();
    while let Some(event) = stream.message().await.expect("поток событий") {
        let what = match event.what.expect("событие с содержимым") {
            What::MachineCreated(e) => format!("created {}", e.machine),
            What::MachinePhase(e) => format!("phase {}", e.machine),
            What::MachineRemoved(e) => format!("removed {}", e.machine),
            What::PointCaptured(e) => format!("captured {}", e.point),
            What::PointReady(e) => format!("ready {}", e.point),
            What::DiskCreated(e) => format!("disk {}", e.disk),
            What::DiskReady(e) => format!("disk ready {}", e.disk),
            What::PointFailed(e) => format!("failed {}", e.point),
            What::DiskRemoved(e) => format!("disk gone {}", e.disk),
            What::PointRemoved(e) => format!("point gone {}", e.point),
            What::Changed(e) => format!("changed {}", e.id),
            What::MachineCalledOff(e) => format!("called off {}", e.machine),
            What::LeaderElected(_) => "leader".to_owned(),
            What::NodeHealth(e) => format!("node {} {}", e.node, if e.to == 0 { "alive" } else { "dead" }),
            other => panic!("нежданное событие {other:?}"),
        };
        seen.push((event.at, what));
    }
    seen
}

#[tokio::test]
async fn a_machine_comes_back_from_a_point_at_its_old_address() {
    let (fake, client) = start().await;
    let boot = client.disks().from_image("library/redis:8").name("root").label("app", "redis").wait();
    let boot = boot.await.expect("диск из образа");
    let net = Net::new("net0", NETWORK);
    let old =
        arrived(client.machines().create_oci(&boot.id, Size::default()).net(net).label("app", "redis").wait()).await;
    let at = address(&old);
    client.machine(&old.id).add_service(UsesService::new("lazarus-guest")).await.expect("сервис");

    fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    let point = client.machine(&old.id).capture().await.expect("снимок");
    assert_eq!(point.state, PointState::Keeping);
    let frozen = point.disk("boot").expect("диск точки").clone();
    let held = client.disk(&frozen).get().await.expect("диск точки");
    assert_eq!((held.name.as_str(), held.labels.len()), ("", 0), "у диска точки нет ни имени, ни меток");
    let refused = client.disk(&frozen).copy().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NotReady { .. }))), "{refused:?}");
    let refused = client.machines().create_from_point(&point.id, &boot.id).await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NotReady { .. }))), "{refused:?}");

    an_hour_later().await;
    let kept = settled(&client, &point.id).await;
    assert_eq!(kept.state, PointState::Ready);

    let copy = client.disk(&frozen).copy().wait().await.expect("копия диска точки");
    assert_eq!(copy.labels.len(), 0, "копии диска точки метки взять неоткуда");
    let same =
        || client.machines().create_from_point(&point.id, &copy.id).net(Net::new("net0", NETWORK).address(at.clone()));
    // Карту точки надо назвать; это проверяется раньше занятого адреса.
    let refused = client.machines().create_from_point(&point.id, &copy.id).await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::Mismatch { .. }))), "{refused:?}");
    let other =
        client.machines().create_from_point(&point.id, &copy.id).net(Net::new("net1", NETWORK).address(at.clone()));
    let refused = other.await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::Mismatch { .. }))), "{refused:?}");
    // Сеть при старте из точки может быть другой: отказ — про неё, а не про устройства.
    let elsewhere =
        client.machines().create_from_point(&point.id, &copy.id).net(Net::new("net0", "nowhere").address(at.clone()));
    let refused = elsewhere.await;
    assert!(matches!(refused, Err(Error::Missing(Missing::NoSuchNetwork { .. }))), "{refused:?}");
    let refused = same().await;
    assert!(
        matches!(refused, Err(Error::Conflict(Conflict::AddressTaken { ref address, .. })) if *address == at),
        "{refused:?}"
    );
    let refused = client.machine(&old.id).remove().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::WrongPhase { phase: Phase::Running, .. }))), "{refused:?}");
    arrived(client.machine(&old.id).stop().force().wait()).await;
    client.machine(&old.id).remove().await.expect("удаление");

    let new = arrived(same().on("worker-2").wait()).await;
    assert_eq!(address(&new), at);
    assert_eq!(new.from, None, "запустившаяся из точки больше не из неё");
    assert_eq!(new.on.as_ref().map(ToString::to_string).as_deref(), Some("worker-2"));
    assert_eq!(new.labels, old.labels);
    assert_eq!((new.shape.cpus, new.shape.memory), (old.shape.cpus, old.shape.memory));
    assert_eq!(new.inside.as_ref().map(|inside| inside.services.len()), Some(1));

    let all = events(&client, 0, None).await;
    assert!(all.windows(2).all(|pair| pair[0].0 <= pair[1].0), "{all:?}");
    let told: Vec<&str> = all.iter().map(|(_, what)| what.as_str()).collect();
    let expected = [
        format!("disk {}", boot.id),
        format!("disk ready {}", boot.id),
        format!("created {}", old.id),
        format!("phase {}", old.id),
        format!("disk {frozen}"),
        format!("captured {}", point.id),
        format!("disk ready {frozen}"),
        format!("ready {}", point.id),
        format!("disk {}", copy.id),
        format!("changed {}", old.id),
        format!("phase {}", old.id),
        format!("removed {}", old.id),
        format!("created {}", new.id),
        format!("phase {}", new.id),
    ];
    assert_eq!(told, expected);
    assert_eq!(all[4].0, all[5].0, "снимок и его диск — один коммит");
    assert_eq!(events(&client, all[7].0, None).await, all[8..]);
    assert_eq!(events(&client, 0, Some(&new.id)).await, all[12..]);

    client.point(&point.id).remove().await.expect("удаление точки");
    let removed = events(&client, all[13].0, None).await;
    assert_eq!(
        removed.iter().map(|(_, what)| what.clone()).collect::<Vec<_>>(),
        [format!("disk gone {frozen}"), format!("point gone {}", point.id)]
    );
    assert_eq!(removed[0].0, removed[1].0);
    let own = client.disk(&boot.id).copy().wait().await.expect("копия диска машины");
    assert_eq!((own.name.as_str(), &own.labels), ("", &boot.labels), "метки копии переходят, имя нет");
}

#[tokio::test]
async fn refusals_reach_the_sdk_typed() {
    let (fake, client) = start().await;
    let gone = client.machine("mch-0").get().await;
    assert!(matches!(gone, Err(Error::Missing(Missing::NoSuchMachine { .. }))), "{gone:?}");
    let gone = client.point("pnt-0").ready().await;
    assert!(matches!(gone, Err(Error::Missing(Missing::NoSuchPoint { .. }))), "{gone:?}");
    let gone = client.disk("dsk-0").copy().await;
    assert!(matches!(gone, Err(Error::Missing(Missing::NoSuchDisk { .. }))), "{gone:?}");
    let not_built = client.disk("dsk-0").grow(virtax::Bytes::gib(2)).await;
    assert!(matches!(not_built, Err(Error::Unavailable(Unavailable::NotInApi))), "{not_built:?}");

    let running = machine(&client).await;
    let boot = running.shape.devices.first().map(|device| match device {
        virtax::Device::Block(block) => block.disk.clone(),
        virtax::Device::Net(_) => panic!("первым идёт загрузочный блок"),
    });
    let boot = boot.expect("загрузочный диск");
    let refused = client.disk(&boot).remove().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::DiskInUse { .. }))), "{refused:?}");

    // Машину остановили раньше, чем точка записана: точка провалена.
    fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    let point = client.machine(&running.id).capture().await.expect("снимок");
    let frozen = point.disk("boot").expect("диск точки").clone();
    let held = client.disk(&frozen).remove().await;
    assert!(matches!(held, Err(Error::Conflict(Conflict::DiskHeld { .. }))), "{held:?}");
    arrived(client.machine(&running.id).stop().wait()).await;
    let failed = settled(&client, &point.id).await;
    assert!(matches!(failed.state, PointState::Failed { .. }), "{failed:?}");
    // Срок готовности прошёл: проваленная точка такой и остаётся.
    an_hour_later().await;
    let still = client.point(&point.id).get().await.expect("точка");
    assert!(matches!(still.state, PointState::Failed { .. }), "{still:?}");
    let told = events(&client, 0, Some(&running.id)).await;
    let of_point: Vec<&str> =
        told.iter().map(|(_, what)| what.as_str()).filter(|w| w.ends_with(&point.id.to_string())).collect();
    assert_eq!(of_point, [format!("captured {}", point.id), format!("failed {}", point.id)]);
    let refused = client.disk(&frozen).copy().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NeverReady { .. }))), "{refused:?}");
    refused_as_stopped(&client, &running.id).await;

    client.point(&point.id).remove().await.expect("удаление точки");
    let gone = client.disk(&frozen).get().await;
    assert!(matches!(gone, Err(Error::Missing(Missing::NoSuchDisk { .. }))), "{gone:?}");
}

#[tokio::test]
async fn the_rest_of_the_calls_answer() {
    let (_fake, client) = start().await;
    let made = machine(&client).await;
    let second = client.disks().create(virtax::Bytes::gib(1)).wait().await.expect("пустой диск");
    let block =
        client.machines().create_oci(&disk(&client).await.id, Size::default()).block(Block::new("data", &second.id));
    let other = arrived(block.wait()).await;

    let found = client.machines().list().phase(Phase::Running).await.expect("список");
    assert_eq!(found.len(), 2);
    let updated = client.machine(&made.id).update().label("role", "primary").await.expect("метки");
    assert_eq!(updated.labels.keys().collect::<Vec<_>>(), ["role"]);
    let closed = client.machine(&made.id).egress("net0", Egress::Nothing).await.expect("egress");
    assert_eq!(closed.shape.nets().next().map(|net| &net.egress), Some(&Egress::Nothing));
    let served = client.machine(&made.id).add_service(UsesService::new("lazarus-guest")).await.expect("сервис");
    assert_eq!(served.inside.map(|inside| inside.services.len()), Some(1));

    let point = client.machine(&other.id).capture().name("base").await.expect("снимок");
    let point = settled(&client, &point.id).await;
    assert_eq!((point.state.clone(), point.disks.len()), (PointState::Ready, 2));
    let listed = client.points().list().of(&other.id).await.expect("точки машины");
    assert_eq!(listed.len(), 1);
    let pinned = client.point(&point.id).pin().on("worker-2").await.expect("pin").pinned.expect("закреплена");
    assert_eq!(pinned.to.map(|to| to.len()), Some(1));
    let pinned = client.point(&point.id).pin().await.expect("pin на все").pinned.expect("закреплена");
    assert_eq!((pinned.to, pinned.on.len()), (None, 2));
    let refused = client.point(&point.id).pin().on("worker-9").await;
    assert!(matches!(refused, Err(Error::Missing(Missing::NoSuchNode { .. }))), "{refused:?}");
    let refused = client.point(&point.id).pin().on("control-1").await;
    assert!(matches!(refused, Err(Error::Invalid(virtax::Invalid::NotWorker { .. }))), "{refused:?}");
    assert!(client.point(&point.id).unpin().await.expect("unpin").pinned.is_none());

    let nodes = client.nodes().await.expect("узлы");
    assert_eq!((nodes.controls.len(), nodes.members.len()), (1, 2));
}

/// Следующее событие потока вовремя.
async fn told(stream: &mut Events) -> What {
    let event = tokio::time::timeout(WITHIN, stream.message()).await.expect("вовремя").expect("поток");
    event.expect("поток открыт").what.expect("событие с содержимым")
}

#[tokio::test]
async fn an_open_stream_hears_of_what_happens_next() {
    let (_fake, client) = start().await;
    let before = disk(&client).await;
    let mut stream = follow(&client, None).await;
    let after = disk(&client).await;
    let first = told(&mut stream).await;
    assert!(matches!(&first, What::DiskCreated(e) if e.disk == after.id.to_string()), "{first:?} после {before:?}");
}

#[tokio::test]
async fn create_answers_before_the_machine_runs() {
    let (fake, client) = start().await;
    let made = unstarted(&fake, &client).await;
    assert_eq!(made.phase, Phase::Stopped);
    a_second_later().await;
    assert_eq!(client.machine(&made.id).get().await.expect("машина").phase, Phase::Stopped);
    refused_as_stopped(&client, &made.id).await;
    an_hour_later().await;
    assert_eq!(client.machine(&made.id).get().await.expect("машина").phase, Phase::Running);
}

#[tokio::test]
async fn a_disk_is_not_ready_when_the_call_answers() {
    let (fake, client) = start().await;
    fake.set_delays(Delays { image: HOUR, ..Delays::default() });
    let image = client.disks().from_image("library/redis:8").await.expect("диск из образа");
    a_second_later().await;
    let early = client.disk(&image.id).get().await.expect("диск");
    assert_eq!((early.size, early.says), (virtax::Bytes::new(0), None));
    let refused = client.machines().create_oci(&image.id, Size::default()).command(["/bin/true"]).await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NotReady { .. }))), "{refused:?}");
    // Догадка подделки: без своей команды отказ про то, что запускать нечего.
    let refused = client.machines().create_oci(&image.id, Size::default()).await;
    assert!(matches!(refused, Err(Error::Invalid(virtax::Invalid::NothingToRun { .. }))), "{refused:?}");
    an_hour_later().await;
    let ready = client.disk(&image.id).get().await.expect("диск");
    assert_eq!((ready.state, ready.size), (DiskState::Ready, virtax::Bytes::gib(10)));
    assert!(ready.says.is_some(), "слова образа приходят с готовностью");

    fake.set_delays(Delays { empty: HOUR, ..Delays::default() });
    let empty = client.disks().create(virtax::Bytes::gib(1)).await.expect("пустой диск");
    a_second_later().await;
    let data = Block::new("data", &empty.id);
    let another = client.disks().from_image("library/redis:8").wait().await.expect("диск из образа");
    let refused = client.machines().create_oci(&another.id, Size::default()).block(data).await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NotReady { .. }))), "{refused:?}");
    an_hour_later().await;
    assert_eq!(client.disk(&empty.id).get().await.expect("диск").state, DiskState::Ready);
}

#[tokio::test]
async fn a_copy_of_a_ready_disk_is_ready_in_the_answer() {
    let (_fake, client) = start().await;
    let source = disk(&client).await;
    let before = events(&client, 0, None).await.last().expect("события были").0;

    let copy = client.disk(&source.id).copy().await.expect("копия");
    assert_eq!((copy.state.clone(), &copy.says, copy.size), (DiskState::Ready, &source.says, source.size));
    let waited = client.disk(&source.id).copy().wait().await.expect("копия с ожиданием");
    assert_eq!(waited.state, DiskState::Ready);
    client.machines().create_oci(&copy.id, Size::default()).await.expect("машина на копии сразу");

    a_second_later().await;
    let told = events(&client, before, None).await;
    let of_disks: Vec<&str> = told.iter().map(|(_, what)| what.as_str()).filter(|w| w.starts_with("disk")).collect();
    assert_eq!(of_disks, [format!("disk {}", copy.id), format!("disk {}", waited.id)]);
}

/// Копия, которой до готовности ещё час.
async fn slow_copy(fake: &Fake, client: &Client) -> Disk {
    let source = disk(client).await;
    fake.set_delays(Delays { copy: HOUR, ..Delays::default() });
    client.disk(&source.id).copy().await.expect("копия")
}

#[tokio::test]
async fn a_delayed_copy_becomes_ready_later() {
    let (fake, client) = start().await;
    let copy = slow_copy(&fake, &client).await;
    assert!(matches!(copy.state, DiskState::Making { .. }), "{copy:?}");
    let refused = client.machines().create_oci(&copy.id, Size::default()).await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NotReady { .. }))), "{refused:?}");
    an_hour_later().await;
    let ready = client.disk(&copy.id).ready().await.expect("готова");
    assert_eq!(ready.state, DiskState::Ready);
    assert!(fake.fail_disk(copy.id.as_ref(), "поздно").is_err(), "готовый не проваливается");
}

#[tokio::test]
async fn a_failed_copy_never_becomes_ready() {
    let (fake, client) = start().await;
    let copy = slow_copy(&fake, &client).await;
    let before = events(&client, 0, None).await.last().expect("события были").0;

    fake.fail_disk(copy.id.as_ref(), "пул не записал").expect("отказ");
    an_hour_later().await;
    let told = events(&client, before, None).await;
    assert!(told.iter().all(|(_, what)| !what.starts_with("disk")), "{told:?}");
    let failed = client.disk(&copy.id).get().await.expect("диск");
    assert_eq!(failed.state, DiskState::Failed { why: "пул не записал".into() });
    let waited = client.disk(&copy.id).ready().await.expect("ответ, а не ожидание без конца");
    assert_eq!(waited.state, failed.state);
    let refused = client.machines().create_oci(&copy.id, Size::default()).await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NeverReady { .. }))), "{refused:?}");
    client.disk(&copy.id).remove().await.expect("удаление");
    assert!(fake.fail_disk(copy.id.as_ref(), "нет его").is_err());
}

#[tokio::test]
async fn a_stopped_machine_is_on_no_worker() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    fake.set_delays(Delays { stop: HOUR, ..Delays::default() });
    client.machine(&running.id).stop().await.expect("остановка");
    let stopping = client.machine(&running.id).get().await.expect("машина");
    assert_eq!(stopping.on, running.on, "пока машина не остановилась, воркер у неё есть");
    assert!(stopping.on.is_some());
    an_hour_later().await;
    assert_eq!(client.machine(&running.id).get().await.expect("машина").on, None);
    let listed = client.machines().list().await.expect("список");
    assert_eq!(listed.first().map(|m| m.on.clone()), Some(None));

    // Не успевшая запуститься останавливается сразу.
    let made = unstarted(&fake, &client).await;
    assert!(made.on.is_some());
    client.machine(&made.id).stop().await.expect("остановка");
    assert_eq!(client.machine(&made.id).get().await.expect("машина").on, None);
}

#[tokio::test]
async fn a_point_tells_what_is_inside_the_machine() {
    let (_fake, client) = start().await;
    let boot = disk(&client).await;
    let making = client.machines().create_oci(&boot.id, Size::default()).command(["/main.sh"]).env("ROLE", "primary");
    let running = arrived(making.wait()).await;
    client.machine(&running.id).add_service(UsesService::new("lazarus-guest")).await.expect("сервис");
    let inside = client.machine(&running.id).get().await.expect("машина").inside.expect("внутри");
    assert_eq!(inside.services.len(), 1);
    // Названное при `Create` вместе с тем, что не названо и взято из образа.
    assert_eq!(
        (inside.run.command.as_slice(), inside.run.args.as_slice()),
        (&["/main.sh".into()][..], &["redis".into()][..])
    );
    assert_eq!(inside.run.workdir.as_deref(), Some("/"));
    let env = &inside.environment.env;
    assert_eq!(env.get("ROLE"), Some(&EnvValue::Text("primary".into())));
    let path = "/usr/local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
    assert_eq!(env.get("PATH"), Some(&EnvValue::Text(path.into())));

    let captured = client.machine(&running.id).capture().await.expect("снимок");
    assert_eq!(captured.inside.as_ref(), Some(&inside));
    assert_eq!(settled(&client, &captured.id).await.inside.as_ref(), Some(&inside));
    let got = client.point(&captured.id).get().await.expect("точка");
    assert_eq!(got.inside.as_ref(), Some(&inside));
    let listed = client.points().list().await.expect("точки");
    assert_eq!(listed.first().and_then(|point| point.inside.as_ref()), Some(&inside));
}

#[tokio::test]
async fn a_machine_runs_on_until_the_stop_gets_through() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    let early = client.machine(&running.id).capture().await.expect("снимок");
    fake.set_delays(Delays { stop: HOUR * 2, ready: HOUR * 3, ..Delays::default() });
    client.machine(&running.id).stop().force().await.expect("остановка");
    a_second_later().await;
    let refused = client.machine(&running.id).remove().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::WrongPhase { phase: Phase::Running, .. }))), "{refused:?}");
    // Сам вызов точку не проваливает, и снимок во время остановки принимается.
    assert_eq!(client.point(&early.id).get().await.expect("точка").state, PointState::Keeping);
    let late = client.machine(&running.id).capture().await.expect("снимок");

    // Успевшая стать готовой до остановки — готова, и событие о ней приходит.
    an_hour_later().await;
    assert_eq!(client.point(&early.id).get().await.expect("точка").state, PointState::Ready);
    let told = events(&client, 0, None).await;
    assert!(told.iter().any(|(_, what)| *what == format!("ready {}", early.id)), "{told:?}");
    assert_eq!(client.machine(&running.id).get().await.expect("машина").phase, Phase::Running);

    an_hour_later().await;
    let failed = client.point(&late.id).get().await.expect("точка");
    assert!(matches!(failed.state, PointState::Failed { .. }), "{failed:?}");
    client.machine(&running.id).remove().await.expect("удаление");
}

#[tokio::test]
async fn a_machine_stopped_before_it_started_never_runs() {
    let (fake, client) = start().await;
    let made = unstarted(&fake, &client).await;
    client.machine(&made.id).stop().await.expect("остановка");
    an_hour_later().await;
    assert_eq!(client.machine(&made.id).get().await.expect("машина").phase, Phase::Stopped);
    let told = events(&client, 0, Some(&made.id)).await;
    let told: Vec<&str> = told.iter().map(|(_, what)| what.as_str()).collect();
    assert_eq!(told, [format!("created {}", made.id), format!("changed {}", made.id)]);
}

#[tokio::test]
async fn capture_answers_before_the_point_is_taken() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    fake.set_delays(Delays { taken: HOUR, ready: HOUR, ..Delays::default() });
    let point = client.machine(&running.id).capture().await.expect("снимок");
    assert_eq!(point.state, PointState::Keeping);
    let told = events(&client, 0, Some(&running.id)).await;
    assert_eq!(told.last().map(|(_, what)| what.clone()), Some(format!("captured {}", point.id)));
    // Снят, но ещё не записан.
    an_hour_later().await;
    assert_eq!(client.point(&point.id).get().await.expect("точка").state, PointState::Keeping);
    an_hour_later().await;
    let kept = settled(&client, &point.id).await;
    assert_eq!(kept.state, PointState::Ready);

    // Остановка между ответом и снимком проваливает точку.
    let lost = client.machine(&running.id).capture().await.expect("снимок");
    client.machine(&running.id).stop().await.expect("остановка");
    let failed = settled(&client, &lost.id).await;
    assert!(matches!(failed.state, PointState::Failed { .. }), "{failed:?}");
}

#[test]
fn no_delay_is_zero_by_default() {
    let Delays { taken, ready, empty, image, copy, stop, start, guest, dead, merge } = Delays::default();
    // Копия на virtax готова уже в ответе.
    assert!(copy.is_zero());
    for delay in [taken, ready, empty, image, stop, start, guest, dead, merge] {
        assert!(!delay.is_zero() && delay < Duration::from_secs(1), "{delay:?}");
    }
}

#[tokio::test]
async fn a_cut_client_goes_on_after_the_last_event_it_saw() {
    let (fake, client) = start().await;
    let (_, point) = keeping(&fake, &client).await;
    let mut seen = events(&client, 0, None).await;
    let last = seen.last().expect("события были").0;
    let mut stream = follow(&client, Some(last)).await;

    fake.cut();
    let cut = tokio::time::timeout(WITHIN, stream.message()).await.expect("вовремя");
    assert!(cut.is_err(), "{cut:?}");
    // Точка дозрела, пока клиент был без связи.
    an_hour_later().await;

    seen.extend(events(&client, last, None).await);
    assert_eq!(seen.last().map(|(_, what)| what.clone()), Some(format!("ready {}", point.id)));
    // Свежий клиент читает тот же мир с начала: ничего не потеряно и не повторено.
    assert_eq!(seen, events(&connect(&fake).await, 0, None).await);
}

#[tokio::test]
async fn a_missing_command_is_refused_before_an_unready_disk() {
    let (fake, client) = start().await;
    let empty = client.disks().create(virtax::Bytes::gib(1)).wait().await.expect("пустой диск");
    let first = client.machines().create_oci(&empty.id, Size::default()).command(["/bin/true"]);
    let first = arrived(first.wait()).await;
    fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    let point = client.machine(&first.id).capture().await.expect("снимок");
    let frozen = point.disk("boot").expect("диск точки").clone();
    let refused = client.machines().create_oci(&frozen, Size::default()).await;
    assert!(matches!(refused, Err(Error::Invalid(virtax::Invalid::NothingToRun { .. }))), "{refused:?}");
}

#[tokio::test]
async fn a_stopped_fake_cuts_its_clients_off_and_frees_the_address() {
    let (fake, client) = start().await;
    let ip = fake.ip();
    let old = disk(&client).await;
    let (_, point) = keeping(&fake, &client).await;
    let mut stream = follow(&client, None).await;
    let waiter = client.clone();
    let waiting = tokio::spawn(async move { waiter.point(&point.id).ready().await });

    tokio::time::timeout(WITHIN, fake.stop()).await.expect("соединения закрылись");
    let cut = tokio::time::timeout(WITHIN, stream.message()).await.expect("вовремя");
    assert!(cut.is_err(), "{cut:?}");
    let answer = tokio::time::timeout(WITHIN, waiting).await.expect("вовремя").expect("задача");
    assert!(answer.is_err(), "{answer:?}");

    // Тот же клиент находит новую подделку на прежнем адресе, а мир в ней пустой.
    let new = Fake::start(ip).await.expect("адрес свободен");
    let gone = tokio::time::timeout(WITHIN, client.disk(&old.id).get()).await.expect("вовремя");
    assert!(matches!(gone, Err(Error::Missing(Missing::NoSuchDisk { .. }))), "{gone:?}");

    // Уронить ручку — тот же сигнал.
    let mut stream = follow(&client, None).await;
    drop(new);
    let cut = tokio::time::timeout(WITHIN, stream.message()).await.expect("вовремя");
    assert!(cut.is_err(), "{cut:?}");
}

#[tokio::test]
async fn fakes_side_by_side_get_their_own_addresses() {
    let (first, one) = start().await;
    let (second, other) = start().await;
    assert_ne!(first.ip(), second.ip());
    let made = disk(&one).await;
    let unknown = other.disk(&made.id).get().await;
    assert!(matches!(unknown, Err(Error::Missing(Missing::NoSuchDisk { .. }))), "{unknown:?}");
}

async fn capture(client: &Client, of: &MachineId) -> PointId {
    client.machine(of).capture().await.expect("снимок").id
}

/// Точка дозрела или нет через секунду после снимка.
async fn captured(client: &Client, of: &MachineId) -> (PointId, PointState) {
    let id = capture(client, of).await;
    a_second_later().await;
    let state = client.point(&id).get().await.expect("точка").state;
    (id, state)
}

async fn health(client: &Client) -> Vec<virtax::Health> {
    let members = client.nodes().await.expect("узлы").members.into_iter();
    members
        .map(|member| match member {
            virtax::Member::Worker(worker) => worker.health,
            other => panic!("не воркер: {other:?}"),
        })
        .collect()
}

async fn port(client: &Client, to: &MachineId) -> virtax::PublicPort {
    let to = virtax::Target::new(to.clone(), "net0", 6379);
    client.ports().allocate("public", virtax::PortProtocol::Tcp).to(to).await.expect("порт")
}

/// Машина из точки на другом воркере с тем же адресом.
async fn restored(client: &Client, point: &PointId, address: &str) -> Machine {
    let frozen = client.point(point).get().await.expect("точка").disk("boot").expect("диск точки").clone();
    let copy = client.disk(&frozen).copy().await.expect("копия");
    let net = Net::new("net0", NETWORK).address(address);
    arrived(client.machines().create_from_point(point, &copy.id).net(net).on("worker-2").wait()).await
}

#[tokio::test]
async fn a_dead_workers_machine_is_replaced_at_its_address() {
    let (fake, client) = start().await;
    let old = machine(&client).await;
    let (kept, state) = captured(&client, &old.id).await;
    assert_eq!(state, PointState::Ready);
    let public = port(&client, &old.id).await;
    let at = public.id.to_string();

    fake.set_delays(Delays { dead: HOUR, ..Delays::default() });
    fake.kill_worker("worker-1");
    assert!(!fake.alive(old.id.as_ref()));
    // Пока воркер не объявлен мёртвым, узел управления ничего не знает.
    let unrecorded = capture(&client, &old.id).await;
    a_second_later().await;
    assert_eq!(client.point(&unrecorded).get().await.expect("точка").state, PointState::Keeping);
    let refused = client.machine(&old.id).remove().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::WrongPhase { phase: Phase::Running, .. }))), "{refused:?}");
    assert_eq!(health(&client).await, [virtax::Health::Alive; 2]);
    let before = events(&client, 0, None).await.last().expect("события были").0;

    an_hour_later().await;
    assert_eq!(health(&client).await, [virtax::Health::Dead, virtax::Health::Alive]);
    client.machine(&old.id).stop().force().await.expect("остановка");
    a_second_later().await;
    let stopping = client.machine(&old.id).get().await.expect("машина");
    assert_eq!((stopping.phase, stopping.on.as_ref()), (Phase::Running, old.on.as_ref()));
    client.machine(&old.id).remove().await.expect("удаление");
    assert_eq!(client.point(&kept).get().await.expect("точка").state, PointState::Ready);
    assert!(matches!(settled(&client, &unrecorded).await.state, PointState::Failed { .. }));
    let empty = client.port(at.as_str()).get().await.expect("порт остаётся");
    assert_eq!((empty.address.as_str(), empty.port, empty.to), (public.address.as_str(), public.port, None));
    let new = restored(&client, &kept, &address(&old)).await;
    client.port(at.as_str()).point(Some(virtax::Target::new(new.id.clone(), "net0", 6379))).await.expect("цель");

    let reach = [old.id.to_string(), new.id.to_string()].map(Reach::Machine);
    assert_eq!(fake.reached(&at), [reach[0].clone(), Reach::Silent, Reach::Refused, reach[1].clone()]);
    let told = events(&client, before, None).await;
    let named: Vec<&str> = told.iter().map(|(_, what)| what.as_str()).collect();
    let order = [
        "node worker-1 dead".to_owned(),
        format!("changed {}", old.id),
        format!("removed {}", old.id),
        format!("changed {at}"),
    ];
    assert_eq!(named.get(..4), Some(&order.each_ref().map(String::as_str)[..]));
    assert_eq!(told[2].0, told[3].0, "удаление машины и порт без цели — один коммит");
    let rest = &named[4..];
    let tail = [format!("created {}", new.id), format!("phase {}", new.id), format!("changed {at}")];
    let from_created = rest.iter().position(|w| w.starts_with("created")).expect("создание");
    assert_eq!(rest[from_created..], tail);
}

#[tokio::test]
async fn a_cut_off_worker_keeps_the_removed_machine_until_it_returns() {
    let (fake, client) = start().await;
    let old = machine(&client).await;
    let id = old.id.to_string();
    fake.packet(&id, "до обрыва").expect("пакет");

    fake.isolate_worker("worker-1");
    a_second_later().await;
    client.machine(&old.id).remove().await.expect("на мёртвом проходит и без Stop");
    assert!(fake.alive(&id), "удалённая машина идёт дальше на отрезанном воркере");
    assert_eq!(fake.sent(&id), ["до обрыва"]);
    fake.return_worker("worker-1");
    assert!(!fake.alive(&id));
    assert_eq!(health(&client).await, [virtax::Health::Alive; 2]);
    let told = events(&client, 0, None).await;
    assert_eq!(told.last().map(|(_, what)| what.as_str()), Some("node worker-1 alive"));
    let asked = EventsRequest { after: Some(0), follow: Some(false), machine: None, node: Some("worker-1".to_owned()) };
    let of_node: Vec<String> = listed(&client, asked).await.into_iter().map(|(_, what)| what).collect();
    assert_eq!(of_node, ["node worker-1 dead", "node worker-1 alive"]);
}

#[tokio::test]
async fn nothing_leaves_a_cut_off_worker_and_it_goes_on_afterwards() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    let id = running.id.to_string();
    let public = port(&client, &running.id).await.id.to_string();
    fake.set_delays(Delays { dead: HOUR, ..Delays::default() });

    fake.isolate_worker("worker-1");
    fake.packet(&id, "в обрыве").expect("процесс жив");
    let (point, state) = captured(&client, &running.id).await;
    assert_eq!(state, PointState::Keeping);
    assert!(fake.sent(&id).is_empty());
    assert_eq!(fake.reach(&public), Some(Reach::Silent));
    fake.return_worker("worker-1");
    assert_eq!(settled(&client, &point).await.state, PointState::Ready);
    assert_eq!(fake.written(&id), ["в обрыве"]);
    assert_eq!(fake.reach(&public), Some(Reach::Machine(id)));
}

#[tokio::test]
async fn a_worker_that_reboots_before_dead_after_starts_its_machine_again() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    let id = running.id.to_string();
    fake.packet(&id, "в памяти").expect("пакет");
    fake.set_delays(Delays { dead: HOUR, ready: HOUR, ..Delays::default() });
    let point = capture(&client, &running.id).await;
    let before = events(&client, 0, None).await.last().expect("события были").0;

    fake.kill_worker("worker-1");
    fake.return_worker("worker-1");
    an_hour_later().await;

    let again = client.machine(&running.id).get().await.expect("машина");
    assert_eq!(
        (again.phase, again.on.as_ref(), address(&again)),
        (Phase::Running, running.on.as_ref(), address(&running))
    );
    assert!(fake.alive(&id) && fake.written(&id).is_empty(), "память пуста");
    assert!(matches!(settled(&client, &point).await.state, PointState::Failed { .. }));
    let told = events(&client, before, None).await;
    assert_eq!(told.into_iter().map(|(_, what)| what).collect::<Vec<_>>(), [format!("failed {point}")]);
}

#[tokio::test]
async fn a_machine_whose_vmm_died_stays_stopped() {
    let (fake, client) = start().await;
    let boot = client.disks().from_image("library/redis:8").name("root").wait().await.expect("диск из образа");
    let net = Net::new("net0", NETWORK);
    let running = arrived(client.machines().create_oci(&boot.id, Size::default()).net(net).wait()).await;
    let public = port(&client, &running.id).await.id.to_string();
    let before = events(&client, 0, None).await.last().expect("события были").0;

    fake.kill_vmm(running.id.as_ref()).expect("убит");
    an_hour_later().await;

    let dead = client.machine(&running.id).get().await.expect("машина");
    assert_eq!((dead.phase, dead.wanted, dead.on), (Phase::Stopped, Phase::Stopped, None));
    assert!(!fake.alive(running.id.as_ref()));
    let told = events(&client, before, None).await;
    assert_eq!(told.into_iter().map(|(_, what)| what).collect::<Vec<_>>(), [format!("phase {}", running.id)]);
    refused_as_stopped(&client, &running.id).await;
    assert_eq!(fake.reach(&public), Some(Reach::Silent));
    assert!(fake.kill_vmm(running.id.as_ref()).is_err());

    // Удаляется сразу, без Stop; диск остаётся со своим именем.
    let removed = client.machine(&running.id).remove().await.expect("удаление");
    let left = client.disk(removed.left.first().expect("диск машины")).get().await.expect("диск");
    assert_eq!(left.name, "root");
}

#[tokio::test]
async fn a_stopped_pool_keeps_no_point_and_one_call_is_refused() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    fake.stop_pool();
    let (point, state) = captured(&client, &running.id).await;
    assert_eq!(state, PointState::Keeping);
    fake.start_pool();
    assert_eq!(settled(&client, &point).await.state, PointState::Ready);

    fake.refuse_next();
    let refused = client.machine(&running.id).capture().await;
    assert!(matches!(refused, Err(Error::Transport(_))), "{refused:?}");
    assert_eq!(client.points().list().await.expect("точки").len(), 1, "отклонённый вызов ничего не сделал");
    capture(&client, &running.id).await;
}

#[tokio::test]
async fn the_sixty_fourth_layer_waits_until_the_layers_merge() {
    let (_fake, client) = start().await;
    let running = machine(&client).await;
    let mut points = Vec::new();
    for _ in 1..64 {
        let point = capture(&client, &running.id).await;
        assert_eq!(settled(&client, &point).await.state, PointState::Ready);
        points.push(point);
    }
    assert_eq!(waiting(&client, &running.id).await, None);
    let before = events(&client, 0, None).await.last().expect("события были").0;
    let (stuck, state) = captured(&client, &running.id).await;
    assert_eq!(state, PointState::Keeping);
    let said = |point: &PointId| {
        Some(format!(
            "its capture as point {point} has not gone through yet, and is tried again: its memory on this worker has \
             64 layers, as many as a region may have, and cannot be frozen once more"
        ))
    };
    assert_eq!(waiting(&client, &running.id).await, said(&stuck));
    let told = events(&client, before, Some(&running.id)).await;
    assert_eq!(told.last().map(|(_, what)| what.clone()), Some(format!("changed {}", running.id)));
    let last = points.pop().expect("точки были");
    // Машина из точки стоит на её слоях: ей тоже некуда.
    let heir = restored(&client, &last, "10.232.0.200").await;
    assert_eq!(captured(&client, &heir.id).await.1, PointState::Keeping);
    for point in &points {
        client.point(point).remove().await.expect("удаление");
    }
    an_hour_later().await;
    assert_eq!(client.point(&stuck).get().await.expect("точка").state, PointState::Keeping);
    let (second, state) = captured(&client, &running.id).await;
    assert_eq!(state, PointState::Keeping, "последняя готовая держит цепочку");
    assert_eq!(waiting(&client, &running.id).await, said(&second));
    // Удалённая упёршаяся точка из `waiting` уходит, оставшаяся названа.
    client.point(&second).remove().await.expect("удаление");
    assert_eq!(waiting(&client, &running.id).await, said(&stuck));

    // Удалили все — слои слились, та же точка стала готовой, и причины больше нет.
    client.point(&last).remove().await.expect("удаление");
    assert_eq!(settled(&client, &stuck).await.state, PointState::Ready);
    assert_eq!(waiting(&client, &running.id).await, None);
    // Слитое и дозревшая точка занимают по слою: проходят ещё 61 снимок.
    for _ in 0..61 {
        let point = capture(&client, &running.id).await;
        assert_eq!(settled(&client, &point).await.state, PointState::Ready);
    }
    let (stuck, state) = captured(&client, &running.id).await;
    assert_eq!(state, PointState::Keeping);
    client.point(&stuck).remove().await.expect("удаление");
    assert_eq!(waiting(&client, &running.id).await, None);
}

#[tokio::test]
async fn the_layer_limit_does_not_talk_over_a_stranded_machine() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    let oldest = capture(&client, &running.id).await;
    settled(&client, &oldest).await;
    for _ in 2..64 {
        let point = capture(&client, &running.id).await;
        settled(&client, &point).await;
    }
    assert_eq!(captured(&client, &running.id).await.1, PointState::Keeping);
    fake.kill_worker("worker-1");
    fake.strand(running.id.as_ref()).expect("застрянет");
    fake.return_worker("worker-1");
    let why = waiting(&client, &running.id).await.expect("почему не запускается");
    assert!(why.contains("is not whole in the pool"), "{why}");

    client.point(&oldest).remove().await.expect("удаление");
    assert_eq!(waiting(&client, &running.id).await, Some(why));
}

#[tokio::test]
async fn layers_above_a_live_point_merge_and_capture_waits() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    let mut points = Vec::new();
    for _ in 0..12 {
        let point = capture(&client, &running.id).await;
        settled(&client, &point).await;
        points.push(point);
    }
    fake.set_delays(Delays { merge: HOUR, ..Delays::default() });
    for point in &points[1..] {
        client.point(point).remove().await.expect("удаление");
    }
    let (waiting, state) = captured(&client, &running.id).await;
    assert_eq!(state, PointState::Keeping);
    an_hour_later().await;
    assert_eq!(settled(&client, &waiting).await.state, PointState::Ready);
    // Базовую точку слияние не тронуло: машина из неё поднимается.
    client.machine(&running.id).stop().force().await.expect("остановка");
    a_second_later().await;
    client.machine(&running.id).remove().await.expect("удаление");
    restored(&client, &points[0], &address(&running)).await;
}

#[tokio::test]
async fn a_port_is_allocated_listed_updated_and_pointed() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    let bare = client.ports().allocate("public", virtax::PortProtocol::Tcp).await.expect("порт без цели");
    let at = bare.id.to_string();
    assert_eq!((bare.to.clone(), fake.reach(&at)), (None, Some(Reach::Refused)));
    let same = || client.ports().allocate("public", virtax::PortProtocol::Tcp).port(virtax::Ports::One(bare.port));
    let taken = same().await;
    assert!(matches!(taken, Err(Error::Conflict(Conflict::PortTaken { address: None, .. }))), "{taken:?}");
    let taken = same().address(bare.address.as_str()).await;
    assert!(
        matches!(taken, Err(Error::Conflict(Conflict::PortTaken { address: Some(ref at), .. })) if *at == bare.address),
        "{taken:?}"
    );
    let span = virtax::Ports::Span(bare.port, bare.port);
    let full = client.ports().allocate("public", virtax::PortProtocol::Tcp).port(span).await;
    assert!(matches!(full, Err(Error::Exhausted(virtax::Exhausted::NoFreePort { address: None, .. }))), "{full:?}");
    let closed = client.ports().allocate("public", virtax::PortProtocol::Tcp).from(["192.0.2.0/24"]).await;
    let closed = closed.expect("порт не для всех");
    let got = client.port(closed.id.clone()).get().await.expect("порт");
    assert_eq!(got.from, ["192.0.2.0/24"]);

    let to = virtax::Target::new(running.id.clone(), "net0", 6379);
    client.port(at.as_str()).point(Some(to.clone())).await.expect("цель");
    client.port(at.as_str()).update().label("app", "redis").await.expect("метки");
    let got = client.port(at.as_str()).get().await.expect("порт");
    assert_eq!((got.to.as_ref(), got.labels.get("app").map(String::as_str)), (Some(&to), Some("redis")));
    let listed = client.ports().list().machine(running.id.clone()).await.expect("порты машины");
    assert_eq!(listed, std::slice::from_ref(&got), "чужие порты в список машины не входят");

    let before = events(&client, 0, None).await.len();
    client.port(at.as_str()).point(Some(to)).await.expect("та же цель");
    client.port(at.as_str()).update().label("app", "redis").await.expect("те же метки");
    assert_eq!(events(&client, 0, None).await.len(), before, "без изменений нет и события");

    arrived(client.machine(&running.id).stop().wait()).await;
    assert_eq!(fake.reach(&at), Some(Reach::Silent));
    client.port(at.as_str()).point(None).await.expect("без цели");
    assert_eq!(fake.reach(&at), Some(Reach::Refused));
    let gone = client.port("prt-0").get().await;
    assert!(matches!(gone, Err(Error::Missing(Missing::NoSuchPort { .. }))), "{gone:?}");
    let wrong = virtax::Target::new(running.id.clone(), "net9", 1);
    let refused = client.port(at.as_str()).point(Some(wrong)).await;
    assert!(matches!(refused, Err(Error::Missing(Missing::NoSuchDevice { .. }))), "{refused:?}");
}

#[tokio::test]
async fn a_network_of_its_own_takes_a_machine_and_is_kept_while_it_does() {
    let (_fake, client) = start().await;
    let made = client.networks().create().name("lazarus-parking").label("lazarus", "parking").await.expect("сеть");
    let found = client.networks().list().label("lazarus", "parking").await.expect("список");
    assert_eq!(found, std::slice::from_ref(&made));
    assert_eq!(client.network(made.id.clone()).get().await.expect("сеть"), made);
    let boot = disk(&client).await;
    let net = Net::new("net0", made.id.clone());
    let parked = arrived(client.machines().create_oci(&boot.id, Size::default()).net(net).wait()).await;
    let refused = client.network(made.id.clone()).remove().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NetworkInUse { .. }))), "{refused:?}");
    client.machine(&parked.id).stop().await.expect("остановка");
    a_second_later().await;
    client.machine(&parked.id).remove().await.expect("удаление");
    client.network(made.id.clone()).remove().await.expect("удаление сети");
    let gone = client.network(made.id).get().await;
    assert!(matches!(gone, Err(Error::Missing(Missing::NoSuchNetwork { .. }))), "{gone:?}");
}

#[tokio::test]
async fn every_capture_holds_pool_until_the_disk_is_removed() {
    let (_fake, client) = start().await;
    let used = async || client.pool().await.expect("пул").volumes[0].used;
    let running = machine(&client).await;
    let empty = used().await;
    let first = capture(&client, &running.id).await;
    let second = capture(&client, &running.id).await;
    settled(&client, &second).await;
    let held = used().await;
    assert_ne!(held, empty);
    // Два снимка одного диска — два сегмента.
    assert_eq!(held, virtax::Bytes::mib(128));
    for point in [first, second] {
        client.point(&point).remove().await.expect("удаление");
    }
    assert_eq!(used().await, held, "слои остаются на диске машины");
    let boot = boot_disk(&running);
    client.machine(&running.id).stop().await.expect("остановка");
    a_second_later().await;
    let copy = client.disk(boot).copy().await.expect("копия");
    let removed = client.machine(&running.id).remove().await.expect("удаление");
    for disk in removed.left {
        client.disk(&disk).remove().await.expect("диск");
    }
    assert_eq!(used().await, held, "копия наследует слои");
    client.disk(&copy.id).remove().await.expect("копия");
    assert_eq!(used().await, empty);
}

/// Машина из точки, которой до запуска ещё час.
async fn unstarted_from(fake: &Fake, client: &Client, point: &PointId) -> Machine {
    fake.set_delays(Delays { start: HOUR, dead: HOUR, ..Delays::default() });
    let frozen = client.point(point).get().await.expect("точка").disk("boot").expect("диск точки").clone();
    let copy = client.disk(&frozen).copy().await.expect("копия");
    let net = Net::new("net0", NETWORK);
    client.machines().create_from_point(point, &copy.id).net(net).on("worker-2").await.expect("машина")
}

#[tokio::test]
async fn a_machine_from_a_point_has_its_memory_only_once_started() {
    let (fake, client) = start().await;
    let old = machine(&client).await;
    fake.packet(old.id.as_ref(), "в точке").expect("пакет");
    let (point, state) = captured(&client, &old.id).await;
    assert_eq!(state, PointState::Ready);

    let stopped = unstarted_from(&fake, &client, &point).await;
    assert_eq!(stopped.from.as_ref(), Some(&point));
    assert!(!fake.alive(stopped.id.as_ref()));
    client.machine(&stopped.id).stop().await.expect("остановка");
    let stopped = client.machine(&stopped.id).get().await.expect("машина");
    assert_eq!((stopped.phase, stopped.on), (Phase::Stopped, None));
    assert!(!fake.alive(stopped.id.as_ref()));
    client.machine(&stopped.id).remove().await.expect("удаление");

    // Воркер перезагрузился между Create и запуском: память точки цела.
    let new = unstarted_from(&fake, &client, &point).await;
    fake.kill_worker("worker-2");
    fake.return_worker("worker-2");
    assert_eq!(client.machine(&new.id).get().await.expect("машина").phase, Phase::Running);
    assert_eq!(fake.written(new.id.as_ref()), ["в точке"]);
}

#[tokio::test]
async fn the_timer_of_a_past_failure_does_not_declare_a_worker_dead() {
    let (fake, client) = start().await;
    fake.set_delays(Delays { dead: HOUR, ..Delays::default() });
    fake.kill_worker("worker-1");
    pass(HOUR / 2).await;
    fake.return_worker("worker-1");
    fake.kill_worker("worker-1");
    // Срок первого отказа прошёл, второго — нет.
    pass(HOUR / 2 + Duration::from_secs(1)).await;
    assert_eq!(health(&client).await, [virtax::Health::Alive; 2]);
    pass(HOUR / 2).await;
    assert_eq!(health(&client).await, [virtax::Health::Dead, virtax::Health::Alive]);
}

#[tokio::test]
async fn disks_are_listed_by_label_freshness_and_use() {
    let (_fake, client) = start().await;
    let running = machine(&client).await;
    let (point, _) = captured(&client, &running.id).await;
    let frozen = client.point(&point).get().await.expect("точка").disk("boot").expect("диск точки").clone();
    let copy = client.disk(&frozen).copy().label("lazarus.term", "2").await.expect("копия");

    let found = client.disks().list().label("lazarus.term", "2").await.expect("список");
    assert_eq!(found, std::slice::from_ref(&copy));
    let held = client.disks().list().frozen(true).await.expect("замороженные");
    assert_eq!(held.iter().map(|disk| &disk.id).collect::<Vec<_>>(), [&frozen]);
    let all = client.disks().list().await.expect("все").len();
    let unused = client.disks().list().unused().await.expect("свободные");
    assert_eq!((all, unused.len()), (3, 2));
    assert!(unused.iter().any(|disk| disk.id == copy.id));
}

#[tokio::test]
async fn a_network_with_a_range_gives_out_addresses_that_cannot_be_named() {
    let (_fake, client) = start().await;
    let made = client.networks().create().name("own").range("10.140.0.0/24").await.expect("сеть");
    assert_eq!(client.network(made.id.clone()).get().await.expect("сеть").range.as_deref(), Some("10.140.0.0/24"));
    let create = async |at: Option<&str>| {
        let net = Net::new("net0", made.id.clone());
        let net = match at {
            Some(at) => net.address(at),
            None => net,
        };
        let boot = disk(&client).await;
        client.machines().create_oci(&boot.id, Size::default()).net(net).await
    };
    assert_eq!(address(&create(Some("10.140.0.2")).await.expect("названный адрес")), "10.140.0.2");
    // Сам virtax берёт наименьший свободный, начиная с первого.
    for given in ["10.140.0.0", "10.140.0.1", "10.140.0.3"] {
        assert_eq!(address(&create(None).await.expect("машина")), given);
    }
    for refused in ["10.140.0.0", "10.140.0.1", "10.140.0.255", "10.141.0.7"] {
        let refused = create(Some(refused)).await;
        assert!(matches!(refused, Err(Error::Invalid(virtax::Invalid::NotOfTheNetwork { .. }))), "{refused:?}");
    }

    let tiny = client.networks().create().name("tiny").range("10.141.0.0/30").await.expect("сеть");
    let create = async || {
        let boot = disk(&client).await;
        client.machines().create_oci(&boot.id, Size::default()).net(Net::new("net0", tiny.id.clone())).await
    };
    for given in ["10.141.0.0", "10.141.0.1", "10.141.0.2", "10.141.0.3"] {
        assert_eq!(address(&create().await.expect("машина")), given);
    }
    let full = create().await;
    assert!(
        matches!(&full, Err(Error::Exhausted(virtax::Exhausted::NoAddressFree { block })) if block == "10.141.0.0/30"),
        "{full:?}"
    );
}

#[tokio::test]
async fn an_unplugged_net_frees_its_address_and_hears_nothing() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    let at = port(&client, &running.id).await.id.to_string();
    let missing = client.machine(&running.id).unplug("net9").await;
    assert!(matches!(missing, Err(Error::Missing(Missing::NoSuchDevice { .. }))), "{missing:?}");

    let bare = client.machine(&running.id).unplug("net0").await.expect("карта снята");

    assert_eq!((bare.phase, bare.shape.nets().count()), (Phase::Running, 0));
    assert_eq!(fake.reach(&at), Some(Reach::Silent));
    assert_eq!(address(&machine(&client).await), address(&running));
}

#[tokio::test]
async fn the_pool_tells_what_was_named_for_each_worker() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    client.disk(boot_disk(&running)).copy().await.expect("копия");
    let seen = async || {
        let volume = client.pool().await.expect("пул").volumes.remove(0);
        let by = volume.by.iter().map(|by| (by.node.to_string(), by.handed.get(), by.used.get()));
        (volume.handed.get(), volume.used.get(), by.collect::<Vec<_>>())
    };
    let unnamed = (0, 64 << 20, Vec::new());
    assert_eq!(seen().await, unnamed);

    fake.set_pool(&[(WORKERS[0], 640, 100), (WORKERS[1], 128, 7)]);
    let by = vec![(WORKERS[0].to_owned(), 640, 100), (WORKERS[1].to_owned(), 128, 7)];
    assert_eq!(seen().await, (768, 107, by));

    fake.set_pool(&[]);
    assert_eq!(seen().await, unnamed);
}

#[tokio::test]
async fn a_copy_of_a_disk_in_use_adds_a_layer_to_it() {
    let (_fake, client) = start().await;
    let running = machine(&client).await;
    let boot = boot_disk(&running);
    let used = async || client.pool().await.expect("пул").volumes[0].used;
    let copied_and_removed = async || {
        let copy = client.disk(&boot).copy().await.expect("копия");
        client.disk(&copy.id).remove().await.expect("удаление копии");
    };
    copied_and_removed().await;
    // Копии уже нет: слой держит сам источник.
    assert_eq!(used().await, virtax::Bytes::mib(64));
    copied_and_removed().await;
    assert_eq!(used().await, virtax::Bytes::mib(128));
    client.machine(&running.id).stop().await.expect("остановка");
    a_second_later().await;
    copied_and_removed().await;
    assert_eq!(used().await, virtax::Bytes::mib(128), "копия закрытого диска слоя не добавляет");
}

async fn waiting(client: &Client, id: &MachineId) -> Option<String> {
    client.machine(id).get().await.expect("машина").waiting
}

#[tokio::test]
async fn a_remove_right_after_a_stop_says_where_the_machine_is_going() {
    let (fake, client) = start().await;
    let running = machine(&client).await;
    let refused = client.machine(&running.id).remove().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::WrongPhase { toward: None, .. }))), "{refused:?}");

    fake.set_delays(Delays { stop: HOUR, ..Delays::default() });
    client.machine(&running.id).stop().force().await.expect("остановка");
    let refused = client.machine(&running.id).remove().await;
    assert!(
        matches!(
            refused,
            Err(Error::Conflict(Conflict::WrongPhase { phase: Phase::Running, toward: Some(Phase::Stopped), .. }))
        ),
        "{refused:?}"
    );
    an_hour_later().await;
    client.machine(&running.id).remove().await.expect("повтор проходит");
}

#[tokio::test]
async fn a_point_outlives_its_removed_machine_only_when_told_to() {
    let (fake, client) = start().await;
    let (running, late) = keeping(&fake, &client).await;
    let lost = capture(&client, &running.id).await;
    fake.outlive_machine(late.id.as_ref()).expect("записана");
    arrived(client.machine(&running.id).stop().force().wait()).await;
    client.machine(&running.id).remove().await.expect("удаление");
    assert!(matches!(settled(&client, &lost).await.state, PointState::Failed { .. }), "по умолчанию — провал");
    assert_eq!(client.point(&late.id).get().await.expect("точка").state, PointState::Keeping);

    an_hour_later().await;
    assert_eq!(settled(&client, &late.id).await.state, PointState::Ready);
    client.point(&late.id).remove().await.expect("удаление");
    assert!(fake.outlive_machine(late.id.as_ref()).is_err());
}

#[tokio::test]
async fn a_failed_point_cannot_be_told_to_outlive_its_machine() {
    let (fake, client) = start().await;
    let (running, point) = keeping(&fake, &client).await;
    // Память уже снята, а до готовности ещё далеко.
    a_second_later().await;
    arrived(client.machine(&running.id).stop().force().wait()).await;
    assert!(matches!(settled(&client, &point.id).await.state, PointState::Failed { .. }));
    assert!(fake.outlive_machine(point.id.as_ref()).is_err());
}

#[tokio::test]
async fn a_called_off_start_leaves_the_machine_stopped() {
    let (fake, client) = start().await;
    let made = unstarted(&fake, &client).await;
    fake.call_off_start(made.id.as_ref(), "no room on the worker").expect("отмена");
    assert!(fake.call_off_start(made.id.as_ref(), "again").is_err());
    an_hour_later().await;

    let now = client.machine(&made.id).get().await.expect("машина");
    assert_eq!((now.phase, now.wanted, now.on), (Phase::Stopped, Phase::Stopped, None));
    let off = now.called_off.expect("отмена видна");
    assert_eq!((off.doing, off.why.as_str()), (virtax::Doing::Start, "no room on the worker"));
    let told = events(&client, 0, Some(&made.id)).await;
    let told: Vec<&str> = told.iter().map(|(_, what)| what.as_str()).collect();
    assert_eq!(told, [format!("created {}", made.id), format!("called off {}", made.id)]);
}

#[tokio::test]
async fn a_restarted_control_keeps_the_world_and_forgets_the_events() {
    let (fake, client) = start().await;
    let (running, point) = keeping(&fake, &client).await;
    fake.set_delays(Delays { dead: HOUR, ..Delays::default() });
    fake.isolate_worker("worker-2");
    pass(HOUR / 2).await;
    let seen = events(&client, 0, None).await.last().expect("события были").0;
    let mut old = follow(&client, Some(seen)).await;

    fake.restart_control();
    let cut = tokio::time::timeout(WITHIN, old.message()).await.expect("вовремя");
    assert!(cut.is_err(), "{cut:?}");
    let client = connect(&fake).await;
    let kept = client.machine(&running.id).get().await.expect("машина");
    assert_eq!((kept.phase, address(&kept)), (Phase::Running, address(&running)));
    assert_eq!(client.point(&point.id).get().await.expect("точка").state, PointState::Keeping);
    let history = events(&client, 0, None).await;
    assert_eq!(history.iter().map(|(_, what)| what.as_str()).collect::<Vec<_>>(), ["leader"]);
    assert!(history[0].0 > seen, "номера продолжаются");
    assert_eq!(events(&client, seen, None).await, history, "прежний after принят");

    // Прежний срок молчащего воркера не считается: нужен новый.
    pass(HOUR / 2 + Duration::from_secs(1)).await;
    assert_eq!(health(&client).await, [virtax::Health::Alive; 2]);
    pass(HOUR / 2).await;
    assert_eq!(health(&client).await, [virtax::Health::Alive, virtax::Health::Dead]);
    fake.restart_control();
    let client = connect(&fake).await;
    assert_eq!(health(&client).await, [virtax::Health::Alive; 2], "объявленный мёртвым тоже снова alive");
}

#[tokio::test]
async fn a_change_of_labels_alone_is_an_event() {
    let (_fake, client) = start().await;
    let running = machine(&client).await;
    let before = events(&client, 0, None).await.last().expect("события были").0;
    for _ in 0..2 {
        client.machine(&running.id).update().label("app", "other").await.expect("метки");
    }
    let told = events(&client, before, Some(&running.id)).await;
    let told: Vec<&str> = told.iter().map(|(_, what)| what.as_str()).collect();
    assert_eq!(told, [format!("changed {}", running.id)], "второй вызов ничего не менял");
}

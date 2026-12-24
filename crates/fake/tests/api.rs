//! Подделка через настоящий SDK. Задержки, которые тест не должен пережидать, он ставит в час и проматывает часы.

use std::time::Duration;

use lazarus_fake_virtax::{Delays, Fake, NETWORK};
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
    let request =
        EventsRequest { after: Some(after), follow: Some(false), machine: of.map(ToString::to_string), node: None };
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
    let refused = client.disk(&frozen).copy().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NotReady { .. }))), "{refused:?}");
    let refused = client.machines().create_from_point(&point.id, &boot.id).await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NotReady { .. }))), "{refused:?}");

    an_hour_later().await;
    let kept = settled(&client, &point.id).await;
    assert_eq!(kept.state, PointState::Ready);

    let copy = client.disk(&frozen).copy().wait().await.expect("копия диска точки");
    assert_eq!((copy.name.as_str(), &copy.labels), ("", &boot.labels), "метки копии переходят, имя нет");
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
    assert_eq!(new.from.as_ref(), Some(&point.id));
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
        format!("phase {}", old.id),
        format!("removed {}", old.id),
        format!("created {}", new.id),
        format!("phase {}", new.id),
    ];
    assert_eq!(told, expected);
    assert_eq!(all[4].0, all[5].0, "снимок и его диск — один коммит");
    assert_eq!(events(&client, all[7].0, None).await, all[8..]);
    assert_eq!(events(&client, 0, Some(&new.id)).await, all[11..]);

    client.point(&point.id).remove().await.expect("удаление точки");
    let removed = events(&client, all[12].0, None).await;
    assert_eq!(
        removed.iter().map(|(_, what)| what.clone()).collect::<Vec<_>>(),
        [format!("disk gone {frozen}"), format!("point gone {}", point.id)]
    );
    assert_eq!(removed[0].0, removed[1].0);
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
    let refused = client.machine(&running.id).capture().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::WrongPhase { phase: Phase::Stopped, .. }))), "{refused:?}");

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
    let refused = client.machine(&made.id).capture().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::WrongPhase { phase: Phase::Stopped, .. }))), "{refused:?}");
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
    assert_eq!(told, [format!("created {}", made.id)]);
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
    let Delays { taken, ready, empty, image, stop, start, guest } = Delays::default();
    for delay in [taken, ready, empty, image, stop, start, guest] {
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

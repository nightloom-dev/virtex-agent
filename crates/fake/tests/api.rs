//! Подделка через настоящий SDK. Порт у SDK всегда 7400, поэтому каждому тесту свой адрес из 127.15.0.0/24.

use std::time::Duration;

use lazarus_fake_virtax::{Delays, Fake, NETWORK};
use virtax::{
    Arrival, Block, Client, Conflict, Disk, Egress, Error, Machine, MachineId, Missing, Net, Phase, PointState, Size,
    Unavailable, UsesService,
};
use virtax_control_api::cluster::{EventsRequest, event::What};

const WITHIN: Duration = Duration::from_secs(20);

async fn start(host: u8) -> (Fake, Client) {
    let ip = std::net::IpAddr::from([127, 15, 0, host]);
    let fake = Fake::start(ip).await.expect("порт 7400 свободен");
    let api = ip.to_string().parse().expect("адрес API");
    let client = Client::connect(&api, "secret".parse::<virtax::ApiKey>().expect("ключ")).await.expect("клиент");
    (fake, client)
}

async fn disk(client: &Client) -> Disk {
    client.disks().from_image("library/redis:8").wait().await.expect("диск из образа")
}

async fn machine(client: &Client) -> Machine {
    let boot = disk(client).await;
    let net = Net::new("net0", NETWORK);
    client.machines().create_oci(&boot.id, Size::default()).net(net).label("app", "redis").await.expect("машина")
}

fn address(machine: &Machine) -> String {
    machine.shape.nets().next().and_then(|net| net.address.clone()).expect("у машины есть адрес")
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
    let (fake, client) = start(1).await;
    let boot = client.disks().from_image("library/redis:8").name("root").label("app", "redis").wait();
    let boot = boot.await.expect("диск из образа");
    let net = Net::new("net0", NETWORK);
    let made = client.machines().create_oci(&boot.id, Size::default()).net(net).label("app", "redis").wait();
    let Arrival::Arrived(old) = tokio::time::timeout(WITHIN, made).await.expect("вовремя").expect("машина")
    else {
        panic!("машина не дошла до running");
    };
    let at = address(&old);
    client.machine(&old.id).add_service(UsesService::new("lazarus-guest")).await.expect("сервис");

    fake.set_delays(Delays { ready: Duration::from_secs(3600), ..Delays::default() });
    let point = client.machine(&old.id).capture().await.expect("снимок");
    assert_eq!(point.state, PointState::Keeping);
    assert!(point.inside.is_none());
    let frozen = point.disk("boot").expect("диск точки").clone();
    let refused = client.disk(&frozen).copy().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NotReady { .. }))), "{refused:?}");
    let refused = client.machines().create_from_point(&point.id, &boot.id).await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::NotReady { .. }))), "{refused:?}");

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(3601)).await;
    tokio::time::resume();
    let kept = tokio::time::timeout(WITHIN, client.point(&point.id).ready()).await.expect("вовремя").expect("точка");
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
    let refused = same().await;
    assert!(
        matches!(refused, Err(Error::Conflict(Conflict::AddressTaken { ref address, .. })) if *address == at),
        "{refused:?}"
    );
    let refused = client.machine(&old.id).remove().await;
    assert!(matches!(refused, Err(Error::Conflict(Conflict::WrongPhase { phase: Phase::Running, .. }))), "{refused:?}");
    client.machine(&old.id).stop().force().await.expect("остановка");
    client.machine(&old.id).remove().await.expect("удаление");

    let new = same().on("worker-2").await.expect("машина из точки");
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
        format!("captured {}", point.id),
        format!("disk {frozen}"),
        format!("disk ready {frozen}"),
        format!("ready {}", point.id),
        format!("disk {}", copy.id),
        format!("disk ready {}", copy.id),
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
        [format!("point gone {}", point.id), format!("disk gone {frozen}"),]
    );
    assert_eq!(removed[0].0, removed[1].0);
}

#[tokio::test]
async fn refusals_reach_the_sdk_typed() {
    let (fake, client) = start(2).await;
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
    fake.set_delays(Delays { ready: Duration::from_secs(3600), ..Delays::default() });
    let point = client.machine(&running.id).capture().await.expect("снимок");
    let frozen = point.disk("boot").expect("диск точки").clone();
    let held = client.disk(&frozen).remove().await;
    assert!(matches!(held, Err(Error::Conflict(Conflict::DiskHeld { .. }))), "{held:?}");
    client.machine(&running.id).stop().await.expect("остановка");
    let failed = tokio::time::timeout(WITHIN, client.point(&point.id).ready()).await.expect("вовремя").expect("точка");
    assert!(matches!(failed.state, PointState::Failed { .. }), "{failed:?}");
    let told = events(&client, 0, Some(&running.id)).await;
    assert_eq!(told.last().map(|(_, what)| what.clone()), Some(format!("failed {}", point.id)));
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
    let (fake, client) = start(3).await;
    let made = machine(&client).await;
    let second = client.disks().create(virtax::Bytes::gib(1)).await.expect("пустой диск");
    let block =
        client.machines().create_oci(&disk(&client).await.id, Size::default()).block(Block::new("data", &second.id));
    let other = block.await.expect("машина с двумя дисками");

    let found = client.machines().list().phase(Phase::Running).await.expect("список");
    assert_eq!(found.len(), 2);
    let updated = client.machine(&made.id).update().label("role", "primary").await.expect("метки");
    assert_eq!(updated.labels.keys().collect::<Vec<_>>(), ["role"]);
    let closed = client.machine(&made.id).egress("net0", Egress::Nothing).await.expect("egress");
    assert_eq!(closed.shape.nets().next().map(|net| &net.egress), Some(&Egress::Nothing));
    let served = client.machine(&made.id).add_service(UsesService::new("lazarus-guest")).await.expect("сервис");
    assert_eq!(served.inside.map(|inside| inside.services.len()), Some(1));

    // `taken` задерживает сам ответ Capture.
    fake.set_delays(Delays { taken: Duration::from_secs(600), ..Delays::default() });
    tokio::time::pause();
    let asked = tokio::time::Instant::now();
    let point = client.machine(&other.id).capture().name("base").await.expect("снимок");
    assert!(asked.elapsed() >= Duration::from_secs(600));
    tokio::time::resume();
    let point = tokio::time::timeout(WITHIN, client.point(&point.id).ready()).await.expect("вовремя").expect("точка");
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
async fn told(stream: &mut tonic::Streaming<virtax_control_api::cluster::Event>) -> What {
    let event = tokio::time::timeout(WITHIN, stream.message()).await.expect("вовремя").expect("поток");
    event.expect("поток открыт").what.expect("событие с содержимым")
}

#[tokio::test]
async fn an_open_stream_hears_of_what_happens_next() {
    let (_fake, client) = start(4).await;
    let before = disk(&client).await;
    let request = EventsRequest { after: None, follow: Some(true), machine: None, node: None };
    let mut stream = client.services().cluster.clone().events(request).await.expect("события").into_inner();
    let after = disk(&client).await;
    let first = told(&mut stream).await;
    assert!(matches!(&first, What::DiskCreated(e) if e.disk == after.id.to_string()), "{first:?} после {before:?}");
}

#[tokio::test]
async fn create_answers_before_the_machine_runs() {
    let (_fake, client) = start(5).await;
    let made = machine(&client).await;
    assert_eq!(made.phase, Phase::Stopped);
    assert_eq!(client.machine(&made.id).get().await.expect("машина").phase, Phase::Running);
}

#[tokio::test]
async fn a_missing_command_is_refused_before_an_unready_disk() {
    let (fake, client) = start(6).await;
    let empty = client.disks().create(virtax::Bytes::gib(1)).await.expect("пустой диск");
    let first = client.machines().create_oci(&empty.id, Size::default()).command(["/bin/true"]).await.expect("машина");
    fake.set_delays(Delays { ready: Duration::from_secs(3600), ..Delays::default() });
    let point = client.machine(&first.id).capture().await.expect("снимок");
    let frozen = point.disk("boot").expect("диск точки").clone();
    let refused = client.machines().create_oci(&frozen, Size::default()).await;
    assert!(matches!(refused, Err(Error::Invalid(virtax::Invalid::NothingToRun { .. }))), "{refused:?}");
}

#[tokio::test]
async fn a_stopped_fake_cuts_its_clients_off_and_frees_the_address() {
    let (fake, client) = start(7).await;
    let old = disk(&client).await;
    fake.set_delays(Delays { ready: Duration::from_secs(3600), ..Delays::default() });
    let running = machine(&client).await;
    let point = client.machine(&running.id).capture().await.expect("снимок");
    let request = EventsRequest { after: None, follow: Some(true), machine: None, node: None };
    let mut stream = client.services().cluster.clone().events(request).await.expect("события").into_inner();
    let waiter = client.clone();
    let waiting = tokio::spawn(async move { waiter.point(&point.id).ready().await });

    tokio::time::timeout(WITHIN, fake.stop()).await.expect("соединения закрылись");
    let cut = tokio::time::timeout(WITHIN, stream.message()).await.expect("вовремя");
    assert!(cut.is_err(), "{cut:?}");
    let answer = tokio::time::timeout(WITHIN, waiting).await.expect("вовремя").expect("задача");
    assert!(answer.is_err(), "{answer:?}");

    // Тот же клиент находит новую подделку на прежнем адресе, а мир в ней пустой.
    let new = Fake::start(std::net::IpAddr::from([127, 15, 0, 7])).await.expect("адрес свободен");
    let gone = tokio::time::timeout(WITHIN, client.disk(&old.id).get()).await.expect("вовремя");
    assert!(matches!(gone, Err(Error::Missing(Missing::NoSuchDisk { .. }))), "{gone:?}");

    // Уронить ручку — тот же сигнал.
    let request = EventsRequest { after: None, follow: Some(true), machine: None, node: None };
    let mut stream = client.services().cluster.clone().events(request).await.expect("события").into_inner();
    drop(new);
    let cut = tokio::time::timeout(WITHIN, stream.message()).await.expect("вовремя");
    assert!(cut.is_err(), "{cut:?}");
}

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
            _ => continue,
        };
        seen.push((event.at, what));
    }
    seen
}

#[tokio::test]
async fn a_machine_comes_back_from_a_point_at_its_old_address() {
    let (fake, client) = start(1).await;
    let boot = disk(&client).await;
    let net = Net::new("net0", NETWORK);
    let made = client.machines().create_oci(&boot.id, Size::default()).net(net).label("app", "redis").wait();
    let Arrival::Arrived(old) = tokio::time::timeout(WITHIN, made).await.expect("вовремя").expect("машина")
    else {
        panic!("машина не дошла до running");
    };
    let at = address(&old);

    fake.set_delays(Delays { ready: Duration::from_secs(3600), ..Delays::default() });
    let point = client.machine(&old.id).capture().await.expect("снимок");
    assert_eq!(point.state, PointState::Keeping);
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
    let same =
        || client.machines().create_from_point(&point.id, &copy.id).net(Net::new("net0", NETWORK).address(at.clone()));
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

    let all = events(&client, 0, None).await;
    assert!(all.windows(2).all(|pair| pair[0].0 < pair[1].0), "{all:?}");
    let told: Vec<&str> = all.iter().map(|(_, what)| what.as_str()).collect();
    let expected = [
        format!("created {}", old.id),
        format!("captured {}", point.id),
        format!("ready {}", point.id),
        format!("phase {}", old.id),
        format!("removed {}", old.id),
        format!("created {}", new.id),
    ];
    assert_eq!(told, expected);
    assert_eq!(events(&client, all[2].0, None).await, all[3..]);
    assert_eq!(events(&client, 0, Some(&new.id)).await, all[5..]);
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
    fake.set_delays(Delays { taken: Duration::from_millis(50), ..Delays::default() });
    let asked = std::time::Instant::now();
    let point = client.machine(&other.id).capture().name("base").wait().await.expect("точка");
    assert!(asked.elapsed() >= Duration::from_millis(50));
    assert_eq!((point.state.clone(), point.disks.len()), (PointState::Ready, 2));
    let listed = client.points().list().of(&other.id).await.expect("точки машины");
    assert_eq!(listed.len(), 1);
    let pinned = client.point(&point.id).pin().on("worker-2").await.expect("pin");
    assert!(pinned.pinned.is_some());
    assert!(client.point(&point.id).unpin().await.expect("unpin").pinned.is_none());

    let nodes = client.nodes().await.expect("узлы");
    assert_eq!((nodes.controls.len(), nodes.members.len()), (1, 2));
}

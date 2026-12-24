//! Действия контроллера на подделке через настоящий SDK. Задержки, которые тест не должен пережидать, он ставит в час и
//! проматывает часы.

use std::time::Duration;

use lazarus_ctrl::cloud::{Cloud, CloudEvent, Failure, Mark, Node, Virtax};
use lazarus_fake_virtax::{Delays, Fake, NETWORK, WORKERS};
use tokio::sync::mpsc::Receiver;
use virtax::{Client, Net, Point, PointState, Size, UsesService};

const WITHIN: Duration = Duration::from_secs(20);
const HOUR: Duration = Duration::from_secs(3600);

async fn connect(fake: &Fake) -> Client {
    let key = "secret".parse::<virtax::ApiKey>().expect("ключ");
    Client::connect(&fake.ip().to_string().parse().expect("адрес API"), key).await.expect("клиент")
}

async fn start() -> (Fake, Client, Virtax) {
    let fake = Fake::start_free().await.expect("свободный адрес");
    let client = connect(&fake).await;
    (fake, client.clone(), Virtax::new(client))
}

async fn machine(client: &Client) -> String {
    let boot = client.disks().from_image("library/redis:8").wait().await.expect("диск");
    let net = Net::new("net0", NETWORK);
    let create = client.machines().create_oci(&boot.id, Size::default()).net(net).label("app", "redis");
    let arrived = tokio::time::timeout(WITHIN, create.wait()).await.expect("вовремя").expect("машина");
    match arrived {
        virtax::Arrival::Arrived(machine) => machine.id.to_string(),
        other => panic!("машина не дошла: {other:?}"),
    }
}

fn mark(epoch: u64) -> Mark {
    Mark { term: 3, epoch, boot_id: "0b9a2f4e-boot".to_owned() }
}

async fn ready(client: &Client, point: &str) {
    tokio::time::timeout(WITHIN, client.point(point).ready()).await.expect("вовремя").expect("точка");
}

async fn an_hour_later() {
    tokio::time::pause();
    tokio::time::advance(HOUR + Duration::from_secs(1)).await;
    tokio::time::resume();
}

async fn next(events: &mut Receiver<CloudEvent>) -> CloudEvent {
    tokio::time::timeout(WITHIN, events.recv()).await.expect("вовремя").expect("поток жив")
}

/// Следующая готовая точка.
async fn next_ready(events: &mut Receiver<CloudEvent>) -> String {
    loop {
        if let CloudEvent::PointReady { point, .. } = next(events).await {
            return point;
        }
    }
}

/// Подписка на события: первым приходит `Reread`.
async fn subscribed(cloud: &Virtax) -> Receiver<CloudEvent> {
    let mut events = cloud.events();
    assert_eq!(next(&mut events).await, CloudEvent::Reread);
    events
}

/// Точка первой эпохи, которая час не станет готовой.
async fn never_ready(fake: &Fake, cloud: &Virtax, machine: &str) -> Point {
    fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    cloud.capture(machine, &mark(1)).await.expect("снимок")
}

#[tokio::test]
async fn repeated_capture_gives_the_same_point_with_its_marks() {
    let (_fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    let first = cloud.capture(&machine, &mark(1)).await.expect("снимок");
    assert_eq!(cloud.capture(&machine, &mark(1)).await.expect("повтор").id, first.id);
    ready(&client, first.id.as_str()).await;
    assert_eq!(cloud.capture(&machine, &mark(1)).await.expect("повтор готовой").id, first.id);
    assert_ne!(cloud.capture(&machine, &mark(2)).await.expect("новая эпоха").id, first.id);

    let points = cloud.points(&machine).await.expect("точки");
    assert_eq!(points.len(), 2);
    let kept = points.iter().find(|p| p.id == first.id).expect("первая");
    assert_eq!(Mark::read(&kept.labels), Some(mark(1)));
    assert_eq!(kept.labels["app"], "redis", "метки машины переходят на точку");
}

#[tokio::test]
async fn failed_point_is_not_taken_for_a_capture() {
    let (fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    let point = never_ready(&fake, &cloud, &machine).await;
    client.machine(machine.as_str()).stop().force().await.expect("остановка");
    let failed = tokio::time::timeout(WITHIN, client.point(point.id.as_str()).ready()).await.expect("вовремя");
    assert!(matches!(failed.map(|p| p.state), Ok(PointState::Failed { .. })));
    // Проваленная не годится, а с остановленной машины новую не снять.
    assert!(matches!(cloud.capture(&machine, &mark(1)).await, Err(Failure::Refused(_))));
}

#[tokio::test]
async fn point_is_removed_once_and_repeating_is_fine() {
    let (_fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    let point = cloud.capture(&machine, &mark(1)).await.expect("снимок").id.to_string();
    cloud.remove_point(&point).await.expect("удаление");
    cloud.remove_point(&point).await.expect("повтор");
    assert!(cloud.points(&machine).await.expect("точки").is_empty());
}

#[tokio::test]
async fn guest_is_added_once_beside_other_services() {
    let (_fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    client.machine(machine.as_str()).add_service(UsesService::new("other")).await.expect("чужой сервис");
    cloud.add_guest(&machine).await.expect("сервис");
    cloud.add_guest(&machine).await.expect("повтор");
    let inside = cloud.machine(&machine).await.expect("чтение").expect("машина").inside.expect("oci");
    let names: Vec<_> = inside.services.iter().map(|s| s.service.as_str()).collect();
    assert_eq!(names, ["other", "lazarus-guest"]);
}

#[tokio::test]
async fn missing_machine_and_missing_api_are_told_apart() {
    let (fake, _client, cloud) = start().await;
    assert_eq!(cloud.machine("mch-none").await, Ok(None));
    assert!(matches!(cloud.capture("mch-none", &mark(1)).await, Err(Failure::Refused(_))));
    assert!(matches!(cloud.add_guest("mch-none").await, Err(Failure::Refused(_))));
    let at = fake.ip().to_string();
    let workers = WORKERS.map(|name| Node { name: name.to_owned(), at: at.clone(), alive: true });
    assert_eq!(cloud.nodes().await.expect("узлы"), workers);
    fake.stop().await;
    // SDK ищет узел секундами: проматываем.
    tokio::time::pause();
    let unreachable = tokio::time::timeout(WITHIN, cloud.machine("mch-none")).await.expect("вовремя");
    assert!(matches!(unreachable, Err(Failure::Retry(_))), "{unreachable:?}");
}

#[tokio::test]
async fn cut_stream_does_not_lose_point_ready() {
    let (fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    let mut events = subscribed(&cloud).await;
    let first = cloud.capture(&machine, &mark(1)).await.expect("снимок").id.to_string();
    assert_eq!(next_ready(&mut events).await, first);

    fake.set_delays(Delays { ready: HOUR, ..Delays::default() });
    let second = cloud.capture(&machine, &mark(2)).await.expect("снимок").id.to_string();
    fake.cut();
    // Готовность наступает, пока подписки нет.
    an_hour_later().await;
    assert_eq!(next(&mut events).await, CloudEvent::Reread);
    assert_eq!(next_ready(&mut events).await, second);
}

#[tokio::test]
async fn restarted_node_without_history_asks_to_reread() {
    let (fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    let mut events = subscribed(&cloud).await;
    let point = cloud.capture(&machine, &mark(1)).await.expect("снимок").id.to_string();
    assert_eq!(next_ready(&mut events).await, point);

    let ip = fake.ip();
    fake.stop().await;
    let _restarted = Fake::start(ip).await.expect("тот же адрес");
    // Узел принял прежнюю позицию без отказа, а что было до подписки, из потока уже не узнать.
    assert_eq!(next(&mut events).await, CloudEvent::Reread);
}

#[tokio::test]
async fn failed_point_comes_from_the_stream() {
    let (fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    let mut events = subscribed(&cloud).await;
    let point = never_ready(&fake, &cloud, &machine).await;
    client.machine(machine.as_str()).stop().force().await.expect("остановка");
    loop {
        if let CloudEvent::PointFailed { machine: of, point: failed, why } = next(&mut events).await {
            assert_eq!((of, failed), (machine, point.id.to_string()));
            assert!(!why.is_empty());
            return;
        }
    }
}

#[tokio::test]
async fn ready_point_is_chosen_among_those_with_the_same_marks() {
    let (fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    let first = never_ready(&fake, &cloud, &machine).await;
    fake.set_delays(Delays::default());
    let capture = client.machine(machine.as_str()).capture();
    let second = first.labels.iter().fold(capture, |c, (key, value)| c.label(key, value)).await.expect("вторая");
    ready(&client, second.id.as_str()).await;
    assert_eq!(cloud.capture(&machine, &mark(1)).await.expect("повтор").id, second.id);
}

#[tokio::test]
async fn cut_before_any_event_asks_to_reread() {
    let (fake, _client, cloud) = start().await;
    let mut events = subscribed(&cloud).await;
    fake.cut();
    // Позиции ещё нет: что случилось за обрыв, по потоку не узнать.
    assert_eq!(next(&mut events).await, CloudEvent::Reread);
}

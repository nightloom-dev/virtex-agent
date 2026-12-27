//! Действия контроллера на подделке через настоящий SDK. Задержки, которые тест не должен пережидать, он ставит в час и
//! проматывает часы.

use std::collections::BTreeMap;
use std::time::Duration;

use contracts::GuardCall;
use contracts::lazarus::{ReleaseRequest, SealAnswer, SealRequest, StatusAnswer, StatusRequest, WindowKind};
use lazarus_ctrl::cloud::{Cloud, CloudEvent, Failure, Mark, Node, Pool, Share, Virtax};
use lazarus_ctrl::failover::{Clean, Decision, End, Failover, Raise, decided};
use lazarus_ctrl::link::Inside;
use lazarus_fake_virtax::{Delays, Fake, NETWORK, Reach, WORKERS};
use prost::Message;
use tokio::sync::mpsc::Receiver;
use tonic::{Code, Status};
use virtax::{
    Block, Bytes, Client, Disk, DiskId, DiskState, Egress, Machine, Net, Phase, Point, PointState, PortProtocol, Size,
    Target, UsesService,
};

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
async fn point_does_not_carry_the_mark_of_protection() {
    let (_fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    cloud.set_standby(&machine, "worker-2", None).await.expect("метка");
    cloud.set_failed(&machine, "потеряна").await.expect("метка");
    let mut labels = read(&client, &machine).await.labels;
    labels.insert("lazarus.protect".into(), "off".into());
    client.machine(machine.as_str()).update().labels(labels).await.expect("метки");
    let point = cloud.capture(&machine, &mark(1)).await.expect("снимок");
    for label in ["lazarus.standby", "lazarus.failed", "lazarus.protect"] {
        assert!(!point.labels.contains_key(label), "{label}: {:?}", point.labels);
    }
    assert_eq!(point.labels["app"], "redis");
}

/// Метки заменяются целиком: две правки разом, и вторая стёрла бы первую.
#[tokio::test]
async fn labels_set_at_once_do_not_erase_each_other() {
    let (_fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    for n in 0..20 {
        let standby = format!("worker-{n}");
        let window = [None, Some((WindowKind::Full, 7))][n % 2];
        let (first, second) =
            tokio::join!(cloud.set_standby(&machine, &standby, None), cloud.set_window(&machine, window));
        first.and(second).expect("метки");
        let labels = read(&client, &machine).await.labels;
        assert_eq!(&labels["lazarus.standby"], &standby);
        let window = ["lazarus.window", "lazarus.window.epoch"].map(|key| labels.get(key).map(String::as_str));
        assert_eq!(window, [[None; 2], [Some("WINDOW_KIND_FULL"), Some("7")]][n % 2]);
    }
}

/// Слова тревоги длиннее метки virtax обрезаются по букве; защита, начатая заново, `FAILED` снимает.
#[tokio::test]
async fn words_of_a_failure_are_cut_to_fit_and_lifted_by_a_new_protection() {
    let (_fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    let words = format!("x{}", "ы".repeat(200));
    cloud.set_failed(&machine, &words).await.expect("метка");
    assert_eq!(read(&client, &machine).await.labels["lazarus.failed"], format!("x{}", "ы".repeat(127)));
    cloud.set_standby(&machine, "worker-2", None).await.expect("метка");
    assert!(read(&client, &machine).await.labels.contains_key("lazarus.failed"), "резервный сменили, и только");
    cloud.set_standby(&machine, "worker-2", Some(("boot", 1))).await.expect("метка");
    let labels = read(&client, &machine).await.labels;
    assert_eq!((labels.get("lazarus.failed"), labels["lazarus.boot_id"].as_str()), (None, "boot"));
    cloud.set_failed("mch-none", &words).await.expect("машины нет — писать некуда");
}

#[tokio::test]
async fn end_of_a_failover_is_written_once_on_its_decision() {
    let (_fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    let point = cloud.capture(&machine, &mark(7)).await.expect("снимок").id.to_string();
    let written = async || Decision::read(&client.point(point.as_str()).get().await.expect("точка"));
    let failed = || End::Failed("попытки вышли".into());
    cloud.end(&point, 4, failed()).await.expect("решения нет");
    assert_eq!(written().await, None);

    let texts = ["unit", "to", "standby"].map(str::to_owned);
    let [unit, to, standby] = texts;
    let decided = Decision { unit, to, standby, window: Some(WindowKind::Full), ..decision(4) };
    cloud.decide(&point, &decided).await.expect("решение");
    cloud.end(&point, 3, failed()).await.expect("решение другого поколения");
    assert_eq!(written().await.as_ref(), Some(&decided));
    cloud.end(&point, 4, failed()).await.expect("конец");
    // Опоздавшая запись того же решения конец не стирает.
    cloud.decide(&point, &decided).await.expect("повтор");
    assert_eq!(written().await, Some(Decision { end: Some(failed()), ..decided.clone() }));
    cloud.end(&point, 4, End::Protected).await.expect("защищена снова");
    assert_eq!(written().await, Some(Decision { end: Some(End::Protected), ..decided.clone() }));
    cloud.decide(&point, &Decision { term: 5, ..decided.clone() }).await.expect("следующее решение");
    assert_eq!(written().await, Some(Decision { term: 5, ..decided }));

    cloud.remove_point(&point).await.expect("точка удалена");
    cloud.end(&point, 5, failed()).await.expect("писать некуда");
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

/// Как место раздаёт virtax, подделка не изображает: числа называет тест.
#[tokio::test]
async fn pool_is_read_with_its_shares_and_reserve_and_a_failed_read_is_a_failure() {
    let (fake, _client, cloud) = start().await;
    let empty = Pool { size: 1 << 40, reserve: 64 << 30, ..Pool::default() };
    assert_eq!(cloud.pool().await, Ok(empty.clone()));
    let told = [(WORKERS[0], 640 << 30, 100 << 30), (WORKERS[1], 128 << 30, 7 << 30)];
    fake.set_pool(&told);
    let shares = told.map(|(worker, handed, used)| Share { worker: worker.to_owned(), handed, used }).into();
    let pool = Pool { handed: 768 << 30, shares, ..empty };
    assert_eq!(cloud.pool().await, Ok(pool.clone()));
    // Остаток своего и не розданное никому, без запаса.
    assert_eq!(WORKERS.map(|worker| pool.room(worker) >> 30), [540 + 256 - 64, 121 + 256 - 64]);
    fake.stop().await;
    let failed = tokio::time::timeout(WITHIN, cloud.pool()).await.expect("вовремя");
    assert!(matches!(failed, Err(Failure::Retry(_))), "{failed:?}");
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

/// Машина с загрузочным диском и диском данных, защищаемая от потери воркера.
async fn with_data(client: &Client) -> String {
    let boot = client.disks().from_image("library/redis:8").wait().await.expect("диск");
    let data = client.disks().create(Bytes::gib(1)).wait().await.expect("диск данных");
    let block = Block::new("data", &data.id).mount_at("/data");
    let create = client.machines().create_oci(&boot.id, Size::default()).block(block);
    // Не младший свободный адрес: его подделка выдала бы и без просьбы.
    let net = Net::new("net0", NETWORK).address("10.232.0.50");
    let create = create.net(net).name("cache").label("app", "redis");
    let arrived = tokio::time::timeout(WITHIN, create.wait()).await.expect("вовремя").expect("машина");
    arrived.machine().id.to_string()
}

async fn until(client: &Client, machine: &str, phase: Phase) {
    let handle = client.machine(machine);
    tokio::time::timeout(WITHIN, handle.until(phase)).await.expect("вовремя").expect("фаза");
}

async fn read(client: &Client, machine: &str) -> Machine {
    client.machine(machine).get().await.expect("машина")
}

fn disks_of(machine: &Machine) -> Vec<DiskId> {
    machine.shape.blocks().map(|block| block.disk.clone()).collect()
}

fn address_of(machine: &Machine) -> Option<String> {
    machine.shape.nets().next().expect("карта").address.clone()
}

/// На второй воркер поколением 4.
fn onto(e_last: u64) -> Raise<'static> {
    Raise { on: WORKERS[1], term: 4, e_last, marks: &[] }
}

fn decision(term: u64) -> Decision {
    Decision { term, ..Decision::default() }
}

fn card() -> [String; 1] {
    ["net0".to_owned()]
}

#[tokio::test]
async fn a_dead_workers_machine_is_moved_and_every_step_can_be_repeated() {
    let (fake, client, cloud) = start().await;
    let old = with_data(&client).await;
    let public = client.ports().allocate("public", PortProtocol::Tcp);
    let public = public.to(Target::new(old.as_str(), "net0", 6379)).await.expect("порт").id.to_string();
    let point = cloud.capture(&old, &mark(7)).await.expect("снимок").id.to_string();
    ready(&client, &point).await;
    let parking = cloud.parking(&card()).await.expect("стоянка");
    assert_eq!(read(&client, &parking).await.wanted, Phase::Stopped, "остановлена сразу после заведения");
    assert_eq!(cloud.parking(&card()).await.expect("повтор"), parking);
    let before = read(&client, &old).await;

    fake.set_delays(Delays { dead: HOUR, ..Delays::default() });
    fake.kill_worker(WORKERS[0]);
    an_hour_later().await;
    fake.set_delays(Delays::default());

    for _ in 0..2 {
        cloud.decide(&point, &decision(4)).await.expect("решение");
        cloud.stop(&old).await.expect("остановка");
    }
    let ports = cloud.ports(&old).await.expect("порты");
    assert_eq!(ports.len(), 1);
    for _ in 0..2 {
        cloud.move_port(&ports[0], &parking).await.expect("на стоянку");
    }
    for _ in 0..2 {
        cloud.remove(&old).await.expect("удаление");
        cloud.stop(&old).await.expect("останавливать нечего");
    }
    let copies = cloud.copy_disks(&point, 4, &BTreeMap::new(), None).await.expect("копии");
    assert_eq!(cloud.copy_disks(&point, 4, &BTreeMap::new(), None).await.expect("повтор"), copies);
    assert_eq!(copies.keys().collect::<Vec<_>>(), ["boot", "data"]);
    let new = cloud.raise(&point, &copies, &onto(7)).await.expect("машина");
    assert_eq!(cloud.raise(&point, &copies, &onto(7)).await.expect("повтор"), new);
    for _ in 0..2 {
        cloud.move_port(&ports[0], &new).await.expect("на новую машину");
        cloud.running(&new, WITHIN).await.expect("работает");
    }
    assert_eq!(cloud.copy_disks(&point, 4, &BTreeMap::new(), None).await.expect("копии заняты машиной"), copies);
    for disk in disks_of(&before) {
        cloud.remove_disk(disk.as_ref()).await.expect("старый диск");
        cloud.remove_disk(disk.as_ref()).await.expect("повтор");
        assert!(client.disk(&disk).get().await.is_err());
    }

    let made = read(&client, &new).await;
    assert_eq!(made.on.as_ref().map(ToString::to_string).as_deref(), Some(WORKERS[1]));
    assert_eq!(address_of(&made), address_of(&before));
    assert_eq!(made.name, "cache");
    assert_eq!(made.shape.nets().next().expect("карта").egress, Egress::Nothing);
    let data = made.shape.blocks().find(|b| b.name == "data").expect("диск данных");
    assert_eq!((&data.disk, data.mount_at.as_deref()), (&copies["data"], Some("/data")));
    let labels = [("app", "redis"), ("lazarus.term", "4"), ("lazarus.e_last", "7")];
    for (key, value) in labels {
        assert_eq!(made.labels.get(key).map(String::as_str), Some(value), "{key}");
    }
    assert_eq!(decided(&made.labels), None, "решение остаётся на точке");
    let kept = client.point(point.as_str()).get().await.expect("точка");
    assert_eq!((decided(&kept.labels), Mark::read(&kept.labels)), (Some(4), Some(mark(7))));
    assert!(matches!(cloud.decide(&point, &decision(3)).await, Err(Failure::Refused(_))));

    // Две старые машины нет, есть новая и стоянка.
    assert_eq!(client.machines().list().await.expect("машины").len(), 2);
    let at = client.port(public.as_str()).get().await.expect("порт");
    assert_eq!(at.to, Some(Target::new(new.as_str(), "net0", 6379)));
    // `Refused` — это порт без цели.
    let seen = fake.reached(&public);
    assert!(!seen.contains(&Reach::Refused), "{seen:?}");
    assert_eq!(seen.last(), Some(&Reach::Machine(new)));
}

fn clean(unit: &str, boot_id: &str, writes: u64) -> Clean {
    Clean { unit: unit.to_owned(), boot_id: boot_id.to_owned(), writes }
}

/// Чистые копии защиты по именам блоков.
async fn clean_of(client: &Client, unit: &str) -> BTreeMap<String, DiskId> {
    let listed = client.disks().list().label("lazarus", "clean").label("lazarus.unit", unit).await.expect("диски");
    let named = |disk: Disk| (disk.labels["lazarus.block"].clone(), disk.id);
    let count = listed.len();
    let named: BTreeMap<_, _> = listed.into_iter().map(named).collect();
    assert_eq!(named.len(), count, "по одной на блок");
    named
}

/// На копии то, что было в точке, а не то, что на диске машины сейчас; поднятая на ней машина разницы не видит.
#[tokio::test]
async fn clean_copy_holds_every_disk_of_the_point_and_is_made_once() {
    let (fake, client, cloud) = start().await;
    let old = with_data(&client).await;
    let point = cloud.capture(&old, &mark(7)).await.expect("снимок").id.to_string();
    ready(&client, &point).await;
    fake.write_disk(&old).expect("запись");
    let first = clean("u", "boot-1", 5);
    cloud.copy_clean(&point, &first).await.expect("копии");
    let copies = clean_of(&client, "u").await;
    assert_eq!(copies.keys().collect::<Vec<_>>(), ["boot", "data"]);
    let labels = client.disk(&copies["data"]).get().await.expect("копия").labels;
    let who = [("", "clean"), (".unit", "u"), (".boot_id", "boot-1"), (".writes", "5"), (".block", "data")];
    let expected = who.into_iter().chain([(".term", "3"), (".epoch", "7")]);
    assert_eq!(labels, expected.map(|(key, value)| (format!("lazarus{key}"), value.to_owned())).collect());

    // Одну из двух унесло: недостающая делается, готовая остаётся.
    cloud.remove_disk(copies["data"].as_ref()).await.expect("удаление");
    cloud.copy_clean(&point, &first).await.expect("повтор");
    let again = clean_of(&client, "u").await;
    assert!(again["boot"] == copies["boot"] && again["data"] != copies["data"], "{again:?}");

    cloud.stop(&old).await.expect("остановка");
    until(&client, &old, Phase::Stopped).await;
    cloud.remove(&old).await.expect("удаление");
    let new = cloud.raise(&point, &again, &onto(7)).await.expect("машина");
    assert!(!fake.wrong_disk(&new));
}

/// То же число у другой загрузки — другое содержимое: счёт в ней начался заново.
#[tokio::test]
async fn clean_copy_of_another_count_or_boot_is_not_taken_and_only_the_named_one_stays() {
    let (_fake, client, cloud) = start().await;
    let point = kept(&client, &cloud).await;
    let [first, second, rebooted] = [("boot-1", 5), ("boot-1", 6), ("boot-2", 6)].map(|(boot, n)| clean("u", boot, n));
    cloud.copy_clean(&point, &clean("other", "boot-1", 5)).await.expect("чужая копия");
    let other = clean_of(&client, "other").await;
    let mut seen = Vec::new();
    for now in [&first, &second, &rebooted] {
        cloud.copy_clean(&point, now).await.expect("копия");
        cloud.drop_clean("u", Some(now)).await.expect("прежние удалены");
        cloud.drop_clean("u", Some(now)).await.expect("повтор");
        seen.push(clean_of(&client, "u").await["boot"].clone());
    }
    assert!(seen[0] != seen[1] && seen[1] != seen[2], "{seen:?}");
    cloud.drop_clean("u", None).await.expect("удалены все");
    assert!(clean_of(&client, "u").await.is_empty());
    assert_eq!(clean_of(&client, "other").await, other, "чужую не трогаем");
}

/// Откуда диски переезда, видно по содержимому: чистая копия здесь нарочно не с этой точки, и машина на ней — на чужом.
/// Блока в копии нет или счёт на ней другой — берут диск самой точки. Возраст прежней копии остаётся при ней.
#[tokio::test]
async fn disks_of_a_planned_move_come_from_the_clean_copy() {
    let both = ["boot", "data"];
    for (lost, writes, short) in [(&both[..0], 5, true), (&both[..1], 5, true), (&both, 5, false), (&[], 6, false)] {
        let (fake, client, cloud) = start().await;
        let (old, mut points) = (with_data(&client).await, Vec::new());
        for epoch in [7, 8] {
            points.push(cloud.capture(&old, &mark(epoch)).await.expect("снимок").id.to_string());
            ready(&client, points.last().expect("точка")).await;
            fake.write_disk(&old).expect("запись");
            assert_eq!(cloud.copy_clean(&points[points.len() - 1], &clean("u", "boot-1", 5)).await, Ok((3, 7)));
        }
        for block in lost {
            cloud.remove_disk(clean_of(&client, "u").await[*block].as_ref()).await.expect("удаление");
        }
        cloud.stop(&old).await.expect("остановка");
        until(&client, &old, Phase::Stopped).await;
        cloud.remove(&old).await.expect("удаление");
        let now = clean("u", "boot-1", writes);
        let copies = cloud.copy_disks(&points[1], 4, &BTreeMap::new(), Some(&now)).await.expect("копии");
        cloud.drop_clean("u", None).await.expect("рабочих дисков уборка не тронет");
        let new = cloud.raise(&points[1], &copies, &onto(8)).await.expect("машина");
        assert_eq!(fake.wrong_disk(&new), short, "{lost:?}, {writes}");
    }
}

/// Одну из двух копий унесло, и её сняли заново с более поздней точки: возраст всего набора — по ней, какой бы ни был блок.
#[tokio::test]
async fn clean_copy_is_as_old_as_its_latest_disk() {
    for block in ["boot", "data"] {
        let (_fake, client, cloud) = start().await;
        let old = with_data(&client).await;
        let same = clean("u", "boot-1", 5);
        for (epoch, taken) in [(7, 7), (8, 7), (9, 9), (10, 9)] {
            let point = cloud.capture(&old, &mark(epoch)).await.expect("снимок").id.to_string();
            ready(&client, &point).await;
            if epoch == 9 {
                cloud.remove_disk(clean_of(&client, "u").await[block].as_ref()).await.expect("удаление");
            }
            assert_eq!(cloud.copy_clean(&point, &same).await, Ok((3, taken)), "{block}, {epoch}");
        }
    }
}

#[tokio::test]
async fn running_machine_is_removed_only_after_it_stops() {
    let (fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    fake.set_delays(Delays { stop: HOUR, ..Delays::default() });
    assert_eq!(cloud.remove(&machine).await, Ok(false));
    cloud.stop(&machine).await.expect("остановка");
    assert_eq!(cloud.remove(&machine).await, Ok(false), "ещё не остановлена");
}

/// Отделённая машина работает дальше, но адрес её уже свободен, и найти её можно (ADR-0022).
#[tokio::test]
async fn detached_machine_loses_its_cards_and_keeps_its_labels() {
    let (_fake, client, cloud) = start().await;
    let machine = with_data(&client).await;
    assert_eq!(cloud.detached().await, Ok(Vec::new()));
    let before = read(&client, &machine).await;
    for _ in 0..2 {
        cloud.detach(&machine, "unit-1").await.expect("отделена");
    }
    let [apart] = &cloud.detached().await.expect("список")[..] else { panic!("она одна") };
    assert_eq!((apart.id.to_string(), apart.shape.nets().count()), (machine, 0));
    assert_eq!(disks_of(apart), disks_of(&before));
    assert_eq!(apart.labels.get("lazarus.unit").map(String::as_str), Some("unit-1"));
    assert!(before.labels.iter().all(|(key, value)| apart.labels.get(key) == Some(value)), "{:?}", apart.labels);
    cloud.detach("нет такой", "unit-1").await.expect("отделять нечего");
}

#[tokio::test]
async fn parking_is_one_and_outlives_the_controller() {
    let (fake, client, cloud) = start().await;
    let nets = card();
    let (first, second) = tokio::join!(cloud.parking(&nets), cloud.parking(&nets));
    let parking = first.expect("стоянка");
    assert_eq!(second.expect("вторая защита"), parking);
    until(&client, &parking, Phase::Stopped).await;

    let restarted = Virtax::new(connect(&fake).await);
    assert_eq!(restarted.parking(&nets).await.expect("после рестарта"), parking);
    assert_eq!(client.machines().list().await.expect("машины").len(), 1);
    assert_eq!(client.disks().list().label("lazarus", "parking").await.expect("диски").len(), 1);
    let networks = client.networks().list().label("lazarus", "parking").await.expect("сети");
    assert_eq!(networks.len(), 1);
}

#[tokio::test]
async fn a_machine_with_another_card_gets_its_own_parking() {
    let (_fake, client, cloud) = start().await;
    let first = cloud.parking(&card()).await.expect("стоянка");
    let boot = client.disks().from_image("library/redis:8").wait().await.expect("диск");
    let create = client.machines().create_oci(&boot.id, Size::default()).net(Net::new("lan0", NETWORK));
    let arrived = tokio::time::timeout(WITHIN, create.wait()).await.expect("вовремя").expect("машина");
    let machine = arrived.machine().id.to_string();
    let public = client.ports().allocate("public", PortProtocol::Tcp);
    public.to(Target::new(machine.as_str(), "lan0", 6379)).await.expect("порт");

    let lan = ["lan0".to_owned()];
    let second = cloud.parking(&lan).await.expect("вторая стоянка");
    assert_ne!(second, first);
    let ports = cloud.ports(&machine).await.expect("порты");
    cloud.move_port(&ports[0], &second).await.expect("на стоянку");
    assert_eq!(cloud.ports(&second).await.expect("порты стоянки").len(), 1);

    assert_eq!(cloud.parking(&lan).await.expect("повтор второй"), second);
    assert_eq!(cloud.parking(&card()).await.expect("повтор первой"), first);
    let kept = read(&client, &first).await;
    assert_eq!(kept.wanted, Phase::Stopped);
    assert_eq!(kept.shape.nets().map(|net| net.name.as_str()).collect::<Vec<_>>(), ["net0"]);
    assert_eq!(client.disks().list().label("lazarus", "parking").await.expect("диски").len(), 2);
}

#[tokio::test]
async fn machines_with_the_same_term_are_not_mixed_up() {
    let (fake, client, cloud) = start().await;
    let mut old = Vec::new();
    for number in [6379, 5432] {
        let id = machine(&client).await;
        let public = client.ports().allocate("public", PortProtocol::Tcp);
        public.to(Target::new(id.as_str(), "net0", number)).await.expect("порт");
        let point = cloud.capture(&id, &mark(1)).await.expect("снимок").id.to_string();
        ready(&client, &point).await;
        let address = address_of(&read(&client, &id).await);
        old.push((id, point, address, number));
    }
    fake.set_delays(Delays { dead: HOUR, ..Delays::default() });
    fake.kill_worker(WORKERS[0]);
    an_hour_later().await;
    fake.set_delays(Delays::default());

    let mut new = Vec::new();
    for (id, point, address, number) in &old {
        let ports = cloud.ports(id).await.expect("порты");
        assert_eq!(ports.len(), 1);
        cloud.stop(id).await.expect("остановка");
        cloud.remove(id).await.expect("удаление");
        let copies = cloud.copy_disks(point, 4, &BTreeMap::new(), None).await.expect("копии");
        let made = cloud.raise(point, &copies, &onto(1)).await.expect("машина");
        cloud.move_port(&ports[0], &made).await.expect("на новую машину");
        let machine = read(&client, &made).await;
        assert_eq!(&address_of(&machine), address);
        assert_eq!(disks_of(&machine), [copies["boot"].clone()]);
        let at = cloud.ports(&made).await.expect("порты новой");
        assert_eq!(at.iter().filter_map(|p| p.to.as_ref()).map(|to| to.port).collect::<Vec<_>>(), [*number]);
        new.push(made);
    }
    assert_ne!(new[0], new[1]);
}

#[tokio::test]
async fn running_parking_is_stopped() {
    let (_fake, client, cloud) = start().await;
    let boot = client.disks().from_image("library/redis:8").wait().await.expect("диск");
    // Запустить остановленную подделка не умеет: работающая — сразу с меткой стоянки.
    let create = client.machines().create_oci(&boot.id, Size::default()).label("lazarus", "parking");
    let create = create.net(Net::new("net0", NETWORK));
    let arrived = tokio::time::timeout(WITHIN, create.wait()).await.expect("вовремя").expect("машина");
    let parking = arrived.machine().id.to_string();
    assert_eq!(cloud.parking(&card()).await.expect("стоянка"), parking);
    until(&client, &parking, Phase::Stopped).await;
}

#[tokio::test]
async fn machine_that_does_not_start_is_reported_with_its_worker() {
    let (fake, client, cloud) = start().await;
    let old = machine(&client).await;
    let point = cloud.capture(&old, &mark(1)).await.expect("снимок").id.to_string();
    ready(&client, &point).await;
    cloud.stop(&old).await.expect("остановка");
    until(&client, &old, Phase::Stopped).await;
    cloud.remove(&old).await.expect("удаление");
    let copies = cloud.copy_disks(&point, 4, &BTreeMap::new(), None).await.expect("копии");
    fake.set_delays(Delays { start: HOUR * 2, ..Delays::default() });
    let new = cloud.raise(&point, &copies, &onto(1)).await.expect("машина");
    tokio::time::pause();
    let late = cloud.running(&new, HOUR).await;
    assert!(matches!(&late, Err(Failure::Retry(why)) if why.contains(WORKERS[1])), "{late:?}");
}

#[tokio::test]
async fn parking_with_only_one_of_the_cards_does_not_fit() {
    let (_fake, _client, cloud) = start().await;
    let parking = cloud.parking(&card()).await.expect("стоянка");
    let both = ["net0".to_owned(), "lan0".to_owned()];
    assert_eq!(cloud.parked(&both).await, Ok(None));
    assert_eq!(cloud.parked(&card()).await, Ok(Some(parking)));
}

#[tokio::test]
async fn abandoned_parking_is_finished_with_the_same_disk_and_network() {
    let (fake, client, cloud) = start().await;
    fake.set_delays(Delays { empty: HOUR, ..Delays::default() });
    let disks = || client.disks().list().label("lazarus", "parking");
    let networks = || client.networks().list().label("lazarus", "parking");
    // Бросаем, когда диск и сеть уже заведены, а не по сроку: занятой машине его не хватает.
    let both = async {
        while disks().await.expect("диски").is_empty() || networks().await.expect("сети").is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let card = card();
    tokio::select! {
        made = cloud.parking(&card) => panic!("пустой диск не готов: {made:?}"),
        both = tokio::time::timeout(WITHIN, both) => both.expect("диск и сеть"),
    }
    let disk = disks().await.expect("диски")[0].id.clone();
    let network = networks().await.expect("сети")[0].id.clone();

    an_hour_later().await;
    let parking = tokio::time::timeout(WITHIN, cloud.parking(&card)).await.expect("вовремя").expect("стоянка");
    let made = read(&client, &parking).await;
    assert_eq!(disks_of(&made), [disk]);
    assert_eq!(made.shape.nets().next().expect("карта").network, network);
    assert_eq!(disks().await.expect("диски").len(), 1);
    assert_eq!(networks().await.expect("сети").len(), 1);
}

/// Готовая точка новой машины.
async fn kept(client: &Client, cloud: &Virtax) -> String {
    let of = machine(client).await;
    let point = cloud.capture(&of, &mark(1)).await.expect("снимок").id.to_string();
    ready(client, &point).await;
    point
}

/// Подделка отдаёт имя и метки и замороженным дискам точки, virtax — нет: здесь старый диск от них отличается.
#[tokio::test]
async fn copy_takes_name_and_labels_from_the_old_disk() {
    let (_fake, client, cloud) = start().await;
    let point = kept(&client, &cloud).await;
    let create = client.disks().create(Bytes::gib(1)).name("pgdata").label("owner", "me");
    let old = create.label("lazarus.term", "2").label("lazarus.gone", "x").wait().await.expect("старый диск");
    let old = BTreeMap::from([("boot".to_owned(), old.id)]);

    let copies = cloud.copy_disks(&point, 4, &old, None).await.expect("копии");
    assert_eq!(cloud.copy_disks(&point, 4, &old, None).await.expect("повтор"), copies);
    let copy = client.disk(&copies["boot"]).get().await.expect("копия");
    assert_eq!(copy.name, "pgdata");
    let ours = [("lazarus.block", "0"), ("lazarus.point", &point), ("lazarus.term", "4"), ("owner", "me")];
    let ours = ours.map(|(key, value)| (key.to_owned(), value.to_owned()));
    assert_eq!(copy.labels, BTreeMap::from(ours));

    // Старого диска уже нет — не ошибка.
    cloud.remove_disk(old["boot"].as_ref()).await.expect("старый диск");
    cloud.copy_disks(&point, 5, &old, None).await.expect("копии без старого диска");
}

/// Ждёт, пока не заведут копию с этой меткой; готовой она ещё не стала.
async fn making(client: &Client, (key, value): (&str, &str)) -> DiskId {
    let made = async {
        loop {
            let listed = client.disks().list().label(key, value).await.expect("диски");
            if let Some(disk) = listed.into_iter().find(|disk| matches!(disk.state, DiskState::Making { .. })) {
                return disk.id;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(WITHIN, made).await.expect("копия заведена")
}

// Поломки: `copy_disks` не ждёт, пока копия готова; отдаёт проваленную, пока ждал; берёт проваленную прошлым вызовом.
// Проверено всеми тремя правками: тест красный.
#[tokio::test]
async fn copy_is_waited_for_and_a_failed_one_is_replaced() {
    let (fake, client, cloud) = start().await;
    let point = kept(&client, &cloud).await;
    let (none, of_point) = (BTreeMap::new(), ("lazarus.point", point.as_str()));
    fake.set_delays(Delays { copy: HOUR, ..Delays::default() });
    let (refused, failed) = tokio::join!(cloud.copy_disks(&point, 4, &none, None), async {
        let copy = making(&client, of_point).await;
        fake.fail_disk(copy.as_ref(), "пул не записал").expect("отказ");
        copy
    });
    assert!(matches!(&refused, Err(Failure::Refused(why)) if why.contains("пул не записал")), "{refused:?}");

    let second = tokio::select! {
        copies = cloud.copy_disks(&point, 4, &none, None) => panic!("новая копия ещё не готова: {copies:?}"),
        copy = making(&client, of_point) => copy,
    };
    assert_ne!(second, failed);
    an_hour_later().await;
    let copies = cloud.copy_disks(&point, 4, &none, None).await.expect("копии");
    assert_eq!(copies["boot"], second, "та же, что завёл прошлый вызов");
    assert_eq!(client.disk(&second).get().await.expect("копия").state, DiskState::Ready);
}

/// То же у чистой копии: переезд на неготовую ждал бы её дольше, чем снимают новую.
// Поломки: `copy_clean` не ждёт, пока копия готова; берёт и проваленную; каждый раз делает новую. Проверено.
#[tokio::test]
async fn clean_copy_is_waited_for_and_a_failed_one_is_replaced() {
    let (fake, client, cloud) = start().await;
    let point = kept(&client, &cloud).await;
    let (now, marked) = (clean("u", "boot-1", 5), ("lazarus", "clean"));
    fake.set_delays(Delays { copy: HOUR, ..Delays::default() });
    let (refused, failed) = tokio::join!(cloud.copy_clean(&point, &now), async {
        let copy = making(&client, marked).await;
        fake.fail_disk(copy.as_ref(), "пул не записал").expect("отказ");
        copy
    });
    assert!(matches!(&refused, Err(Failure::Refused(why)) if why.contains("пул не записал")), "{refused:?}");

    let second = tokio::select! {
        taken = cloud.copy_clean(&point, &now) => panic!("новая копия ещё не готова: {taken:?}"),
        copy = making(&client, marked) => copy,
    };
    assert_ne!(second, failed);
    an_hour_later().await;
    let again = tokio::time::timeout(WITHIN, cloud.copy_clean(&point, &now));
    again.await.expect("новой не ждём").expect("копия");
    assert_eq!(client.disk(&second).get().await.expect("копия").state, DiskState::Ready);
    let all = client.disks().list().label("lazarus", "clean").await.expect("диски");
    let usable = all.iter().filter(|disk| disk.state == DiskState::Ready).map(|disk| &disk.id);
    assert_eq!(usable.collect::<Vec<_>>(), [&second], "та же, что завёл прошлый вызов");
}

/// Вызов агента запасным путём: `Inside/Call`.
async fn ask<C: GuardCall>(cloud: &Virtax, machine: &str, request: C) -> Result<C::Answer, Status> {
    let answer = cloud.call(machine, C::METHOD, request.encode_to_vec()).await?;
    Ok(C::Answer::decode(answer.as_slice()).expect("ответ агента"))
}

// Поломки: в `Virtax::call` чужое имя сервиса; куски ответа не складываются в `bytes`; коды отказа агента сливаются в
// один. Проверено всеми тремя правками. Подделка отвечает одним куском: склейку нескольких тест не видит.
#[tokio::test]
async fn agent_is_called_through_the_cluster_and_keeps_its_answer_and_codes() {
    let (_fake, client, cloud) = start().await;
    let machine = machine(&client).await;
    cloud.add_guest(&machine).await.expect("сервис");
    let status = tokio::time::timeout(WITHIN, async {
        loop {
            match ask(&cloud, &machine, StatusRequest {}).await {
                Ok(status) => break status,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("агент слушает");

    let SealAnswer { held, boot_id, run } =
        ask(&cloud, &machine, SealRequest { term: 2, epoch: 5 }).await.expect("Seal");
    assert!(held == 0 && !boot_id.is_empty() && !run.is_empty(), "{held} {boot_id} {run}");
    let now = ask(&cloud, &machine, StatusRequest {}).await.expect("Status");
    assert_eq!(now, StatusAnswer { term: 2, sealed: 5, boot_id, ..status });

    let old = ask(&cloud, &machine, SealRequest { term: 1, epoch: 6 }).await.expect_err("term позади");
    assert_eq!(old.code(), Code::Aborted, "{old}");
    let unsealed = ReleaseRequest { term: 2, epoch: 9, run };
    let refused = ask(&cloud, &machine, unsealed).await.expect_err("эпоха не запечатана");
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused}");
    let gone = ask(&cloud, "mch-none", StatusRequest {}).await.expect_err("нет машины");
    assert_eq!(gone.code(), Code::NotFound, "{gone}");
}

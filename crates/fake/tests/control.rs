//! Сверка с настоящим узлом управления (ADR-0015): один сценарий из вызовов, которым не нужен воркер, — сети, порты,
//! диски, метки, события, отказы. На подделке он идёт всегда и сравнивается с записью `control.txt`. С переменными
//! `LAZARUS_TEST_VIRTAX` (адрес) и `LAZARUS_TEST_VIRTAX_KEY` тот же сценарий идёт ещё и на этом узле, и ответы с
//! событиями сравниваются с подделкой построчно; id заменены порядковыми номерами. Разошлись — неправа подделка.
//!
//! Узел нужен свежий (порты сценарий не освобождает) и с диапазоном портов `public` = `203.0.113.1/32`.

use std::collections::BTreeMap;
use std::fmt::{Debug, Display};
use std::io::Write;
use std::time::Duration;

use lazarus_fake_virtax::{Delays, Fake};
use virtax::{ApiKey, Bytes, Client, Disk, MachineId, PortProtocol, Ports, PublicPort, Target};
use virtax_control_api::cluster::EventsRequest;
use virtax_control_api::{disk, machine, network, point, port};
use virtax_machine::proto::{PortOrRange, PortRange, port_or_range::PortOrRange as Asked};

/// Что ответил узел, строка за строкой.
struct Log<'a> {
    client: &'a Client,
    /// Номер последнего прочитанного события.
    at: u64,
    /// Настоящий узел, бывает, отдаёт событие чуть позже ответа на вызов: его ждут, пока поток столько не промолчит.
    /// У подделки событие есть уже к ответу, ждать нечего.
    quiet: Option<Duration>,
    lines: Vec<String>,
}

impl Log<'_> {
    /// События после `at`, кроме тех, что узел шлёт о себе: о лидере и узлах.
    async fn events(&mut self) -> Vec<String> {
        let request =
            EventsRequest { after: Some(self.at), follow: Some(self.quiet.is_some()), machine: None, node: None };
        let mut stream = self.client.services().cluster.clone().events(request).await.expect("события").into_inner();
        let mut seen = Vec::new();
        loop {
            let next = match self.quiet {
                Some(quiet) => match tokio::time::timeout(quiet, stream.message()).await {
                    Ok(next) => next,
                    Err(_) => break,
                },
                None => stream.message().await,
            };
            let Some(event) = next.expect("поток событий") else { break };
            self.at = event.at;
            let what = format!("{:?}", event.what.expect("событие без содержимого"));
            if !what.starts_with("Leader") && !what.starts_with("Node") && !what.contains("of: Node,") {
                seen.push(format!("    событие {what}"));
            }
        }
        seen
    }

    async fn say<T, E: Debug + Display>(
        &mut self,
        step: &str,
        got: Result<T, E>,
        show: impl Fn(&T) -> String,
    ) -> Option<T> {
        let (line, kept) = match got {
            Ok(value) => (format!("{step}: ok {}", show(&value)), Some(value)),
            Err(error) => (format!("{step}: ОТКАЗ {error} || {error:?}"), None),
        };
        self.lines.push(line.trim_end().to_owned());
        let events = self.events().await;
        self.lines.extend(events);
        kept
    }

    /// Ответ gRPC как есть: код, сообщение и подробности, из которых SDK собирает отказ.
    fn raw<T>(&mut self, step: &str, got: Result<tonic::Response<T>, tonic::Status>) {
        self.lines.push(match got {
            Ok(_) => format!("gRPC, {step}: ok"),
            Err(status) => {
                let details: String = status.details().iter().map(|byte| format!("{byte:02x}")).collect();
                format!("gRPC, {step}: {:?} «{}» {details}", status.code(), status.message())
            }
        });
    }
}

fn port_line(p: &PublicPort) -> String {
    format!("{} :{} to={:?} from={:?} name={:?} labels={:?}", p.id, p.port, p.to, p.from, p.name, p.labels)
}

fn disk_names(disks: &impl AsRef<[Disk]>) -> String {
    let mut names: Vec<_> = disks.as_ref().iter().map(|d| format!("{}:{}", d.name, d.frozen)).collect();
    names.sort();
    format!("{names:?}")
}

async fn ports(log: &mut Log<'_>) {
    let client = log.client;
    let tcp = || client.ports().allocate("public", PortProtocol::Tcp);
    let one = tcp().port(Ports::One(20001)).await;
    let address = log.say("порт 20001", one, port_line).await.expect("первый порт").address;
    log.say("тот же порт", tcp().port(Ports::One(20001)).await, port_line).await;
    let named = tcp().port(Ports::One(20001)).address(address.as_str()).await;
    log.say("тот же порт, адрес назван", named, port_line).await;
    log.say("занятый диапазон", tcp().port(Ports::Span(20001, 20001)).await, port_line).await;
    let named = tcp().port(Ports::Span(20001, 20001)).address(address.as_str()).await;
    log.say("занятый диапазон, адрес назван", named, port_line).await;
    log.say("диапазон со свободным", tcp().port(Ports::Span(20001, 20002)).await, port_line).await;
    let udp = client.ports().allocate("public", PortProtocol::Udp).port(Ports::One(20001)).await;
    log.say("тот же номер, udp", udp, port_line).await;

    let closed = tcp().port(Ports::One(20003)).from(["192.0.2.0/24"]).name("closed").label("a", "b").await;
    let closed = log.say("порт не для всех", closed, port_line).await.expect("порт с метками").id;
    log.say("прочитать", client.port(closed.clone()).get().await, port_line).await;
    log.say("те же метки", client.port(closed.clone()).update().label("a", "b").await, port_line).await;
    log.say("то же имя", client.port(closed.clone()).update().name("closed").await, port_line).await;
    log.say("новые метки", client.port(closed.clone()).update().label("c", "d").await, port_line).await;
    log.say("нет цели -> нет цели", client.port(closed.clone()).point(None).await, port_line).await;
    let nobody = Target::new(MachineId::from("mch_00000000000000000000".to_owned()), "net0", 1);
    log.say("цель — машины нет", client.port(closed).point(Some(nobody.clone())).await, port_line).await;
    log.say("выдать на машину, которой нет", tcp().to(nobody).await, port_line).await;

    let missing = || client.port("prt_00000000000000000000");
    log.say("порта нет", missing().get().await, port_line).await;
    log.say("порта нет, цель", missing().point(None).await, port_line).await;
    log.say("порта нет, метки", missing().update().label("a", "b").await, port_line).await;
    let found = client.ports().list().label("c", "d").await;
    log.say("порты по метке", found, |l| format!("{:?}", l.iter().map(|p| p.port).collect::<Vec<_>>())).await;
    let found = client.ports().list().machine(MachineId::from("mch_00000000000000000000".to_owned())).await;
    log.say("порты машины", found, |l| l.len().to_string()).await;
}

async fn networks(log: &mut Log<'_>) {
    let client = log.client;
    let made = client.networks().create().name("lazarus-parking").label("lazarus", "parking").await;
    let made = log.say("сеть", made, |n| format!("{} {:?} {:?}", n.id, n.name, n.labels)).await.expect("сеть").id;
    let found = client.networks().list().label("lazarus", "parking").await;
    log.say("сеть по метке", found, |l| l.len().to_string()).await;
    log.say("сеть удалить", client.network(made.clone()).remove().await, |_| String::new()).await;
    log.say("сети уже нет", client.network(made).remove().await, |_| String::new()).await;
}

async fn disks(log: &mut Log<'_>) {
    let client = log.client;
    let shown = |d: &Disk| format!("{} {:?} {:?}", d.id, d.state, d.labels);
    let one = client.disks().create(Bytes::gib(1)).name("one").label("lazarus", "parking").await;
    let one = log.say("диск", one, shown).await.expect("диск").id;
    let two = client.disks().create(Bytes::gib(1)).name("two");
    let two = two.label("lazarus.term", "2").label("lazarus.disk", "0").await;
    log.say("второй диск", two, shown).await;

    let list = || client.disks().list();
    log.say("диски", list().await, disk_names).await;
    log.say("диски по метке", list().label("lazarus.term", "2").await, disk_names).await;
    let both = list().label("lazarus.term", "2").label("lazarus.disk", "1").await;
    log.say("диски по двум меткам", both, disk_names).await;
    log.say("диски по имени", list().name("one").await, disk_names).await;
    log.say("замороженные", list().frozen(true).await, disk_names).await;
    log.say("незамороженные", list().frozen(false).await, disk_names).await;
    log.say("свободные", list().unused().await, disk_names).await;
    log.say("свободные по метке", list().unused().label("lazarus", "parking").await, disk_names).await;
    log.say("копия неготового", client.disk(&one).copy().await, shown).await;
    log.say("удалить", client.disk(&one).remove().await, |_| String::new()).await;
}

/// Отказы мимо SDK: у подделки и узла должны совпасть не только варианты ошибок.
async fn statuses(log: &mut Log<'_>) {
    let services = log.client.services();
    let ask = |asked: Asked, address: Option<&str>| port::AllocateRequest {
        range: "public".into(),
        port: Some(PortOrRange { port_or_range: Some(asked) }),
        address: address.map(str::to_owned),
        ..Default::default()
    };
    let span = || Asked::Ports(PortRange { from: 21001, to: 21001 });
    let mut ports = services.port.clone();
    log.raw("выдать", ports.allocate(ask(Asked::Port(21001), None)).await);
    log.raw("занят", ports.allocate(ask(Asked::Port(21001), None)).await);
    log.raw("занят, адрес", ports.allocate(ask(Asked::Port(21001), Some("203.0.113.1"))).await);
    log.raw("нет свободного", ports.allocate(ask(span(), None)).await);
    log.raw("нет свободного, адрес", ports.allocate(ask(span(), Some("203.0.113.1"))).await);

    let id = |kind: &str| format!("{kind}_00000000000000000000");
    log.raw("порта нет", ports.get(port::GetRequest { port: id("prt") }).await);
    let mut networks = services.network.clone();
    log.raw("сети нет", networks.get(network::GetRequest { network: id("net") }).await);
    log.raw("сети нет, удалить", networks.remove(network::RemoveRequest { network: id("net") }).await);
    log.raw("диска нет", services.disk.clone().get(disk::GetRequest { disk: id("dsk") }).await);
    log.raw("точки нет", services.point.clone().get(point::GetRequest { point: id("pnt") }).await);
    let mut machines = services.machine.clone();
    log.raw("машины нет", machines.get(machine::GetRequest { machine: id("mch") }).await);
    let stop = machine::StopRequest { machine: id("mch"), ..Default::default() };
    log.raw("машины нет, остановить", machines.stop(stop).await);
}

/// У подделки id вида `dsk-6`, у virtax — `dsk_43a1…`: оба становятся `dsk#1` по порядку появления.
fn numbered(lines: &[String]) -> Vec<String> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut of_kind: BTreeMap<&str, usize> = BTreeMap::new();
    lines
        .iter()
        .map(|line| {
            let mut out = String::new();
            let mut rest = line.as_str();
            while let Some(first) = rest.chars().next() {
                let kind = ["prt", "net", "dsk", "pnt", "mch"]
                    .into_iter()
                    .find(|kind| rest.strip_prefix(kind).is_some_and(|tail| tail.starts_with(['-', '_'])));
                let Some(kind) = kind else {
                    out.push(first);
                    rest = &rest[first.len_utf8()..];
                    continue;
                };
                let tail = &rest[kind.len() + 1..];
                let end = tail.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(tail.len());
                let (id, after) = rest.split_at(kind.len() + 1 + end);
                let number = *seen.entry(id.to_owned()).or_insert_with(|| {
                    let count = of_kind.entry(kind).or_default();
                    *count += 1;
                    *count
                });
                out.push_str(&format!("{kind}#{number}"));
                rest = after;
            }
            out
        })
        .collect()
}

async fn script(api: &str, key: &str, quiet: Option<Duration>) -> Vec<String> {
    let api = api.parse().expect("адрес узла управления");
    let client = Client::connect(&api, key.parse::<ApiKey>().expect("ключ API")).await.expect("узел управления");
    let mut log = Log { client: &client, at: 0, quiet, lines: Vec::new() };
    log.events().await; // что было до сценария
    ports(&mut log).await;
    networks(&mut log).await;
    disks(&mut log).await;
    statuses(&mut log).await;
    numbered(&log.lines)
}

fn same(expected: &[&str], got: &[String], what: &str) {
    for (at, (want, have)) in expected.iter().zip(got).enumerate() {
        assert_eq!(have, want, "{what}: строка {}", at + 1);
    }
    assert_eq!(got.len(), expected.len(), "{what}: разное число строк, получено:\n{}", got.join("\n"));
}

#[tokio::test]
async fn the_fake_answers_as_recorded_and_as_the_real_control_node() {
    let fake = Fake::start_free().await.expect("подделка");
    // Без воркера пустой диск virtax не готовится никогда; подделке это задаёт задержка.
    fake.set_delays(Delays { empty: Duration::from_secs(3600), ..Default::default() });
    let on_fake = script(&fake.ip().to_string(), "secret", None).await;
    same(&include_str!("control.txt").lines().collect::<Vec<_>>(), &on_fake, "подделка против записи");

    let set = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    match (set("LAZARUS_TEST_VIRTAX"), set("LAZARUS_TEST_VIRTAX_KEY")) {
        (Some(api), Some(key)) => {
            let on_real = script(&api, &key, Some(Duration::from_millis(500))).await;
            let on_fake: Vec<&str> = on_fake.iter().map(String::as_str).collect();
            same(&on_fake, &on_real, "virtax против подделки (слева virtax, справа подделка)");
        }
        // Мимо перехвата вывода тестами: строка видна и у зелёного прогона.
        (None, None) => writeln!(
            std::io::stderr(),
            "СВЕРКИ С НАСТОЯЩИМ УЗЛОМ УПРАВЛЕНИЯ НЕ БЫЛО: не заданы LAZARUS_TEST_VIRTAX и LAZARUS_TEST_VIRTAX_KEY"
        )
        .expect("stderr"),
        _ => panic!("для сверки нужны обе переменные: LAZARUS_TEST_VIRTAX и LAZARUS_TEST_VIRTAX_KEY"),
    }
}

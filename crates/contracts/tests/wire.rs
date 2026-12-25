//! Каждое сообщение и каждый вызов из `docs/architecture/contracts/*.proto` есть в крейте и доходит целым. Список берётся из
//! самих .proto: новое поле, сообщение или вызов без проверки здесь — красный тест.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use contracts::lazarus::{self as l, event::What, failover_step::Step, host_said::Said};
use contracts::{GuardCall, virtax_init as v};
use prost::encoding::{DecodeContext, decode_key, skip_field};
use prost::{Message, Name};
use prost_types::{FileDescriptorSet, MethodDescriptorProto};
use tokio_stream::{Stream, StreamExt};
use tonic::{Request, Response, Status, Streaming};

fn protos() -> FileDescriptorSet {
    FileDescriptorSet::decode(&include_bytes!(concat!(env!("OUT_DIR"), "/contracts.bin"))[..]).unwrap()
}

/// «/пакет.Сервис/Метод» -> описание.
fn calls() -> BTreeMap<String, MethodDescriptorProto> {
    let mut all = BTreeMap::new();
    for file in protos().file {
        for service in &file.service {
            for method in &service.method {
                all.insert(format!("/{}.{}/{}", file.package(), service.name(), method.name()), method.clone());
            }
        }
    }
    all
}

/// Номера полей, которые реально ушли в байты.
fn tags(mut bytes: &[u8]) -> BTreeSet<i32> {
    let mut seen = BTreeSet::new();
    while !bytes.is_empty() {
        let (tag, wire) = decode_key(&mut bytes).unwrap();
        skip_field(wire, tag, &mut bytes, DecodeContext::default()).unwrap();
        seen.insert(tag as i32);
    }
    seen
}

#[derive(Default)]
struct Seen(BTreeMap<String, BTreeSet<i32>>);

impl Seen {
    fn trip<M: Message + Name + Default + PartialEq + Debug>(&mut self, m: M) -> &mut Self {
        let bytes = m.encode_to_vec();
        assert_eq!(M::decode(&bytes[..]).unwrap(), m);
        self.0.entry(M::full_name()).or_default().extend(tags(&bytes));
        self
    }
}

fn unit() -> l::Unit {
    l::Unit {
        unit: "mch_1".into(),
        machine: "mch_2".into(),
        name: "redis".into(),
        state: l::State::Compacting.into(),
        worker: "worker-0".into(),
        standby: "worker-1".into(),
        term: 2,
        epoch: 41,
        point: "pnt_1".into(),
        chain: 7,
        generation: 3,
        window: Some(window()),
        alarm: "нет точки 10 с".into(),
        counters: Some(counters()),
    }
}

fn window() -> l::Window {
    l::Window { kind: l::WindowKind::Generation.into(), reason: l::WindowReason::Epochs.into(), since_us: 5 }
}

fn counters() -> l::Counters {
    l::Counters {
        epochs: 1,
        captures_refused: 2,
        points_failed: 3,
        packets_released: 4,
        packets_dropped: 5,
        windows: 6,
        window_us: 7,
        failovers: 8,
    }
}

fn worker() -> l::Worker {
    l::Worker { name: "worker-0".into(), alive: true, linked: true, silent_ms: 90 }
}

fn epoch() -> l::EpochDone {
    l::EpochDone {
        term: 1,
        epoch: 2,
        packets: 3,
        seal_us: 4,
        capture_us: 5,
        ready_us: 6,
        confirm_us: 7,
        release_us: 8,
        chain: 9,
        base: true,
    }
}

fn happened(what: What) -> l::Event {
    l::Event { at: 1, time_us: 2, run: "r1".into(), unit: "mch_1".into(), what: Some(what) }
}

#[test]
fn every_message_and_field_survives_the_wire() {
    let mut seen = Seen::default();

    // guard-guest-host-ctrl.proto
    seen.trip(l::SealRequest { term: 1, epoch: u64::MAX })
        .trip(l::SealAnswer { held: 3, boot_id: "b".into(), run: "r".into() })
        .trip(l::ReleaseRequest { term: 1, epoch: 2, run: "r".into() })
        .trip(l::ReleaseAnswer { released: 3 })
        .trip(l::PromoteRequest { term: 2, epoch: 2 })
        .trip(l::PromoteAnswer { released: 3 })
        .trip(l::StatusRequest {})
        .trip(l::StatusAnswer {
            term: 1,
            sealed: 2,
            released: 1,
            held_packets: 4,
            dropped: 5,
            boot_id: "b".into(),
            unsealed_packets: 1,
            fault: "нет правила".into(),
            disk_writes: Some(6),
        });

    // door-guest-host.proto
    seen.trip(l::DirtyRequest { held: 1, boot_id: "b".into() }).trip(l::DirtyAnswer {});

    // link-host-ctrl.proto
    let heartbeat = l::Heartbeat { worker: "worker-0".into(), sequence: 9 };
    let dirty = l::OutputDirty { machine: "mch_1".into(), held: 1, boot_id: "b".into() };
    let answered = l::Answered { call: 7, answer: vec![1, 2], error: "нет машины".into(), code: 5 };
    seen.trip(heartbeat.clone())
        .trip(dirty.clone())
        .trip(answered.clone())
        .trip(l::HostSaid { said: Some(Said::Heartbeat(heartbeat)) })
        .trip(l::HostSaid { said: Some(Said::Dirty(dirty)) })
        .trip(l::HostSaid { said: Some(Said::Answered(answered)) })
        .trip(l::CtrlSaid {
            call: 7,
            machine: "mch_1".into(),
            method: contracts::guard::SEAL.into(),
            request: vec![8, 1],
            timeout_ms: 1000,
        });

    // operator-ctrl-cli-bench.proto
    let state =
        l::StateChanged {
            from: l::State::Protected.into(), to: l::State::Suspect.into(), why: "три heartbeat".into()
        };
    let opened =
        l::WindowOpened { kind: l::WindowKind::Full.into(), reason: l::WindowReason::Idle.into(), base_epoch: 40 };
    let closed = l::WindowClosed { kind: l::WindowKind::Full.into(), base_epoch: 41 };
    let step =
        l::FailoverStep { step: Step::Created.into(), term: 2, epoch: 41, machine: "mch_2".into(), planned: true };
    let failed = l::PointFailed { epoch: 42, point: "pnt_2".into(), why: "воркер умер".into() };
    let alarm = l::Alarm { text: "нет резерва".into(), raised: true };
    let missed = l::Missed { first: 100 };
    seen.trip(l::ProtectRequest { machine: "mch_1".into(), standby: "worker-1".into() })
        .trip(l::ProtectAnswer { unit: Some(unit()) })
        .trip(l::UnitsRequest { unit: "mch_1".into() })
        .trip(l::UnitsAnswer { units: vec![unit()], workers: vec![worker()], run: "r1".into(), now_us: 6 })
        .trip(unit())
        .trip(window())
        .trip(counters())
        .trip(worker())
        .trip(l::EventsRequest { after: 5, follow: true, run: "r1".into() })
        .trip(state.clone())
        .trip(epoch())
        .trip(opened)
        .trip(closed)
        .trip(step.clone())
        .trip(failed.clone())
        .trip(alarm.clone())
        .trip(missed);
    for what in [
        What::State(state),
        What::Epoch(epoch()),
        What::WindowOpened(opened),
        What::WindowClosed(closed),
        What::Failover(step),
        What::PointFailed(failed),
        What::Alarm(alarm),
        What::Missed(missed),
    ] {
        seen.trip(happened(what));
    }

    // virtax-init-guest.proto
    seen.trip(v::ConfigureRequest { config: "{}".into(), machine: "mch_1".into(), why: v::Why::ConfigChanged.into() })
        .trip(v::ConfigureAnswer { configured: true })
        .trip(v::HookRequest { moment: v::Hook::AfterStartFromPoint.into() })
        .trip(v::HookAnswer { done: true });

    let mut declared = Seen::default();
    for file in protos().file {
        for message in &file.message_type {
            assert!(message.nested_type.is_empty(), "вложенных сообщений эта проверка не видит: {}", message.name());
            let fields = message.field.iter().map(|f| f.number()).collect();
            declared.0.insert(format!("{}.{}", file.package(), message.name()), fields);
        }
    }
    assert_eq!(seen.0, declared.0, "слева — проверенные поля, справа — объявленные в .proto");
}

/// Путь, вопрос и ответ каждого `GuardCall` — те же, что в .proto.
#[test]
fn guard_calls_match_the_proto() {
    fn check<Q: GuardCall + Name>(calls: &BTreeMap<String, MethodDescriptorProto>) -> String
    where
        Q::Answer: Name,
    {
        let call = &calls[Q::METHOD];
        assert_eq!(call.input_type(), format!(".{}", Q::full_name()));
        assert_eq!(call.output_type(), format!(".{}", Q::Answer::full_name()));
        Q::METHOD.to_string()
    }
    let calls = calls();
    let checked = BTreeSet::from([
        check::<l::SealRequest>(&calls),
        check::<l::ReleaseRequest>(&calls),
        check::<l::PromoteRequest>(&calls),
        check::<l::StatusRequest>(&calls),
    ]);
    let guard: BTreeSet<String> = calls.into_keys().filter(|path| path.starts_with("/lazarus.v1.Guard/")).collect();
    assert_eq!(checked, guard);
}

/// Отвечает на все вызовы тем, что пришло: по ответу видно, что вопрос доехал.
struct Echo;

type Answers<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

#[tonic::async_trait]
impl l::guard_server::Guard for Echo {
    async fn seal(&self, r: Request<l::SealRequest>) -> Result<Response<l::SealAnswer>, Status> {
        Ok(Response::new(l::SealAnswer { held: r.into_inner().epoch as u32, ..Default::default() }))
    }
    async fn release(&self, r: Request<l::ReleaseRequest>) -> Result<Response<l::ReleaseAnswer>, Status> {
        Ok(Response::new(l::ReleaseAnswer { released: r.into_inner().epoch as u32 }))
    }
    async fn promote(&self, r: Request<l::PromoteRequest>) -> Result<Response<l::PromoteAnswer>, Status> {
        Err(Status::failed_precondition(format!("эпоха {}", r.into_inner().epoch)))
    }
    async fn status(&self, _: Request<l::StatusRequest>) -> Result<Response<l::StatusAnswer>, Status> {
        Ok(Response::new(l::StatusAnswer { sealed: 4, ..Default::default() }))
    }
}

#[tonic::async_trait]
impl l::door_server::Door for Echo {
    async fn dirty(&self, r: Request<l::DirtyRequest>) -> Result<Response<l::DirtyAnswer>, Status> {
        Err(Status::unavailable(r.into_inner().boot_id))
    }
}

#[tonic::async_trait]
impl l::link_server::Link for Echo {
    type AttachStream = Answers<l::CtrlSaid>;
    async fn attach(&self, r: Request<Streaming<l::HostSaid>>) -> Result<Response<Self::AttachStream>, Status> {
        Ok(Response::new(Box::pin(r.into_inner().map(|said| match said?.said {
            Some(Said::Heartbeat(h)) => Ok(l::CtrlSaid { call: h.sequence, ..Default::default() }),
            other => Err(Status::internal(format!("{other:?}"))),
        }))))
    }
}

#[tonic::async_trait]
impl l::operator_server::Operator for Echo {
    type EventsStream = Answers<l::Event>;
    async fn protect(&self, r: Request<l::ProtectRequest>) -> Result<Response<l::ProtectAnswer>, Status> {
        let unit = l::Unit { machine: r.into_inner().machine, ..Default::default() };
        Ok(Response::new(l::ProtectAnswer { unit: Some(unit) }))
    }
    async fn status(&self, r: Request<l::UnitsRequest>) -> Result<Response<l::UnitsAnswer>, Status> {
        Ok(Response::new(l::UnitsAnswer { run: r.into_inner().unit, ..Default::default() }))
    }
    async fn events(&self, r: Request<l::EventsRequest>) -> Result<Response<Self::EventsStream>, Status> {
        let after = r.into_inner().after;
        let events = [after + 1, after + 2].map(|at| Ok(l::Event { at, ..Default::default() }));
        Ok(Response::new(Box::pin(tokio_stream::iter(events))))
    }
}

#[tonic::async_trait]
impl v::guest_server::Guest for Echo {
    async fn configure(&self, r: Request<v::ConfigureRequest>) -> Result<Response<v::ConfigureAnswer>, Status> {
        Ok(Response::new(v::ConfigureAnswer { configured: r.into_inner().config == "{}" }))
    }
    async fn hook(&self, r: Request<v::HookRequest>) -> Result<Response<v::HookAnswer>, Status> {
        Ok(Response::new(v::HookAnswer { done: r.into_inner().moment() == v::Hook::AfterWake }))
    }
}

#[tokio::test]
async fn every_call_reaches_its_method() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let serve = tonic::transport::Server::builder()
        .add_service(l::guard_server::GuardServer::new(Echo))
        .add_service(l::door_server::DoorServer::new(Echo))
        .add_service(l::link_server::LinkServer::new(Echo))
        .add_service(l::operator_server::OperatorServer::new(Echo))
        .add_service(v::guest_server::GuestServer::new(Echo))
        .serve_with_incoming(tokio_stream::once(Ok::<_, std::io::Error>(server)));
    tokio::spawn(serve);

    let mut half = Some(client);
    let channel = tonic::transport::Endpoint::from_static("http://localhost")
        .connect_with_connector(tower::service_fn(move |_| {
            let io = half.take().ok_or_else(|| std::io::Error::other("второе соединение"));
            async move { io.map(hyper_util::rt::TokioIo::new) }
        }))
        .await
        .unwrap();

    let called = Arc::new(Mutex::new(BTreeSet::new()));
    let note = {
        let called = called.clone();
        move |r: Request<()>| {
            let call = r.extensions().get::<tonic::GrpcMethod>().expect("имя вызова");
            called.lock().unwrap().insert(format!("/{}/{}", call.service(), call.method()));
            Ok(r)
        }
    };

    let mut guard = l::guard_client::GuardClient::with_interceptor(channel.clone(), note.clone());
    assert_eq!(guard.seal(l::SealRequest { term: 1, epoch: 5 }).await.unwrap().into_inner().held, 5);
    assert_eq!(
        guard
            .release(l::ReleaseRequest { term: 1, epoch: 6, ..Default::default() })
            .await
            .unwrap()
            .into_inner()
            .released,
        6
    );
    let refused = guard.promote(l::PromoteRequest { term: 2, epoch: 7 }).await.unwrap_err();
    assert_eq!((refused.code(), refused.message()), (tonic::Code::FailedPrecondition, "эпоха 7"));
    assert_eq!(guard.status(l::StatusRequest {}).await.unwrap().into_inner().sealed, 4);

    let mut door = l::door_client::DoorClient::with_interceptor(channel.clone(), note.clone());
    let refused = door.dirty(l::DirtyRequest { held: 1, boot_id: "b7".into() }).await.unwrap_err();
    assert_eq!((refused.code(), refused.message()), (tonic::Code::Unavailable, "b7"));

    let mut link = l::link_client::LinkClient::with_interceptor(channel.clone(), note.clone());
    let beats = [11, 12].map(|sequence| l::HostSaid {
        said: Some(Said::Heartbeat(l::Heartbeat { worker: "worker-0".into(), sequence })),
    });
    let said = link.attach(tokio_stream::iter(beats)).await.unwrap().into_inner();
    let calls_back: Vec<u64> = said.map(|s| s.unwrap().call).collect().await;
    assert_eq!(calls_back, [11, 12]);

    let mut operator = l::operator_client::OperatorClient::with_interceptor(channel.clone(), note.clone());
    let ask = l::ProtectRequest { machine: "mch_1".into(), standby: "worker-1".into() };
    assert_eq!(operator.protect(ask).await.unwrap().into_inner().unit.unwrap().machine, "mch_1");
    let units = operator.status(l::UnitsRequest { unit: "mch_9".into() }).await.unwrap().into_inner();
    assert_eq!(units.run, "mch_9");
    let events = operator.events(l::EventsRequest { after: 40, ..Default::default() }).await.unwrap().into_inner();
    assert_eq!(events.map(|e| e.unwrap().at).collect::<Vec<_>>().await, [41, 42]);

    let mut guest = v::guest_client::GuestClient::with_interceptor(channel, note);
    let configure = v::ConfigureRequest { config: "{}".into(), ..Default::default() };
    assert!(guest.configure(configure).await.unwrap().into_inner().configured);
    let hook = v::HookRequest { moment: v::Hook::AfterWake.into() };
    assert!(guest.hook(hook).await.unwrap().into_inner().done);

    let declared: BTreeSet<String> = calls().into_keys().collect();
    assert_eq!(*called.lock().unwrap(), declared, "слева — вызванное, справа — объявленное в .proto");
}

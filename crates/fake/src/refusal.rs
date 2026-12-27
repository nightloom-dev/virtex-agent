//! Отказы в том виде, в каком их читает SDK: `google.rpc.Status` с одной деталью в `grpc-status-details-bin`.
//! Тексты и коды — из официальной подделки npm-пакета virtax 0.1.18 и `error.rs` крейта.

use prost::Message;
use tonic::{Code, Status};
use virtax_control_api::cluster as api;
use virtax_control_api::inside;
use virtax_machine::proto as model;

#[derive(Clone, PartialEq, Message)]
struct RpcStatus {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
    #[prost(message, repeated, tag = "3")]
    details: Vec<prost_types::Any>,
}

fn typed(code: Code, sentence: &str, name: &str, detail: &impl Message) -> Status {
    let status = RpcStatus {
        code: code as i32,
        message: sentence.to_owned(),
        details: vec![prost_types::Any {
            type_url: format!("type.googleapis.com/virtax.{name}"),
            value: detail.encode_to_vec(),
        }],
    };
    Status::with_details(code, sentence, status.encode_to_vec().into())
}

fn missing(sentence: &str, name: &str, detail: &impl Message) -> Status {
    typed(Code::NotFound, sentence, name, detail)
}

fn conflict(sentence: &str, name: &str, detail: &impl Message) -> Status {
    typed(Code::FailedPrecondition, sentence, name, detail)
}

fn invalid(sentence: &str, name: &str, detail: &impl Message) -> Status {
    typed(Code::InvalidArgument, sentence, name, detail)
}

pub fn no_machine(id: &str) -> Status {
    missing("no such machine", "machine.NoSuchMachine", &model::NoSuchMachine { machine: id.to_owned() })
}

pub fn no_disk(id: &str) -> Status {
    missing("no such disk", "machine.NoSuchDisk", &model::NoSuchDisk { disk: id.to_owned() })
}

pub fn no_point(id: &str) -> Status {
    missing("no such point", "machine.NoSuchPoint", &model::NoSuchPoint { point: id.to_owned() })
}

pub fn no_network(id: &str) -> Status {
    missing("no such network", "machine.NoSuchNetwork", &model::NoSuchNetwork { network: id.to_owned() })
}

pub fn network_in_use(id: &str) -> Status {
    let detail = model::NetworkInUse { network: id.to_owned() };
    conflict("machines still have nets on the network", "machine.NetworkInUse", &detail)
}

pub fn no_port(id: &str) -> Status {
    missing("no such public port", "cluster.NoSuchPort", &virtax_cluster_proto::NoSuchPort { port: id.to_owned() })
}

/// `address` в отказе — только названный в запросе.
pub fn port_taken(port: u32, address: Option<String>) -> Status {
    let detail = virtax_cluster_proto::PortTaken { port, address };
    conflict("the port is taken", "cluster.PortTaken", &detail)
}

pub fn no_free_port(address: Option<String>) -> Status {
    let detail = virtax_cluster_proto::NoFreePort { address };
    typed(Code::ResourceExhausted, "no port is free", "cluster.NoFreePort", &detail)
}

/// `block` — диапазон сети, свободных адресов в котором нет.
pub fn no_address_free(block: &str) -> Status {
    let detail = virtax_cluster_proto::NoAddressFree { block: block.to_owned() };
    typed(Code::ResourceExhausted, "no address of the machines' block is free", "cluster.NoAddressFree", &detail)
}

pub fn no_device(name: &str) -> Status {
    missing(
        "the machine has no block or net of this name",
        "machine.NoSuchDevice",
        &model::NoSuchDevice { name: name.to_owned() },
    )
}

pub fn no_node(name: &str) -> Status {
    missing("no such node", "control.cluster.NoSuchNode", &api::NoSuchNode { node: name.to_owned() })
}

pub fn not_worker(name: &str) -> Status {
    invalid("the node is not a worker", "control.cluster.NotWorker", &api::NotWorker { node: name.to_owned() })
}

/// `toward` — куда идёт машина, пока она между фазами: тогда вызов стоит повторить.
pub fn wrong_phase(phase: model::Phase, wanted: model::Phase) -> Status {
    let toward = (wanted != phase).then(|| wanted.into());
    let detail = model::WrongPhase { phase: phase.into(), toward };
    conflict("the machine cannot do this in the phase it is in", "machine.WrongPhase", &detail)
}

pub fn address_taken(address: &str) -> Status {
    let detail = model::AddressTaken { address: address.to_owned() };
    conflict("another net in the cluster has the address", "machine.AddressTaken", &detail)
}

pub fn not_of_the_network(address: &str, range: &str) -> Status {
    let detail = model::NotOfTheNetwork { address: address.to_owned(), range: range.to_owned() };
    invalid("the address is not one of the network's range", "machine.NotOfTheNetwork", &detail)
}

pub fn disk_in_use(disk: &str, machine: &str) -> Status {
    let detail = model::DiskInUse { disk: disk.to_owned(), machine: machine.to_owned() };
    conflict("a machine has the disk as a block", "machine.DiskInUse", &detail)
}

pub fn disk_held(disk: &str, point: &str) -> Status {
    let detail = model::DiskHeld { disk: disk.to_owned(), point: point.to_owned() };
    conflict("a point still has the disk", "machine.DiskHeld", &detail)
}

pub fn disk_frozen(disk: &str) -> Status {
    let detail = model::DiskFrozen { disk: disk.to_owned() };
    conflict("a frozen disk can be copied, and no machine can have it as a block", "machine.DiskFrozen", &detail)
}

pub fn not_ready(what: model::not_ready::What) -> Status {
    conflict("it is still being made", "machine.NotReady", &model::NotReady { what: Some(what) })
}

pub fn never_ready(disk: &str, why: &str) -> Status {
    let detail = model::NeverReady { disk: disk.to_owned(), why: why.to_owned() };
    conflict("the disk could not be made, and never becomes ready", "machine.NeverReady", &detail)
}

pub fn point_failed(point: &str, why: &str) -> Status {
    let detail = model::PointFailed { point: point.to_owned(), why: why.to_owned() };
    conflict("the point could not be kept, and never becomes ready", "machine.PointFailed", &detail)
}

pub fn mismatch(device: &str) -> Status {
    let detail = model::Mismatch { device: device.to_owned() };
    conflict("the devices do not line up with the point the machine is to start from", "machine.Mismatch", &detail)
}

pub fn name_twice(name: &str) -> Status {
    invalid(
        "two devices of a machine have the same name",
        "machine.NameTwice",
        &model::NameTwice { name: name.to_owned() },
    )
}

pub fn nothing_to_run(disk: &str) -> Status {
    let sentence = "no command was given, and the boot disk was not made from an image that says what to run";
    invalid(sentence, "machine.NothingToRun", &model::NothingToRun { disk: disk.to_owned() })
}

pub fn no_init(machine: &str) -> Status {
    let detail = model::NoInit { machine: machine.to_owned() };
    conflict("nothing of virtax runs inside an efi machine", "machine.NoInit", &detail)
}

/// `asked` — адрес или машина, которых нет у этого воркера.
pub fn no_caller(asked: &str) -> Status {
    let detail = virtax_cluster_proto::NoSuchCaller { address: asked.to_owned() };
    missing("no machine on this worker has this address", "cluster.NoSuchCaller", &detail)
}

pub fn no_service(service: &str) -> Status {
    let detail = inside::NoSuchService { service: service.to_owned() };
    missing("the machine has no such guest service", "init.NoSuchService", &detail)
}

pub fn nothing_listens() -> Status {
    missing("nothing listens there inside the machine", "init.NothingListens", &inside::NothingListens {})
}

pub fn not_given(field: &str) -> Status {
    Status::invalid_argument(format!("the request leaves out {field}"))
}

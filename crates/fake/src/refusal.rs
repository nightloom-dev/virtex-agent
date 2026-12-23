//! Отказы в том виде, в каком их читает SDK: `google.rpc.Status` с одной деталью в `grpc-status-details-bin`.
//! Тексты и коды — из официальной подделки npm-пакета virtax 0.1.18 и `error.rs` крейта.

use prost::Message;
use tonic::{Code, Status};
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
            type_url: format!("type.googleapis.com/virtax.machine.{name}"),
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
    missing("no such machine", "NoSuchMachine", &model::NoSuchMachine { machine: id.to_owned() })
}

pub fn no_disk(id: &str) -> Status {
    missing("no such disk", "NoSuchDisk", &model::NoSuchDisk { disk: id.to_owned() })
}

pub fn no_point(id: &str) -> Status {
    missing("no such point", "NoSuchPoint", &model::NoSuchPoint { point: id.to_owned() })
}

pub fn no_network(id: &str) -> Status {
    missing("no such network", "NoSuchNetwork", &model::NoSuchNetwork { network: id.to_owned() })
}

pub fn no_device(name: &str) -> Status {
    missing(
        "the machine has no block or net of this name",
        "NoSuchDevice",
        &model::NoSuchDevice { name: name.to_owned() },
    )
}

pub fn wrong_phase(phase: model::Phase) -> Status {
    let detail = model::WrongPhase { phase: phase.into(), toward: None };
    conflict("the machine cannot do this in the phase it is in", "WrongPhase", &detail)
}

pub fn address_taken(address: &str) -> Status {
    let detail = model::AddressTaken { address: address.to_owned() };
    conflict("another net in the cluster has the address", "AddressTaken", &detail)
}

pub fn disk_in_use(disk: &str, machine: &str) -> Status {
    let detail = model::DiskInUse { disk: disk.to_owned(), machine: machine.to_owned() };
    conflict("a machine has the disk as a block", "DiskInUse", &detail)
}

pub fn disk_held(disk: &str, point: &str) -> Status {
    let detail = model::DiskHeld { disk: disk.to_owned(), point: point.to_owned() };
    conflict("a point still has the disk", "DiskHeld", &detail)
}

pub fn disk_frozen(disk: &str) -> Status {
    let detail = model::DiskFrozen { disk: disk.to_owned() };
    conflict("a frozen disk can be copied, and no machine can have it as a block", "DiskFrozen", &detail)
}

pub fn not_ready(what: model::not_ready::What) -> Status {
    conflict("it is still being made", "NotReady", &model::NotReady { what: Some(what) })
}

pub fn never_ready(disk: &str, why: &str) -> Status {
    let detail = model::NeverReady { disk: disk.to_owned(), why: why.to_owned() };
    conflict("the disk could not be made, and never becomes ready", "NeverReady", &detail)
}

pub fn point_failed(point: &str, why: &str) -> Status {
    let detail = model::PointFailed { point: point.to_owned(), why: why.to_owned() };
    conflict("the point could not be kept, and never becomes ready", "PointFailed", &detail)
}

pub fn mismatch(device: &str) -> Status {
    let detail = model::Mismatch { device: device.to_owned() };
    conflict("the devices do not line up with the point the machine is to start from", "Mismatch", &detail)
}

pub fn name_twice(name: &str) -> Status {
    invalid("two devices of a machine have the same name", "NameTwice", &model::NameTwice { name: name.to_owned() })
}

pub fn nothing_to_run(disk: &str) -> Status {
    let sentence = "no command was given, and the boot disk was not made from an image that says what to run";
    invalid(sentence, "NothingToRun", &model::NothingToRun { disk: disk.to_owned() })
}

pub fn no_init(machine: &str) -> Status {
    let detail = model::NoInit { machine: machine.to_owned() };
    conflict("nothing of virtax runs inside an efi machine", "NoInit", &detail)
}

pub fn not_given(field: &str) -> Status {
    Status::invalid_argument(format!("the request leaves out {field}"))
}

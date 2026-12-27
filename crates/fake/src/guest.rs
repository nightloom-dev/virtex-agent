//! Гость машины: память, которую снимает `Capture`, агент в ней (`Guard` и `virtax.init.Guest`) и настоящий агент на
//! unix-сокете. Правила `Guard` — из `guard-guest-host-ctrl.proto`; код агента взять нельзя (INV-6).

use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use contracts::lazarus as guard;
use contracts::virtax_init as init;
use contracts::{GUEST_SERVICE, guard as calls};
use prost::Message;
use prost::bytes::{Buf, BufMut};
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::Endpoint;
use tonic::{Request, Status};
use virtax_machine::proto::{Phase, UsesService};

use crate::{State, World, refusal};

const CONFIGURE: &str = "/virtax.init.Guest/Configure";
const HOOK: &str = "/virtax.init.Guest/Hook";
/// Сколько init ждёт ответа на `Configure` и `Hook`.
const INIT_WAITS: Duration = Duration::from_secs(5);

/// Память работающей машины.
#[derive(Clone, Default)]
pub(crate) struct Memory {
    /// Всё, что приложение выдавало наружу, выпущено оно или ещё удержано.
    pub(crate) written: Vec<String>,
    /// Счётчик ядра: записи на диски с начала жизни этой памяти.
    pub(crate) disk_writes: u64,
    /// Ядро создаёт его при первом чтении; живёт, пока жива память машины.
    boot_id: Option<String>,
    agent: Option<Agent>,
    /// Агент уже слушает сокет.
    listens: bool,
}

#[derive(Clone, Default)]
struct Agent {
    boot_id: String,
    run: String,
    term: u64,
    sealed: u64,
    released: u64,
    /// Запечатанные и не выпущенные эпохи.
    epochs: BTreeSet<u64>,
    /// Пакеты по порядку с эпохой, чья граница их накрыла.
    held: VecDeque<(String, Option<u64>)>,
}

impl Agent {
    fn admit(&mut self, term: u64) -> Result<(), Status> {
        if term < self.term {
            return Err(Status::aborted("term позади"));
        }
        self.term = term;
        Ok(())
    }

    /// Выпускает наружу всё до границы эпохи.
    fn drain(&mut self, epoch: u64, out: &mut Vec<String>) -> u32 {
        self.released = epoch;
        self.epochs.retain(|&sealed| sealed > epoch);
        let mut released = 0;
        while self.held.front().is_some_and(|(_, bound)| bound.is_some_and(|bound| bound <= epoch)) {
            out.extend(self.held.pop_front().map(|(packet, _)| packet));
            released += 1;
        }
        released
    }

    fn sealed_count(&self) -> u32 {
        count(self.held.iter().filter(|(_, bound)| bound.is_some()).count())
    }

    fn seal(&mut self, asked: guard::SealRequest) -> Result<guard::SealAnswer, Status> {
        self.admit(asked.term)?;
        if asked.epoch < self.sealed {
            return Err(Status::failed_precondition("эпоха позади"));
        }
        if asked.epoch > self.sealed {
            self.sealed = asked.epoch;
            self.epochs.insert(asked.epoch);
            for (_, bound) in &mut self.held {
                bound.get_or_insert(asked.epoch);
            }
        }
        Ok(guard::SealAnswer { held: self.sealed_count(), boot_id: self.boot_id.clone(), run: self.run.clone() })
    }

    fn release(&mut self, asked: guard::ReleaseRequest, out: &mut Vec<String>) -> Result<guard::ReleaseAnswer, Status> {
        if asked.run != self.run {
            return Err(Status::failed_precondition("эпоху запечатал другой запуск агента"));
        }
        if asked.term < self.term {
            return Err(Status::aborted("term позади"));
        }
        let unknown = asked.epoch > self.released && !self.epochs.contains(&asked.epoch);
        if asked.term > self.term || unknown {
            return Err(Status::failed_precondition("эпоха не запечатана"));
        }
        let released = if asked.epoch > self.released { self.drain(asked.epoch, out) } else { 0 };
        Ok(guard::ReleaseAnswer { released })
    }

    fn promote(&mut self, asked: guard::PromoteRequest, out: &mut Vec<String>) -> Result<guard::PromoteAnswer, Status> {
        self.admit(asked.term)?;
        if asked.epoch != self.sealed {
            return Err(Status::failed_precondition("последняя запечатанная эпоха другая"));
        }
        let released = if self.epochs.is_empty() { 0 } else { self.drain(asked.epoch, out) };
        Ok(guard::PromoteAnswer { released })
    }

    fn status(&self, disk_writes: u64) -> guard::StatusAnswer {
        let held = count(self.held.len());
        guard::StatusAnswer {
            term: self.term,
            sealed: self.sealed,
            released: self.released,
            held_packets: held,
            unsealed_packets: held - self.sealed_count(),
            boot_id: self.boot_id.clone(),
            disk_writes: Some(disk_writes),
            ..guard::StatusAnswer::default()
        }
    }

    fn answer(
        &mut self,
        method: &str,
        said: &[u8],
        disk_writes: u64,
        out: &mut Vec<String>,
    ) -> Result<Vec<u8>, Status> {
        fn read<M: Message + Default>(said: &[u8]) -> Result<M, Status> {
            M::decode(said).map_err(|error| Status::internal(error.to_string()))
        }
        Ok(match method {
            calls::SEAL => self.seal(read(said)?)?.encode_to_vec(),
            calls::RELEASE => self.release(read(said)?, out)?.encode_to_vec(),
            calls::PROMOTE => self.promote(read(said)?, out)?.encode_to_vec(),
            calls::STATUS => self.status(disk_writes).encode_to_vec(),
            CONFIGURE => init::ConfigureAnswer { configured: true }.encode_to_vec(),
            HOOK => init::HookAnswer { done: true }.encode_to_vec(),
            _ => return Err(Status::unimplemented(format!("агент не знает вызова {method}"))),
        })
    }
}

fn count(packets: usize) -> u32 {
    u32::try_from(packets).unwrap_or(u32::MAX)
}

/// Что init говорит агенту: вызов и его сообщение.
pub(crate) type Told = (&'static str, Vec<u8>);

pub(crate) fn configure(machine: &str, service: &UsesService, why: init::Why) -> Told {
    let config = service.config.clone().unwrap_or_default();
    let request = init::ConfigureRequest { config, machine: machine.to_owned(), why: why.into() };
    (CONFIGURE, request.encode_to_vec())
}

impl State {
    fn guest_service(&self, id: &str) -> Option<&UsesService> {
        let inside = self.machines.get(id)?.inside.as_ref()?;
        inside.services.iter().find(|service| service.service == GUEST_SERVICE)
    }

    /// Запускает и гасит агента в памяти по списку сервисов машины. `true` — агент только что запущен.
    pub(crate) fn run_agent(&mut self, id: &str) -> bool {
        let wanted = self.guest_service(id).is_some();
        let fresh = wanted && self.memory.get(id).is_some_and(|memory| memory.agent.is_none());
        let ids = fresh.then(|| (self.new_id("boot"), self.new_id("run")));
        if let Some(memory) = self.memory.get_mut(id) {
            if !wanted {
                (memory.agent, memory.listens) = (None, false);
            } else if let Some((boot, run)) = ids {
                let boot_id = memory.boot_id.get_or_insert(boot).clone();
                memory.agent = Some(Agent { boot_id, run, ..Agent::default() });
            }
        }
        fresh
    }

    /// Машина запустилась: из памяти точки или с нуля. `Some`, если есть агент; `true` — init зовёт у него хук:
    /// он из точки и уже слушал. Иначе — `Configure`.
    pub(crate) fn boot(&mut self, id: &str) -> Option<bool> {
        // Запустившаяся из точки больше не из неё: дальше она живёт своей памятью.
        if let Some(machine) = self.machines.get_mut(id) {
            machine.from = None;
        }
        if let Some(memory) = self.unstarted.remove(id) {
            self.memory.insert(id.to_owned(), memory);
        }
        let restored = self.memory.contains_key(id);
        self.memory.entry(id.to_owned()).or_default();
        let fresh = self.run_agent(id);
        self.guest_service(id)?;
        Some(restored && !fresh && self.memory.get(id).is_some_and(|memory| memory.listens))
    }

    pub(crate) fn listens(&self, id: &str) -> bool {
        self.memory.get(id).is_some_and(|memory| memory.listens)
    }

    pub(crate) fn running(&self, id: &str) -> Result<(), Status> {
        let machine = self.machines.get(id).ok_or_else(|| refusal::no_machine(id))?;
        match machine.phase() {
            Phase::Running => Ok(()),
            phase => Err(refusal::wrong_phase(phase, machine.wanted())),
        }
    }

    /// Приложение машины отдаёт пакет наружу. Без агента он уходит сразу.
    pub(crate) fn packet(&mut self, id: &str, packet: String) -> Result<(), Status> {
        self.running(id)?;
        if self.agent_socket.is_some() && self.guest_service(id).is_some() {
            return Err(Status::failed_precondition("пакеты настоящего агента идут через его ядро"));
        }
        let cut = self.cut_off(id);
        let memory = self.memory.get_mut(id).ok_or_else(refusal::nothing_listens)?;
        memory.written.push(packet.clone());
        match &mut memory.agent {
            Some(agent) => agent.held.push_back((packet, None)),
            // С воркера без сети не уходит ничего.
            None if cut => {}
            None => self.sent.entry(id.to_owned()).or_default().push(packet),
        }
        Ok(())
    }
}

impl World {
    /// Один вызов guest-сервиса машины: сообщения идут байтами, как через `Inside/Call` и `Hosted/Call`.
    pub(crate) async fn call(&self, id: &str, service: &str, method: &str, said: Vec<u8>) -> Result<Vec<u8>, Status> {
        let socket = {
            let mut state = self.lock();
            state.running(id)?;
            // Для узла управления она работает, а на воркере её нет.
            if state.stranded(id) {
                return Err(refusal::no_caller(id));
            }
            let inside = state.machines.get(id).and_then(|machine| machine.inside.as_ref());
            let inside = inside.ok_or_else(|| refusal::no_init(id))?;
            if !inside.services.iter().any(|used| used.service == service) {
                return Err(refusal::no_service(service));
            }
            if service != GUEST_SERVICE {
                return Err(refusal::nothing_listens());
            }
            if !state.memory.get(id).is_some_and(|memory| memory.listens) {
                return Err(refusal::nothing_listens());
            }
            match state.agent_socket.clone() {
                Some(socket) => socket,
                None => {
                    let cut = state.cut_off(id);
                    let State { memory, sent, .. } = &mut *state;
                    let memory = memory.get_mut(id).ok_or_else(refusal::nothing_listens)?;
                    let agent = memory.agent.as_mut().ok_or_else(refusal::nothing_listens)?;
                    let mut lost = Vec::new();
                    let out = if cut { &mut lost } else { sent.entry(id.to_owned()).or_default() };
                    return agent.answer(method, &said, memory.disk_writes, out);
                }
            }
        };
        over_socket(&socket, method, said).await
    }

    /// init здоровается с агентом: новый слушает только через `Delays::guest`, поднятый из точки — сразу. `Configure`
    /// несёт конфиг на тот момент, когда агент начал слушать.
    pub(crate) fn greet(self: &Arc<Self>, state: &mut State, id: String, hook: bool) {
        let Some(memory) = state.memory.get(&id) else { return };
        let Some(run) = memory.agent.as_ref().map(|agent| agent.run.clone()) else { return };
        // Слушающему слово встаёт в очередь сразу, чтобы смена конфига его не обогнала.
        if memory.listens {
            return self.welcome(state, &id, &run, hook);
        }
        let world = self.clone();
        self.later(state.delays.guest, move |state| world.welcome(state, &id, &run, hook));
    }

    /// Агент этого запуска слушает: первое слово ему.
    fn welcome(self: &Arc<Self>, state: &mut State, id: &str, run: &str, hook: bool) {
        let Some(service) = state.guest_service(id) else { return };
        let told = if hook {
            let moment = init::Hook::AfterStartFromPoint.into();
            (HOOK, init::HookRequest { moment }.encode_to_vec())
        } else {
            configure(id, service, init::Why::Started)
        };
        // Агента за это время могли перезапустить: у нового свой срок.
        let memory = state.memory.get_mut(id);
        let Some(memory) = memory.filter(|m| m.agent.as_ref().is_some_and(|agent| agent.run == run)) else {
            return;
        };
        memory.listens = true;
        self.say(state, id, told);
    }

    /// Ставит слово init в очередь машины: агент получает их по одному и в этом порядке. Не ответил или отказал —
    /// virtax идёт дальше без него.
    pub(crate) fn say(self: &Arc<Self>, state: &mut State, id: &str, (method, said): Told) {
        let before = state.words.remove(id);
        let (world, machine) = (self.clone(), id.to_owned());
        let word = tokio::spawn(async move {
            if let Some(before) = before {
                // Ошибка — прошлое слово упало: это уже видно в его задаче.
                let _ = before.await;
            }
            let _ = tokio::time::timeout(INIT_WAITS, world.call(&machine, GUEST_SERVICE, method, said)).await;
        });
        state.words.insert(id.to_owned(), word);
    }
}

async fn over_socket(socket: &Path, method: &str, said: Vec<u8>) -> Result<Vec<u8>, Status> {
    let method = PathAndQuery::try_from(method).map_err(|_| Status::invalid_argument("не путь вызова"))?;
    let endpoint = Endpoint::from_shared(format!("unix://{}", socket.display()));
    let endpoint = endpoint.map_err(|error| Status::internal(error.to_string()))?;
    let channel = endpoint.connect().await.map_err(|_| refusal::nothing_listens())?;
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready().await.map_err(|_| refusal::nothing_listens())?;
    Ok(grpc.unary(Request::new(said), method, Bytes).await?.into_inner())
}

/// Сообщения как есть: подделка их не разбирает.
struct Bytes;

impl Codec for Bytes {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = Bytes;
    type Decoder = Bytes;

    fn encoder(&mut self) -> Bytes {
        Bytes
    }

    fn decoder(&mut self) -> Bytes {
        Bytes
    }
}

impl Encoder for Bytes {
    type Item = Vec<u8>;
    type Error = Status;

    fn encode(&mut self, item: Vec<u8>, out: &mut EncodeBuf<'_>) -> Result<(), Status> {
        out.put_slice(&item);
        Ok(())
    }
}

impl Decoder for Bytes {
    type Item = Vec<u8>;
    type Error = Status;

    fn decode(&mut self, from: &mut DecodeBuf<'_>) -> Result<Option<Vec<u8>>, Status> {
        let length = from.remaining();
        Ok(Some(from.copy_to_bytes(length).to_vec()))
    }
}

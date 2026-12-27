//! `Machine` и `Inside/Services`.

use std::net::Ipv4Addr;
use std::ops::RangeInclusive;

use contracts::virtax_init::Why;
use tonic::Streaming;
use tonic::codegen::BoxStream;
use tonic::{Request, Response, Status};
use virtax_cluster_proto::{Placed, Wanted};
use virtax_control_api::cluster::{self as events, changed::Of, event::What};
use virtax_control_api::inside::{self, ServicesRequest, inside_server::Inside};
use virtax_control_api::machine::{self as api, machine_server::Machine};
use virtax_machine::proto::{self as model, Phase, device::Kind as Device, not_ready, start::From};

use crate::guest::configure;
use crate::{Api, State, WORKERS, describe, hosted, matches, now, refusal};

pub(crate) const STOPPED: &str = "its machine stopped before the point's state was kept";
const REMOVED: &str = "its machine was removed before the point's state was kept";

impl State {
    /// Событие `Changed` машины.
    pub(crate) fn changed(&mut self, id: &str) {
        self.happen(What::Changed(events::Changed { of: Of::Machine.into(), id: id.to_owned(), gone: false }));
    }

    fn machine(&mut self, id: &str) -> Result<&mut Placed, Status> {
        self.machines.get_mut(id).ok_or_else(|| refusal::no_machine(id))
    }

    /// Машина, у которой этот диск блоком.
    pub(crate) fn user(&self, disk: &str) -> Option<&str> {
        let mut machines = self.machines.values();
        let user = machines.find(|m| devices(m).any(|d| matches!(d, Device::Block(b) if b.disk == disk)));
        user.map(|m| m.id.as_str())
    }

    /// Блоки машины: имя и диск.
    pub(crate) fn blocks(&self, id: &str) -> impl Iterator<Item = (&str, &str)> {
        self.machines.get(id).into_iter().flat_map(devices).filter_map(|d| match d {
            Device::Block(block) => Some((block.name.as_str(), block.disk.as_str())),
            Device::Net(_) => None,
        })
    }

    pub(crate) fn write_disk(&mut self, id: &str) -> Result<(), Status> {
        self.running(id)?;
        self.memory.get_mut(id).ok_or_else(refusal::nothing_listens)?.disk_writes += 1;
        let disks: Vec<String> = self.blocks(id).map(|(_, disk)| disk.to_owned()).collect();
        for disk in disks {
            self.ids += 1;
            self.contents.insert(disk, self.ids);
        }
        Ok(())
    }

    /// Есть ли среди названных блоков диск не с тем содержимым, что у одноимённого диска точки. `Create` этого не
    /// проверяет, как и virtax.
    fn differs(&self, point: &str, asked: &[model::Device]) -> bool {
        let Some(point) = self.points.get(point) else { return false };
        asked.iter().any(|device| {
            let Some(Device::Block(block)) = &device.kind else { return false };
            let kept = point.disks.iter().find(|kept| kept.name == block.name);
            kept.is_some_and(|kept| self.contents.get(&kept.disk) != self.contents.get(&block.disk))
        })
    }

    fn taken(&self, address: &str) -> bool {
        let mut nets = self.machines.values().flat_map(devices);
        nets.any(|d| matches!(d, Device::Net(n) if n.address.as_deref() == Some(address)))
    }

    /// Проверяет устройства новой машины по порядку и раздаёт адреса тем сетевым картам, где их не назвали.
    fn plug(&self, asked: Vec<model::Device>) -> Result<Vec<model::Device>, Status> {
        let mut plugged: Vec<model::Device> = Vec::new();
        for device in asked {
            let mut kind = device.kind.ok_or_else(|| refusal::not_given("devices.kind"))?;
            let name = name_of(&kind);
            if plugged.iter().filter_map(|d| d.kind.as_ref()).any(|other| name_of(other) == name) {
                return Err(refusal::name_twice(name));
            }
            let others = || plugged.iter().filter_map(|d| d.kind.as_ref());
            match &mut kind {
                Device::Block(block) => {
                    let id = &block.disk;
                    let disk = self.disks.get(id).ok_or_else(|| refusal::no_disk(id))?;
                    if let Some(why) = &disk.failed {
                        return Err(refusal::never_ready(id, why));
                    }
                    if !disk.ready {
                        return Err(refusal::not_ready(not_ready::What::Disk(id.clone())));
                    }
                    if disk.frozen {
                        return Err(refusal::disk_frozen(id));
                    }
                    let here = others().any(|d| matches!(d, Device::Block(b) if b.disk == *id));
                    if here || self.user(id).is_some() {
                        return Err(refusal::disk_in_use(id, self.user(id).unwrap_or_default()));
                    }
                }
                Device::Net(net) => {
                    let network = self.networks.get(&net.network);
                    let network = network.ok_or_else(|| refusal::no_network(&net.network))?;
                    let range = network.range.as_deref().unwrap_or_default();
                    let block = block(range);
                    let used = |address: &str| {
                        self.taken(address)
                            || others().any(|d| matches!(d, Device::Net(n) if n.address.as_deref() == Some(address)))
                    };
                    match &net.address {
                        Some(address) if block.as_ref().is_some_and(|block| !nameable(block, address)) => {
                            return Err(refusal::not_of_the_network(address, range));
                        }
                        Some(address) if used(address) => return Err(refusal::address_taken(address)),
                        Some(_) => {}
                        None => {
                            net.address = match block {
                                // Сам virtax раздаёт и те адреса, что назвать нельзя (A-44).
                                Some(block) => {
                                    let free = block.map(|a| Ipv4Addr::from(a).to_string()).find(|a| !used(a));
                                    Some(free.ok_or_else(|| refusal::no_address_free(range))?)
                                }
                                None => (2..).map(|n| format!("10.232.0.{n}")).find(|a| !used(a)),
                            };
                        }
                    }
                }
            }
            plugged.push(model::Device { kind: Some(kind) });
        }
        Ok(plugged)
    }

    fn create(&mut self, request: api::CreateRequest) -> Result<Placed, Status> {
        let from = request.start.and_then(|start| start.from).ok_or_else(|| refusal::not_given("start"))?;
        let mut machine = Placed {
            on: request.on.or_else(|| Some(WORKERS[0].to_owned())),
            phase: Phase::Stopped.into(),
            wanted: Phase::Running.into(),
            made: now(),
            ..Placed::default()
        };
        let mut asked = request.devices;
        let (boot, size, kind, inside) = match from {
            From::Oci(oci) => (oci.disk, oci.size, model::Kind::Oci, oci.inside),
            From::Efi(efi) => (efi.disk, efi.size, model::Kind::Efi, None),
            From::Point(from) => {
                let point = self.points.get(&from.point).ok_or_else(|| refusal::no_point(&from.point))?;
                if let Some(why) = &point.failed {
                    return Err(refusal::point_failed(&point.id, why));
                }
                if !point.ready {
                    return Err(refusal::not_ready(not_ready::What::Point(point.id.clone())));
                }
                let shape = point.shape.clone().unwrap_or_default();
                // Каждое устройство точки, кроме загрузочного, называют явно: тем же именем и того же вида, сеть может быть другой.
                for device in shape.devices.iter().filter_map(|d| d.kind.as_ref()) {
                    let name = name_of(device);
                    if name != "boot" && !asked.iter().filter_map(|d| d.kind.as_ref()).any(|d| lines_up(device, d)) {
                        return Err(refusal::mismatch(name));
                    }
                }
                machine.shape = Some(shape);
                machine.inside = point.inside.clone();
                machine.labels = point.labels.clone();
                machine.tags = point.tags.clone();
                machine.from = Some(from.point);
                (from.disk, None, model::Kind::Oci, None)
            }
        };
        // Порядок узла управления: есть ли что запускать, потом готовы ли диски.
        if machine.from.is_none() && kind == model::Kind::Oci {
            let disk = self.disks.get(&boot).ok_or_else(|| refusal::no_disk(&boot))?;
            let says = disk.says.clone().unwrap_or_default();
            let mut inside = inside.unwrap_or_default();
            let run = inside.run.get_or_insert_default();
            if run.command.is_empty() {
                run.command = says.command;
            }
            if run.command.is_empty() {
                return Err(refusal::nothing_to_run(&boot));
            }
            if run.args.is_empty() {
                run.args = says.args;
            }
            run.workdir = run.workdir.take().or(says.workdir);
            let env = &mut inside.environment.get_or_insert_default().env;
            for (name, text) in says.env {
                let value = model::EnvValue { env_value: Some(model::env_value::EnvValue::Value(text)) };
                env.entry(name).or_insert(value);
            }
            machine.inside = Some(inside);
        }
        let block = model::BlockDevice { name: "boot".to_owned(), disk: boot.clone(), mount_at: None };
        asked.insert(0, model::Device { kind: Some(Device::Block(block)) });
        let devices = self.plug(asked)?;
        let wrong_disk = machine.from.as_ref().is_some_and(|point| self.differs(point, &devices));
        if machine.from.is_none() {
            let size = size.ok_or_else(|| refusal::not_given("size"))?;
            let most = size.most.unwrap_or_default();
            let most = model::Most { cpus: most.cpus.unwrap_or(size.cpus), memory: most.memory.unwrap_or(size.memory) };
            machine.shape = Some(model::Shape {
                cpus: size.cpus,
                memory: size.memory,
                most: Some(most),
                kind: kind.into(),
                devices: Vec::new(),
            });
        }
        if let Some(shape) = &mut machine.shape {
            shape.devices = devices;
        }
        describe(&mut machine.name, &mut machine.labels, &mut machine.tags, request.described);
        machine.id = self.new_id("mch");
        if wrong_disk {
            self.wrong_disks.insert(machine.id.clone());
        }
        if let Some(memory) = machine.from.as_ref().and_then(|point| self.snapshots.get(point)) {
            self.unstarted.insert(machine.id.clone(), memory.clone());
        }
        // Машина из точки стоит на её слоях.
        if let Some(chain) = machine.from.as_ref().and_then(|point| self.faults.kept.get(point)) {
            self.faults.chains.insert(machine.id.clone(), chain.clone());
        }
        // Ответ `Create` — ещё `stopped`; запуск следует за ним.
        self.happen(What::MachineCreated(events::MachineCreated { machine: machine.id.clone() }));
        self.machines.insert(machine.id.clone(), machine.clone());
        Ok(machine)
    }

    fn stop(&mut self, id: &str) -> Result<Wanted, Status> {
        let machine = self.machine(id)?;
        let asked = machine.wanted != i32::from(Phase::Stopped);
        machine.wanted = Phase::Stopped.into();
        // Не запускавшаяся уже стоит: фазу она менять не будет, и воркер у неё забирают сразу.
        if machine.phase() == Phase::Stopped {
            machine.on = None;
        }
        if asked {
            self.changed(id);
        }
        Ok(Wanted { machine: id.to_owned(), wanted: Phase::Stopped.into(), gently: None })
    }

    /// Машина доходит до того, чего от неё хотят, если её за это время не удалили. Ответ — как у `boot`.
    pub(crate) fn arrive(&mut self, id: &str) -> Option<bool> {
        // Без связи воркер ничего не делает, а застрявшую машину не трогает вовсе.
        if self.cut_off(id) || self.stranded(id) {
            return None;
        }
        let machine = self.machines.get_mut(id).filter(|m| m.phase != m.wanted)?;
        let (from, to) = (machine.phase, machine.wanted);
        machine.phase = to;
        // Остановленная машина ни на каком воркере не стоит.
        if to == i32::from(Phase::Stopped) {
            machine.on = None;
        }
        self.happen(What::MachinePhase(events::MachinePhase { machine: id.to_owned(), from, to }));
        if to == i32::from(Phase::Stopped) {
            self.forget_memory(id);
            // Что не успело стать готовым до самой остановки, уже не станет.
            self.fail_points(id, STOPPED);
            return None;
        }
        self.boot(id)
    }

    fn remove(&mut self, id: &str) -> Result<api::RemoveAnswer, Status> {
        let found = self.machine(id)?;
        let (phase, wanted, on) = (found.phase(), found.wanted(), found.on.clone());
        if matches!(phase, Phase::Running | Phase::Paused) && !self.dead(on.as_deref()) {
            return Err(refusal::wrong_phase(phase, wanted));
        }
        let machine = self.machines.remove(id).ok_or_else(|| refusal::no_machine(id))?;
        let left = devices(&machine).filter_map(|d| match d {
            Device::Block(block) => Some(block.disk.clone()),
            Device::Net(_) => None,
        });
        let answer = api::RemoveAnswer { removed: id.to_owned(), left: left.collect() };
        match on.filter(|on| self.unreachable(Some(on))) {
            Some(on) => {
                self.faults.orphans.insert(id.to_owned(), on);
            }
            None => self.forget_memory(id),
        }
        // Порт остаётся за владельцем, без цели — тем же коммитом.
        let mut happened = vec![What::MachineRemoved(events::MachineRemoved { machine: id.to_owned() })];
        for port in self.ports.values_mut().filter(|p| p.to.as_ref().is_some_and(|to| to.machine == id)) {
            port.to = None;
            happened.push(What::Changed(events::Changed { of: Of::Port.into(), id: port.id.clone(), gone: false }));
        }
        self.happen_together(happened);
        self.fail_points(id, REMOVED);
        Ok(answer)
    }

    /// Снимает сетевую карту; блоки подделка снимать не умеет.
    fn unplug(&mut self, id: &str, name: &str) -> Result<Placed, Status> {
        let machine = self.machine(id)?;
        let shape = machine.shape.get_or_insert_default();
        let found = shape.devices.iter().position(|d| d.kind.as_ref().is_some_and(|kind| name_of(kind) == name));
        let found = found.ok_or_else(|| refusal::no_device(name))?;
        if !matches!(shape.devices[found].kind, Some(Device::Net(_))) {
            return Err(Status::unimplemented("подделка снимает только сетевые карты"));
        }
        shape.devices.remove(found);
        let machine = machine.clone();
        self.changed(id);
        Ok(machine)
    }

    fn egress(&mut self, request: api::EgressRequest) -> Result<Placed, Status> {
        let machine = self.machine(&request.machine)?;
        let devices = machine.shape.iter_mut().flat_map(|shape| &mut shape.devices);
        let net = devices
            .filter_map(|d| match &mut d.kind {
                Some(Device::Net(net)) if net.name == request.net => Some(net),
                _ => None,
            })
            .next()
            .ok_or_else(|| refusal::no_device(&request.net))?;
        net.egress = request.egress;
        Ok(machine.clone())
    }
}

/// Блоки и сетевые карты машины; загрузочный блок первым.
fn devices(machine: &Placed) -> impl Iterator<Item = &Device> {
    machine.shape.iter().flat_map(|shape| &shape.devices).filter_map(|d| d.kind.as_ref())
}

pub(crate) fn has_net(machine: &Placed, name: &str) -> bool {
    devices(machine).any(|d| matches!(d, Device::Net(net) if net.name == name))
}

/// Адреса блока `a.b.c.d/n`; у сети без диапазона — `None`.
fn block(range: &str) -> Option<RangeInclusive<u32>> {
    let (address, prefix) = range.split_once('/')?;
    let address = u32::from(address.parse::<Ipv4Addr>().ok()?);
    let host = u32::MAX.checked_shr(prefix.parse().ok()?).unwrap_or(0);
    Some(address & !host..=address | host)
}

/// Можно ли назвать этот адрес карте: в блоке и не первый, не второй и не последний.
fn nameable(block: &RangeInclusive<u32>, address: &str) -> bool {
    address.parse::<Ipv4Addr>().is_ok_and(|address| {
        let address = u32::from(address);
        address > block.start().saturating_add(1) && address < *block.end()
    })
}

/// Годится ли названное устройство на место того, что было у точки.
fn lines_up(kept: &Device, given: &Device) -> bool {
    match (kept, given) {
        (Device::Block(kept), Device::Block(given)) => kept.name == given.name,
        (Device::Net(kept), Device::Net(given)) => kept.name == given.name,
        _ => false,
    }
}

fn name_of(device: &Device) -> &str {
    match device {
        Device::Block(block) => &block.name,
        Device::Net(net) => &net.name,
    }
}

#[tonic::async_trait]
impl Machine for Api {
    async fn create(&self, request: Request<api::CreateRequest>) -> Result<Response<Placed>, Status> {
        let delay = self.0.lock().delays.start;
        let machine = self.0.change(|state| state.create(request.into_inner()))?;
        let id = machine.id.clone();
        let world = self.0.clone();
        self.0.later(delay, move |state| {
            if let Some(hook) = state.arrive(&id) {
                world.greet(state, id, hook);
            }
        });
        Ok(Response::new(machine))
    }

    async fn get(&self, request: Request<api::GetRequest>) -> Result<Response<Placed>, Status> {
        let machine = self.0.lock().machine(&request.into_inner().machine)?.clone();
        Ok(Response::new(machine))
    }

    async fn list(&self, request: Request<api::ListRequest>) -> Result<Response<api::ListAnswer>, Status> {
        let asked = request.into_inner();
        let state = self.0.lock();
        let machines = state.machines.values().filter(|m| {
            asked.on.as_ref().is_none_or(|on| m.on.as_ref() == Some(on))
                && asked.phase.is_none_or(|phase| m.phase == phase)
                && asked.kind.is_none_or(|kind| m.shape.as_ref().is_some_and(|shape| shape.kind == kind))
                && asked
                    .network
                    .as_ref()
                    .is_none_or(|network| devices(m).any(|d| matches!(d, Device::Net(n) if n.network == *network)))
                && asked
                    .disk
                    .as_ref()
                    .is_none_or(|disk| devices(m).any(|d| matches!(d, Device::Block(b) if b.disk == *disk)))
                && matches(asked.matching.as_ref(), &m.name, &m.labels, &m.tags)
        });
        Ok(Response::new(api::ListAnswer { machines: machines.cloned().collect() }))
    }

    async fn update(&self, request: Request<api::UpdateRequest>) -> Result<Response<Placed>, Status> {
        let request = request.into_inner();
        let machine = self.0.change(|state| {
            let machine = state.machine(&request.machine)?;
            let before = machine.clone();
            describe(&mut machine.name, &mut machine.labels, &mut machine.tags, request.described);
            let machine = machine.clone();
            if machine != before {
                state.changed(&machine.id);
            }
            Ok::<_, Status>(machine)
        })?;
        Ok(Response::new(machine))
    }

    async fn stop(&self, request: Request<api::StopRequest>) -> Result<Response<Wanted>, Status> {
        let delay = self.0.lock().delays.stop;
        let wanted = self.0.change(|state| state.stop(&request.into_inner().machine))?;
        let id = wanted.machine.clone();
        // Остановившейся машине говорить нечего.
        self.0.later(delay, move |state| {
            let _ = state.arrive(&id);
        });
        Ok(Response::new(wanted))
    }

    async fn remove(&self, request: Request<api::RemoveRequest>) -> Result<Response<api::RemoveAnswer>, Status> {
        self.0.change(|state| state.remove(&request.into_inner().machine)).map(Response::new)
    }

    async fn capture(&self, request: Request<api::CaptureRequest>) -> Result<Response<model::Point>, Status> {
        let request = request.into_inner();
        let delays = self.0.lock().delays;
        let point = self.0.change(|state| {
            let machine = state.machine(&request.machine)?.clone();
            if machine.phase() == Phase::Stopped {
                return Err(refusal::wrong_phase(Phase::Stopped, machine.wanted()));
            }
            Ok(state.capture(&machine, request.described))
        })?;
        // Ответ — это «принято»; сам снимок делается позже и снаружи виден только по `Ready`.
        let id = point.id.clone();
        let taken = id.clone();
        self.0.later(delays.taken, move |state| {
            state.snapshot(&taken);
        });
        self.0.later(delays.taken.saturating_add(delays.ready), move |state| state.keep(&id));
        Ok(Response::new(point))
    }

    async fn unplug(&self, request: Request<api::UnplugRequest>) -> Result<Response<Placed>, Status> {
        let request = request.into_inner();
        self.0.change(|state| state.unplug(&request.machine, &request.name)).map(Response::new)
    }

    async fn egress(&self, request: Request<api::EgressRequest>) -> Result<Response<Placed>, Status> {
        self.0.change(|state| state.egress(request.into_inner())).map(Response::new)
    }
}

#[tonic::async_trait]
impl Inside for Api {
    async fn services(&self, request: Request<ServicesRequest>) -> Result<Response<Placed>, Status> {
        let request = request.into_inner();
        let machine = self.0.change(|state| {
            let machine = state.machine(&request.machine)?;
            let inside = machine.inside.as_mut().ok_or_else(|| refusal::no_init(&request.machine))?;
            let before = std::mem::replace(&mut inside.services, request.services);
            let machine = machine.clone();
            // Ответа агента `Services` не ждёт.
            if state.run_agent(&machine.id) {
                self.0.greet(state, machine.id.clone(), false);
            } else if state.listens(&machine.id) {
                let services = machine.inside.iter().flat_map(|inside| &inside.services);
                let changed = services
                    .filter(|used| used.service == contracts::GUEST_SERVICE)
                    .find(|used| !before.contains(used));
                if let Some(used) = changed {
                    let told = configure(&machine.id, used, Why::ConfigChanged);
                    tokio::spawn(self.0.clone().tell(machine.id.clone(), told));
                }
            }
            Ok::<_, Status>(machine)
        })?;
        Ok(Response::new(machine))
    }

    async fn call(
        &self,
        request: Request<Streaming<inside::CallRequest>>,
    ) -> Result<Response<BoxStream<inside::Chunk>>, Status> {
        hosted::inside_call(&self.0, request.into_inner()).await
    }
}

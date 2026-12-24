//! `Port` и `Network`. Соединения подделка не носит: говорит, что увидел бы клиент.

use tonic::{Request, Response, Status};
use virtax_cluster_proto::{Protocol, PublicPort, Target};
use virtax_control_api::cluster::{self as events, changed::Of, event::What};
use virtax_control_api::network::{self as networks, network_server::Network as Networks};
use virtax_control_api::port::{self as ports, port_server::Port as Ports};
use virtax_machine::proto::{self as model, Network, Phase, device, port_or_range::PortOrRange};

use crate::{Api, Fake, State, describe, matches, now, refusal};

/// Единственный внешний адрес подделки (из сети для документации).
const ADDRESS: &str = "203.0.113.1";
/// Отсюда раздаются порты, номер которых не назвали.
const FIRST_PORT: u32 = 10_000;

/// Что увидит клиент, соединяющийся с публичным портом (ADR-0017).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Порт без цели: `RST`, открытое соединение рвётся.
    Refused,
    /// Цель не работает: пакеты пропадают, открытое соединение живёт.
    Silent,
    /// Доходит до машины.
    Machine(String),
}

impl State {
    fn reach(&self, port: &PublicPort) -> Reach {
        let Some(to) = &port.to else { return Reach::Refused };
        let machine = self.machines.get(&to.machine).filter(|m| m.phase() == Phase::Running);
        if machine.is_some() && self.memory.contains_key(&to.machine) && !self.cut_off(&to.machine) {
            Reach::Machine(to.machine.clone())
        } else {
            Reach::Silent
        }
    }

    /// Дописывает в историю портов то, что изменилось.
    pub(crate) fn note_reach(&mut self) {
        let now: Vec<_> = self.ports.values().map(|port| (port.id.clone(), self.reach(port))).collect();
        for (port, reach) in now {
            let seen = self.reached.entry(port).or_default();
            if seen.last() != Some(&reach) {
                seen.push(reach);
            }
        }
    }

    fn port_changed(&mut self, id: &str) {
        self.happen(What::Changed(events::Changed { of: Of::Port.into(), id: id.to_owned(), gone: false }));
    }

    fn check_target(&self, to: Option<&Target>) -> Result<(), Status> {
        let Some(to) = to else { return Ok(()) };
        let machine = self.machines.get(&to.machine).ok_or_else(|| refusal::no_machine(&to.machine))?;
        let mut devices = machine.shape.iter().flat_map(|shape| &shape.devices).filter_map(|d| d.kind.as_ref());
        devices
            .any(|d| matches!(d, device::Kind::Net(net) if net.name == to.net))
            .then_some(())
            .ok_or_else(|| refusal::no_device(&to.net))
    }

    fn allocate(&mut self, request: ports::AllocateRequest) -> Result<PublicPort, Status> {
        self.check_target(request.to.as_ref())?;
        let asked = request.address;
        let address = asked.clone().unwrap_or_else(|| ADDRESS.to_owned());
        let protocol = Protocol::try_from(request.protocol).unwrap_or(Protocol::Tcp);
        let free = |port: &u32| {
            !self.ports.values().any(|p| p.address == address && p.port == *port && p.protocol() == protocol)
        };
        let port = match request.port.and_then(|asked| asked.port_or_range) {
            Some(PortOrRange::Port(one)) => Some(one).filter(free).ok_or_else(|| refusal::port_taken(one, asked))?,
            Some(PortOrRange::Ports(span)) => {
                (span.from..=span.to).find(free).ok_or_else(|| refusal::no_free_port(asked))?
            }
            None => (FIRST_PORT..=u32::from(u16::MAX)).find(free).ok_or_else(|| refusal::no_free_port(asked))?,
        };
        let mut given = PublicPort {
            id: self.new_id("prt"),
            range: request.range,
            address,
            port,
            protocol: protocol.into(),
            to: request.to,
            from: request.from.map(|from| from.blocks).unwrap_or_default(),
            made: now(),
            ..PublicPort::default()
        };
        describe(&mut given.name, &mut given.labels, &mut given.tags, request.described);
        self.ports.insert(given.id.clone(), given.clone());
        self.port_changed(&given.id);
        Ok(given)
    }

    fn port(&mut self, id: &str) -> Result<&mut PublicPort, Status> {
        self.ports.get_mut(id).ok_or_else(|| refusal::no_port(id))
    }
}

impl Fake {
    /// Что увидел бы клиент порта сейчас; `None` — порта нет.
    pub fn reach(&self, port: &str) -> Option<Reach> {
        let state = self.world.lock();
        state.ports.get(port).map(|port| state.reach(port))
    }

    /// Всё, что клиент порта видел с его выдачи, по порядку и без повторов подряд.
    pub fn reached(&self, port: &str) -> Vec<Reach> {
        self.world.lock().reached.get(port).cloned().unwrap_or_default()
    }
}

#[tonic::async_trait]
impl Ports for Api {
    async fn allocate(&self, request: Request<ports::AllocateRequest>) -> Result<Response<PublicPort>, Status> {
        self.0.change(|state| state.allocate(request.into_inner())).map(Response::new)
    }

    async fn get(&self, request: Request<ports::GetRequest>) -> Result<Response<PublicPort>, Status> {
        let port = self.0.lock().port(&request.into_inner().port)?.clone();
        Ok(Response::new(port))
    }

    async fn list(&self, request: Request<ports::ListRequest>) -> Result<Response<ports::ListAnswer>, Status> {
        let asked = request.into_inner();
        let state = self.0.lock();
        let ports = state.ports.values().filter(|p| {
            asked.range.as_ref().is_none_or(|range| p.range == *range)
                && asked.machine.as_ref().is_none_or(|m| p.to.as_ref().is_some_and(|to| to.machine == *m))
                && matches(asked.matching.as_ref(), &p.name, &p.labels, &p.tags)
        });
        Ok(Response::new(ports::ListAnswer { ports: ports.cloned().collect() }))
    }

    async fn update(&self, request: Request<ports::UpdateRequest>) -> Result<Response<PublicPort>, Status> {
        let request = request.into_inner();
        let port = self.0.change(|state| {
            let port = state.port(&request.port)?;
            let before = port.clone();
            describe(&mut port.name, &mut port.labels, &mut port.tags, request.described);
            let port = port.clone();
            // Ничего не изменилось — события нет.
            if port != before {
                state.port_changed(&port.id);
            }
            Ok::<_, Status>(port)
        })?;
        Ok(Response::new(port))
    }

    async fn point(&self, request: Request<ports::PointRequest>) -> Result<Response<PublicPort>, Status> {
        let request = request.into_inner();
        let port = self.0.change(|state| {
            state.check_target(request.to.as_ref())?;
            let port = state.port(&request.port)?;
            let before = std::mem::replace(&mut port.to, request.to);
            let port = port.clone();
            if port.to != before {
                state.port_changed(&port.id);
            }
            Ok::<_, Status>(port)
        })?;
        Ok(Response::new(port))
    }
}

#[tonic::async_trait]
impl Networks for Api {
    async fn create(&self, request: Request<networks::CreateRequest>) -> Result<Response<Network>, Status> {
        let request = request.into_inner();
        let network = self.0.change(|state| {
            let id = state.new_id("net");
            let mut network = Network { id: id.clone(), range: request.range, made: now(), ..Network::default() };
            describe(&mut network.name, &mut network.labels, &mut network.tags, request.described);
            state.networks.insert(id.clone(), network.clone());
            state.happen(What::NetworkCreated(events::NetworkCreated { network: id }));
            network
        });
        Ok(Response::new(network))
    }

    async fn get(&self, request: Request<networks::GetRequest>) -> Result<Response<Network>, Status> {
        let id = request.into_inner().network;
        let network = self.0.lock().networks.get(&id).cloned().ok_or_else(|| refusal::no_network(&id))?;
        Ok(Response::new(network))
    }

    async fn list(&self, request: Request<networks::ListRequest>) -> Result<Response<networks::ListAnswer>, Status> {
        let asked = request.into_inner();
        let state = self.0.lock();
        let networks = state.networks.values();
        let found = networks.filter(|n| matches(asked.matching.as_ref(), &n.name, &n.labels, &n.tags));
        Ok(Response::new(networks::ListAnswer { networks: found.cloned().collect() }))
    }

    async fn remove(
        &self,
        request: Request<networks::RemoveRequest>,
    ) -> Result<Response<networks::RemoveAnswer>, Status> {
        let id = request.into_inner().network;
        self.0.change(|state| {
            let mut devices = state.machines.values().flat_map(|m| &m.shape).flat_map(|shape| &shape.devices);
            if devices.any(|d| matches!(&d.kind, Some(model::device::Kind::Net(net)) if net.network == id)) {
                return Err(refusal::network_in_use(&id));
            }
            state.networks.remove(&id).ok_or_else(|| refusal::no_network(&id))?;
            state.happen(What::NetworkRemoved(events::NetworkRemoved { network: id.clone() }));
            Ok(())
        })?;
        Ok(Response::new(networks::RemoveAnswer { removed: id }))
    }
}

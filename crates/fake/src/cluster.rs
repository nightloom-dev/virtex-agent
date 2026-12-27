//! `Cluster`: узлы, лидер, события.

use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::codegen::BoxStream;
use tonic::{Request, Response, Status};
use virtax_cluster_proto as proto;
use virtax_control_api::cluster::{self as api, Event, cluster_server::Cluster, event::What};

use crate::{Api, CONTROL, WORKERS, gone};

/// Пул подделки. Запас — как у virtax: 5%, но не меньше 64 ГиБ и не больше половины.
const POOL: u64 = 1 << 40;

impl Api {
    /// Он же лидер: SDK соединяется с `at:7400`.
    fn control(&self) -> proto::Control {
        proto::Control { name: CONTROL.to_owned(), at: self.0.at.to_string(), ..proto::Control::default() }
    }
}

/// Относится ли событие к тому, о чём спросили.
fn about(event: &Event, asked: &api::EventsRequest) -> bool {
    let machine = match &event.what {
        Some(What::MachineCreated(e)) => Some(&e.machine),
        Some(What::MachineRemoved(e)) => Some(&e.machine),
        Some(What::MachinePhase(e)) => Some(&e.machine),
        Some(What::MachineCalledOff(e)) => Some(&e.machine),
        Some(What::PointCaptured(e)) => Some(&e.of),
        Some(What::PointReady(e)) => Some(&e.of),
        Some(What::PointFailed(e)) => Some(&e.of),
        Some(What::PointRemoved(e)) => Some(&e.of),
        Some(What::Changed(e)) if e.of() == api::changed::Of::Machine => Some(&e.id),
        _ => None,
    };
    let node = match &event.what {
        Some(What::NodeHealth(e)) => Some(&e.node),
        _ => None,
    };
    asked.node.as_ref().is_none_or(|asked| node == Some(asked))
        && asked.machine.as_ref().is_none_or(|asked| machine == Some(asked))
}

#[tonic::async_trait]
impl Cluster for Api {
    async fn nodes(&self, _: Request<api::NodesRequest>) -> Result<Response<api::NodesAnswer>, Status> {
        let dead = WORKERS.map(|name| self.0.lock().dead(Some(name)));
        let members = WORKERS.iter().zip(dead).map(|(&name, dead)| {
            let health = if dead { proto::Health::Dead } else { proto::Health::Alive };
            let worker = proto::Worker { name: name.to_owned(), at: self.0.at.to_string() };
            proto::Member {
                node: Some(proto::Learner { kind: Some(proto::learner::Kind::Worker(worker)) }),
                membership: proto::Membership::Serving.into(),
                placement: Some(proto::Placement::Included.into()),
                health: health.into(),
                ..proto::Member::default()
            }
        });
        let control = self.control();
        let leader = Some(control.name.clone());
        Ok(Response::new(api::NodesAnswer { controls: vec![control], members: members.collect(), leader }))
    }

    async fn pool(&self, _: Request<api::PoolRequest>) -> Result<Response<api::PoolAnswer>, Status> {
        let (by, layers) = {
            let state = self.0.lock();
            (state.shares.clone(), state.pool_used())
        };
        let handed = by.iter().map(|share| share.handed).sum();
        let used = if by.is_empty() { layers } else { by.iter().map(|share| share.used).sum() };
        let volume = api::PoolVolumeSeen { volume: "pool".to_owned(), size: POOL, used, handed, by };
        let reserve = (POOL / 20).clamp(64 << 30, POOL / 2);
        Ok(Response::new(api::PoolAnswer { volumes: vec![volume], reserve }))
    }

    async fn leadership(
        &self,
        _: Request<api::LeadershipRequest>,
    ) -> Result<Response<BoxStream<api::LeadershipAnswer>>, Status> {
        let (tell, told) = mpsc::channel(1);
        let answer = api::LeadershipAnswer { leader: Some(self.control()) };
        let stopped = self.0.clone().stopped();
        tokio::spawn(async move {
            // Лидер не меняется: поток закрывается, только когда подделку гасят или перестают слушать.
            if tell.send(Ok(answer)).await.is_ok() {
                tokio::select! {
                    () = stopped => {}
                    () = tell.closed() => {}
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(told))))
    }

    async fn events(&self, request: Request<api::EventsRequest>) -> Result<Response<BoxStream<Event>>, Status> {
        let asked = request.into_inner();
        let world = self.0.clone();
        let mut changed = world.changed.subscribe();
        // Без `after` — только новые: начало потока фиксируется до ответа.
        let mut after = asked.after.unwrap_or_else(|| world.lock().events.last().map_or(0, |e| e.at));
        let (tell, told) = mpsc::channel(16);
        let (stopped, last) = (world.clone().stopped(), tell.clone());
        let follow = async move {
            loop {
                let new: Vec<Event> = world.lock().events.iter().filter(|e| e.at > after).cloned().collect();
                for event in new {
                    after = event.at;
                    if about(&event, &asked) && tell.send(Ok(event)).await.is_err() {
                        return;
                    }
                }
                if asked.follow == Some(false) {
                    return;
                }
                tokio::select! {
                    _ = changed.changed() => {}
                    () = tell.closed() => return,
                }
            }
        };
        tokio::spawn(async move {
            tokio::select! {
                () = follow => {}
                // Оборванный поток не должен выглядеть законченным.
                () = stopped => {
                    let _ = last.try_send(Err(gone()));
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(told))))
    }
}

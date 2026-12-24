//! `Cluster`: узлы, лидер, события.

use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::codegen::BoxStream;
use tonic::{Request, Response, Status};
use virtax_cluster_proto as proto;
use virtax_control_api::cluster::{self as api, Event, cluster_server::Cluster, event::What};

use crate::{Api, CONTROL, WORKERS, gone};

impl Api {
    /// Он же лидер: SDK соединяется с `at:7400`.
    fn control(&self) -> proto::Control {
        proto::Control { name: CONTROL.to_owned(), at: self.0.at.to_string(), ..proto::Control::default() }
    }
}

/// Относится ли событие к тому, о чём спросили. Событий об узлах здесь пока нет.
fn about(event: &Event, asked: &api::EventsRequest) -> bool {
    let machine = match &event.what {
        Some(What::MachineCreated(e)) => Some(&e.machine),
        Some(What::MachineRemoved(e)) => Some(&e.machine),
        Some(What::MachinePhase(e)) => Some(&e.machine),
        Some(What::PointCaptured(e)) => Some(&e.of),
        Some(What::PointReady(e)) => Some(&e.of),
        Some(What::PointFailed(e)) => Some(&e.of),
        Some(What::PointRemoved(e)) => Some(&e.of),
        _ => None,
    };
    asked.node.is_none() && asked.machine.as_ref().is_none_or(|asked| machine == Some(asked))
}

#[tonic::async_trait]
impl Cluster for Api {
    async fn nodes(&self, _: Request<api::NodesRequest>) -> Result<Response<api::NodesAnswer>, Status> {
        let members = WORKERS.map(|name| {
            let worker = proto::Worker { name: name.to_owned(), at: self.0.at.to_string() };
            proto::Member {
                node: Some(proto::Learner { kind: Some(proto::learner::Kind::Worker(worker)) }),
                membership: proto::Membership::Serving.into(),
                placement: Some(proto::Placement::Included.into()),
                health: proto::Health::Alive.into(),
                ..proto::Member::default()
            }
        });
        let control = self.control();
        let leader = Some(control.name.clone());
        Ok(Response::new(api::NodesAnswer { controls: vec![control], members: members.to_vec(), leader }))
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

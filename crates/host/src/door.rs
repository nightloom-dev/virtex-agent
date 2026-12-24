//! `Door` для гостя: «есть удержанный вывод» → `OutputDirty` в поток к контроллеру (ADR-0007, ADR-0013).

use contracts::lazarus::door_server::Door;
use contracts::lazarus::host_said::Said;
use contracts::lazarus::{DirtyAnswer, DirtyRequest, HostSaid, OutputDirty};
use tokio::sync::{mpsc, watch};
use tonic::transport::Channel;
use tonic::{Code, Request, Response, Status};
use virtax_cluster_proto::WhoIsRequest;
use virtax_cluster_proto::hosted_client::HostedClient;

use crate::link::relayed;

/// Очередь открытого сейчас потока; `None` — потока нет.
pub type Stream = watch::Receiver<Option<mpsc::Sender<HostSaid>>>;

pub struct Guest {
    pub hosted: HostedClient<Channel>,
    pub stream: Stream,
}

#[tonic::async_trait]
impl Door for Guest {
    async fn dirty(&self, request: Request<DirtyRequest>) -> Result<Response<DirtyAnswer>, Status> {
        let address = request.remote_addr().ok_or_else(|| Status::internal("нет адреса источника"))?;
        let address = address.ip().to_canonical().to_string();
        // Каждый раз заново: после failover тот же адрес у другой машины.
        let placed = self.hosted.clone().who_is(WhoIsRequest { address }).await.map_err(|status| {
            let refused = relayed(status);
            match refused.code() {
                Code::NotFound => Status::permission_denied(refused.message()),
                _ => Status::unavailable(refused.message()),
            }
        })?;
        let DirtyRequest { held, boot_id } = request.into_inner();
        let dirty = OutputDirty { machine: placed.into_inner().id, held, boot_id };
        // Очередь берём после `WhoIs`: пока он шёл, поток мог смениться.
        let stream = self.stream.borrow().clone();
        let sent = stream.and_then(|say| say.try_send(HostSaid { said: Some(Said::Dirty(dirty)) }).ok());
        sent.ok_or_else(|| Status::unavailable("нет потока к контроллеру"))?;
        Ok(Response::new(DirtyAnswer {}))
    }
}

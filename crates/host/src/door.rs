//! `Door` для гостя: «есть удержанный вывод» → `OutputDirty` в поток к контроллеру (ADR-0007, ADR-0013).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use contracts::lazarus::door_server::Door;
use contracts::lazarus::host_said::Said;
use contracts::lazarus::{DirtyAnswer, DirtyRequest, HostSaid, OutputDirty};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tonic::transport::Channel;
use tonic::{Code, Request, Response, Status};
use virtax_cluster_proto::WhoIsRequest;
use virtax_cluster_proto::hosted_client::HostedClient;

use crate::link::relayed;

/// Не чаще — строка о запертом выводе одной машины.
const REPEAT: Duration = Duration::from_secs(1);

/// Поток к контроллеру, каким его видит `Door`.
pub enum Uplink {
    /// Очередь открытого сейчас потока.
    Open(mpsc::Sender<HostSaid>),
    /// Потока нет с `since`; `lost` — до этого он был.
    Gone { since: Instant, lost: bool },
}

pub type Stream = watch::Receiver<Uplink>;

/// Когда в последний раз писали, что вывод машины заперт. Пусто — с появления потока не писали.
pub type Locked = Arc<Mutex<HashMap<String, Instant>>>;

pub struct Guest {
    pub hosted: HostedClient<Channel>,
    pub stream: Stream,
    pub locked: Locked,
}

impl Guest {
    /// Строка в журнал сервиса: на отрезанном воркере запертый вывод больше негде увидеть. Попадает в кадр — по-английски.
    fn report(&self, machine: &str, held: u32, since: Instant) {
        let mut locked = self.locked.lock().unwrap_or_else(PoisonError::into_inner);
        if locked.get(machine).is_some_and(|at| at.elapsed() < REPEAT) {
            return;
        }
        locked.insert(machine.to_owned(), Instant::now());
        let gone = since.elapsed().as_secs();
        tracing::warn!("output locked: machine {machine}, {held} packets held, no controller for {gone} s");
    }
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
        let machine = placed.into_inner().id;
        // Поток смотрим после `WhoIs`: пока он шёл, поток мог смениться.
        let sent = match &*self.stream.borrow() {
            Uplink::Open(say) => {
                let dirty = OutputDirty { machine, held, boot_id };
                say.try_send(HostSaid { said: Some(Said::Dirty(dirty)) }).is_ok()
            }
            Uplink::Gone { since, .. } => {
                self.report(&machine, held, *since);
                false
            }
        };
        if !sent {
            return Err(Status::unavailable("нет потока к контроллеру"));
        }
        Ok(Response::new(DirtyAnswer {}))
    }
}

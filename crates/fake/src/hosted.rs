//! Путь к гостю машины: сокет воркера `virtax.cluster.Hosted` и вызов `Inside/Call`.

use std::io;
use std::path::Path;

use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::codegen::BoxStream;
use tonic::transport::Server;
use tonic::{Request, Response, Status, Streaming};
use virtax_cluster_proto::hosted_server::{Hosted, HostedServer};
use virtax_cluster_proto::{HostedCallRequest, HostedChunk, Placed, WhoIsRequest, hosted_call_request as hosted};
use virtax_control_api::inside::{self, call_request};
use virtax_machine::proto::device;

use crate::{Fake, WORKERS, World, refusal};

/// Сокет одного воркера.
#[derive(Clone)]
struct Worker {
    world: std::sync::Arc<World>,
    name: String,
}

impl Fake {
    /// Сокет воркера `worker` по пути `socket` — то, что host-сервис получает в `--worker=`. Гаснет вместе с подделкой.
    ///
    /// # Errors
    ///
    /// Нет такого воркера или сокет не создаётся (в том числе путь уже занят).
    pub fn serve_worker(&self, worker: &str, socket: &Path) -> io::Result<()> {
        if !WORKERS.contains(&worker) {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("нет воркера {worker}")));
        }
        let incoming = UnixListenerStream::new(UnixListener::bind(socket)?);
        let service = HostedServer::new(Worker { world: self.world.clone(), name: worker.to_owned() });
        let stopping = self.world.clone().stopped();
        tokio::spawn(async move {
            let router = Server::builder().add_service(service);
            if let Err(error) = router.serve_with_incoming_shutdown(incoming, stopping).await {
                panic!("сокет воркера подделки перестал слушать: {error}");
            }
        });
        Ok(())
    }
}

impl Worker {
    /// Машина этого воркера, подходящая под `is`; `asked` — о чём спрашивали, для отказа.
    fn placed(&self, asked: &str, is: impl Fn(&Placed) -> bool) -> Result<Placed, Status> {
        let state = self.world.lock();
        // Host-сервис обесточенного воркера не работает.
        if state.powered_off(&self.name) {
            return Err(Status::unavailable("воркер без питания"));
        }
        let mut own = state.machines.values().filter(|machine| machine.on.as_deref() == Some(&self.name));
        own.find(|machine| is(machine)).cloned().ok_or_else(|| refusal::no_caller(asked))
    }
}

fn has_address(machine: &Placed, address: &str) -> bool {
    let devices = machine.shape.iter().flat_map(|shape| &shape.devices);
    devices
        .filter_map(|device| device.kind.as_ref())
        .any(|device| matches!(device, device::Kind::Net(net) if net.address.as_deref() == Some(address)))
}

/// Единственное сообщение вызова: `Guard` унарный.
async fn only<T>(mut requests: Streaming<T>, chunk: impl Fn(T) -> Option<Vec<u8>>) -> Result<Vec<u8>, Status> {
    let one = || Status::invalid_argument("в вызове должно быть ровно одно сообщение");
    let said = requests.message().await?.and_then(&chunk).ok_or_else(one)?;
    if requests.message().await?.is_some() {
        return Err(one());
    }
    Ok(said)
}

fn answered<T: Send + 'static>(chunk: T) -> Response<BoxStream<T>> {
    Response::new(Box::pin(tokio_stream::once(Ok(chunk))))
}

#[tonic::async_trait]
impl Hosted for Worker {
    async fn who_is(&self, request: Request<WhoIsRequest>) -> Result<Response<Placed>, Status> {
        let address = request.into_inner().address;
        self.placed(&address, |machine| has_address(machine, &address)).map(Response::new)
    }

    async fn call(
        &self,
        request: Request<Streaming<HostedCallRequest>>,
    ) -> Result<Response<BoxStream<HostedChunk>>, Status> {
        let mut requests = request.into_inner();
        let Some(HostedCallRequest { request: Some(hosted::Request::Start(start)) }) = requests.message().await? else {
            return Err(Status::invalid_argument("вызов начинается со start"));
        };
        self.placed(&start.machine, |machine| machine.id == start.machine)?;
        let said = only(requests, |next| match next.request {
            Some(hosted::Request::Chunk(chunk)) => Some(chunk.bytes),
            _ => None,
        })
        .await?;
        let bytes = self.world.call(&start.machine, &start.service, &start.method, said).await?;
        Ok(answered(HostedChunk { bytes }))
    }
}

/// `Inside/Call`: то же, что `Hosted/Call`, для любой машины кластера.
pub(crate) async fn inside_call(
    world: &World,
    mut requests: Streaming<inside::CallRequest>,
) -> Result<Response<BoxStream<inside::Chunk>>, Status> {
    let Some(inside::CallRequest { request: Some(call_request::Request::Start(start)) }) = requests.message().await?
    else {
        return Err(Status::invalid_argument("вызов начинается со start"));
    };
    let said = only(requests, |next| match next.request {
        Some(call_request::Request::Chunk(chunk)) => Some(chunk.bytes),
        _ => None,
    })
    .await?;
    if world.lock().cut_off(&start.machine) {
        return Err(Status::unavailable("воркер машины без связи"));
    }
    let bytes = world.call(&start.machine, &start.service, &start.method, said).await?;
    Ok(answered(inside::Chunk { bytes }))
}

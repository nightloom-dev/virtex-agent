//! Сервер потока `Link` (ADR-0007, ADR-0013): потоки `lazarus-host`, счёт heartbeat и вызовы агента. Чей поток, решает
//! адрес соединения; имя из Heartbeat идёт только в журнал.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use contracts::GuardCall;
use contracts::lazarus::host_said::Said;
use contracts::lazarus::link_server::LinkServer;
use contracts::lazarus::{Answered, CtrlSaid, HostSaid, OutputDirty, link_server};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt};
use tonic::{Request, Response, Status, Streaming};

use crate::access::{Token, Workers};

/// Три интервала heartbeat по 100 мс без единого — heartbeat пропал.
const LOST_AFTER: Duration = Duration::from_millis(300);
/// Сколько воркер должен быть без потока, чтобы вызовы пошли запасным путём.
const FALLBACK_AFTER: Duration = Duration::from_secs(1);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1);
/// Команды, которые хост ещё не забрал.
const QUEUED: usize = 256;

/// Запасной путь до агента — `Inside/Call`.
#[tonic::async_trait]
pub trait Inside: Send + Sync + 'static {
    async fn call(&self, machine: &str, method: &str, request: Vec<u8>) -> Result<Vec<u8>, Status>;
}

/// Что пришло от хостов. Какие машины на воркере, знает получатель.
#[derive(Debug, PartialEq)]
pub enum LinkEvent {
    /// `worker` — чей поток принёс сообщение: о чужой машине говорить некому.
    Dirty {
        worker: String,
        dirty: OutputDirty,
    },
    HeartbeatLost {
        worker: String,
    },
    HeartbeatBack {
        worker: String,
    },
}

/// Команды контроллера в один поток.
pub type Commands = ReceiverStream<Result<CtrlSaid, Status>>;

struct Open {
    id: u64,
    commands: mpsc::Sender<Result<CtrlSaid, Status>>,
    /// Вызовы этого потока без ответа: поток ушёл — отправители уничтожены, вызовы сразу видят обрыв.
    calls: HashMap<u64, oneshot::Sender<Answered>>,
    /// Уничтожение останавливает чтение вытесненного потока.
    _reading: oneshot::Sender<()>,
}

#[derive(Default)]
struct State {
    workers: Workers,
    open: HashMap<String, Open>,
    /// С какого момента у воркера нет потока; не было ни одного — с запуска.
    gone: HashMap<String, Instant>,
    /// Когда пришёл последний heartbeat воркера, чей поток хоть раз открывался.
    beats: HashMap<String, watch::Sender<Instant>>,
    /// Номера потоков и вызовов; начинаются с времени запуска в микросекундах.
    last: u64,
}

struct Shared {
    token: Token,
    inside: Box<dyn Inside>,
    events: mpsc::UnboundedSender<LinkEvent>,
    started: Instant,
    state: Mutex<State>,
}

/// Сервер `Link`; клоны разделяют потоки. Пока не дан список воркеров, не пускает никого.
#[derive(Clone)]
pub struct Link(Arc<Shared>);

impl Link {
    pub fn new(token: Token, inside: impl Inside) -> (Self, mpsc::UnboundedReceiver<LinkEvent>) {
        let (events, received) = mpsc::unbounded_channel();
        // Следующий запуск начинает выше прошлого, пока часы не переведены назад: опоздавший ответ на вызов прошлого
        // запуска не совпадёт с номером нового.
        let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).expect("часы раньше 1970 года");
        let state = State { last: since_epoch.as_micros() as u64, ..State::default() };
        let shared =
            Shared { token, inside: Box::new(inside), events, started: Instant::now(), state: Mutex::new(state) };
        (Self(Arc::new(shared)), received)
    }

    /// Новый список из `Cluster/Nodes`. Уже открытые потоки остаются.
    pub fn set_workers(&self, workers: Workers) {
        self.state().workers = workers;
    }

    /// Служба для `tonic::transport::Server`; TLS даёт [`crate::access::server_tls`].
    pub fn service(&self) -> LinkServer<Self> {
        LinkServer::new(self.clone())
    }

    /// Вызов агента машины на этом воркере. Нулевой тайм-аут — 1 с. Нет потока дольше 1 с — запасным путём; жив ли узел,
    /// решает вызывающий.
    pub async fn call<C: GuardCall>(
        &self,
        worker: &str,
        machine: &str,
        request: &C,
        timeout: Duration,
    ) -> Result<C::Answer, Status> {
        let timeout = if timeout.is_zero() { DEFAULT_TIMEOUT } else { timeout };
        let asked = self.ask(worker, machine, C::METHOD, request.encode_to_vec(), timeout);
        let answer = tokio::time::timeout(timeout, asked)
            .await
            .map_err(|_| Status::deadline_exceeded(format!("{} на {worker}: нет ответа", C::METHOD)))??;
        <C::Answer as prost::Message>::decode(answer.as_slice())
            .map_err(|e| Status::internal(format!("{}: ответ не разобрать: {e}", C::METHOD)))
    }

    /// Пойдут ли вызовы этому воркеру запасным путём: у него нет потока дольше 1 с.
    pub fn around(&self, worker: &str) -> bool {
        self.absent(&self.state(), worker)
    }

    /// Открыт ли поток воркера и сколько нет его heartbeat; не было ни одного потока — с запуска.
    pub fn heard(&self, worker: &str) -> (bool, Duration) {
        let state = self.state();
        let beat = state.beats.get(worker).map_or(self.0.started, |beats| *beats.borrow());
        (state.open.contains_key(worker), beat.elapsed())
    }

    fn absent(&self, state: &State, worker: &str) -> bool {
        !state.open.contains_key(worker) && state.gone.get(worker).unwrap_or(&self.0.started).elapsed() > FALLBACK_AFTER
    }

    async fn ask(
        &self,
        worker: &str,
        machine: &str,
        method: &str,
        request: Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>, Status> {
        let sent = {
            let mut state = self.state();
            state.last += 1;
            let call = state.last;
            let around = self.absent(&state, worker);
            let state = &mut *state;
            match state.open.get_mut(worker) {
                Some(open) => {
                    let (answer, answered) = oneshot::channel();
                    let said = CtrlSaid {
                        call,
                        machine: machine.to_owned(),
                        method: method.to_owned(),
                        request: request.clone(),
                        timeout_ms: u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX),
                    };
                    open.commands.try_send(Ok(said)).map_err(|_| Status::unavailable("хост не забирает команды"))?;
                    // Заодно забываем тех, кто уже не ждёт.
                    open.calls.retain(|_, waiting| !waiting.is_closed());
                    open.calls.insert(call, answer);
                    Some(answered)
                }
                None if around => None,
                None => return Err(Status::unavailable(format!("у {worker} нет потока"))),
            }
        };
        let Some(answered) = sent else {
            return self.0.inside.call(machine, method, request).await;
        };
        let answered = answered.await.map_err(|_| Status::unavailable("поток lazarus-host оборвался"))?;
        match answered.code {
            0 => Ok(answered.answer),
            code => Err(Status::new(tonic::Code::from(code as i32), answered.error)),
        }
    }

    /// Поток с адреса `peer`: то, что делает `Attach` после проверки токена. Прежний поток того же воркера вытесняется.
    pub fn open(
        &self,
        peer: IpAddr,
        said: impl Stream<Item = Result<HostSaid, Status>> + Send + Unpin + 'static,
    ) -> Result<Commands, Status> {
        let (commands, received) = mpsc::channel(QUEUED);
        let (reading, evicted) = oneshot::channel();
        let mut state = self.state();
        let Some(worker) = state.workers.at(peer).map(str::to_owned) else {
            tracing::warn!(%peer, "поток с адреса не из списка узлов");
            return Err(Status::permission_denied("адрес не из списка узлов"));
        };
        state.last += 1;
        let id = state.last;
        let open = Open { id, commands: commands.clone(), calls: HashMap::new(), _reading: reading };
        if let Some(old) = state.open.insert(worker.clone(), open) {
            tracing::warn!(worker, "новый поток вытеснил прежний");
            // Очередь полна — старый поток просто закончится.
            let _ = old.commands.try_send(Err(Status::aborted("вытеснен новым потоком")));
        } else {
            tracing::info!(worker, "поток открыт");
        }
        state.beats.entry(worker.clone()).or_insert_with(|| {
            let (beat, beats) = watch::channel(Instant::now());
            tokio::spawn(count_heartbeats(worker.clone(), beats, self.0.events.clone()));
            beat
        });
        drop(state);
        tokio::spawn(self.clone().read(worker, id, said, commands, evicted));
        Ok(ReceiverStream::new(received))
    }

    async fn read(
        self,
        worker: String,
        id: u64,
        mut said: impl Stream<Item = Result<HostSaid, Status>> + Send + Unpin + 'static,
        commands: mpsc::Sender<Result<CtrlSaid, Status>>,
        mut evicted: oneshot::Receiver<()>,
    ) {
        let mut named = false;
        loop {
            let next = tokio::select! {
                _ = &mut evicted => return,
                _ = commands.closed() => break,
                next = said.next() => next,
            };
            let Some(Ok(message)) = next else { break };
            let mut state = self.state();
            let state = &mut *state;
            let Some(open) = state.open.get_mut(&worker).filter(|open| open.id == id) else { return };
            match message.said {
                Some(Said::Heartbeat(heartbeat)) => {
                    if !std::mem::replace(&mut named, true) {
                        tracing::info!(worker, name = heartbeat.worker, "первый heartbeat");
                    }
                    if let Some(beat) = state.beats.get(&worker) {
                        beat.send_replace(Instant::now());
                    }
                }
                // Получателя нет только при остановке контроллера.
                Some(Said::Dirty(dirty)) => {
                    let _ = self.0.events.send(LinkEvent::Dirty { worker: worker.clone(), dirty });
                }
                Some(Said::Answered(answered)) => {
                    if let Some(waiting) = open.calls.remove(&answered.call) {
                        // Вызов уже мог уйти по тайм-ауту.
                        let _ = waiting.send(answered);
                    }
                }
                None => {}
            }
        }
        let mut state = self.state();
        if state.open.get(&worker).is_some_and(|open| open.id == id) {
            tracing::warn!(worker, "поток оборвался");
            state.open.remove(&worker);
            state.gone.insert(worker, Instant::now());
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().expect("замок потоков")
    }
}

/// Счёт переживает поток: оборванный или новый без heartbeat — та же тишина.
async fn count_heartbeats(
    worker: String,
    mut beats: watch::Receiver<Instant>,
    events: mpsc::UnboundedSender<LinkEvent>,
) {
    loop {
        match tokio::time::timeout(LOST_AFTER, beats.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return,
            Err(_) => {
                let _ = events.send(LinkEvent::HeartbeatLost { worker: worker.clone() });
                if beats.changed().await.is_err() {
                    return;
                }
                let _ = events.send(LinkEvent::HeartbeatBack { worker: worker.clone() });
            }
        }
    }
}

#[tonic::async_trait]
impl link_server::Link for Link {
    type AttachStream = Commands;

    async fn attach(&self, request: Request<Streaming<HostSaid>>) -> Result<Response<Commands>, Status> {
        self.0.token.check(request.metadata())?;
        let peer = request.remote_addr().ok_or_else(|| Status::permission_denied("у соединения нет адреса"))?;
        Ok(Response::new(self.open(peer.ip(), request.into_inner())?))
    }
}

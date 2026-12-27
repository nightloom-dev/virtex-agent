//! Обвязка вокруг [`Ledger`]: очередь, `Guard` и `virtax.init.Guest` на unix-сокете, клиент `Door`.
//!
//! Очередь и правило не встали — агент отвечает с причиной в `Status.fault` и через [`FAULT_LINGER`] выходит, чтобы init
//! запустил заново. Сбой очереди на ходу — выход сразу. Правило при любом исходе остаётся.

use std::fmt::Display;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::time::Duration;

use contracts::lazarus::door_client::DoorClient;
use contracts::lazarus::guard_server::{Guard, GuardServer};
use contracts::lazarus::{
    DirtyRequest, PromoteAnswer, PromoteRequest, ReleaseAnswer, ReleaseRequest, SealAnswer, SealRequest, StatusAnswer,
    StatusRequest,
};
use contracts::virtax_init::guest_server::{Guest, GuestServer};
use contracts::virtax_init::{ConfigureAnswer, ConfigureRequest, HookAnswer, HookRequest};
use contracts::{DOOR_PORT, QUEUE};
use tokio::net::UnixListener;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::{Channel, Endpoint, Server};
use tonic::{Code, Request, Response, Status};

use crate::disks;
use crate::ledger::{Ledger, Verdict};
use crate::netlink::{Queue, Watch};
use crate::rules;

/// Адрес `lazarus-host` из шаблона `cluster.toml`, пока конфиг сервиса не назвал другой.
const DOOR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(10, 64, 255, 201), DOOR_PORT);
/// Как часто повторяется `Door.Dirty` (ADR-0013); столько же ждём ответа.
const DIRTY_EVERY: Duration = Duration::from_millis(200);
/// Сколько агент без очереди или правила отвечает на `Status`, прежде чем выйти.
const FAULT_LINGER: Duration = Duration::from_secs(5);
/// Где ядро считает записи на диски.
const SYS_BLOCK: &str = "/sys/block";
/// Больше ядро в одной очереди не держит.
const MAXLEN: u32 = 65_536;
const RCVBUF: u32 = 8 << 20;

struct State {
    ledger: Ledger,
    queue: Option<Queue>,
    door: SocketAddrV4,
}

struct Agent {
    state: Mutex<State>,
    boot_id: String,
    run: String,
    /// Появился первый незапечатанный пакет или пришёл хук.
    dirty: Notify,
    /// Причина, по которой счёт записей неизвестен, пишется в журнал один раз.
    disks_unknown: Once,
}

/// Выход запирает вывод: вместе с сокетом очереди ядро отбрасывает удержанное и новое, правило остаётся.
fn die(why: impl Display) -> ! {
    eprintln!("lazarus-guest: {why}; вывод заперт, выхожу");
    std::process::exit(1);
}

fn kernel_id(name: &str) -> io::Result<String> {
    let path = format!("/proc/sys/kernel/random/{name}");
    // Без имени файла `main` припишет ошибку сокету.
    let text = std::fs::read_to_string(&path).map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?;
    Ok(text.trim().to_string())
}

/// Поднимает очередь, потом правило, и только после этого начинает отвечать на `socket`.
pub async fn serve(socket: &Path) -> io::Result<()> {
    let mut ledger = Ledger::new();
    let queue = Queue::bind(QUEUE, MAXLEN, RCVBUF);
    rules::tune_tcp();
    // Правило ставится и без очереди: без слушателя ядро отбрасывает всё, что в неё идёт.
    let rule = rules::install(DOOR);
    let queue = match (queue, rule) {
        (Ok(queue), Ok(())) => {
            ledger.armed();
            Some(queue)
        }
        (queue, rule) => {
            let why = queue.as_ref().err().map(|e| format!("queue: {e}")).into_iter().chain(rule.err());
            let why = why.collect::<Vec<_>>().join("; ");
            eprintln!("lazarus-guest: {why}");
            ledger.fail(why);
            None
        }
    };
    // ADR-0016: читаются один раз и до первого ответа. `uuid` каждый раз новый — это и есть запуск агента. Только после
    // правила: ошибка чтения завершает агента, и без правила вывод остался бы открыт.
    let (boot_id, run) = (kernel_id("boot_id")?, kernel_id("uuid")?);
    let watch = queue.as_ref().map(Queue::watch).transpose()?;
    let state = Mutex::new(State { ledger, queue, door: DOOR });
    let agent = Arc::new(Agent { state, boot_id, run, dirty: Notify::new(), disks_unknown: Once::new() });

    match std::fs::remove_file(socket) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let server = Server::builder()
        .add_service(GuardServer::from_arc(agent.clone()))
        .add_service(GuestServer::from_arc(agent.clone()))
        .serve_with_incoming(UnixListenerStream::new(UnixListener::bind(socket)?));
    // Не `spawn`: паника в любой из ветвей должна ронять процесс, а не оставлять агента без неё.
    tokio::select! {
        served = server => served.map_err(io::Error::other),
        () = agent.read(watch) => Ok(()),
        () = agent.tell_host() => Ok(()),
    }
}

impl Agent {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("учёт после паники")
    }

    /// Читает сокет очереди досуха. Конец наступает: пока замок взят, verdict не даётся, а держит ядро не больше `MAXLEN`.
    fn drain(&self, state: &mut State) {
        let Some(queue) = state.queue.as_mut() else { return };
        let mut ids = Vec::new();
        loop {
            let more = queue.recv(&mut ids).unwrap_or_else(|e| die(format_args!("очередь: {e}")));
            for id in ids.drain(..) {
                if state.ledger.packet(id) {
                    self.dirty.notify_one();
                }
            }
            if !more {
                return;
            }
        }
    }

    async fn read(&self, watch: Option<Watch>) {
        let Some(watch) = watch else {
            sleep(FAULT_LINGER).await;
            die("очередь или правило не встали");
        };
        loop {
            let mut ready = watch.readable().await.unwrap_or_else(|e| die(format_args!("очередь: {e}")));
            self.drain(&mut self.state());
            ready.clear_ready();
        }
    }

    /// `Door.Dirty`: сразу и каждые [`DIRTY_EVERY`], пока есть незапечатанное.
    async fn tell_host(&self) {
        let mut client: Option<(SocketAddrV4, DoorClient<Channel>)> = None;
        loop {
            self.dirty.notified().await;
            loop {
                let (status, door) = {
                    let state = self.state();
                    (state.ledger.status(), state.door)
                };
                if status.unsealed_packets == 0 {
                    break;
                }
                let (_, door_client) = match client.take().filter(|(at, _)| *at == door) {
                    Some(kept) => client.insert(kept),
                    None => {
                        let endpoint = Endpoint::from_shared(format!("http://{door}")).expect("адрес из SocketAddrV4");
                        // Без срока соединение с молчащим хостом живёт в фоне секунды после брошенного вызова.
                        client.insert((door, DoorClient::new(endpoint.connect_timeout(DIRTY_EVERY).connect_lazy())))
                    }
                };
                let ask = DirtyRequest { held: status.held_packets, boot_id: self.boot_id.clone() };
                let call = async {
                    let (answer, ()) = tokio::join!(timeout(DIRTY_EVERY, door_client.dirty(ask)), sleep(DIRTY_EVERY));
                    answer.is_ok_and(|a| a.is_ok())
                };
                tokio::select! {
                    told = call => if !told {
                        // Соединение могло остаться от прежнего воркера: следующий раз — новое.
                        client = None;
                    },
                    () = self.dirty.notified() => {}
                }
            }
        }
    }

    fn give(state: &State, verdict: &Verdict) {
        if let (Some(queue), Some(upto)) = (&state.queue, verdict.upto) {
            queue.release(upto).unwrap_or_else(|e| die(format_args!("verdict: {e}")));
        }
    }
}

fn refused(state: &State, code: Code) -> Status {
    let fault = state.ledger.status().fault;
    let why = if fault.is_empty() { code.description().to_string() } else { fault };
    Status::new(code, why)
}

#[tonic::async_trait]
impl Guard for Agent {
    async fn seal(&self, request: Request<SealRequest>) -> Result<Response<SealAnswer>, Status> {
        let ask = request.into_inner();
        let mut state = self.state();
        // Всё, что уже в очереди, принадлежит этой эпохе: снимок ещё не начат.
        self.drain(&mut state);
        let held = state.ledger.seal(ask.term, ask.epoch).map_err(|code| refused(&state, code))?;
        Ok(Response::new(SealAnswer { held, boot_id: self.boot_id.clone(), run: self.run.clone() }))
    }

    async fn release(&self, request: Request<ReleaseRequest>) -> Result<Response<ReleaseAnswer>, Status> {
        let ask = request.into_inner();
        let mut state = self.state();
        // ADR-0016: эпоху, запечатанную другим запуском, учёт не видит.
        if ask.run != self.run && state.ledger.status().fault.is_empty() {
            return Err(Status::failed_precondition("the epoch was sealed by another run of the agent"));
        }
        let verdict = state.ledger.release(ask.term, ask.epoch).map_err(|code| refused(&state, code))?;
        Self::give(&state, &verdict);
        Ok(Response::new(ReleaseAnswer { released: verdict.released }))
    }

    async fn promote(&self, request: Request<PromoteRequest>) -> Result<Response<PromoteAnswer>, Status> {
        let ask = request.into_inner();
        let mut state = self.state();
        let verdict = state.ledger.promote(ask.term, ask.epoch).map_err(|code| refused(&state, code))?;
        Self::give(&state, &verdict);
        Ok(Response::new(PromoteAnswer { released: verdict.released }))
    }

    async fn status(&self, _: Request<StatusRequest>) -> Result<Response<StatusAnswer>, Status> {
        let mut state = self.state();
        self.drain(&mut state);
        let mut status = state.ledger.status();
        status.boot_id = self.boot_id.clone();
        status.disk_writes = disks::writes(Path::new(SYS_BLOCK)).unwrap_or_else(|why| {
            self.disks_unknown.call_once(|| eprintln!("lazarus-guest: счёт записей неизвестен: {why}"));
            None
        });
        if let Some(queue) = &state.queue {
            let counters = queue.counters().unwrap_or_else(|e| die(format_args!("счётчики очереди: {e}")));
            status.dropped = counters.full.saturating_add(counters.overrun);
        }
        Ok(Response::new(status))
    }
}

/// Конфиг сервиса. Пустой или `null` (так init virtax 0.1.18 передаёт отсутствующий) — всё по умолчанию.
#[derive(serde::Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Config {
    door: Option<SocketAddrV4>,
}

#[tonic::async_trait]
impl Guest for Agent {
    async fn configure(&self, request: Request<ConfigureRequest>) -> Result<Response<ConfigureAnswer>, Status> {
        let text = request.into_inner().config;
        let config: Config = match text.trim() {
            "" => Config::default(),
            json => serde_json::from_str::<Option<Config>>(json)
                .map_err(|e| Status::invalid_argument(format!("конфиг: {e}")))?
                .unwrap_or_default(),
        };
        let door = config.door.unwrap_or(DOOR);
        let mut state = self.state();
        // Без очереди правило не трогаем: агент всё равно сейчас выйдет.
        if state.queue.is_some() {
            rules::move_door(state.door, door).unwrap_or_else(|e| die(e));
            state.door = door;
        }
        Ok(Response::new(ConfigureAnswer { configured: state.queue.is_some() }))
    }

    /// Учёт хук не меняет: агент и так держит всё до `Release` или `Promote`. После старта из точки хост может быть
    /// другим, поэтому о незапечатанном сообщаем заново.
    async fn hook(&self, _: Request<HookRequest>) -> Result<Response<HookAnswer>, Status> {
        if self.state().ledger.hook() {
            self.dirty.notify_one();
        }
        Ok(Response::new(HookAnswer { done: true }))
    }
}

#[cfg(test)]
mod tests {
    //! Нужны права и программы из тестов очереди (`netlink`): тот же сетевой namespace с правилом на UDP.

    use super::*;
    use crate::netlink::tests::{NUM, Net};

    #[test]
    fn kernel_id_error_names_its_file() {
        let error = kernel_id("no-such-id").unwrap_err();
        assert!(error.to_string().starts_with("/proc/sys/kernel/random/no-such-id: "), "{error}");
    }

    /// `read` не запущен: сокет очереди читает только сам вызов.
    #[tokio::test]
    async fn seal_and_status_drain_the_queue_themselves() {
        let net = Net::new();
        let mut ledger = Ledger::new();
        let queue = Some(Queue::bind(NUM, 100, 1 << 20).unwrap());
        ledger.armed();
        let agent = Agent {
            state: Mutex::new(State { ledger, queue, door: DOOR }),
            boot_id: String::new(),
            run: String::new(),
            dirty: Notify::new(),
            disks_unknown: Once::new(),
        };

        net.send(0..3);
        let sealed = agent.seal(Request::new(SealRequest { term: 1, epoch: 1 })).await.unwrap().into_inner();
        assert_eq!(sealed.held, 3);

        net.send(3..5);
        let status = agent.status(Request::new(StatusRequest {})).await.unwrap().into_inner();
        assert_eq!((status.held_packets, status.unsealed_packets), (5, 2));
    }
}

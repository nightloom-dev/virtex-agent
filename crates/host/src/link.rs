//! Поток `Link.Attach` к контроллеру: heartbeat и вызовы агента через `Hosted.Call` (ADR-0007, ADR-0013).

use std::collections::HashMap;
use std::path::Path;
use std::sync::PoisonError;
use std::time::Duration;

use anyhow::Context;
use contracts::lazarus::host_said::Said;
use contracts::lazarus::link_client::LinkClient;
use contracts::lazarus::{Answered, CtrlSaid, Heartbeat, HostSaid};
use contracts::{CTRL_NAME, GUEST_SERVICE};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep, timeout, timeout_at};
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Request, Status};
use virtax::{Error, Missing};
use virtax_cluster_proto::hosted_client::HostedClient;
use virtax_cluster_proto::{HostedCallRequest, HostedCallStart, HostedChunk, hosted_call_request as hosted};

use crate::door::{self, Uplink};

const HEARTBEAT: Duration = Duration::from_millis(100);
const FIRST_PAUSE: Duration = Duration::from_millis(100);
/// Больше не ждём: пока потока нет, контроллер ходит к машинам запасным путём.
const MAX_PAUSE: Duration = Duration::from_secs(2);
/// Срок каждого шага: соединение TCP, TLS-рукопожатие, ответ на `Attach`.
const CONNECT: Duration = Duration::from_secs(3);
/// Тайм-аут вызова, если команда его не назвала.
const CALL: Duration = Duration::from_secs(1);
/// Сообщения, которые транспорт ещё не забрал.
const QUEUED: usize = 256;

pub struct Host {
    ctrl: Endpoint,
    authorization: MetadataValue<Ascii>,
    hosted: HostedClient<Channel>,
    /// Только для журнала контроллера.
    name: String,
    /// Есть ли поток и его очередь — для `Door`.
    uplink: watch::Sender<Uplink>,
    /// Что `Door` написал о запертом выводе, пока потока не было.
    locked: door::Locked,
}

impl Host {
    pub fn new(ctrl: &str, ca: &str, token: &str, worker: &Path) -> anyhow::Result<Self> {
        // Без TLS токен ушёл бы открытым текстом.
        anyhow::ensure!(ctrl.starts_with("https://"), "ctrl в конфиге должен начинаться с https://");
        let tls = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(ca))
            .domain_name(CTRL_NAME)
            // `connect_timeout` ниже рукопожатия не касается.
            .timeout(CONNECT);
        let ctrl = Endpoint::from_shared(ctrl.to_owned())
            .and_then(|endpoint| endpoint.tls_config(tls))
            .context("ctrl и ca из конфига")?
            .connect_timeout(CONNECT)
            // Пропавший без FIN контроллер иначе не заметить: heartbeat уходят в никуда.
            .http2_keep_alive_interval(Duration::from_secs(1))
            .keep_alive_timeout(Duration::from_secs(2));
        // Ошибка разбора не должна нести сам токен.
        let mut authorization: MetadataValue<Ascii> =
            format!("Bearer {token}").parse().ok().context("в токене недопустимые символы")?;
        authorization.set_sensitive(true);
        let worker = Endpoint::from_shared(format!("unix://{}", worker.display())).context("путь сокета воркера")?;
        let name = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_owned();
        let uplink = watch::Sender::new(Uplink::Gone { since: Instant::now(), lost: false });
        let hosted = HostedClient::new(worker.connect_lazy());
        Ok(Self { ctrl, authorization, hosted, name, uplink, locked: door::Locked::default() })
    }

    pub fn door(&self) -> door::Guest {
        door::Guest { hosted: self.hosted.clone(), stream: self.uplink.subscribe(), locked: self.locked.clone() }
    }

    /// Держит поток открытым: обрыв или отказ — пауза, растущая вдвое, и заново.
    pub async fn run(self) {
        let mut sequence = 0;
        let mut pause = FIRST_PAUSE;
        loop {
            let mut opened = None;
            let ended = self.session(&mut sequence, &mut opened).await;
            // Неудачная попытка отсчёт «без контроллера» не сдвигает.
            if opened.is_some() {
                self.uplink.send_replace(Uplink::Gone { since: Instant::now(), lost: true });
            }
            match ended {
                Ok(()) => tracing::warn!("контроллер закрыл поток"),
                Err(error) => tracing::warn!("нет потока к контроллеру: {error:#}"),
            }
            // Поток, проживший недолго (вытеснен, отказ), паузу не сбрасывает.
            if opened.is_some_and(|at: Instant| at.elapsed() > MAX_PAUSE) {
                pause = FIRST_PAUSE;
            }
            sleep(pause).await;
            pause = (pause * 2).min(MAX_PAUSE);
        }
    }

    fn heartbeat(&self, sequence: &mut u64) -> HostSaid {
        *sequence += 1;
        let heartbeat = Heartbeat { worker: self.name.clone(), sequence: *sequence };
        HostSaid { said: Some(Said::Heartbeat(heartbeat)) }
    }

    /// Один поток от открытия до обрыва. Всё начатое по его командам умирает вместе с ним: номера вызовов чужому потоку
    /// ничего не значат. В `opened` — когда контроллер принял `Attach`.
    async fn session(&self, sequence: &mut u64, opened: &mut Option<Instant>) -> anyhow::Result<()> {
        let (say, said) = mpsc::channel(QUEUED);
        say.try_send(self.heartbeat(sequence)).context("первый heartbeat")?;
        let channel = self.ctrl.connect().await?;
        let mut request = Request::new(ReceiverStream::new(said));
        request.metadata_mut().insert("authorization", self.authorization.clone());
        let attached = timeout(CONNECT, LinkClient::new(channel).attach(request)).await;
        let mut commands = attached.context("Attach без ответа")??.into_inner();
        *opened = Some(Instant::now());
        let before = self.uplink.send_replace(Uplink::Open(say.clone()));
        tracing::info!("поток к контроллеру открыт");
        // И после первого потока процесса, если до него успели написать о запертом выводе.
        let reported = std::mem::take(&mut *self.locked.lock().unwrap_or_else(PoisonError::into_inner));
        if matches!(before, Uplink::Gone { lost: true, .. }) || !reported.is_empty() {
            tracing::info!("controller is back");
        }

        let mut beat = interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
        beat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut calls = JoinSet::new();
        // Последняя команда каждой машины: следующая ждёт, пока та не закончится.
        let mut last: HashMap<String, oneshot::Receiver<()>> = HashMap::new();
        loop {
            tokio::select! {
                _ = beat.tick() => {
                    // Очередь полна — контроллер не читает, и лишний heartbeat ему не поможет.
                    let _ = say.try_send(self.heartbeat(sequence));
                }
                command = commands.message() => {
                    let Some(command) = command? else { return Ok(()) };
                    let (done, next) = oneshot::channel();
                    let previous = last.insert(command.machine.clone(), next);
                    calls.spawn(carry(self.hosted.clone(), command, previous, say.clone(), done));
                }
                Some(_) = calls.join_next() => {}
            }
        }
    }
}

/// Одна команда: дождаться предыдущей той же машины, спросить агента, ответить. Тайм-аут идёт с получения команды.
async fn carry(
    hosted: HostedClient<Channel>,
    command: CtrlSaid,
    previous: Option<oneshot::Receiver<()>>,
    say: mpsc::Sender<HostSaid>,
    // Уничтожается вместе с задачей: это и есть «закончилась».
    _done: oneshot::Sender<()>,
) {
    let CtrlSaid { call, machine, method, request, timeout_ms } = command;
    let limit = if timeout_ms == 0 { CALL } else { Duration::from_millis(timeout_ms.into()) };
    let deadline = Instant::now() + limit;
    let late = || Status::deadline_exceeded(format!("{method}: the agent did not answer in {} ms", limit.as_millis()));
    // Предыдущая, которой не дождались.
    let mut running = None;
    if let Some(mut previous) = previous
        && timeout_at(deadline, &mut previous).await.is_err()
    {
        running = Some(previous);
    }
    let answer = match running {
        Some(_) => Err(late()),
        None => timeout_at(deadline, ask(hosted, &machine, &method, request)).await.unwrap_or_else(|_| Err(late())),
    };
    let answered = match answer {
        Ok(answer) => Answered { call, answer, error: String::new(), code: Code::Ok as u32 },
        Err(status) => {
            let error = status.message().to_owned();
            Answered { call, answer: Vec::new(), error, code: status.code() as u32 }
        }
    };
    // Поток уже оборван — ответ никому не нужен.
    let _ = say.send(HostSaid { said: Some(Said::Answered(answered)) }).await;
    // Не дождались предыдущей: следующая всё равно не должна её обогнать.
    if let Some(running) = running {
        let _ = running.await;
    }
}

async fn ask(
    mut hosted: HostedClient<Channel>,
    machine: &str,
    method: &str,
    request: Vec<u8>,
) -> Result<Vec<u8>, Status> {
    let start =
        HostedCallStart { machine: machine.to_owned(), service: GUEST_SERVICE.to_owned(), method: method.to_owned() };
    let parts = [hosted::Request::Start(start), hosted::Request::Chunk(HostedChunk { bytes: request })];
    let parts = parts.map(|part| HostedCallRequest { request: Some(part) });
    let mut chunks = hosted.call(tokio_stream::iter(parts)).await.map_err(relayed)?.into_inner();
    let mut answer = Vec::new();
    while let Some(chunk) = chunks.message().await.map_err(relayed)? {
        answer.extend(chunk.bytes);
    }
    Ok(answer)
}

/// Отказ `Hosted` (`Call`, `WhoIs`) кодами контракта `Link`. У своих отказов virtax есть подробности в статусе;
/// без них это ответ агента или обрыв, и код остаётся. Увидено на virtax 0.1.18 в эмуляции 24.12: незнакомый адрес,
/// чужая или остановленная машина — `NoSuchCaller` с `NOT_FOUND`; машина на паузе своего `Capture` — сразу
/// `WrongPhase`.
pub fn relayed(status: Status) -> Status {
    if status.details().is_empty() {
        return status;
    }
    let message = status.message().to_owned();
    match Error::from(status) {
        // 5 — только «машины на этом воркере нет»; SDK узнаёт такой отказ, если он пришёл с кодом `NOT_FOUND`.
        Error::Missing(Missing::Other { name, .. }) if name == "virtax.cluster.NoSuchCaller" => {
            Status::not_found(message)
        }
        // Свой `FAILED_PRECONDITION` или `NOT_FOUND` virtax нельзя отдать как отказ агента или пропажу машины.
        _ => Status::unavailable(message),
    }
}

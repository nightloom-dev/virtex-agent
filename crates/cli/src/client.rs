//! Связь с контроллером: TLS на имя `lazarus-ctrl` и токен оператора в каждом вызове (ADR-0014).

use std::error::Error;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, anyhow};
use contracts::CTRL_NAME;
use contracts::lazarus::operator_client::OperatorClient;
use contracts::lazarus::{Event, EventsRequest, ProtectAnswer, ProtectRequest, UnitsAnswer, UnitsRequest};
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Request, Status, Streaming};

/// Срок соединения и каждого вызова, который отвечает сразу.
const ANSWER: Duration = Duration::from_secs(3);

pub struct Ctrl {
    client: OperatorClient<Channel>,
    authorization: MetadataValue<Ascii>,
}

/// Ответа не было: вышел срок `answer()` или оборвалось соединение. source есть только у того, что tonic сделал из ошибки
/// транспорта; у ответа сервера его нет, какой бы ни был код.
pub fn lost(status: &Status) -> bool {
    status.code() == Code::DeadlineExceeded || status.source().is_some()
}

/// Отказ контроллера словами: код и причина. Метаданные ответа не печатаются.
pub fn refusal(status: Status) -> anyhow::Error {
    let what = match status.code() {
        Code::Unauthenticated => "the controller rejected the token",
        _ if lost(&status) => "the controller is unreachable",
        _ => "the controller refused",
    };
    anyhow!("{what} ({:?}): {}", status.code(), status.message())
}

impl Ctrl {
    pub async fn connect(address: &str, ca: &Path, token: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(!address.contains("://"), "the controller address is host:port, without a scheme");
        let ca = std::fs::read(ca).with_context(|| format!("CA file {}", ca.display()))?;
        let tls =
            ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)).domain_name(CTRL_NAME).timeout(ANSWER);
        // Ошибка разбора не должна нести сам токен.
        let mut authorization: MetadataValue<Ascii> =
            format!("Bearer {token}").parse().ok().context("the token has characters that are not allowed")?;
        authorization.set_sensitive(true);
        let channel = Endpoint::from_shared(format!("https://{address}"))
            .and_then(|endpoint| endpoint.tls_config(tls))
            .context("controller address or CA file")?
            .connect_timeout(ANSWER)
            // Иначе пропавший без FIN контроллер оставит `events --follow` ждать вечно.
            .http2_keep_alive_interval(Duration::from_secs(1))
            .keep_alive_timeout(ANSWER)
            .connect()
            .await
            .map_err(|e| anyhow::Error::new(e).context("no connection to the controller"))?;
        Ok(Self { client: OperatorClient::new(channel), authorization })
    }

    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        request.metadata_mut().insert("authorization", self.authorization.clone());
        request
    }

    /// `Status` с его кодом отказа.
    pub async fn answer(&self, unit: &str) -> Result<UnitsAnswer, Status> {
        let request = self.request(UnitsRequest { unit: unit.to_owned() });
        let mut client = self.client.clone();
        let answered = tokio::time::timeout(ANSWER, client.status(request)).await;
        answered.map_err(|_| Status::deadline_exceeded("no answer to Status"))?.map(tonic::Response::into_inner)
    }

    pub async fn status(&self, unit: &str) -> anyhow::Result<UnitsAnswer> {
        self.answer(unit).await.map_err(refusal)
    }

    /// Ждёт столько, сколько готов ждать зовущий: контроллер отвечает, когда ответит агент.
    pub async fn protect(&self, asked: ProtectRequest) -> Result<ProtectAnswer, Status> {
        let answered = self.client.clone().protect(self.request(asked)).await;
        answered.map(tonic::Response::into_inner)
    }

    pub async fn events(&self, asked: EventsRequest) -> anyhow::Result<Streaming<Event>> {
        let mut client = self.client.clone();
        let answered = tokio::time::timeout(ANSWER, client.events(self.request(asked))).await;
        let answered = answered.map_err(|_| Status::deadline_exceeded("no answer to Events")).map_err(refusal)?;
        Ok(answered.map_err(refusal)?.into_inner())
    }
}

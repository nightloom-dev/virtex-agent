//! Связь с контроллером: TLS на имя `lazarus-ctrl` и токен оператора в каждом вызове (ADR-0014).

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

/// Отказ контроллера словами: код и причина. Метаданные ответа не печатаются.
pub fn refusal(status: Status) -> anyhow::Error {
    let what = match status.code() {
        Code::Unauthenticated => "контроллер не принял токен",
        // Unknown контроллер не шлёт: так tonic называет оборванное соединение.
        Code::Unavailable | Code::DeadlineExceeded | Code::Unknown => "контроллер недоступен",
        _ => "отказ контроллера",
    };
    anyhow!("{what} ({:?}): {}", status.code(), status.message())
}

impl Ctrl {
    pub async fn connect(address: &str, ca: &Path, token: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(!address.contains("://"), "адрес контроллера — адрес:порт, без схемы");
        let ca = std::fs::read(ca).with_context(|| format!("файл CA {}", ca.display()))?;
        let tls =
            ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)).domain_name(CTRL_NAME).timeout(ANSWER);
        // Ошибка разбора не должна нести сам токен.
        let mut authorization: MetadataValue<Ascii> =
            format!("Bearer {token}").parse().ok().context("в токене недопустимые символы")?;
        authorization.set_sensitive(true);
        let channel = Endpoint::from_shared(format!("https://{address}"))
            .and_then(|endpoint| endpoint.tls_config(tls))
            .context("адрес контроллера или файл CA")?
            .connect_timeout(ANSWER)
            // Иначе пропавший без FIN контроллер оставит `events --follow` ждать вечно.
            .http2_keep_alive_interval(Duration::from_secs(1))
            .keep_alive_timeout(ANSWER)
            .connect()
            .await
            .map_err(|e| anyhow::Error::new(e).context("нет связи с контроллером"))?;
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
        answered.map_err(|_| Status::deadline_exceeded("Status без ответа"))?.map(tonic::Response::into_inner)
    }

    pub async fn status(&self, unit: &str) -> anyhow::Result<UnitsAnswer> {
        self.answer(unit).await.map_err(refusal)
    }

    /// Ждёт столько, сколько готов ждать зовущий: контроллер отвечает, когда ответит агент.
    pub async fn protect(&self, asked: ProtectRequest) -> anyhow::Result<ProtectAnswer> {
        let answered = self.client.clone().protect(self.request(asked)).await;
        Ok(answered.map_err(refusal)?.into_inner())
    }

    pub async fn events(&self, asked: EventsRequest) -> anyhow::Result<Streaming<Event>> {
        let mut client = self.client.clone();
        let answered = tokio::time::timeout(ANSWER, client.events(self.request(asked))).await;
        Ok(answered.context("Events без ответа")?.map_err(refusal)?.into_inner())
    }
}

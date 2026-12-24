//! `lazarus-ctrl` без аргументов, всё из окружения (docs/modules/deploy.md): `Link` и `Operator` на порту 7600 под TLS.
//! Всё, чего не хватает, названо до открытия порта; значения секретов в вывод не попадают.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use contracts::CTRL_PORT;
use lazarus_ctrl::access::{Token, server_tls};
use lazarus_ctrl::cloud::Virtax;
use lazarus_ctrl::fleet::{Fleet, Settings};
use lazarus_ctrl::link::Link;
use lazarus_ctrl::operator::Operator;
use tokio::signal::unix::{SignalKind, signal};
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use virtax::{Api, ApiKey, Client};

/// Без пингов полуоткрытое соединение считается живым потоком.
const KEEPALIVE: Duration = Duration::from_millis(500);

fn required(name: &str) -> anyhow::Result<String> {
    let value = std::env::var(name).ok().filter(|value| !value.is_empty());
    value.with_context(|| format!("нет переменной {name}"))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_writer(std::io::stderr).with_ansi(false).init();
    let cert = PathBuf::from(required("LAZARUS_TLS_CERT")?);
    let key = PathBuf::from(required("LAZARUS_TLS_KEY")?);
    let (host, operator) = (required("LAZARUS_HOST_TOKEN")?, required("LAZARUS_OPERATOR_TOKEN")?);
    if host == operator {
        bail!("LAZARUS_HOST_TOKEN и LAZARUS_OPERATOR_TOKEN одинаковы: у хоста и оператора должны быть разные токены");
    }
    // Причины отказов разбора не печатаются: в них мог бы оказаться ключ, в том числе из перепутанной переменной.
    let api: Api = required("VIRTAX_API")?
        .parse()
        .ok()
        .context("VIRTAX_API не разобрать: нужен адрес или имя без порта либо https://имя")?;
    let api_key: ApiKey = required("VIRTAX_API_KEY")?.parse().ok().context("VIRTAX_API_KEY не разобрать")?;
    let table = std::env::var("LAZARUS_WORKER_ADDRS").unwrap_or_default();
    let tls = server_tls(&cert, &key).context("сертификат или ключ не читается")?;
    let mut server = Server::builder()
        .tls_config(tls)
        .context("LAZARUS_TLS_CERT и LAZARUS_TLS_KEY не годятся для TLS")?
        .http2_keepalive_interval(Some(KEEPALIVE))
        .http2_keepalive_timeout(Some(KEEPALIVE));
    let cloud = Virtax::new(Client::connect(&api, api_key).await.context("Control API")?);
    let (host, operator) =
        (Token::new(&host).context("пустой токен хоста")?, Token::new(&operator).context("пустой токен оператора")?);

    let mut terminate = signal(SignalKind::terminate()).context("SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("SIGINT")?;
    let at = SocketAddr::from((Ipv4Addr::UNSPECIFIED, CTRL_PORT));
    let incoming = TcpIncoming::bind(at).with_context(|| format!("порт {at}"))?.with_nodelay(Some(true));
    let (link, heard) = Link::new(host, cloud.clone());
    let fleet = Arc::new(Fleet::start(Arc::new(cloud), link.clone(), heard, table, Settings::default()));
    let operator = Operator::new(operator, fleet).service();
    let serving = server.add_service(link.service()).add_service(operator).serve_with_incoming(incoming);
    tracing::info!(%at, "lazarus-ctrl слушает");
    // Без плавного закрытия: потоки хостов не кончаются. Защищаемые машины остаются запертыми, как при падении.
    tokio::select! {
        served = serving => served.context("сервер перестал слушать"),
        _ = terminate.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
    }
}

//! `lazarus-ctrl` без аргументов, всё из окружения (docs/modules/deploy.md): `Link` и `Operator` на порту 7600 под TLS.
//! Всё, чего не хватает, названо до открытия порта; значения секретов в вывод не попадают.
//! Необязательные `LAZARUS_WINDOW_MS` и `LAZARUS_MERGE_MS` — окно коалесцинга и выдержка на слияние,
//! `LAZARUS_RELOCATE_EPOCHS` — через сколько эпох машине пора на короткий диск (ADR-0023), 0 — выключено.

use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use contracts::CTRL_PORT;
use lazarus_ctrl::access::{Token, Workers, server_tls};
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

/// Настройки по умолчанию с тем, что задано в окружении; пустая переменная — как не заданная.
fn settings(variable: impl Fn(&str) -> Option<OsString>) -> anyhow::Result<Settings> {
    // Значение в отказ не попадает: в переменную по ошибке мог попасть секрет.
    let number = |name: &str, range: RangeInclusive<u64>, of: &str| {
        let Some(value) = variable(name).filter(|value| !value.is_empty()) else { return Ok(None) };
        let number = value.to_str().and_then(|value| value.parse().ok()).filter(|number| range.contains(number));
        let (from, to) = (range.start(), range.end());
        number.map(Some).with_context(|| format!("{name}: нужно целое число {of} от {from} до {to}"))
    };
    let millis = |name: &str, range: RangeInclusive<u64>, default: Duration| {
        anyhow::Ok(number(name, range, "миллисекунд")?.map_or(default, Duration::from_millis))
    };
    let mut settings = Settings::default();
    let machine = &mut settings.machine;
    machine.window = millis("LAZARUS_WINDOW_MS", 1..=1000, machine.window)?;
    machine.merge = millis("LAZARUS_MERGE_MS", 0..=10_000, machine.merge)?;
    machine.relocate = number("LAZARUS_RELOCATE_EPOCHS", 0..=1_000_000, "эпох")?.unwrap_or(machine.relocate);
    Ok(settings)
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
    Workers::check(&table).map_err(|why| anyhow!(why))?;
    let settings = settings(|name| std::env::var_os(name))?;
    let tls = server_tls(&cert, &key)?;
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
    let fleet = Arc::new(Fleet::start(Arc::new(cloud), link.clone(), heard, table, settings));
    let operator = Operator::new(operator, fleet).service();
    let serving = server.add_service(link.service()).add_service(operator).serve_with_incoming(incoming);
    let (window, merge) = (settings.machine.window.as_millis(), settings.machine.merge.as_millis());
    let relocate = settings.machine.relocate;
    tracing::info!("действуют LAZARUS_WINDOW_MS={window} LAZARUS_MERGE_MS={merge} LAZARUS_RELOCATE_EPOCHS={relocate}");
    tracing::info!(%at, "lazarus-ctrl слушает");
    // Без плавного закрытия: потоки хостов не кончаются. Защищаемые машины остаются запертыми, как при падении.
    tokio::select! {
        served = serving => served.context("сервер перестал слушать"),
        _ = terminate.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(name: &str, value: &str) -> anyhow::Result<Settings> {
        settings(|asked| (asked == name).then(|| value.into()))
    }

    #[test]
    fn windows_from_the_environment_reach_the_settings() {
        let default = Settings::default().machine;
        for unset in [settings(|_| None), with("LAZARUS_MERGE_MS", "")] {
            let machine = unset.unwrap().machine;
            assert_eq!((machine.window, machine.merge), (Duration::from_millis(20), default.merge));
        }
        for (value, millis) in [("0", 0), ("350", 350), ("10000", 10_000)] {
            let machine = with("LAZARUS_MERGE_MS", value).unwrap().machine;
            assert_eq!((machine.window, machine.merge), (default.window, Duration::from_millis(millis)));
        }
        for (value, millis) in [("1", 1), ("1000", 1000)] {
            let machine = with("LAZARUS_WINDOW_MS", value).unwrap().machine;
            assert_eq!((machine.window, machine.merge), (Duration::from_millis(millis), default.merge));
        }
        let relocate = |value| with("LAZARUS_RELOCATE_EPOCHS", value).map(|settings| settings.machine.relocate);
        assert_eq!(default.relocate, 0);
        for (value, epochs) in [("", 0), ("0", 0), ("80", 80), ("1000000", 1_000_000)] {
            assert_eq!(relocate(value).unwrap(), epochs, "{value}");
        }
        for value in ["-1", "80.5", "1000001"] {
            let why = relocate(value).unwrap_err().to_string();
            assert_eq!(why, "LAZARUS_RELOCATE_EPOCHS: нужно целое число эпох от 0 до 1000000");
        }
    }
}

//! lazarus-host — host-сервис на каждом воркере. Назначение и правила — docs/modules/host.md.

mod door;
mod link;

use std::ffi::OsString;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use anyhow::Context;
use contracts::DOOR_PORT;
use contracts::lazarus::door_server::DoorServer;
use serde::Deserialize;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;

/// Переменная с токеном хоста: virtax кладёт её из хранилища секретов.
const TOKEN: &str = "LAZARUS_TOKEN";

/// Файл из `--config=`.
#[derive(Deserialize)]
struct Config {
    /// `https://…` — порт `Link` контроллера.
    ctrl: String,
    /// Сертификат, которому верим, без строк BEGIN и END; чужие корни не подходят. С целым PEM в настройках сервиса
    /// `virtax-install` откажет в следующем `up`: по первому PEM на узле он узнаёт свой кластер.
    ca: String,
}

/// Значение `--<name>=`. virtax дописывает свои аргументы после аргументов из `command`; незнакомые пропускаем.
fn argument(args: &[OsString], name: &str) -> anyhow::Result<PathBuf> {
    let prefix = format!("--{name}=");
    let value = args.iter().rev().find_map(|arg| arg.to_str()?.strip_prefix(&prefix));
    value.map(PathBuf::from).with_context(|| format!("нет аргумента {prefix}"))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_writer(std::io::stderr).with_ansi(false).init();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let (config, worker) = (argument(&args, "config")?, argument(&args, "worker")?);
    // virtax передаёт адрес без порта.
    let listen = argument(&args, "listen")?;
    let listen: IpAddr = listen.to_str().and_then(|at| at.parse().ok()).context("в --listen= не адрес")?;
    let text = std::fs::read(&config).with_context(|| format!("конфиг {}", config.display()))?;
    let config: Config = serde_json::from_slice(&text).with_context(|| format!("конфиг {}", config.display()))?;
    let token = std::env::var(TOKEN).ok().filter(|token| !token.is_empty());
    let token = token.with_context(|| format!("нет переменной {TOKEN}"))?;
    let ca = format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", config.ca);
    let host = link::Host::new(&config.ctrl, &ca, &token, &worker)?;
    let at = SocketAddr::new(listen, DOOR_PORT);
    let incoming = TcpIncoming::bind(at).with_context(|| format!("порт Door {at}"))?;
    let door = Server::builder().add_service(DoorServer::new(host.door())).serve_with_incoming(incoming);
    tokio::select! {
        served = door => served.context("Door перестал слушать"),
        () = host.run() => Ok(()),
    }
}

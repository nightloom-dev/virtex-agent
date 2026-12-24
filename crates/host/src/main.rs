//! lazarus-host — host-сервис на каждом воркере. Назначение и правила — docs/modules/host.md.

mod link;

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::Context;
use serde::Deserialize;

/// Переменная с токеном хоста: virtax кладёт её из хранилища секретов.
const TOKEN: &str = "LAZARUS_TOKEN";

/// Файл из `--config=`.
#[derive(Deserialize)]
struct Config {
    /// `https://…` — порт `Link` контроллера.
    ctrl: String,
    /// PEM, которому верим; чужие корни не подходят.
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
    let text = std::fs::read(&config).with_context(|| format!("конфиг {}", config.display()))?;
    let config: Config = serde_json::from_slice(&text).with_context(|| format!("конфиг {}", config.display()))?;
    let token = std::env::var(TOKEN).ok().filter(|token| !token.is_empty());
    let token = token.with_context(|| format!("нет переменной {TOKEN}"))?;
    link::Host::new(&config.ctrl, &config.ca, &token, &worker)?.run().await;
    Ok(())
}

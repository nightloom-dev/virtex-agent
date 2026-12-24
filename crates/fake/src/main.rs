//! `lazarus-fake-virtax <адрес> <каталог> [<сокет агента>]` — подделка отдельным процессом для сборки всей системы на
//! одной машине: Control API на `<адрес>:7400`, сокеты воркеров `<каталог>/<воркер>.sock`, гость — настоящий агент на
//! названном сокете или, без него, гость в памяти. Готова, когда напечатала `ready`. Живёт, пока не убьют.

use std::io;
use std::net::IpAddr;
use std::path::PathBuf;

use lazarus_fake_virtax::{Fake, WORKERS};

#[tokio::main]
async fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = || io::Error::new(io::ErrorKind::InvalidInput, "нужно: <адрес> <каталог> [<сокет агента>]");
    let ip: IpAddr = args.next().and_then(|ip| ip.parse().ok()).ok_or_else(usage)?;
    let dir = PathBuf::from(args.next().ok_or_else(usage)?);
    let fake = Fake::start(ip).await?;
    if let Some(agent) = args.next() {
        fake.guest_socket(agent);
    }
    for worker in WORKERS {
        let socket = dir.join(format!("{worker}.sock"));
        // Сокет прошлого запуска остаётся файлом и мешает занять путь.
        match std::fs::remove_file(&socket) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        fake.serve_worker(worker, &socket)?;
    }
    println!("ready");
    std::future::pending().await
}

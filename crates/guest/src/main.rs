//! lazarus-guest — агент внутри защищаемой машины. Назначение и правила — docs/modules/guest.md.

use std::path::PathBuf;
use std::process::ExitCode;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    // virtax: путь сокета — последний аргумент.
    let Some(socket) = std::env::args_os().skip(1).last().map(PathBuf::from) else {
        eprintln!("lazarus-guest: нужен путь сокета последним аргументом");
        return ExitCode::from(2);
    };
    match lazarus_guest::agent::serve(&socket).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("lazarus-guest: {}: {e}", socket.display());
            ExitCode::FAILURE
        }
    }
}

//! lazarus-bench — нагрузка и верификатор. Назначение и правила — docs/modules/bench.md.

mod conn;
mod load;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use lazarus_bench::check::{FailuresFile, check};
use lazarus_bench::history::parse;

#[derive(Parser)]
#[command(name = "lazarus-bench")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Нагрузка Redis по живым соединениям без переподключений; в конце — сводка строкой JSON.
    Redis(load::Args),
    /// Проверить историю: отчёт строкой JSON, код 1 при нарушениях.
    Check {
        history: PathBuf,
        /// Отказы и окна; без файла отказов не было.
        #[arg(long)]
        failures: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let done = match Cli::parse().command {
        Command::Redis(args) => load::run(args).await.map(|()| ExitCode::SUCCESS),
        Command::Check { history, failures } => verify(&history, failures.as_deref()),
    };
    done.unwrap_or_else(|e| {
        eprintln!("lazarus-bench: {e:#}");
        ExitCode::from(2)
    })
}

fn verify(history: &Path, failures: Option<&Path>) -> Result<ExitCode> {
    let read = |p: &Path| std::fs::read_to_string(p).with_context(|| format!("не прочитан {}", p.display()));
    let failures: FailuresFile = match failures {
        Some(p) => serde_json::from_str(&read(p)?).context("файл отказов")?,
        None => FailuresFile::default(),
    };
    let history = parse(&read(history)?).map_err(|e| anyhow!("история: {e}"))?;
    let report = check(&history, failures.failures()).map_err(|e| anyhow!("история: {e}"))?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(if report.violations.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

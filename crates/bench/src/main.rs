//! lazarus-bench — нагрузка и верификатор. Назначение и правила — docs/modules/bench.md.

mod conn;
mod load;
mod postgres;
mod run;
mod ssh;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use lazarus_bench::check::{FailuresFile, check};
use lazarus_bench::cost;
use lazarus_bench::history::parse;
use lazarus_bench::report::{self, Folder, Text as _};

#[derive(Parser)]
#[command(name = "lazarus-bench")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Redis load over live connections without reconnects; prints a JSON summary line at the end.
    Redis(load::Args),
    /// Journaled transfers between Postgres accounts without reconnects; password from LAZARUS_PG_PASSWORD.
    Postgres(postgres::Args),
    /// Load on live system ssh sessions (a shell and vim) without reconnects; prints a JSON summary line.
    Ssh(ssh::Args),
    /// Check a history: a JSON report line, exit code 1 on violations.
    Check {
        history: PathBuf,
        /// Faults and windows; without this file there were no faults.
        #[arg(long)]
        failures: Option<PathBuf>,
    },
    /// Fault series report from run folders: BASE.json and BASE.md, exit code 1 on headline violations.
    Report {
        #[arg(required = true)]
        folders: Vec<PathBuf>,
        #[arg(long)]
        out: String,
    },
    /// One long run under load: BASE.json, BASE.md, BASE.svg; exit code 1 on violations outside windows.
    Soak {
        folder: PathBuf,
        #[arg(long)]
        out: String,
    },
    /// Cost of protection, one run folder per point: BASE.json, BASE.md, BASE.svg.
    Curve {
        #[arg(required = true)]
        folders: Vec<PathBuf>,
        #[arg(long)]
        out: String,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let done = match Cli::parse().command {
        Command::Redis(args) => load::run(args).await.map(|()| ExitCode::SUCCESS),
        Command::Postgres(args) => postgres::run(args).await.map(|()| ExitCode::SUCCESS),
        Command::Ssh(args) => ssh::run(args).await.map(|()| ExitCode::SUCCESS),
        Command::Check { history, failures } => verify(&history, failures.as_deref()),
        Command::Report { folders, out } => summarize(&folders, &out),
        Command::Soak { folder: dir, out } => folder(&dir)
            .and_then(|f| cost::soak(&f).map_err(|e| anyhow!("{e}")))
            .and_then(|r| publish(&out, &r, r.markdown(), Some(r.svg()), r.broken())),
        Command::Curve { folders, out } => folders
            .iter()
            .map(|d| folder(d))
            .collect::<Result<Vec<_>>>()
            .and_then(|f| cost::curve(&f).map_err(|e| anyhow!("{e}")))
            .and_then(|r| publish(&out, &r, r.markdown(), Some(r.svg()), r.broken())),
    };
    done.unwrap_or_else(|e| {
        eprintln!("lazarus-bench: {e:#}");
        ExitCode::from(2)
    })
}

fn read(p: &Path) -> Result<String> {
    std::fs::read_to_string(p).with_context(|| format!("cannot read {}", p.display()))
}

/// Все файлы одной папки прогона, имя -> содержимое.
fn folder(dir: &Path) -> Result<Folder> {
    let mut files = Folder::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("cannot read folder {}", dir.display()))? {
        let path = entry?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
        if name.ends_with(".json") || name.ends_with(".jsonl") || name == "gaps.txt" {
            files.insert(name, read(&path)?);
        }
    }
    Ok(files)
}

fn summarize(folders: &[PathBuf], out: &str) -> Result<ExitCode> {
    let folders: Vec<Folder> = folders.iter().map(|d| folder(d)).collect::<Result<_>>()?;
    let report = report::build(&folders).map_err(|e| anyhow!("{e}"))?;
    publish(out, &report, report.markdown(), None, report.broken())
}

/// БАЗА.json, БАЗА.md и, если есть рисунок, БАЗА.svg.
fn publish(out: &str, json: &impl serde::Serialize, md: String, svg: Option<String>, broken: bool) -> Result<ExitCode> {
    let json = serde_json::to_string_pretty(json)? + "\n";
    for (ext, text) in [("json", Some(json)), ("md", Some(md)), ("svg", svg)] {
        let Some(text) = text else { continue };
        let path = format!("{out}.{ext}");
        std::fs::write(&path, text).with_context(|| format!("cannot write {path}"))?;
    }
    Ok(if broken { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

fn verify(history: &Path, failures: Option<&Path>) -> Result<ExitCode> {
    let failures: FailuresFile = match failures {
        Some(p) => serde_json::from_str(&read(p)?).context("failures file")?,
        None => FailuresFile::default(),
    };
    let history = parse(&read(history)?).map_err(|e| anyhow!("history: {e}"))?;
    let report = check(&history, failures.failures()).map_err(|e| anyhow!("history: {e}"))?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(if report.violations.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

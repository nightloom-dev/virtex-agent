//! lazarus — команда оператора (ADR-0014). Назначение и правила — docs/modules/cli.md.

mod client;
mod dashboard;
mod json;
mod live;
mod table;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand};
use contracts::lazarus::{EventsRequest, ProtectAnswer, ProtectRequest, State, Unit, event::What};
use tonic::Code;

use crate::client::Ctrl;

/// Как часто `protect` спрашивает состояние.
const POLL: Duration = Duration::from_millis(200);
/// Как часто `status --watch` обновляет таблицу.
const REFRESH: Duration = Duration::from_millis(500);

#[derive(Parser)]
#[command(name = "lazarus", about = "Operator commands of lazarus")]
struct Cli {
    #[command(flatten)]
    connect: Connect,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Connect {
    #[arg(
        long,
        global = true,
        env = "LAZARUS_CTRL",
        hide_env_values = true,
        help = "Controller: host:port, no scheme"
    )]
    ctrl: Option<String>,
    #[arg(long, global = true, env = "LAZARUS_CA", help = "CA file that signed the controller certificate")]
    ca: Option<PathBuf>,
    // Из окружения надёжнее: флаг виден в списке процессов.
    #[arg(long, global = true, env = "LAZARUS_TOKEN", hide_env_values = true)]
    #[arg(help = "Operator token; prefer the environment: a flag shows in the process list")]
    token: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Protect a machine and wait until it is PROTECTED")]
    Protect {
        machine: String,
        #[arg(long, help = "Worker to bring the machine up on after a failure")]
        standby: String,
        #[arg(long, default_value_t = 300, help = "Seconds to wait for PROTECTED")]
        timeout: u64,
        #[arg(long, help = "Print ProtectAnswer as a line of JSON")]
        json: bool,
    },
    #[command(about = "State of the protected machines and the workers")]
    Status {
        #[arg(help = "Machine; all of them if omitted")]
        unit: Option<String>,
        #[arg(long, conflicts_with = "json", help = "Redraw the table in place")]
        watch: bool,
        #[arg(long, help = "Print UnitsAnswer as a line of JSON")]
        json: bool,
    },
    #[command(about = "Live screen of the cluster")]
    Dashboard {
        #[arg(help = "Machine; the first protected one if omitted")]
        unit: Option<String>,
        #[arg(long, value_name = "FILE", help = "Report of `lazarus-bench report` (BASE.json), source of Lost writes")]
        report: Option<PathBuf>,
    },
    #[command(about = "Journal of the controller: a line of JSON per event")]
    Events {
        #[arg(long, default_value_t = 0, help = "Only events after this place")]
        after: u64,
        #[arg(long, help = "Do not exit, wait for new events")]
        follow: bool,
        #[arg(long, help = "Controller run that --after belongs to; the current one if omitted")]
        run: Option<String>,
    },
}

// Запись в stdout блокирует поток, пока труба полна. Соединение живёт в другом потоке и отвечает на пинги контроллера,
// иначе тот рвёт связь и журнал приходит обрезанным.
#[tokio::main(worker_threads = 1)]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("lazarus: {why:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let Connect { ctrl, ca, token } = cli.connect;
    let address = ctrl.filter(|v| !v.is_empty()).context("--ctrl or LAZARUS_CTRL is not set")?;
    let ca = ca.filter(|v| !v.as_os_str().is_empty()).context("--ca or LAZARUS_CA is not set")?;
    let token = token.filter(|v| !v.is_empty()).context("--token or LAZARUS_TOKEN is not set")?;
    let ctrl = Ctrl::connect(&address, &ca, &token).await?;
    match cli.command {
        Command::Protect { machine, standby, timeout, json } => {
            let unit = protect(&ctrl, machine, standby, Duration::from_secs(timeout)).await?;
            match json {
                true => print(&format!("{}\n", json::protected(&ProtectAnswer { unit: Some(unit) }))),
                false => print(&format!("{}: PROTECTED, standby worker {}\n", unit.machine, unit.standby)),
            }
        }
        Command::Status { unit, watch: true, .. } => watch(&ctrl, &unit.unwrap_or_default()).await,
        Command::Status { unit, json, .. } => {
            let unit = unit.unwrap_or_default();
            let answer = ctrl.status(&unit).await?;
            match json {
                true => print(&format!("{}\n", json::units(&answer))),
                false => print(&table::render(&answer, &unit)),
            }
        }
        Command::Dashboard { unit, report } => live::run(&ctrl, unit.unwrap_or_default(), report.as_deref()).await,
        Command::Events { after, follow, run } => events(&ctrl, after, follow, run).await,
    }
}

/// Пишет в stdout. Читающий закрыл трубу (`| head`) — это конец работы, а не ошибка.
fn print(text: &str) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(0),
        written => written.context("stdout"),
    }
}

/// `Protect` отвечает, когда агент держит вывод; PROTECTED наступает позже, его ждём по `Status`.
/// Потерянный ответ `Protect` спрашиваем повторным `Protect`: для той же машины и standby он успешен (контракт).
async fn protect(ctrl: &Ctrl, machine: String, standby: String, limit: Duration) -> anyhow::Result<Unit> {
    // Без ответа на `Status` повторять `Protect` весь срок незачем: адрес неверен или контроллер не работает.
    ctrl.status(&machine).await?;
    let mut seen = None;
    let mut lost = String::new();
    // Ответа на `Protect` не было ни разу — вызов мог и не дойти, и обещать продолжение нельзя.
    let mut rest = format!("whether the protection began is unknown, see lazarus status {machine}");
    let protected = async {
        let asked = ProtectRequest { machine: machine.clone(), standby };
        let answer = loop {
            match ctrl.protect(asked.clone()).await {
                Ok(answer) => break answer,
                Err(status) if client::lost(&status) => lost = format!("; {}", client::refusal(status)),
                Err(status) => return Err(client::refusal(status)),
            }
            tokio::time::sleep(POLL).await;
        };
        lost.clear();
        rest = "the controller carries on by itself".into();
        let id = answer.unit.map_or(machine, |unit| unit.unit);
        // Запуск контроллера, в ответе которого машина была.
        let mut listed_by = None;
        loop {
            let answer = match ctrl.answer(&id).await {
                Ok(answer) => answer,
                // Контроллер занят или перезапускается, а защиту он доведёт и сам: спрашиваем до своего срока.
                Err(status) if client::lost(&status) => {
                    lost = format!("; {}", client::refusal(status));
                    tokio::time::sleep(POLL).await;
                    continue;
                }
                Err(status) => return Err(client::refusal(status)),
            };
            lost.clear();
            match answer.units.into_iter().next() {
                Some(unit) => {
                    match unit.state() {
                        State::Protected => return Ok(unit),
                        State::Failed => bail!("protection failed: {}", why(ctrl, &unit.unit, State::Failed).await?),
                        state => seen = Some(state),
                    }
                    listed_by = Some(answer.run);
                }
                None if listed_by.as_ref() == Some(&answer.run) => {
                    bail!("protection was removed: {}", why(ctrl, &id, State::Unspecified).await?)
                }
                // Перезапущенный контроллер отвечает раньше, чем перечитал метки: его пустой список ничего не значит.
                None => {}
            }
            tokio::time::sleep(POLL).await;
        }
    };
    match tokio::time::timeout(limit, protected).await {
        Ok(done) => done,
        Err(_) => {
            let state = seen.map_or("unknown", |state| json::state_name(state as i32));
            bail!("not PROTECTED within {} s (state: {state}{lost}); {rest}", limit.as_secs())
        }
    }
}

/// Почему машина перешла в `to` — по последней такой записи журнала.
async fn why(ctrl: &Ctrl, unit: &str, to: State) -> anyhow::Result<String> {
    let mut journal = ctrl.events(EventsRequest::default()).await?;
    let mut why = String::new();
    while let Some(event) = journal.message().await.map_err(client::refusal)? {
        match event.what {
            Some(What::State(change)) if event.unit == unit && change.to() == to => why = change.why,
            _ => {}
        }
    }
    Ok(if why.is_empty() { "no reason given, see lazarus events".into() } else { why })
}

/// Первый ответ обязателен. Дальше обрыв связи не гасит экран: остаётся прошлая таблица с пометкой.
async fn watch(ctrl: &Ctrl, unit: &str) -> anyhow::Result<()> {
    let mut table = table::render(&ctrl.status(unit).await?, unit);
    let mut lost = String::new();
    print("\x1b[2J")?;
    loop {
        // Курсор в начало, строки затираются до конца: кадр не мигает.
        let frame = format!("{table}{lost}").replace('\n', "\x1b[K\n");
        print(&format!("\x1b[H{frame}\x1b[J"))?;
        tokio::time::sleep(REFRESH).await;
        match ctrl.answer(unit).await {
            Ok(answer) => (table, lost) = (table::render(&answer, unit), String::new()),
            Err(status) if status.code() == Code::Unauthenticated => return Err(client::refusal(status)),
            Err(status) => lost = format!("\nSTALE TABLE: {:#}\n", client::refusal(status)),
        }
    }
}

async fn events(ctrl: &Ctrl, after: u64, follow: bool, run: Option<String>) -> anyhow::Result<()> {
    // Место без запуска контроллер не учитывает и отдаёт всё с начала.
    let run = match run {
        Some(run) => run,
        None if after > 0 => ctrl.status("").await?.run,
        None => String::new(),
    };
    let mut journal = ctrl.events(EventsRequest { after, follow, run }).await?;
    while let Some(event) = journal.message().await.map_err(client::refusal)? {
        print(&format!("{}\n", json::event(&event)))?;
    }
    if follow {
        bail!("the controller closed the event stream");
    }
    Ok(())
}

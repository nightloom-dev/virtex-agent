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
#[command(name = "lazarus", about = "Команды оператора lazarus")]
struct Cli {
    #[command(flatten)]
    connect: Connect,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Connect {
    /// Контроллер: адрес:порт без схемы
    #[arg(long, global = true, env = "LAZARUS_CTRL", hide_env_values = true)]
    ctrl: Option<String>,
    /// Файл CA, которым подписан сертификат контроллера
    #[arg(long, global = true, env = "LAZARUS_CA")]
    ca: Option<PathBuf>,
    /// Токен оператора; из окружения надёжнее: флаг виден в списке процессов
    #[arg(long, global = true, env = "LAZARUS_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Защитить машину и дождаться PROTECTED
    Protect {
        machine: String,
        /// Воркер, на котором поднимать после отказа
        #[arg(long)]
        standby: String,
        /// Сколько секунд ждать PROTECTED
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Напечатать ProtectAnswer строкой JSON
        #[arg(long)]
        json: bool,
    },
    /// Состояние защищаемых машин и воркеров
    Status {
        /// Машина; без неё — все
        unit: Option<String>,
        /// Обновлять таблицу на месте
        #[arg(long, conflicts_with = "json")]
        watch: bool,
        /// Напечатать UnitsAnswer строкой JSON
        #[arg(long)]
        json: bool,
    },
    /// Живой экран кластера (текст на экране английский)
    Dashboard {
        /// Машина; без неё — первая под защитой
        unit: Option<String>,
        /// Отчёт `lazarus-bench report` (БАЗА.json): из него Lost writes
        #[arg(long, value_name = "ФАЙЛ")]
        report: Option<PathBuf>,
    },
    /// Журнал контроллера: строка JSON на событие
    Events {
        /// Только события после этого места
        #[arg(long, default_value_t = 0)]
        after: u64,
        /// Не выходить, ждать новых
        #[arg(long)]
        follow: bool,
        /// Запуск контроллера, к которому относится --after; без него — нынешний
        #[arg(long)]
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
    let address = ctrl.filter(|v| !v.is_empty()).context("не задан --ctrl или LAZARUS_CTRL")?;
    let ca = ca.filter(|v| !v.as_os_str().is_empty()).context("не задан --ca или LAZARUS_CA")?;
    let token = token.filter(|v| !v.is_empty()).context("не задан --token или LAZARUS_TOKEN")?;
    let ctrl = Ctrl::connect(&address, &ca, &token).await?;
    match cli.command {
        Command::Protect { machine, standby, timeout, json } => {
            let unit = protect(&ctrl, machine, standby, Duration::from_secs(timeout)).await?;
            match json {
                true => print(&format!("{}\n", json::protected(&ProtectAnswer { unit: Some(unit) }))),
                false => print(&format!("{}: PROTECTED, резервный воркер {}\n", unit.machine, unit.standby)),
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
async fn protect(ctrl: &Ctrl, machine: String, standby: String, limit: Duration) -> anyhow::Result<Unit> {
    let mut seen = None;
    let protected = async {
        let answer = ctrl.protect(ProtectRequest { machine: machine.clone(), standby }).await?;
        let id = answer.unit.map_or(machine, |unit| unit.unit);
        loop {
            let unit = ctrl.status(&id).await?.units.into_iter().next();
            let state = unit.as_ref().map(Unit::state);
            match (unit, state) {
                (Some(unit), Some(State::Protected)) => return Ok(unit),
                (Some(unit), Some(State::Failed)) => {
                    bail!("защита не удалась: {}", why(ctrl, &unit.unit, State::Failed).await?)
                }
                (None, _) => bail!("защиту сняли: {}", why(ctrl, &id, State::Unspecified).await?),
                _ => seen = state,
            }
            tokio::time::sleep(POLL).await;
        }
    };
    match tokio::time::timeout(limit, protected).await {
        Ok(done) => done,
        Err(_) => {
            let state = seen.map_or("неизвестно", |state| json::state_name(state as i32));
            bail!("не дождались PROTECTED за {} с (состояние: {state}); контроллер продолжает сам", limit.as_secs())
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
    Ok(if why.is_empty() { "причина не названа, см. lazarus events".into() } else { why })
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
            Err(status) => lost = format!("\nНЕТ СВЯЗИ, таблица устарела: {:#}\n", client::refusal(status)),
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
        bail!("контроллер закрыл поток событий");
    }
    Ok(())
}

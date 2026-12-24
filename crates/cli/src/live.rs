//! `lazarus dashboard`: терминал, клавиши, опрос контроллера и файл отчёта. Что рисовать, решает `dashboard`.

use std::cell::RefCell;
use std::io::IsTerminal;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, ensure};
use contracts::lazarus::EventsRequest;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event as Input, KeyCode, KeyModifiers};
use ratatui::widgets::Paragraph;
use tokio::time::{Instant, sleep};
use tonic::Code;

use crate::client::{self, Ctrl};
use crate::dashboard::{Lost, Model};

/// Перерисовка и `Status`.
const REFRESH: Duration = Duration::from_millis(200);
/// Как часто смотрим клавиши.
const KEYS: Duration = Duration::from_millis(50);

/// Модель и время последнего ответа `Status`.
type Shared = RefCell<(Model, Instant)>;

pub async fn run(ctrl: &Ctrl, asked: String, report: Option<&Path>) -> anyhow::Result<()> {
    ensure!(std::io::stdout().is_terminal(), "dashboard рисует только в терминале");
    // Первый ответ обязателен: неверный токен виден обычной строкой, а не поверх экрана.
    let mut model = Model::new(asked);
    model.status(ctrl.status("").await?);
    let shared = RefCell::new((model, Instant::now()));
    in_screen(async |terminal| {
        // Всё в одной задаче: паника где угодно разматывает и экран.
        tokio::select! {
            done = draw(terminal, &shared, report) => done,
            refused = poll(ctrl, &shared) => Err(refused),
            () = journal(ctrl, &shared) => Ok(()),
        }
    })
    .await?
}

/// Сырой режим и свой экран на время `body`. Паника возвращает терминал хуком, который ставит `try_init`.
async fn in_screen<T>(body: impl AsyncFnOnce(&mut DefaultTerminal) -> T) -> anyhow::Result<T> {
    let mut terminal = ratatui::try_init().context("терминал")?;
    let done = body(&mut terminal).await;
    ratatui::try_restore().context("терминал не вернуть в прежний режим")?;
    Ok(done)
}

async fn draw(terminal: &mut DefaultTerminal, shared: &Shared, report: Option<&Path>) -> anyhow::Result<()> {
    let mut lost = Report::default();
    let mut due = Instant::now();
    loop {
        if Instant::now() >= due {
            due = Instant::now() + REFRESH;
            let lost = report.and_then(|path| lost.read(path));
            let (model, answered) = &*shared.borrow();
            terminal.draw(|frame| {
                let area = frame.area();
                let lines = model.screen(area.width, area.height, answered.elapsed(), lost);
                frame.render_widget(Paragraph::new(lines), area);
            })?;
        }
        while event::poll(Duration::ZERO)? {
            if let Input::Key(key) = event::read()? {
                let interrupt = key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
                if interrupt || matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
                    return Ok(());
                }
            }
        }
        sleep(KEYS).await;
    }
}

/// Спрашивает `Status`. Кончается только отказом, после которого ждать нечего.
async fn poll(ctrl: &Ctrl, shared: &Shared) -> anyhow::Error {
    loop {
        sleep(REFRESH).await;
        match ctrl.answer("").await {
            Ok(answer) => {
                let (model, answered) = &mut *shared.borrow_mut();
                model.status(answer);
                *answered = Instant::now();
            }
            Err(status) if status.code() == Code::Unauthenticated => return client::refusal(status),
            Err(_) => {}
        }
    }
}

/// Читает журнал, после обрыва — с того же места. Сменился запуск — прежний поток бросает.
async fn journal(ctrl: &Ctrl, shared: &Shared) {
    loop {
        let (run, after) = {
            let model = &shared.borrow().0;
            (model.run.clone(), model.at)
        };
        if let Ok(mut events) = ctrl.events(EventsRequest { after, follow: true, run: run.clone() }).await {
            let mut current = run;
            while shared.borrow().0.run == current {
                tokio::select! {
                    next = events.message() => match next {
                        Ok(Some(event)) => {
                            current.clone_from(&event.run);
                            shared.borrow_mut().0.event(&event);
                        }
                        _ => break,
                    },
                    () = sleep(REFRESH) => {}
                }
            }
        }
        sleep(REFRESH).await;
    }
}

/// Отчёт `lazarus-bench report`: перечитывается, когда файл изменился.
#[derive(Default)]
struct Report {
    seen: Option<(SystemTime, u64)>,
    lost: Lost,
}

impl Report {
    fn read(&mut self, path: &Path) -> Lost {
        let seen = std::fs::metadata(path).ok().and_then(|file| Some((file.modified().ok()?, file.len())));
        if seen != self.seen {
            self.seen = seen;
            self.lost = std::fs::read(path).ok().and_then(|text| losses(&text));
        }
        // Файла нет — `seen` пуст, и прочитанное раньше уже забыто.
        self.lost
    }
}

fn losses(text: &[u8]) -> Lost {
    let report: serde_json::Value = serde_json::from_slice(text).ok()?;
    let count = |field: &str| report.get("losses")?.get(field)?.as_u64();
    Some((count("outside")?, count("in_window")?))
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn the_report_is_read_again_when_it_changes_and_a_bad_one_is_no_number() {
        let path = std::env::temp_dir().join(format!("lazarus-report-{}.json", std::process::id()));
        let mut report = Report::default();
        assert_eq!(report.read(&path), None);
        std::fs::write(&path, r#"{"losses":{"outside":2,"in_window":5,"unclear":1}}"#).unwrap();
        assert_eq!(report.read(&path), Some((2, 5)));
        std::fs::write(&path, r#"{"losses":{"outside":12,"in_window":0}}"#).unwrap();
        assert_eq!(report.read(&path), Some((12, 0)));
        std::fs::write(&path, r#"{"losses":{"outside":"#).unwrap();
        assert_eq!(report.read(&path), None);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(report.read(&path), None);
    }

    /// Не тест сам по себе: его запускает в псевдотерминале следующий.
    #[tokio::test]
    #[ignore = "запускается из a_panic_leaves_the_terminal_as_it_was"]
    async fn panics_inside_the_screen() {
        let _ = in_screen(async |terminal| {
            // Кадр прячет курсор: вернуть надо и его.
            terminal.draw(|_| {}).unwrap();
            assert!(Command::new("stty").arg("-a").status().unwrap().success());
            panic!("паника на экране");
        })
        .await;
    }

    #[test]
    fn a_panic_leaves_the_terminal_as_it_was() {
        let child = format!(
            "stty -g; '{}' --ignored --exact live::tests::panics_inside_the_screen --nocapture; stty -g",
            std::env::current_exe().unwrap().display()
        );
        let output = Command::new("script")
            .args(["-qec", &child, "/dev/null"])
            .output()
            .expect("нужна программа script (util-linux)");
        let said = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = said.lines().map(str::trim_end).filter(|line| !line.is_empty()).collect();
        assert!(said.contains("паника на экране") && said.contains("-icanon"), "{said}");
        assert_eq!(lines.first(), lines.last(), "{said}");
        let at = |code: &str| said.rfind(code).unwrap_or_else(|| panic!("нет {code:?} в {said}"));
        assert!(at("\x1b[?1049l") > at("\x1b[?1049h"), "{said}");
        assert!(at("\x1b[?25h") > at("\x1b[?1049h"), "{said}");
    }
}

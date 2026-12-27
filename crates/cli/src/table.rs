//! Таблица `lazarus status`: годится для видео вместо дашборда (A-28).

use contracts::lazarus::{State, Unit, UnitsAnswer, Window, WindowKind};

use crate::json::{kind_name, reason_name, state_name};

/// Строка с сервера не должна управлять терминалом.
pub fn clean(text: &str) -> String {
    text.replace(char::is_control, " ")
}

/// Окно, которое идёт. У потерянной машины (FAILED) поле остаётся, но окна уже нет: она не защищена и не работает.
pub fn open_window(unit: &Unit) -> Option<&Window> {
    unit.window.as_ref().filter(|_| unit.state() != State::Failed)
}

/// Колонки по самой длинной ячейке, через два пробела.
fn grid(rows: &[Vec<String>]) -> String {
    let columns = rows.first().map_or(0, Vec::len);
    let widths: Vec<usize> =
        (0..columns).map(|i| rows.iter().map(|row| row[i].chars().count()).max().unwrap_or(0)).collect();
    let mut text = String::new();
    for row in rows {
        let cells: Vec<String> = row.iter().zip(&widths).map(|(cell, width)| format!("{cell:width$}")).collect();
        text += cells.join("  ").trim_end();
        text.push('\n');
    }
    text
}

fn head(titles: &[&str]) -> Vec<Vec<String>> {
    vec![titles.iter().map(|&title| title.to_owned()).collect()]
}

/// Сколько окно уже открыто, по часам контроллера.
fn open_for(window: &Window, now_us: u64) -> String {
    format!("{:.1} s", now_us.saturating_sub(window.since_us) as f64 / 1e6)
}

/// `asked` — машина, о которой спрашивали; пусто — обо всех.
pub fn render(answer: &UnitsAnswer, asked: &str) -> String {
    let mut units = head(&["MACHINE", "NAME", "STATE", "TERM", "EPOCH", "CHAIN", "WORKER", "STANDBY", "WINDOW"]);
    let mut notes = String::new();
    for unit in &answer.units {
        let machine = clean(&unit.machine);
        let window = open_window(unit).map(|window| {
            let (kind, reason) = (kind_name(window.kind), reason_name(window.reason));
            let open = open_for(window, answer.now_us);
            let lost = match window.kind() {
                WindowKind::Full => "a failure loses the memory",
                _ => "a failure rolls back to the base point",
            };
            notes += &format!("!! WINDOW {machine}: unprotected for {open} — {kind} ({reason}): {lost}\n");
            format!("{kind} {open}")
        });
        if !unit.alarm.is_empty() {
            notes += &format!("!! ALARM {machine}: {}\n", clean(&unit.alarm));
        }
        units.push(vec![
            machine,
            clean(&unit.name),
            state_name(unit.state).to_owned(),
            unit.term.to_string(),
            unit.epoch.to_string(),
            unit.chain.to_string(),
            clean(&unit.worker),
            clean(&unit.standby),
            window.unwrap_or_else(|| "-".into()),
        ]);
    }
    let mut workers = head(&["WORKER", "VIRTAX", "HOST", "SILENT"]);
    for worker in &answer.workers {
        workers.push(vec![
            clean(&worker.name),
            if worker.alive { "alive" } else { "DEAD" }.into(),
            if worker.linked { "stream up" } else { "NO STREAM" }.into(),
            format!("{} ms", worker.silent_ms),
        ]);
    }
    let units = match answer.units.is_empty() {
        true if asked.is_empty() => "no protected machines\n".to_owned(),
        true => format!("machine {} is not protected\n", clean(asked)),
        false => grid(&units),
    };
    let notes = if notes.is_empty() { notes } else { format!("\n{notes}") };
    format!("{units}{notes}\n{}", grid(&workers))
}

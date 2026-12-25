//! Таблица `lazarus status`: годится для видео вместо дашборда (A-28).

use contracts::lazarus::{UnitsAnswer, Window, WindowKind};

use crate::json::{kind_name, reason_name, state_name};

/// Строка с сервера не должна управлять терминалом.
pub fn clean(text: &str) -> String {
    text.replace(char::is_control, " ")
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
    format!("{:.1} с", now_us.saturating_sub(window.since_us) as f64 / 1e6)
}

/// `asked` — машина, о которой спрашивали; пусто — обо всех.
pub fn render(answer: &UnitsAnswer, asked: &str) -> String {
    let mut units = head(&["МАШИНА", "ИМЯ", "СОСТОЯНИЕ", "TERM", "ЭПОХА", "ЦЕПОЧКА", "ВОРКЕР", "РЕЗЕРВ", "ОКНО"]);
    let mut notes = String::new();
    for unit in &answer.units {
        let machine = clean(&unit.machine);
        let window = unit.window.as_ref().map(|window| {
            let (kind, reason) = (kind_name(window.kind), reason_name(window.reason));
            let open = open_for(window, answer.now_us);
            let lost = match window.kind() {
                WindowKind::Full => "отказ теряет память",
                _ => "отказ откатит к базовой точке",
            };
            notes += &format!("!! ОКНО {machine}: без гарантии {open} — {kind} ({reason}): {lost}\n");
            format!("{kind} {open}")
        });
        if !unit.alarm.is_empty() {
            notes += &format!("!! ТРЕВОГА {machine}: {}\n", clean(&unit.alarm));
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
    let mut workers = head(&["ВОРКЕР", "VIRTAX", "ХОСТ", "МОЛЧИТ"]);
    for worker in &answer.workers {
        workers.push(vec![
            clean(&worker.name),
            if worker.alive { "alive" } else { "DEAD" }.into(),
            if worker.linked { "на связи" } else { "НЕТ ПОТОКА" }.into(),
            format!("{} мс", worker.silent_ms),
        ]);
    }
    let units = match answer.units.is_empty() {
        true if asked.is_empty() => "защищаемых машин нет\n".to_owned(),
        true => format!("машина {} не под защитой\n", clean(asked)),
        false => grid(&units),
    };
    let notes = if notes.is_empty() { notes } else { format!("\n{notes}") };
    format!("{units}{notes}\n{}", grid(&workers))
}

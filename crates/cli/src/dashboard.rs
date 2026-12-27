//! Модель экрана `lazarus dashboard`: ответы `Status` и события `Events` на входе, строки экрана на выходе. Ни сети,
//! ни часов, ни терминала здесь нет. Текст экрана — английский (A-47).

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use contracts::lazarus::event::What;
use contracts::lazarus::failover_step::Step;
use contracts::lazarus::{Event, State, Unit, UnitsAnswer, WindowKind, Worker};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::json::state_name;
use crate::table::{clean, open_window};

/// Меньше — вместо экрана просьба увеличить окно.
const MIN: (u16, u16) = (100, 30);
/// Строк о воркерах, не больше.
const WORKERS: usize = 4;
/// Столько последних эпох на графике.
const EPOCHS: usize = 120;
/// Предел цепочки слоёв virtax и длина поколения ctrl (`generation`): контракт их не несёт.
const LAYERS: u32 = 64;
const GENERATION: u32 = 40;
/// Молчание `Status` дольше этого — нет связи.
const SILENT: Duration = Duration::from_secs(1);
const STAGES: [&str; 5] = ["seal", "capture", "ready", "confirm", "release"];
const STEPS: [&str; 7] = ["verdict", "fenced", "disks", "created", "ports", "running", "promoted"];

/// Потери из отчёта `lazarus-bench report`: вне окон (с неясными) и внутри окон.
pub type Lost = Option<(u64, u64)>;

#[derive(Default)]
pub struct Model {
    /// Машина из команды; пусто — первая из `Status`.
    asked: String,
    /// id защиты на экране: при failover не меняется.
    selected: String,
    /// Запуск контроллера и место последнего события в его журнале.
    pub run: String,
    pub at: u64,
    now_us: u64,
    units: Vec<Unit>,
    workers: Vec<Worker>,
    tracks: BTreeMap<String, Track>,
    /// Начало журнала вытеснено: когда была первая точка, неизвестно.
    missed: bool,
}

/// Что известно о защите из событий этого запуска.
#[derive(Default)]
struct Track {
    epochs: VecDeque<Sample>,
    first_us: Option<u64>,
    /// Открытое окно и `base_epoch` из его открытия.
    window: Option<(WindowKind, u64)>,
    /// Окно открылось после последней эпохи графика.
    unmarked: Option<WindowKind>,
    failover: Option<Failover>,
    last: Option<Failover>,
    /// `term` -> воркер, на котором `Status` видел машину этого поколения.
    homes: BTreeMap<u64, String>,
}

struct Sample {
    stages: [u32; 5],
    base: bool,
    window: Option<WindowKind>,
}

impl Sample {
    fn ms(&self) -> f64 {
        self.stages.iter().map(|&us| f64::from(us)).sum::<f64>() / 1e3
    }
}

#[derive(Default)]
struct Failover {
    start_us: u64,
    end_us: u64,
    /// Поколения до и после; 0 — шагов ещё не было.
    from: u64,
    to: u64,
    steps: Vec<(usize, u64)>,
    failed: bool,
}

impl Model {
    pub fn new(asked: String) -> Self {
        Self { asked, ..Self::default() }
    }

    /// Журнал другого запуска начат заново: всё, что сложено из событий, выбрасывается.
    fn follow(&mut self, run: &str) {
        if self.run != run {
            self.run = run.to_owned();
            (self.at, self.missed) = (0, false);
            self.tracks.clear();
        }
    }

    pub fn status(&mut self, answer: UnitsAnswer) {
        self.follow(&answer.run);
        (self.now_us, self.units, self.workers) = (answer.now_us, answer.units, answer.workers);
        for unit in &self.units {
            // Между решением и новой машиной `term` уже новый, а воркер ещё старый.
            let homes = &mut self.tracks.entry(unit.unit.clone()).or_default().homes;
            match unit.state() {
                State::Arming | State::Protected | State::Compacting | State::Suspect => {
                    homes.insert(unit.term, unit.worker.clone());
                }
                // Воркер мог уже смениться раньше состояния: увиденного прежде это не заменяет.
                State::Fencing | State::Restoring => {
                    homes.entry(unit.term.saturating_sub(1)).or_insert_with(|| unit.worker.clone());
                }
                _ => {}
            }
        }
        let asked = |unit: &&Unit| self.asked.is_empty() || unit.unit == self.asked || unit.machine == self.asked;
        if !self.units.iter().any(|unit| unit.unit == self.selected) {
            self.selected = self.units.iter().find(asked).map(|unit| unit.unit.clone()).unwrap_or_default();
        }
    }

    pub fn event(&mut self, event: &Event) {
        self.follow(&event.run);
        self.at = event.at;
        if let Some(What::Missed(_)) = event.what {
            self.missed = true;
            self.tracks.values_mut().for_each(|track| track.epochs.clear());
            return;
        }
        let track = self.tracks.entry(event.unit.clone()).or_default();
        let time = event.time_us;
        let started = || Failover { start_us: time, ..Failover::default() };
        match &event.what {
            Some(What::Epoch(done)) => {
                track.first_us.get_or_insert(time);
                let stages = [done.seal_us, done.capture_us, done.ready_us, done.confirm_us, done.release_us];
                let window = track.unmarked.take().or(track.window.map(|(kind, _)| kind));
                track.epochs.push_back(Sample { stages, base: done.base, window });
                if track.epochs.len() > EPOCHS {
                    track.epochs.pop_front();
                }
            }
            Some(What::WindowOpened(open)) => {
                track.window = Some((open.kind(), open.base_epoch));
                track.unmarked = Some(open.kind());
            }
            Some(What::WindowClosed(_)) => track.window = None,
            Some(What::State(change)) => match change.to() {
                State::Suspect | State::Fencing | State::Restoring => {
                    track.failover.get_or_insert_with(started);
                }
                State::Failed => {
                    if let Some(failover) = track.failover.take() {
                        track.last = Some(Failover { end_us: time, failed: true, ..failover });
                    }
                }
                State::Unspecified => track.failover = None,
                // Ложное подозрение: решения не было.
                _ => drop(track.failover.take_if(|failover| failover.steps.is_empty())),
            },
            Some(What::Failover(done)) => {
                let Some(step) = (done.step as usize).checked_sub(1).filter(|&step| step < STEPS.len()) else { return };
                let failover = track.failover.get_or_insert_with(started);
                if failover.from == 0 {
                    failover.from = done.term.saturating_sub(1);
                } else if failover.to != done.term {
                    // Новое решение посреди восстановления: шаги идут заново, простой тот же.
                    failover.steps.clear();
                }
                failover.to = done.term;
                failover.steps.push((step, time));
                if done.step() == Step::Promoted {
                    failover.end_us = time;
                    track.last = track.failover.take();
                }
            }
            // Тревогу и счётчики отдаёт `Status`.
            _ => {}
        }
    }

    fn unit(&self) -> Option<&Unit> {
        self.units.iter().find(|unit| unit.unit == self.selected)
    }

    /// Экран `width`×`height`. `silent` — сколько нет ответа `Status`.
    pub fn screen(&self, width: u16, height: u16, silent: Duration, lost: Lost) -> Vec<Line<'static>> {
        if width < MIN.0 || height < MIN.1 {
            let (w, h) = MIN;
            return vec![
                Line::raw(format!("Enlarge the window: at least {w}×{h}, now {width}×{height}.")),
                Line::raw("q quits."),
            ];
        }
        let mut head = vec![Span::raw("lazarus dashboard · q quits")];
        if silent >= SILENT {
            let text = format!("no connection to the controller, {} s", silent.as_secs());
            head.extend([Span::raw("   "), Span::styled(text, red().add_modifier(Modifier::REVERSED))]);
        }
        let mut lines = vec![Line::from(head)];
        lines.push(title("WORKERS"));
        let unit = self.unit();
        workers(&mut lines, &self.workers, unit);
        let Some(unit) = unit else {
            let what = match self.asked.as_str() {
                "" => "a protected machine".to_owned(),
                asked => format!("machine {}", clean(asked)),
            };
            lines.extend([Line::default(), Line::raw(format!("waiting for {what}…"))]);
            return lines;
        };
        let empty = Track::default();
        let track = self.tracks.get(&unit.unit).unwrap_or(&empty);
        self.machine(&mut lines, unit, track, (usize::from(width), usize::from(height)));
        // Под failover и счётчики — 7 строк, под метки и стадии графика — 4: остальное ему.
        let rows = usize::from(height).saturating_sub(lines.len() + 11).max(3);
        graph(&mut lines, track, usize::from(width), rows);
        self.failover(&mut lines, track);
        self.counters(&mut lines, unit, track, lost);
        lines
    }

    fn machine(&self, lines: &mut Vec<Line<'static>>, unit: &Unit, track: &Track, (width, height): (usize, usize)) {
        lines.push(title(&format!("MACHINE {}  {}", clean(&unit.name), clean(&unit.machine))));
        let style = match unit.state() {
            State::Protected => Style::new().fg(Color::Green),
            State::Arming | State::Compacting => Style::new().fg(Color::Yellow),
            State::Failed => Style::new().fg(Color::White).bg(Color::Red),
            _ => red(),
        }
        .add_modifier(Modifier::BOLD);
        let name: Vec<String> = state_name(unit.state).chars().map(String::from).collect();
        let name = format!("   {}   ", name.join(" "));
        let bar = "━".repeat(name.chars().count());
        for text in [format!("┏{bar}┓"), format!("┃{name}┃"), format!("┗{bar}┛")] {
            lines.push(Line::styled(text, style));
        }
        let Unit { term, epoch, generation, chain, .. } = unit;
        lines.push(Line::raw(format!("term {term}   epoch {epoch}   generation {generation}")));
        let cells: String = (1..=LAYERS)
            .map(|layer| match (layer <= *chain, layer == GENERATION) {
                (true, true) => '▓',
                (true, false) => '█',
                (false, true) => '┃',
                (false, false) => '·',
            })
            .collect();
        lines.push(Line::raw(format!("chain {chain}/{LAYERS} {cells}  mark at {GENERATION}")));
        lines.push(open_window(unit).map_or_else(Line::default, |window| {
            let open = self.now_us.saturating_sub(window.since_us) as f64 / 1e6;
            let base = track.window.map_or(unit.epoch, |(_, base)| base);
            let then = match window.kind() {
                WindowKind::Full => "loses the memory".to_owned(),
                _ if base == 0 => "loses the memory".to_owned(),
                _ => format!("rolls back to epoch {base}"),
            };
            let color = if window.kind() == WindowKind::Full { Color::Red } else { Color::Yellow };
            let text = format!("no guarantee for {open:.1} s: a failure now {then}");
            Line::styled(text, Style::new().fg(color).add_modifier(Modifier::BOLD))
        }));
        // Тревоге — две строки; длинной — сколько можно взять у графика, оставив ему три.
        let alarm: Vec<char> = match unit.alarm.as_str() {
            "" => Vec::new(),
            alarm => format!("ALARM: {}", clean(alarm)).chars().collect(),
        };
        let mut parts: Vec<String> = alarm.chunks(width).map(String::from_iter).collect();
        let most = height.saturating_sub(lines.len() + 14).max(2);
        if parts.len() > most {
            parts.truncate(most);
            if let Some(last) = parts.last_mut() {
                last.pop();
                last.push('…');
            }
        }
        parts.resize(parts.len().max(2), String::new());
        lines.extend(parts.into_iter().map(|part| Line::styled(part, red())));
    }

    fn failover(&self, lines: &mut Vec<Line<'static>>, track: &Track) {
        lines.push(title("FAILOVER (controller clock)"));
        let seconds = |from: u64, to: u64| to.saturating_sub(from) as f64 / 1e6;
        if let Some(now) = &track.failover {
            let since = seconds(now.start_us, self.now_us);
            lines.push(Line::styled(format!("in progress: {since:.1} s"), red().add_modifier(Modifier::BOLD)));
            let mut steps: Vec<String> = now
                .steps
                .iter()
                .map(|&(step, at)| format!("{} {:.1}", STEPS[step], seconds(now.start_us, at)))
                .collect();
            let next = now.steps.last().map_or(0, |&(step, _)| step + 1);
            steps.extend(STEPS.get(next).map(|step| format!("{step} …")));
            lines.push(Line::raw(steps.join(" · ")));
            return;
        }
        lines.push(Line::raw(track.last.as_ref().map_or_else(
            || "none in this run".to_owned(),
            |last| {
                let home = |term| track.homes.get(&term).map_or_else(|| "—".to_owned(), |worker| clean(worker));
                let took = seconds(last.start_us, last.end_us);
                let Failover { from, to, .. } = *last;
                match last.failed {
                    true => format!("FAILED after {took:.1} s"),
                    false => format!("term {from} → {to}, {} → {}, {took:.1} s", home(from), home(to)),
                }
            },
        )));
        lines.push(Line::default());
    }

    fn counters(&self, lines: &mut Vec<Line<'static>>, unit: &Unit, track: &Track, lost: Lost) {
        lines.push(title("THIS RUN"));
        let c = unit.counters.unwrap_or_default();
        lines.push(Line::raw(format!(
            "epochs {} · packets released {}, dropped {} · capture refusals {}",
            c.epochs, c.packets_released, c.packets_dropped, c.captures_refused
        )));
        // `window_us` — только закрытые окна; открытое тоже без защиты.
        let open = unit.window.as_ref().map_or(0, |window| self.now_us.saturating_sub(window.since_us));
        let since = track.first_us.filter(|_| !self.missed).map(|first| self.now_us.saturating_sub(first));
        let protected = since.filter(|&since| since > 0).map_or_else(
            || "—".to_owned(),
            |since| format!("{:.1} %", 100.0 * (1.0 - (c.window_us + open) as f64 / since as f64).max(0.0)),
        );
        lines.push(Line::raw(format!(
            "windows {} · protected {protected} of the time · failovers {}",
            c.windows, c.failovers
        )));
        lines.push(Line::raw(match lost {
            Some((outside, inside)) => format!("Lost writes: {outside} · inside windows, separately: {inside}"),
            None => "Lost writes: —".to_owned(),
        }));
    }
}

fn red() -> Style {
    Style::new().fg(Color::Red)
}

fn title(text: &str) -> Line<'static> {
    Line::styled(text.to_owned(), Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED))
}

/// Воркеры машины и резервный — всегда на экране; не помещаются все — про остальных одна строка.
fn workers(lines: &mut Vec<Line<'static>>, all: &[Worker], unit: Option<&Unit>) {
    let pinned = |worker: &Worker| unit.is_some_and(|unit| worker.name == unit.worker || worker.name == unit.standby);
    let mut spare = match all.len() {
        few @ ..=WORKERS => few,
        _ => (WORKERS - 1).saturating_sub(all.iter().filter(|worker| pinned(worker)).count()),
    };
    let before = lines.len();
    for worker in all {
        if pinned(worker) {
            lines.push(worker_line(worker, unit));
        } else if spare > 0 {
            spare -= 1;
            lines.push(worker_line(worker, unit));
        }
    }
    let hidden = all.len() - (lines.len() - before);
    if hidden > 0 {
        lines.push(Line::raw(format!("{hidden} more")));
    }
}

fn worker_line(worker: &Worker, unit: Option<&Unit>) -> Line<'static> {
    let role = unit.map_or("", |unit| match (worker.name == unit.worker, worker.name == unit.standby) {
        (true, true) => "machine, standby",
        (true, false) => "machine",
        (false, true) => "standby",
        (false, false) => "",
    });
    let (alive, color) = if worker.alive { ("alive", Color::Green) } else { ("DEAD", Color::Red) };
    Line::from(vec![
        Span::raw(format!("{:<15} ", clean(&worker.name))),
        Span::styled(format!("{alive:<7}"), Style::new().fg(color)),
        Span::raw(format!(
            "{:<11}silent {:>6} ms   {role}",
            if worker.linked { "stream up" } else { "NO STREAM" },
            worker.silent_ms
        )),
    ])
}

/// Столбик на эпоху; не помещаются все — последние по ширине. p50, p99 и верх шкалы — по тем, что на графике.
fn graph(lines: &mut Vec<Line<'static>>, track: &Track, width: usize, rows: usize) {
    // Окно, после которого эпох ещё не было, тоже занимает колонку.
    let room = width - usize::from(track.unmarked.is_some());
    let shown = || track.epochs.iter().skip(track.epochs.len().saturating_sub(room));
    let mut sorted: Vec<f64> = shown().map(Sample::ms).collect();
    sorted.sort_by(f64::total_cmp);
    // Ближайший ранг.
    let rank = |percent: usize| sorted.get((sorted.len() * percent).div_ceil(100).saturating_sub(1)).copied();
    let max = sorted.last().copied().unwrap_or_default();
    let numbers = match (rank(50), rank(99)) {
        (Some(p50), Some(p99)) => {
            let count = sorted.len();
            format!("last {count} epochs · p50 {p50:.0} ms · p99 {p99:.0} ms · top {max:.0} ms · ▲ base ■ window")
        }
        _ => "no epochs yet".to_owned(),
    };
    lines.push(title(&format!("OUTPUT DELAY  {numbers}")));
    let mut columns: Vec<(f64, bool, Option<WindowKind>)> =
        shown().map(|sample| (sample.ms(), sample.base, sample.window)).collect();
    columns.extend(track.unmarked.map(|kind| (0.0, false, Some(kind))));
    for row in (0..rows).rev() {
        let bars: String = columns
            .iter()
            .map(|&(ms, ..)| {
                // Высота в восьмых клетки; ненулевая эпоха видна всегда.
                let high = if ms > 0.0 { ((ms / max * (rows * 8) as f64).round() as usize).max(1) } else { 0 };
                [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'][high.saturating_sub(row * 8).min(8)]
            })
            .collect();
        lines.push(Line::styled(bars, Style::new().fg(Color::Cyan)));
    }
    let bases: String = columns.iter().map(|&(_, base, _)| if base { '▲' } else { ' ' }).collect();
    lines.push(Line::raw(bases));
    lines.push(Line::from_iter(columns.iter().map(|&(.., window)| match window {
        Some(WindowKind::Full) => Span::styled("■", red()),
        Some(_) => Span::styled("■", Style::new().fg(Color::Yellow)),
        None => Span::raw(" "),
    })));
    lines.push(Line::raw(track.epochs.back().map_or_else(String::new, |last| {
        let stages: Vec<String> =
            STAGES.iter().zip(last.stages).map(|(name, us)| format!("{name} {}", (us + 500) / 1000)).collect();
        format!("{} ms", stages.join(" · "))
    })));
}

#[cfg(test)]
mod tests;

//! Soak по папке прогона (AC-13) — чистая логика: на входе тексты файлов, на выходе только числа,
//! порогов здесь нет. Что в папке и как считается каждое поле — docs/modules/bench-internals.md. Вывод — английский (A-47).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::check::Offset;
use crate::plot;
use crate::report::{self, Event, Folder, Found, Header};
use crate::summary::percentile;

const MINUTE_US: i64 = 60_000_000;
const MIB: f64 = (1u64 << 20) as f64;

#[derive(Deserialize)]
struct Sample {
    at_us: i64,
    status: Option<Status>,
    pool_used: u64,
}

#[derive(Deserialize)]
struct Status {
    run: String,
    units: Vec<Unit>,
}

#[derive(Deserialize)]
struct Unit {
    counters: Option<Counters>,
}

#[derive(Deserialize, Clone, Copy, Default)]
struct Counters {
    epochs: u64,
    captures_refused: u64,
    points_failed: u64,
    failovers: u64,
    windows: u64,
    window_us: u64,
}

#[derive(Debug, Serialize)]
pub struct Windows {
    pub count: u64,
    pub us: u64,
}

#[derive(Debug, Serialize)]
pub struct Pool {
    pub first: u64,
    pub last: u64,
    pub growth: i64,
}

#[derive(Debug, Serialize)]
pub struct Pauses {
    pub n: usize,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

#[derive(Debug, Serialize)]
pub struct Load {
    pub name: String,
    pub rps: f64,
    pub p50_us: Option<i64>,
    pub p95_us: Option<i64>,
    pub p99_us: Option<i64>,
}

/// Эпохи одной минуты нагрузки, мс: сумма всех этапов.
#[derive(Debug, Serialize)]
pub struct Minute {
    pub minute: i64,
    pub n: usize,
    pub p50: f64,
    pub p95: f64,
}

#[derive(Debug, Serialize)]
pub struct Soak {
    pub header: Header,
    pub seconds: f64,
    pub epochs: u64,
    pub captures_refused: u64,
    pub points_failed: u64,
    pub failovers: u64,
    pub windows: Windows,
    pub chain_max: u32,
    pub protected_share: Option<f64>,
    pub pool: Pool,
    pub pauses_ms: Option<Pauses>,
    pub loads: Vec<Load>,
    pub epoch_ms: Vec<Minute>,
    pub violations: Vec<Found>,
    pub unread: usize,
    pub notes: Vec<String>,
    /// Только для рисунка: (минуты от начала нагрузки, занято ГиБ).
    #[serde(skip)]
    used: Vec<(f64, f64)>,
    /// Только для рисунка: секунды под окнами в каждую минуту.
    #[serde(skip)]
    closed: Vec<f64>,
}

/// То, что из одной папки нужно обоим отчётам.
struct Run {
    base: report::Report,
    /// От первой до последней операции клиентов, часы bench.
    from: i64,
    to: i64,
    loads: Vec<Load>,
    /// Выборки внутри нагрузки, по времени; их не меньше двух.
    samples: Vec<Sample>,
    /// Счётчики: разность первой и последней выборки; без защиты — нули.
    counted: Counters,
    offset: Offset,
    events: Vec<Event>,
}

fn run(folder: &Folder) -> Result<Run, String> {
    // Шапку, нарушения, долю защищённого времени и заметки об окнах считает тот же код, что у `report`.
    let base = report::build(std::slice::from_ref(folder))?;
    let protected = base.header.protected;
    if !base.faults.is_empty() {
        return Err("faults.jsonl: a cost run must have no faults".into());
    }
    let loads = report::loads(folder)?;
    let (from, to) = report::span(&loads);
    if from >= to {
        return Err("the load has no client operations".into());
    }
    let mut samples: Vec<Sample> = report::lines(folder, "samples.jsonl")?;
    samples.retain(|s| (from..=to).contains(&s.at_us));
    samples.sort_by_key(|s| s.at_us);
    if samples.len() < 2 {
        return Err("samples.jsonl: fewer than two samples inside the load".into());
    }
    let mut counted = Counters::default();
    let (mut offset, mut events) = (Offset::default(), Vec::new());
    if protected {
        let mut ends = Vec::new();
        let mut runs = BTreeSet::new();
        for sample in &samples {
            let status = sample.status.as_ref();
            let counters = status.and_then(|s| s.units.first()).and_then(|u| u.counters);
            let (Some(status), Some(counters)) = (status, counters) else {
                return Err(format!("samples.jsonl: no counters in the sample at {}", sample.at_us));
            };
            runs.insert(&status.run);
            ends.push(counters);
        }
        if runs.len() > 1 {
            return Err("the controller run changed between samples: its counters started from zero again".into());
        }
        let (a, b) = (ends[0], ends[ends.len() - 1]);
        counted = Counters {
            epochs: b.epochs.saturating_sub(a.epochs),
            captures_refused: b.captures_refused.saturating_sub(a.captures_refused),
            points_failed: b.points_failed.saturating_sub(a.points_failed),
            failovers: b.failovers.saturating_sub(a.failovers),
            windows: b.windows.saturating_sub(a.windows),
            window_us: b.window_us.saturating_sub(a.window_us),
        };
        offset = report::offset(folder)?;
        let lives: Vec<(i64, i64)> = loads.iter().filter_map(|l| l.life).collect();
        events = report::one_unit(report::lines(folder, "events.jsonl")?, offset, &lives)?;
    }
    let loads = loads
        .iter()
        .map(|l| {
            let s = &l.summary;
            Load { name: l.name.to_owned(), rps: s.rps, p50_us: s.p50_us, p95_us: s.p95_us, p99_us: s.p99_us }
        })
        .collect();
    Ok(Run { base, from, to, loads, samples, counted, offset, events })
}

fn seconds(us: i64) -> f64 {
    us as f64 / 1e6
}

/// Столько самых долгих остановок, сколько было эпох: остальные — машина ждала процессора (как в эксперименте 1).
fn pauses(folder: &Folder, epochs: u64, notes: &mut Vec<String>) -> Result<Option<Pauses>, String> {
    let Some(text) = folder.get("gaps.txt") else {
        notes.push("no gaps.txt: machine pauses are unknown".into());
        return Ok(None);
    };
    // В целых микросекундах, чтобы считать тот же процентиль, что у задержек.
    let us = |line: &str| line.trim().parse::<f64>().map(|ms| (ms * 1e3).round() as i64);
    let gaps = text.lines().filter(|l| !l.trim().is_empty()).map(us);
    let mut gaps: Vec<i64> = gaps.collect::<Result<_, _>>().map_err(|e| format!("gaps.txt: {e}"))?;
    let epochs = usize::try_from(epochs).unwrap_or(usize::MAX);
    if gaps.len() < epochs {
        notes.push(format!("gaps.txt: {} pauses for {epochs} epochs", gaps.len()));
    }
    gaps.sort_unstable_by(|a, b| b.cmp(a));
    gaps.truncate(epochs);
    gaps.reverse();
    let ms = |p| percentile(&gaps, p).map(|us| us as f64 / 1e3);
    let all = (ms(50), ms(95), ms(99), ms(100));
    let (Some(p50), Some(p95), Some(p99), Some(max)) = all else {
        notes.push("no epochs or no pauses: nothing to report about pauses".into());
        return Ok(None);
    };
    Ok(Some(Pauses { n: gaps.len(), p50, p95, p99, max }))
}

pub fn soak(folder: &Folder) -> Result<Soak, String> {
    let run = run(folder)?;
    let (from, to, offset) = (run.from, run.to, run.offset);
    let mut notes = run.base.notes;
    let pauses_ms = pauses(folder, run.counted.epochs, &mut notes)?;

    let middle = (offset.min_us + offset.max_us) / 2;
    let mut minutes: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let mut chain_max = 0;
    for e in &run.events {
        let (at, Some(done)) = (e.time_us - middle, &e.epoch) else { continue };
        if !(from..=to).contains(&at) {
            continue;
        }
        chain_max = chain_max.max(done.chain);
        if !done.base {
            let stages = [done.seal_us, done.capture_us, done.ready_us, done.confirm_us, done.release_us];
            minutes.entry((at - from) / MINUTE_US).or_default().push(stages.into_iter().map(i64::from).sum());
        }
    }
    let epoch_ms = minutes
        .into_iter()
        .map(|(minute, mut all)| {
            all.sort_unstable();
            let ms = |p| percentile(&all, p).unwrap_or_default() as f64 / 1e3;
            Minute { minute, n: all.len(), p50: ms(50), p95: ms(95) }
        })
        .collect();

    // Окна заново по тому же журналу; заметки о них уже есть из `base`.
    let windows = report::windows(&run.events, 1, &mut Vec::new());
    let closed = (0..(to - from + MINUTE_US - 1) / MINUTE_US)
        .map(|m| {
            let start = from + m * MINUTE_US;
            seconds(report::unprotected(&windows, offset, (start, to.min(start + MINUTE_US))))
        })
        .collect();

    let samples = &run.samples;
    let (first_at, last_at) = (samples[0].at_us, samples[samples.len() - 1].at_us);
    let quarter = (last_at - first_at) / 4;
    let lowest = |keep: &dyn Fn(i64) -> bool| {
        samples.iter().filter(|s| keep(s.at_us)).map(|s| s.pool_used).min().unwrap_or_default()
    };
    let first = lowest(&|at| at <= first_at + quarter);
    let last = lowest(&|at| at >= last_at - quarter);
    let used = samples.iter().map(|s| (seconds(s.at_us - from) / 60.0, s.pool_used as f64 / MIB / 1024.0)).collect();

    let c = run.counted;
    Ok(Soak {
        header: run.base.header,
        seconds: seconds(to - from),
        epochs: c.epochs,
        captures_refused: c.captures_refused,
        points_failed: c.points_failed,
        failovers: c.failovers,
        windows: Windows { count: c.windows, us: c.window_us },
        chain_max,
        protected_share: run.base.protected_share,
        pool: Pool { first, last, growth: last as i64 - first as i64 },
        pauses_ms,
        loads: run.loads,
        epoch_ms,
        violations: run.base.violations,
        unread: run.base.losses.unread,
        notes,
        used,
        closed,
    })
}

fn outside(violations: &[Found]) -> usize {
    violations.iter().filter(|f| !f.violation.in_window).count()
}

fn head(out: &mut String, title: &str, h: &Header) -> std::fmt::Result {
    let join = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>().join("; ");
    writeln!(out, "# {title}\n")?;
    for (name, value) in [
        ("date", &h.date),
        ("commit", &h.commit),
        ("virtax", &h.virtax),
        ("hardware", &h.hardware),
        ("dead_after, s", &h.dead_after_s),
        ("layout", &h.layout),
    ] {
        writeln!(out, "- {name}: {}", join(value))?;
    }
    Ok(())
}

fn tail(out: &mut String, violations: &[Found], unread: usize, notes: &[String]) -> std::fmt::Result {
    writeln!(out, "\n- violations outside windows: {}, unread keys: {unread}", outside(violations))?;
    for note in notes {
        writeln!(out, "- note: {note}")?;
    }
    Ok(())
}

/// Число для таблицы; нет его — прочерк, а не ноль.
fn cell(value: Option<f64>, digits: usize) -> String {
    value.map_or_else(|| "—".into(), |v| format!("{v:.digits$}"))
}

fn ms(us: Option<i64>) -> Option<f64> {
    us.map(|us| us as f64 / 1e3)
}

impl Soak {
    pub fn broken(&self) -> bool {
        outside(&self.violations) > 0
    }

    pub fn markdown(&self) -> String {
        let mut out = String::new();
        // Запись в String не падает.
        let _ = self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) -> std::fmt::Result {
        head(out, "Soak run", &self.header)?;
        writeln!(out, "\n## Protection\n")?;
        writeln!(out, "- time under load: {:.1} min", self.seconds / 60.0)?;
        writeln!(out, "- epochs: {}", self.epochs)?;
        writeln!(out, "- refused captures: {}, failed points: {}", self.captures_refused, self.points_failed)?;
        writeln!(out, "- failovers: {}", self.failovers)?;
        let w = &self.windows;
        writeln!(out, "- windows without guarantee: {}, {:.1} s in total", w.count, w.us as f64 / 1e6)?;
        let share = self.protected_share.map(|s| s * 100.0);
        writeln!(out, "- protected share of time, %: {}", cell(share, 2))?;
        writeln!(out, "- longest chain of points: {}", self.chain_max)?;
        let p = &self.pool;
        let mib = |bytes: f64| bytes / MIB;
        writeln!(
            out,
            "- pool space used, MiB (lowest in the first and last quarter): {:.0} → {:.0}, growth {:.0}",
            mib(p.first as f64),
            mib(p.last as f64),
            mib(p.growth as f64)
        )?;
        if let Some(Pauses { n, p50, p95, p99, max }) = &self.pauses_ms {
            writeln!(
                out,
                "- machine pauses, ms (p50 / p95 / p99 / max of {n}): {p50:.1} / {p95:.1} / {p99:.1} / {max:.1}"
            )?;
        }
        writeln!(
            out,
            "\n## Load\n\n| load | requests/s | p50, ms | p95, ms | p99, ms |\n| --- | --- | --- | --- | --- |"
        )?;
        for l in &self.loads {
            let [p50, p95, p99] = [l.p50_us, l.p95_us, l.p99_us].map(|us| cell(ms(us), 1));
            writeln!(out, "| {} | {:.0} | {p50} | {p95} | {p99} |", l.name, l.rps)?;
        }
        tail(out, &self.violations, self.unread, &self.notes)
    }

    pub fn svg(&self) -> String {
        let epochs: Vec<(f64, f64)> = self.epoch_ms.iter().map(|m| (m.minute as f64 + 0.5, m.p50)).collect();
        plot::soak(self.seconds / 60.0, &self.used, &epochs, &self.closed)
    }
}

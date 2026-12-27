//! Цена защиты и soak по папкам прогонов (AC-13, AC-14) — чистая логика: на входе тексты файлов, на выходе только числа,
//! порогов здесь нет. Что в папке и как считается каждое поле — docs/modules/bench-internals.md. Вывод — английский (A-47).

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::check::Offset;
use crate::plot;
use crate::report::{self, Event, Folder, Found, Header, Text};
use crate::summary::percentile;

const MINUTE_US: i64 = 60_000_000;
const MIB: f64 = (1u64 << 20) as f64;

/// Поля `meta.json`, которые `report` не читает.
#[derive(Deserialize)]
struct Extra {
    window_ms: Option<u64>,
    memory_mib: Option<u64>,
}

#[derive(Deserialize)]
struct Sample {
    at_us: i64,
    status: Option<Status>,
    pool_used: u64,
    pool_sent: Option<u64>,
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

/// Эпохи одной минуты нагрузки, мс: сумма всех этапов. Без эпох — `n: 0` и `null`.
#[derive(Debug, Serialize)]
pub struct Minute {
    pub minute: i64,
    pub n: usize,
    pub p50: Option<f64>,
    pub p95: Option<f64>,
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

#[derive(Debug, Serialize)]
pub struct Point {
    pub protected: bool,
    pub window_ms: Option<u64>,
    pub memory_mib: u64,
    pub seconds: f64,
    pub rps: f64,
    pub p50_us: Option<i64>,
    pub p99_us: Option<i64>,
    pub epochs: u64,
    pub epochs_per_s: f64,
    pub pool_mib_s: Option<f64>,
    pub epoch_mib: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct Curve {
    pub header: Header,
    pub points: Vec<Point>,
    pub violations: Vec<Found>,
    pub unread: usize,
    pub notes: Vec<String>,
}

/// То, что из одной папки нужно обоим отчётам.
struct Run {
    base: report::Report,
    extra: Extra,
    /// От первой до последней операции клиентов, часы bench.
    from: i64,
    to: i64,
    loads: Vec<Load>,
    kinds: BTreeSet<String>,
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
    let meta = folder.get("meta.json").ok_or("no meta.json")?;
    let extra: Extra = serde_json::from_str(meta).map_err(|e| format!("meta.json: {e}"))?;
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
    let kinds = loads.iter().map(|l| report::kind_of(l.name).to_owned()).collect();
    let loads = loads
        .iter()
        .map(|l| {
            let s = &l.summary;
            Load { name: l.name.to_owned(), rps: s.rps, p50_us: s.p50_us, p95_us: s.p95_us, p99_us: s.p99_us }
        })
        .collect();
    Ok(Run { base, extra, from, to, loads, kinds, samples, counted, offset, events })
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
    // Все минуты нагрузки, и те, где эпох не было: простой защиты должен быть виден.
    let count = (to - from + MINUTE_US - 1) / MINUTE_US;
    let mut minutes: Vec<Vec<i64>> = (0..count).map(|_| Vec::new()).collect();
    let mut chain_max = 0;
    for e in &run.events {
        let (at, Some(done)) = (e.time_us - middle, &e.epoch) else { continue };
        if !(from..=to).contains(&at) {
            continue;
        }
        chain_max = chain_max.max(done.chain);
        if !done.base {
            let stages = [done.seal_us, done.capture_us, done.ready_us, done.confirm_us, done.release_us];
            // Эпоха ровно на последней операции — в последней минуте.
            let minute = ((at - from) / MINUTE_US).min(count - 1);
            minutes[minute as usize].push(stages.into_iter().map(i64::from).sum());
        }
    }
    let empty = minutes.iter().filter(|all| all.is_empty()).count();
    if run.base.header.protected && empty > 0 {
        notes.push(format!("no epochs in {empty} of {count} minutes under load"));
    }
    let epoch_ms = (0..)
        .zip(minutes)
        .map(|(minute, mut all)| {
            all.sort_unstable();
            let at = |p| ms(percentile(&all, p));
            Minute { minute, n: all.len(), p50: at(50), p95: at(95) }
        })
        .collect();

    // Окна заново по тому же журналу; заметки о них уже есть из `base`.
    let windows = report::windows(&run.events, 1, &mut Vec::new());
    let closed = (0..count)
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

/// МиБ/с в пул по первой и последней выборке, где он известен. Число стало меньше — соединение сменилось.
fn pool_rate(samples: &[Sample]) -> Result<f64, &'static str> {
    let sent: Vec<(i64, u64)> = samples.iter().filter_map(|s| Some((s.at_us, s.pool_sent?))).collect();
    if sent.windows(2).any(|w| w[1].1 < w[0].1) {
        return Err("pool_sent went down (the pool connection was replaced)");
    }
    match (sent.first(), sent.last()) {
        (Some(a), Some(b)) if b.0 > a.0 => Ok((b.1 - a.1) as f64 / MIB / seconds(b.0 - a.0)),
        _ => Err("fewer than two samples with pool_sent"),
    }
}

pub fn curve(folders: &[Folder]) -> Result<Curve, String> {
    let mut header = Header::default();
    let (mut points, mut violations, mut unread, mut notes) = (Vec::new(), Vec::new(), 0, Vec::new());
    let mut same = None;
    for (i, folder) in folders.iter().enumerate() {
        let number = i + 1;
        let of_folder = |e: String| format!("folder {number}: {e}");
        let run = run(folder).map_err(of_folder)?;
        let h = run.base.header;
        let memory_mib = run.extra.memory_mib.ok_or_else(|| of_folder("meta.json: no memory_mib".into()))?;
        let window_ms = match (h.protected, run.extra.window_ms) {
            (false, _) => None,
            (true, Some(ms)) => Some(ms),
            (true, None) => return Err(of_folder("meta.json: protected run without window_ms".into())),
        };
        let shared = [
            ("commit", h.commit.clone()),
            ("virtax", h.virtax.clone()),
            ("hardware", h.hardware.clone()),
            ("dead_after_s", h.dead_after_s.clone()),
            ("layout", h.layout.clone()),
            ("memory_mib", BTreeSet::from([memory_mib.to_string()])),
            ("load kind", run.kinds),
        ];
        let expected = same.get_or_insert_with(|| shared.clone());
        if let Some(((name, _), _)) = shared.iter().zip(expected.iter()).find(|(a, b)| a != b) {
            return Err(of_folder(format!("{name} differs from folder 1: not points of one curve")));
        }
        header.date.extend(h.date);
        header.commit = h.commit;
        header.virtax = h.virtax;
        header.hardware = h.hardware;
        header.dead_after_s = h.dead_after_s;
        header.layout = h.layout;
        header.protected |= h.protected;

        if points.iter().any(|p: &Point| p.window_ms == window_ms) {
            return Err(of_folder(format!("a second folder for the point \"{}\"", label(window_ms))));
        }
        let (a, b) = (&run.samples[0], &run.samples[run.samples.len() - 1]);
        let epochs_per_s = run.counted.epochs as f64 / seconds(b.at_us - a.at_us).max(f64::MIN_POSITIVE);
        let pool_mib_s = match pool_rate(&run.samples) {
            Ok(rate) => Some(rate),
            Err(why) => {
                notes.push(format!("{}: no pool traffic number: {why}", label(window_ms)));
                None
            }
        };
        if run.loads.len() > 1 {
            notes.push(format!("{}: several loads, rps is their sum, latencies the worst", label(window_ms)));
        }
        points.push(Point {
            protected: h.protected,
            window_ms,
            memory_mib,
            seconds: seconds(run.to - run.from),
            rps: run.loads.iter().map(|l| l.rps).sum(),
            p50_us: run.loads.iter().filter_map(|l| l.p50_us).max(),
            p99_us: run.loads.iter().filter_map(|l| l.p99_us).max(),
            epochs: run.counted.epochs,
            epochs_per_s,
            pool_mib_s,
            epoch_mib: pool_mib_s.filter(|_| epochs_per_s > 0.0).map(|rate| rate / epochs_per_s),
        });
        unread += run.base.losses.unread;
        violations.extend(run.base.violations.into_iter().map(|f| Found { folder: number, ..f }));
        notes.extend(run.base.notes.into_iter().map(|n| format!("{}: {n}", label(window_ms))));
    }
    points.sort_by_key(|p| p.window_ms);
    Ok(Curve { header, points, violations, unread, notes })
}

fn label(window_ms: Option<u64>) -> String {
    window_ms.map_or_else(|| "no protection".into(), |ms| format!("{ms} ms"))
}

fn head(out: &mut String, title: &str, h: &Header) -> std::fmt::Result {
    writeln!(out, "# {title}\n")?;
    h.list(out, ["date", "commit", "virtax", "hardware", "dead_after, s", "layout"])
}

fn tail(out: &mut String, violations: &[Found], unread: usize, notes: &[String]) -> std::fmt::Result {
    writeln!(
        out,
        "\n- violations outside windows: {}, unread keys: {unread}",
        violations.iter().filter(|f| !f.violation.in_window).count()
    )?;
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

impl Text for Soak {
    fn found(&self) -> &[Found] {
        &self.violations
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
}

impl Soak {
    pub fn svg(&self) -> String {
        // Отрезки подряд идущих минут с эпохами: на минуте без них линия рвётся.
        let epochs: Vec<Vec<(f64, f64)>> = self
            .epoch_ms
            .split(|m| m.p50.is_none())
            .filter(|run| !run.is_empty())
            .map(|run| run.iter().filter_map(|m| Some((m.minute as f64 + 0.5, m.p50?))).collect())
            .collect();
        plot::soak(self.seconds / 60.0, &self.used, &epochs, &self.closed)
    }
}

impl Text for Curve {
    fn found(&self) -> &[Found] {
        &self.violations
    }

    fn write(&self, out: &mut String) -> std::fmt::Result {
        head(out, "Cost of protection", &self.header)?;
        writeln!(
            out,
            "\n| coalescing window | time, s | requests/s | p50, ms | p99, ms | epochs/s | to pool, MiB/s | per epoch, MiB | \
             machine memory, MiB |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- |"
        )?;
        for p in &self.points {
            writeln!(
                out,
                "| {} | {:.0} | {:.0} | {} | {} | {:.2} | {} | {} | {} |",
                label(p.window_ms),
                p.seconds,
                p.rps,
                cell(ms(p.p50_us), 1),
                cell(ms(p.p99_us), 1),
                p.epochs_per_s,
                cell(p.pool_mib_s, 1),
                cell(p.epoch_mib, 2),
                p.memory_mib
            )?;
        }
        tail(out, &self.violations, self.unread, &self.notes)
    }
}

impl Curve {
    pub fn svg(&self) -> String {
        let bars = self.points.iter().map(|p| plot::Category {
            name: label(p.window_ms),
            bare: !p.protected,
            rps: p.rps,
            p50_ms: ms(p.p50_us),
            p99_ms: ms(p.p99_us),
            sent: p.pool_mib_s.filter(|_| p.protected),
            whole: p.protected.then_some(p.memory_mib as f64 * p.epochs_per_s),
        });
        plot::curve(&bars.collect::<Vec<_>>())
    }
}

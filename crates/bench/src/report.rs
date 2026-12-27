//! Отчёт серии отказов по папкам прогонов — чистая логика: на входе тексты файлов. Формат и правила — docs/modules/bench.md.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};

use crate::check::{Class, Failures, Fault, Keeps, Offset, Violation, Window, check};
use crate::history::{Op, Outcome, Record, jsonl, parse};
use crate::summary::{Group, Summary, percentile};

/// Файлы одной папки: имя -> содержимое.
pub type Folder = BTreeMap<String, String>;

const NO_FAULT: &str = "no fault";
/// A-25: эти отказы рвут соединения по замыслу, критерий 0 оборванных их не считает.
const APART: [&str; 2] = ["reboot-fast", "vmm"];
const STAGES: [&str; 5] = ["detection", "fencing", "disks", "start", "release"];
const STEPS: [&str; 5] = ["VERDICT", "FENCED", "DISKS", "RUNNING", "PROMOTED"];
const FIRST_ANSWER: &str = "first answer after PROMOTED";
const TOTAL: &str = "total";

#[derive(Deserialize)]
struct Meta {
    date: String,
    commit: String,
    virtax: String,
    hardware: Vec<String>,
    dead_after_s: f64,
    layout: String,
    protected: bool,
}

#[derive(Deserialize)]
struct Cut {
    kind: String,
    from_us: i64,
    to_us: i64,
}

#[derive(Deserialize)]
struct Clock {
    sent_us: i64,
    now_us: i64,
    received_us: i64,
}

/// Строка `lazarus events`: только то, что нужно отчёту.
#[derive(Deserialize)]
pub(crate) struct Event {
    pub(crate) time_us: i64,
    run: String,
    unit: String,
    pub(crate) epoch: Option<Epoch>,
    window_opened: Option<Opened>,
    window_closed: Option<IgnoredAny>,
    state: Option<Changed>,
    failover: Option<Step>,
    missed: Option<IgnoredAny>,
}

#[derive(Deserialize)]
pub(crate) struct Epoch {
    pub(crate) base: bool,
    /// Без номера эпоха не бывает базовой ни у одного окна.
    #[serde(default)]
    epoch: u64,
    /// Длительности этапов и цепочка — для `soak`.
    #[serde(default)]
    pub(crate) seal_us: u32,
    #[serde(default)]
    pub(crate) capture_us: u32,
    #[serde(default)]
    pub(crate) ready_us: u32,
    #[serde(default)]
    pub(crate) confirm_us: u32,
    #[serde(default)]
    pub(crate) release_us: u32,
    #[serde(default)]
    pub(crate) chain: u32,
}

#[derive(Deserialize)]
struct Opened {
    kind: String,
    /// Куда откатит отказ; 0 — некуда.
    base_epoch: u64,
}

#[derive(Deserialize)]
struct Changed {
    to: String,
}

#[derive(Deserialize)]
struct Step {
    step: String,
    term: u64,
    /// Шаг планового переезда (ADR-0023); в старых журналах поля нет.
    #[serde(default)]
    planned: bool,
}

struct Failover {
    term: u64,
    /// Плановый переезд, а не failover отказа.
    planned: bool,
    /// Шаг -> время по часам контроллера.
    steps: BTreeMap<String, i64>,
    first_us: i64,
}

/// Шапка: все разные значения по папкам.
#[derive(Debug, Default, Serialize)]
pub struct Header {
    pub date: BTreeSet<String>,
    pub commit: BTreeSet<String>,
    pub virtax: BTreeSet<String>,
    pub hardware: BTreeSet<String>,
    pub dead_after_s: BTreeSet<String>,
    pub layout: BTreeSet<String>,
    pub protected: bool,
}

impl Header {
    /// Строки шапки в .md.
    pub(crate) fn list(&self, out: &mut String) -> std::fmt::Result {
        let names = ["date", "commit", "virtax", "hardware", "dead_after, s", "layout"];
        let sets = [&self.date, &self.commit, &self.virtax, &self.hardware, &self.dead_after_s, &self.layout];
        for (name, set) in names.into_iter().zip(sets) {
            writeln!(out, "- {name}: {}", set.iter().cloned().collect::<Vec<_>>().join("; "))?;
        }
        Ok(())
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Losses {
    /// Главная строка: вне окон, старше базовой точки окна поколения и неясные.
    pub outside: usize,
    /// Из главной строки — неясные: часы или неизвестная базовая точка.
    pub unclear: usize,
    pub in_window: usize,
    pub unverified: usize,
    pub unread: usize,
}

#[derive(Debug, Serialize)]
pub struct Found {
    pub folder: usize,
    pub load: String,
    #[serde(flatten)]
    pub violation: Violation,
}

#[derive(Debug, Serialize)]
pub struct Injected {
    pub folder: usize,
    pub kind: String,
    pub from_us: i64,
    pub to_us: i64,
    pub class: Class,
    /// `term` failover этого отказа.
    pub failover: Option<u64>,
    /// Отказ попал в полное окно, и машина пропала насовсем.
    pub lost: bool,
}

#[derive(Debug, Serialize)]
pub struct Spontaneous {
    pub folder: usize,
    pub term: u64,
}

#[derive(Debug, Serialize)]
pub struct Excluded {
    pub folder: usize,
    pub kind: String,
    pub from_us: i64,
    pub reason: &'static str,
}

#[derive(Debug, Default, Serialize)]
pub struct Connections {
    pub total: usize,
    /// Из них заставшие отказ критерия и порвавшиеся без отказа: знаменатель критерия.
    pub judged: usize,
    pub never_connected: usize,
    /// Оборвались вместе с машиной, потерянной в полном окне: в `closed` не входят.
    pub lost: usize,
    /// Вид последнего отказа перед обрывом -> сколько оборвалось.
    pub closed: BTreeMap<String, usize>,
}

#[derive(Debug, Serialize)]
pub struct Rto {
    pub fault: String,
    pub stage: &'static str,
    /// `вид нагрузки/группа` у клиентских строк.
    pub clients: Option<String>,
    pub n: usize,
    pub p50_us: i64,
    pub p95_us: i64,
    pub p99_us: i64,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub header: Header,
    pub losses: Losses,
    /// Машины, потерянные отказом в полном окне (SPEC §4.4).
    pub lost_machines: usize,
    pub violations: Vec<Found>,
    pub faults: Vec<Injected>,
    pub spontaneous: Vec<Spontaneous>,
    /// Плановые переезды (ADR-0023): отказа не было.
    pub moves: usize,
    /// Failover, не дошедшие до PROMOTED.
    pub unfinished: usize,
    /// `вид нагрузки/группа` -> соединения.
    pub connections: BTreeMap<String, Connections>,
    pub rto: Vec<Rto>,
    /// `вид нагрузки/группа` -> вид отказа -> сколько раз живой клиент не получил ответа после PROMOTED до следующего.
    pub unanswered: BTreeMap<String, BTreeMap<String, usize>>,
    /// Отказы, для которых нет ни одного замера «всего».
    pub excluded: Vec<Excluded>,
    pub clock_error_us: Option<i64>,
    pub protected_share: Option<f64>,
    pub recreated: usize,
    /// Окна без WindowClosed и пропуски журнала.
    pub notes: Vec<String>,
}

fn by_kind(counts: &BTreeMap<String, usize>) -> String {
    counts.iter().map(|(kind, n)| format!("{kind}: {n}")).collect::<Vec<_>>().join(", ")
}

/// (вид отказа, этап, клиенты) -> замеры.
type Samples = BTreeMap<(String, usize, Option<String>), Vec<i64>>;

pub(crate) fn lines<T: DeserializeOwned>(folder: &Folder, name: &str) -> Result<Vec<T>, String> {
    let text = folder.get(name).ok_or_else(|| format!("no file {name}"))?;
    jsonl(text).map_err(|e| format!("{name}, {e}"))
}

fn meta(folder: &Folder) -> Result<Meta, String> {
    let text = folder.get("meta.json").ok_or("no file meta.json")?;
    let meta: Meta = serde_json::from_str(text).map_err(|e| format!("meta.json: {e}"))?;
    let texts = [("date", &meta.date), ("commit", &meta.commit), ("virtax", &meta.virtax), ("layout", &meta.layout)];
    let mut empty = texts.iter().find(|(_, v)| v.trim().is_empty()).map(|(name, _)| *name);
    if meta.hardware.is_empty() || meta.hardware.iter().any(|h| h.trim().is_empty()) {
        empty = Some("hardware");
    }
    if meta.dead_after_s <= 0.0 {
        empty = Some("dead_after_s");
    }
    empty.map_or(Ok(meta), |name| Err(format!("meta.json: empty field {name}")))
}

/// Расхождение часов: от наименьшего min до наибольшего max по всем опросам.
pub(crate) fn offset(folder: &Folder) -> Result<Offset, String> {
    let polls: Vec<Clock> = lines(folder, "clock.jsonl")?;
    let each = polls.iter().map(|c| Offset::measure(c.sent_us, c.now_us, c.received_us));
    each.reduce(|a, b| Offset { min_us: a.min_us.min(b.min_us), max_us: a.max_us.max(b.max_us) })
        .ok_or_else(|| "clock.jsonl is empty".into())
}

/// Окна по журналу. Окно, чей конец мог пропасть (новый `run`, `Missed`), кончается первой подтверждённой базовой точкой
/// после разрыва; нет её — концом серии.
pub(crate) fn windows(events: &[Event], number: usize, notes: &mut Vec<String>) -> Vec<Window> {
    let (mut done, mut open): (Vec<Window>, Vec<(i64, Keeps, bool)>) = (Vec::new(), Vec::new());
    let mut run = None;
    for (at, e) in events.iter().enumerate() {
        if run.is_some_and(|r| r != &e.run) || e.missed.is_some() {
            if e.missed.is_some() {
                notes.push(format!(
                    "folder {number}: the journal has a gap (Missed), windows and steps in it are not visible"
                ));
            }
            open.iter_mut().for_each(|w| w.2 = true);
        }
        run = Some(&e.run);
        if let Some(Opened { base_epoch, .. }) = e.window_opened {
            open.push((e.time_us, keeps(&events[..at], base_epoch), false));
        }
        let closed = e.window_closed.is_some();
        let base = e.epoch.as_ref().is_some_and(|p| p.base);
        open.retain(|&(from_us, keeps, cut)| {
            let ends = closed || (cut && base);
            if ends {
                done.push(Window { from_us, to_us: Some(e.time_us), keeps });
                if cut {
                    notes.push(format!(
                        "folder {number}: the window from {from_us} crossed a journal break and was closed by the first \
                         base point after it ({})",
                        e.time_us
                    ));
                }
            }
            !ends
        });
    }
    for (from_us, keeps, _) in open {
        notes.push(format!(
            "folder {number}: the window from {from_us} has no WindowClosed and lasts to the end of the series"
        ));
        done.push(Window { from_us, to_us: None, keeps });
    }
    done
}

/// Отказ, отнявший машину (SPEC §4.4). Потеряна ли она, решает слово контроллера, а не часы: последнее состояние
/// журнала — FAILED, полное окно открыто и не закрыто; виноват последний отказ, начавшийся не позже FAILED. То же правило у
/// `just bench`. Разрыв журнала мог скрыть конец окна.
fn lost_fault(events: &[Event], faults: &[Fault], offset: Offset) -> Option<usize> {
    let (mut run, mut full, mut failed) = (None, false, None);
    for e in events {
        if run.is_some_and(|r| r != &e.run) || e.missed.is_some() {
            full = false;
        }
        run = Some(&e.run);
        if let Some(opened) = &e.window_opened {
            full = opened.kind == "FULL";
        }
        if e.window_closed.is_some() {
            full = false;
        }
        if let Some(state) = &e.state {
            failed = (state.to == "FAILED").then_some(e.time_us);
        }
    }
    let latest = failed.filter(|_| full)? - offset.min_us;
    faults.iter().rposition(|f| f.from_us <= latest)
}

/// Что сохранит откат из окна: граница — `EpochDone` базовой точки этой эпохи, последний перед открытием окна. Одного
/// номера мало: после отката номера эпох повторяются.
fn keeps(before: &[Event], base_epoch: u64) -> Keeps {
    if base_epoch == 0 {
        return Keeps::Nothing;
    }
    let done = before.iter().rev().find(|e| e.epoch.as_ref().is_some_and(|p| p.base && p.epoch == base_epoch));
    done.map_or(Keeps::Unknown, |e| Keeps::Until(e.time_us))
}

/// Шаги одного `term` — один failover, какие бы запуски контроллера их ни писали; повторённый шаг — первый по времени.
/// Плановый — если так помечен хоть один шаг: новый запуск доводит прерванный переезд уже без пометки.
fn failovers(events: &[Event]) -> Vec<Failover> {
    let mut terms: BTreeMap<u64, (bool, BTreeMap<String, i64>)> = BTreeMap::new();
    for e in events {
        let Some(Step { step, term, planned }) = &e.failover else { continue };
        let (moved, steps) = terms.entry(*term).or_default();
        *moved |= planned;
        let time = steps.entry(step.clone()).or_insert(e.time_us);
        *time = (*time).min(e.time_us);
    }
    let first = |(term, (planned, steps)): (u64, (bool, BTreeMap<String, i64>))| {
        let first_us = steps.values().copied().min().unwrap_or_default();
        Failover { term, planned, steps, first_us }
    };
    let mut all: Vec<Failover> = terms.into_iter().map(first).collect();
    all.sort_by_key(|f| f.first_us);
    all
}

/// Журнал помнит все машины запуска контроллера: нужна та одна, чьи события идут во время нагрузок папки. События без
/// машины (`Missed`) остаются.
pub(crate) fn one_unit(mut events: Vec<Event>, offset: Offset, lives: &[(i64, i64)]) -> Result<Vec<Event>, String> {
    let during = |e: &&Event| {
        let (earliest, latest) = (e.time_us - offset.max_us, e.time_us - offset.min_us);
        lives.iter().any(|&(from, to)| earliest <= to && latest >= from)
    };
    let mut units: BTreeSet<&str> = events.iter().filter(during).map(|e| e.unit.as_str()).collect();
    units.remove("");
    let unit = match (units.pop_first(), units.is_empty()) {
        (Some(unit), true) => unit.to_owned(),
        (None, _) => return Err("events.jsonl: no events of a protected machine during the loads".into()),
        _ => return Err("events.jsonl: several protected machines during the loads".into()),
    };
    events.retain(|e| e.unit.is_empty() || e.unit == unit);
    Ok(events)
}

/// Вид нагрузки: имя без номера на конце (`redis-2` -> `redis`).
pub(crate) fn kind_of(name: &str) -> &str {
    match name.rsplit_once('-') {
        Some((kind, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => kind,
        _ => name,
    }
}

pub(crate) struct Load<'a> {
    pub(crate) name: &'a str,
    pub(crate) history: Vec<Record>,
    pub(crate) summary: Summary,
    /// От первой операции клиентов на `seconds` из сводки, часы bench. Строка `closed` — не операция: неподключившийся
    /// пишет её раньше конца подключений, с которого идут `seconds`.
    pub(crate) life: Option<(i64, i64)>,
}

pub(crate) fn loads(folder: &Folder) -> Result<Vec<Load<'_>>, String> {
    let names: BTreeSet<&str> = folder
        .keys()
        .filter_map(|n| {
            let history = n.strip_prefix("history-").and_then(|n| n.strip_suffix(".jsonl"));
            history.or_else(|| n.strip_prefix("load-").and_then(|n| n.strip_suffix(".json")))
        })
        .collect();
    if names.is_empty() {
        return Err("no load at all: history-<name>.jsonl and load-<name>.json".into());
    }
    let load = |name| {
        let file = |f: String| folder.get(&f).ok_or_else(|| format!("no file {f}"));
        let history = parse(file(format!("history-{name}.jsonl"))?).map_err(|e| format!("history {name}: {e}"))?;
        let summary: Summary =
            serde_json::from_str(file(format!("load-{name}.json"))?).map_err(|e| format!("load-{name}.json: {e}"))?;
        let start = operations(&history, &summary).map(|r| r.call_us).min();
        let life = start.map(|from| (from, from + (summary.seconds * 1e6) as i64));
        Ok(Load { name, history, summary, life })
    };
    names.into_iter().map(load).collect()
}

/// Операции клиентов нагрузки: без строк отдельного читателя и без `closed`.
fn operations<'a>(history: &'a [Record], summary: &'a Summary) -> impl Iterator<Item = &'a Record> {
    let of_client = |r: &&Record| summary.clients.iter().any(|c| c.client == r.client);
    history.iter().filter(move |r| !matches!(r.op, Op::Closed(_)) && of_client(r))
}

/// От первой до последней операции клиентов всех нагрузок; нет ни одной — пустой промежуток (начало позже конца).
pub(crate) fn span(loads: &[Load]) -> (i64, i64) {
    let (mut start, mut end) = (i64::MAX, i64::MIN);
    for load in loads {
        for r in operations(&load.history, &load.summary) {
            (start, end) = (start.min(r.call_us), end.max(r.return_us.unwrap_or(r.call_us)));
        }
    }
    (start, end)
}

/// Время под окнами внутри нагрузки `load` по часам bench. Окно берётся по самым широким краям ошибки часов.
pub(crate) fn unprotected(windows: &[Window], offset: Offset, load: (i64, i64)) -> i64 {
    let mut spans: Vec<(i64, i64)> = windows
        .iter()
        .map(|w| {
            let from = (w.from_us - offset.max_us).max(load.0);
            (from, w.to_us.map_or(load.1, |to| (to - offset.min_us).min(load.1)))
        })
        .collect();
    spans.sort_unstable();
    let (mut sum, mut end) = (0, load.0);
    for (from, to) in spans {
        sum += (to - from.max(end)).max(0);
        end = end.max(to);
    }
    sum
}

pub fn build(folders: &[Folder]) -> Result<Report, String> {
    let mut report = Report { recreated: folders.len().saturating_sub(1), ..Report::default() };
    let mut samples = Samples::new();
    let (mut loaded, mut open) = (0, 0);
    for (i, folder) in folders.iter().enumerate() {
        let number = i + 1;
        one(folder, number, &mut report, &mut samples, (&mut loaded, &mut open))
            .map_err(|e| format!("folder {number}: {e}"))?;
    }
    for ((fault, stage, clients), mut values) in samples {
        values.sort_unstable();
        let [p50_us, p95_us, p99_us] = [50, 95, 99].map(|p| percentile(&values, p).unwrap_or_default());
        let stage = *STAGES.get(stage).unwrap_or(if stage == STAGES.len() { &FIRST_ANSWER } else { &TOTAL });
        report.rto.push(Rto { fault, stage, clients, n: values.len(), p50_us, p95_us, p99_us });
    }
    if report.header.protected && loaded > 0 {
        report.protected_share = Some(1.0 - open as f64 / loaded as f64);
    }
    Ok(report)
}

/// Одна папка: добавляет своё в отчёт, замеры RTO и время под нагрузкой и под окнами.
fn one(
    folder: &Folder,
    number: usize,
    report: &mut Report,
    samples: &mut Samples,
    (loaded, open): (&mut i64, &mut i64),
) -> Result<(), String> {
    let meta = meta(folder)?;
    let header = &mut report.header;
    if number > 1 && header.protected != meta.protected {
        return Err("a control run and a protected run in one series".into());
    }
    header.protected = meta.protected;
    header.date.insert(meta.date);
    header.commit.insert(meta.commit);
    header.virtax.insert(meta.virtax);
    header.hardware.extend(meta.hardware);
    header.dead_after_s.insert(meta.dead_after_s.to_string());
    header.layout.insert(meta.layout);

    let mut cuts: Vec<Cut> = lines(folder, "faults.jsonl")?;
    cuts.sort_by_key(|c| c.from_us);
    if let Some(c) = cuts.iter().find(|c| c.to_us < c.from_us || c.kind.is_empty()) {
        return Err(format!("faults.jsonl: fault at {}: empty kind or to_us before from_us", c.from_us));
    }
    let loads = loads(folder)?;
    // Контрольный прогон: ни журнала, ни окон, и часы сверять не с чем.
    let (events, offset) = if meta.protected {
        let offset = offset(folder)?;
        let lives: Vec<(i64, i64)> = loads.iter().filter_map(|l| l.life).collect();
        (one_unit(lines(folder, "events.jsonl")?, offset, &lives)?, offset)
    } else {
        (Vec::new(), Offset::default())
    };
    if meta.protected {
        let width = offset.max_us - offset.min_us;
        report.clock_error_us = report.clock_error_us.max(Some(width));
    }
    let windows = windows(&events, number, &mut report.notes);
    let faults: Vec<Fault> = cuts.iter().map(|c| Fault { from_us: c.from_us, to_us: c.to_us }).collect();
    let failures = Failures { faults: &faults, windows: &windows, offset };

    // Failover принадлежит последнему отказу, начавшемуся не позже вердикта, и у отказа он один.
    let mut own: Vec<Option<Failover>> = faults.iter().map(|_| None).collect();
    let (moves, all): (Vec<_>, Vec<_>) = failovers(&events).into_iter().partition(|f| f.planned);
    report.moves += moves.len();
    report.unfinished += all.iter().filter(|f| !f.steps.contains_key("PROMOTED")).count();
    for f in all {
        let latest = f.first_us - offset.min_us;
        match faults.iter().rposition(|c| c.from_us <= latest) {
            Some(at) if own[at].is_none() => own[at] = Some(f),
            _ => report.spontaneous.push(Spontaneous { folder: number, term: f.term }),
        }
    }

    // Дошедший до PROMOTED failover машину вернул: этот отказ её не отнимал.
    let returned = |at: usize| own[at].as_ref().is_some_and(|f| f.steps.contains_key("PROMOTED"));
    let lost = lost_fault(&events, &faults, offset).filter(|&at| !returned(at));
    report.lost_machines += usize::from(lost.is_some());

    let classes = check(&[], failures)?.faults;
    for (at, ((cut, class), failover)) in cuts.iter().zip(classes).zip(&own).enumerate() {
        report.faults.push(Injected {
            folder: number,
            kind: cut.kind.clone(),
            from_us: cut.from_us,
            to_us: cut.to_us,
            class,
            failover: failover.as_ref().map(|f| f.term),
            lost: lost == Some(at),
        });
    }

    let (start, end) = span(&loads);
    // По отказам: застала ли его хоть одна нагрузка и есть ли замер «всего».
    let (mut under_load, mut measured) = (vec![false; cuts.len()], vec![false; cuts.len()]);
    for Load { name, history, summary, life } in &loads {
        let found = check(history, failures).map_err(|e| format!("history {name}: {e}"))?;
        report.losses.outside += found.lost_acked(false);
        report.losses.in_window += found.lost_acked(true);
        report.losses.unclear += found.violations.iter().filter(|v| v.unclear).count();
        report.losses.unverified += found.unverified;
        let hit: Vec<bool> =
            cuts.iter().map(|c| life.is_some_and(|(from, to)| from <= c.to_us && to >= c.from_us)).collect();
        // Нагрузка застала отказ, отнявший машину: непрочитанное потеряно, и это потеря в окне. Кончившаяся раньше
        // судится как обычно.
        let gone = lost.is_some_and(|at| hit[at]);
        let unread = if gone { &mut report.losses.in_window } else { &mut report.losses.unread };
        *unread += summary.unread;
        let of_name = |violation| Found { folder: number, load: (*name).to_owned(), violation };
        let changed = summary.clients.iter().filter_map(|c| failures.changed(history, c));
        report.violations.extend(found.violations.into_iter().chain(changed).map(of_name));
        for client in &summary.clients {
            let group = match client.group {
                Group::Plain => "plain",
                Group::Capped => "capped",
                Group::NoKeepalive => "no-keepalive",
            };
            let key = format!("{}/{group}", kind_of(name));
            let mine = || history.iter().filter(|r| r.client == client.client);
            let row = report.connections.entry(key.clone()).or_default();
            // Одна строка `closed` без операций — клиент не подключился: это не обрыв живого соединения.
            if client.closed.is_some() && mine().all(|r| matches!(r.op, Op::Closed(_))) {
                row.never_connected += 1;
                continue;
            }
            row.total += 1;
            let alive = |cut: &Cut| client.closed.as_ref().is_none_or(|c| c.at_us >= cut.from_us);
            // Отказ потерянной машины и всё после него соединения не судят.
            let before = &cuts[..lost.unwrap_or(cuts.len())];
            let mut judged = before.iter().zip(&hit).any(|(c, &h)| h && alive(c) && !APART.contains(&c.kind.as_str()));
            let gone = lost.is_some_and(|at| client.closed.as_ref().is_some_and(|c| c.at_us >= cuts[at].from_us));
            if gone {
                row.lost += 1;
            } else if let Some(closed) = &client.closed {
                let after = cuts.iter().zip(&hit).rev().find(|(c, h)| **h && c.from_us <= closed.at_us);
                judged |= after.is_none();
                *row.closed.entry(after.map_or(NO_FAULT, |(c, _)| c.kind.as_str()).to_owned()).or_default() += 1;
            }
            row.judged += usize::from(judged);
            for (at, (cut, failover)) in cuts.iter().zip(&own).enumerate() {
                if !hit[at] || !alive(cut) {
                    continue;
                }
                under_load[at] = true;
                let Some(&promoted) = failover.as_ref().and_then(|f| f.steps.get("PROMOTED")) else { continue };
                let next = cuts.get(at + 1).map_or(i64::MAX, |c| c.from_us);
                let earliest = promoted - offset.max_us;
                let answer = mine()
                    .filter(|r| r.outcome == Outcome::Ok && !matches!(r.op, Op::Closed(_)))
                    .filter_map(|r| r.return_us)
                    .filter(|t| *t >= earliest && *t < next)
                    .min();
                let Some(answer) = answer else {
                    *report.unanswered.entry(key.clone()).or_default().entry(cut.kind.clone()).or_default() += 1;
                    continue;
                };
                measured[at] = true;
                for (stage, value) in [(STAGES.len(), answer - earliest), (STAGES.len() + 1, answer - cut.from_us)] {
                    samples.entry((cut.kind.clone(), stage, Some(key.clone()))).or_default().push(value);
                }
            }
        }
    }

    for (at, (cut, failover)) in cuts.iter().zip(&own).enumerate() {
        if meta.protected && !measured[at] {
            let reason = match failover {
                _ if lost == Some(at) => "machine lost in a full window",
                None => "no failover",
                Some(f) if !f.steps.contains_key("PROMOTED") => "did not reach PROMOTED",
                _ if !under_load[at] => "no load running",
                _ => "no client got an answer",
            };
            report.excluded.push(Excluded { folder: number, kind: cut.kind.clone(), from_us: cut.from_us, reason });
        }
        let Some(f) = failover else { continue };
        for (stage, step) in STEPS.iter().enumerate() {
            let Some(&to) = f.steps.get(*step) else { continue };
            // Обнаружение — через двое часов: берётся наибольшее, какое допускает ошибка.
            let value = match stage.checked_sub(1) {
                None => Some(to - offset.min_us - cut.from_us),
                Some(before) => f.steps.get(STEPS[before]).map(|from| to - from),
            };
            if let Some(value) = value {
                samples.entry((cut.kind.clone(), stage, None)).or_default().push(value);
            }
        }
    }
    if start < end {
        *loaded += end - start;
        *open += unprotected(&windows, offset, (start, end));
    }
    Ok(())
}

/// Общее для отчётов: код выхода и .md.
pub trait Text {
    fn found(&self) -> &[Found];

    fn write(&self, out: &mut String) -> std::fmt::Result;

    /// Есть нарушения в главной строке: не извинённые окном (в том числе неясные).
    fn broken(&self) -> bool {
        self.found().iter().any(|f| !f.violation.in_window)
    }

    fn markdown(&self) -> String {
        let mut out = String::new();
        // Запись в String не падает.
        let _ = self.write(&mut out);
        out
    }
}

impl Text for Report {
    fn found(&self) -> &[Found] {
        &self.violations
    }

    fn write(&self, out: &mut String) -> std::fmt::Result {
        let h = &self.header;
        writeln!(out, "# Fault series{}\n", if h.protected { "" } else { ": control run without protection" })?;
        h.list(out)?;
        let l = &self.losses;
        writeln!(out, "\n## Acknowledged writes\n")?;
        writeln!(out, "- **lost outside windows, older than the base point, or unclear: {}**", l.outside)?;
        writeln!(out, "- of them unclear (clocks or unknown base point): {}", l.unclear)?;
        writeln!(out, "- lost inside windows (separate, not in the sum): {}", l.in_window)?;
        writeln!(out, "- machines lost to a fault in a full window (SPEC §4.4): {}", self.lost_machines)?;
        writeln!(out, "- unverified: {}, unread: {}", l.unverified, l.unread)?;
        let mut kinds: BTreeMap<String, [usize; 2]> = BTreeMap::new();
        for f in &self.violations {
            kinds.entry(format!("{:?}", f.violation.kind)).or_default()[usize::from(f.violation.in_window)] += 1;
        }
        writeln!(out, "\nLinearizability violations:{}\n", if kinds.is_empty() { " none" } else { "" })?;
        for (kind, [outside, inside]) in kinds {
            writeln!(
                out,
                "- {kind}: outside windows, older than the base point, or unclear {outside}, inside windows {inside}"
            )?;
        }

        writeln!(out, "\n## Faults\n\n| kind | in a window | outside windows | unclear |\n| --- | --- | --- | --- |")?;
        let mut classes: BTreeMap<&str, [usize; 3]> = BTreeMap::new();
        for f in &self.faults {
            let column = match f.class {
                Class::Inside => 0,
                Class::Outside => 1,
                Class::Unclear => 2,
            };
            classes.entry(&f.kind).or_default()[column] += 1;
        }
        for (kind, [inside, outside, unclear]) in classes {
            writeln!(out, "| {kind} | {inside} | {outside} | {unclear} |")?;
        }
        if h.protected {
            let lonely = self.faults.iter().filter(|f| f.failover.is_none());
            let lonely: Vec<String> =
                lonely.map(|f| format!("{} (folder {}, {})", f.kind, f.folder, f.from_us)).collect();
            let extra: Vec<String> =
                self.spontaneous.iter().map(|f| format!("term {} (folder {})", f.term, f.folder)).collect();
            writeln!(out, "\n- faults without a failover: {} {}", lonely.len(), lonely.join(", "))?;
            writeln!(out, "- failovers without a fault: {} {}", extra.len(), extra.join(", "))?;
            writeln!(out, "- failovers that did not reach PROMOTED: {}", self.unfinished)?;
            writeln!(out, "- planned moves (not faults): {}", self.moves)?;
        }

        writeln!(
            out,
            "\n## Connections\n\n| clients | total | never connected | dropped after a fault | with the lost machine |"
        )?;
        writeln!(out, "| --- | --- | --- | --- | --- |")?;
        let (mut kept, mut cut, mut apart) = (0, 0, [0; APART.len()]);
        for (key, c) in &self.connections {
            let closed = if c.closed.is_empty() { "0".into() } else { by_kind(&c.closed) };
            writeln!(out, "| {key} | {} | {} | {closed} | {} |", c.total, c.never_connected, c.lost)?;
            if !key.ends_with("/no-keepalive") {
                kept += c.judged;
                for (kind, n) in &c.closed {
                    match APART.iter().position(|a| a == kind) {
                        Some(i) => apart[i] += n,
                        None => cut += n,
                    }
                }
            }
        }
        writeln!(
            out,
            "\n- clients with keepalive, reboot-fast and vmm aside: dropped {cut} of {kept} that met a criterion fault or broke \
             without a fault"
        )?;
        for (kind, n) in APART.iter().zip(apart) {
            writeln!(out, "- outside the criterion, {kind}: {n}")?;
        }

        if h.protected {
            writeln!(out, "\n## RTO, µs\n")?;
            writeln!(
                out,
                "Clock error width: {} µs. Stages timed by two clocks (detection, first answer) take the largest value; \
                 \"detection\" and \"total\" count from the start of the fault interval; the stages do not add up to \
                 \"total\".\n",
                self.clock_error_us.unwrap_or_default()
            )?;
            writeln!(
                out,
                "| fault | stage | clients | n | p50 | p95 | p99 |\n| --- | --- | --- | --- | --- | --- | --- |"
            )?;
            for r in &self.rto {
                let clients = r.clients.as_deref().unwrap_or("—");
                let (fault, stage, n) = (&r.fault, r.stage, r.n);
                writeln!(out, "| {fault} | {stage} | {clients} | {n} | {} | {} | {} |", r.p50_us, r.p95_us, r.p99_us)?;
            }
            for Excluded { folder, kind, from_us, reason } in &self.excluded {
                writeln!(out, "\n- not in \"total\": {kind} (folder {folder}, {from_us}): {reason}")?;
            }
            for (key, kinds) in &self.unanswered {
                let kinds = by_kind(kinds);
                writeln!(out, "\n- {key}: no answer after PROMOTED ({kinds}), these cases are not in RTO")?;
            }
        }

        writeln!(out, "\n## Run\n")?;
        if let Some(share) = self.protected_share {
            writeln!(out, "- protected share of time: {:.2}%", share * 100.0)?;
        }
        writeln!(out, "- times the machine was re-created: {}", self.recreated)?;
        for note in &self.notes {
            writeln!(out, "- {note}")?;
        }
        Ok(())
    }
}

//! Верификатор. Регистр — кластеры «запись и её чтения» (Gibbons, Korach), список — порядок, вынужденный чтениями; счета —
//! равенство суммы. Всё точно и без перебора, потому что значения уникальны.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::history::{Op, Outcome, Record};

const NEVER: i64 = i64::MAX;
const ALWAYS: i64 = i64::MIN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Подтверждённой записи нет, и её никто ни разу не прочитал.
    LostWrite,
    /// Значение читали, потом вернулось старое, и новое больше не появлялось.
    Rollback,
    /// Старое значение после нового, а новое потом читается снова.
    StaleRead,
    /// Старое, новое и снова старое: живы два состояния — два пишущих primary.
    SplitBrain,
    /// Прочитано то, чего никто не писал (или запись точно не прошла, или ещё не начиналась).
    Fabricated,
    /// Дописанное один раз лежит в списке дважды.
    Duplicate,
    SumMismatch,
    /// Порядок в списке не объясняется никакой последовательностью операций.
    NotLinearizable,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Violation {
    pub kind: Kind,
    pub key: String,
    /// Потерянное, выдуманное или повторённое значение; у суммы — увиденная.
    pub value: String,
    /// Запись этого значения была подтверждена клиенту.
    pub acked: bool,
    /// Объясняется отказом внутри окна компактификации.
    pub in_window: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Report {
    pub violations: Vec<Violation>,
    /// Подтверждённые записи, после которых ключ ни разу не прочитан: про них отчёт ничего не говорит.
    pub unverified: usize,
}

impl Report {
    /// Нарушения вне окон (`false`) или внутри них (`true`): в общую сумму они не складываются.
    pub fn violations_in(&self, window: bool) -> impl Iterator<Item = &Violation> {
        self.violations.iter().filter(move |v| v.in_window == window)
    }

    /// Потерянные подтверждённые записи вне окон или внутри.
    pub fn lost_acked(&self, window: bool) -> usize {
        self.violations_in(window).filter(|v| v.acked && matches!(v.kind, Kind::LostWrite | Kind::Rollback)).count()
    }
}

/// Отказ случился где-то в этом промежутке по часам bench.
#[derive(Debug, Clone, Copy)]
pub struct Fault {
    pub from_us: i64,
    pub to_us: i64,
}

/// Окно без гарантии по часам контроллера; `to_us: None` — не закрыто.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub from_us: i64,
    pub to_us: Option<i64>,
}

/// Расхождение часов: «контроллер минус bench» лежит в `min_us..=max_us`.
#[derive(Debug, Clone, Copy)]
pub struct Offset {
    pub min_us: i64,
    pub max_us: i64,
}

impl Offset {
    /// По одному `Status`: запрос ушёл в `sent`, ответ с `now_us` пришёл в `received` (часы bench).
    pub fn measure(sent: i64, now_us: i64, received: i64) -> Self {
        Self { min_us: now_us - received, max_us: now_us - sent }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Failures<'a> {
    pub faults: &'a [Fault],
    pub windows: &'a [Window],
    pub offset: Offset,
}

impl Failures<'_> {
    /// Внутри окна — только если это так при любой ошибке часов.
    pub fn inside(&self, f: Fault) -> bool {
        let (first, last) = (f.from_us.saturating_add(self.offset.min_us), f.to_us.saturating_add(self.offset.max_us));
        self.windows.iter().any(|w| w.from_us <= first && w.to_us.is_none_or(|to| last <= to))
    }

    /// Потерю между `written` и `seen` извиняют, только если все возможные виновники — в окнах.
    fn excused(&self, written: i64, seen: i64) -> bool {
        let mut suspects = self.faults.iter().filter(|f| f.to_us >= written && f.from_us <= seen).peekable();
        suspects.peek().is_some() && suspects.all(|f| self.inside(*f))
    }
}

struct Write {
    call: i64,
    /// Ответ на подтверждённую запись, иначе `NEVER`.
    ack: i64,
    failed: bool,
    /// С какого момента значение точно есть: подтверждение или первое чтение.
    since: i64,
    /// Самый поздний вызов среди записи и чтений этого значения.
    last_call: i64,
}

struct Read<'a> {
    call: i64,
    ret: i64,
    values: Vec<&'a str>,
}

/// Проверяет историю. `Err` — история составлена неверно, судить по ней нельзя.
pub fn check(history: &[Record], failures: Failures) -> Result<Report, String> {
    let mut keys: BTreeMap<&str, Vec<&Record>> = BTreeMap::new();
    for r in history {
        if r.outcome == Outcome::Ok && r.return_us.is_none() {
            return Err(format!("ключ {}: операция ok без времени ответа", r.key));
        }
        keys.entry(&r.key).or_default().push(r);
    }
    let mut report = Report::default();
    for (key, ops) in keys {
        let family = |op: &Op| match op {
            Op::Write(_) | Op::Read(_) => 0,
            Op::Append(_) | Op::List(_) => 1,
            Op::Fund(_) | Op::Total(_) => 2,
        };
        let first = family(&ops[0].op);
        if ops.iter().any(|r| family(&r.op) != first) {
            return Err(format!("ключ {key}: смешаны разные виды операций"));
        }
        match first {
            2 => check_sum(key, &ops, &mut report),
            f => check_values(key, &ops, f == 1, failures, &mut report)?,
        }
    }
    Ok(report)
}

fn violation(kind: Kind, key: &str, value: &str) -> Violation {
    Violation { kind, key: key.into(), value: value.into(), acked: false, in_window: false }
}

fn check_sum(key: &str, ops: &[&Record], report: &mut Report) {
    let ok = || ops.iter().filter(|r| r.outcome == Outcome::Ok);
    let funded = ok().find_map(|r| if let Op::Fund(sum) = r.op { Some(sum) } else { None });
    for r in ok() {
        if let Op::Total(sum) = r.op
            && Some(sum) != funded
        {
            report.violations.push(violation(Kind::SumMismatch, key, &sum.to_string()));
        }
    }
}

fn check_values(key: &str, ops: &[&Record], list: bool, failures: Failures, report: &mut Report) -> Result<(), String> {
    let mut writes: HashMap<&str, Write> = HashMap::new();
    let mut reads: Vec<Read> = Vec::new();
    for r in ops {
        let ret = r.return_us.unwrap_or(NEVER);
        match &r.op {
            Op::Write(v) | Op::Append(v) => {
                let ack = if r.outcome == Outcome::Ok { ret } else { NEVER };
                let failed = r.outcome == Outcome::Fail;
                let write = Write { call: r.call_us, ack, failed, since: ack, last_call: r.call_us };
                if writes.insert(v, write).is_some() {
                    return Err(format!("ключ {key}: значение {v} записано дважды"));
                }
            }
            Op::Read(v) if r.outcome == Outcome::Ok => {
                reads.push(Read { call: r.call_us, ret, values: v.iter().map(String::as_str).collect() });
            }
            Op::List(v) if r.outcome == Outcome::Ok => {
                reads.push(Read { call: r.call_us, ret, values: v.iter().map(String::as_str).collect() });
            }
            _ => {}
        }
    }
    reads.sort_by_key(|r| r.call);
    let last_read = reads.last().map_or(ALWAYS, |r| r.call);
    report.unverified += writes.values().filter(|w| w.ack != NEVER && w.ack >= last_read).count();

    // Убираем из чтений выдуманное и повторы; остальное отмечаем, кем и когда увидено.
    let mut bad: BTreeSet<(&str, bool)> = BTreeSet::new();
    let mut holders: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut kept: Vec<Read> = Vec::new();
    for read in reads {
        let mut seen = HashSet::new();
        let mut values = Vec::new();
        for &v in &read.values {
            match writes.get_mut(v) {
                Some(w) if !w.failed && w.call <= read.ret => {
                    if !seen.insert(v) {
                        bad.insert((v, true));
                        continue;
                    }
                    w.since = w.since.min(read.ret);
                    w.last_call = w.last_call.max(read.call);
                    holders.entry(v).or_default().push(kept.len());
                    values.push(v);
                }
                _ => {
                    bad.insert((v, false));
                }
            }
        }
        // Регистр, вернувший выдуманное, не читается как пустой.
        if list || values.len() == read.values.len() {
            kept.push(Read { values, ..read });
        }
    }
    for (v, duplicate) in bad {
        let kind = if duplicate { Kind::Duplicate } else { Kind::Fabricated };
        report.violations.push(violation(kind, key, v));
    }

    let mut facts: Vec<(&str, &Write)> =
        writes.iter().filter(|(_, w)| w.since != NEVER).map(|(v, w)| (*v, w)).collect();
    facts.sort_by_key(|(v, w)| (w.since, *v));
    // Наибольший `last_call` среди первых n фактов: если он не позже нужного, перебирать нечего.
    let latest: Vec<i64> = facts
        .iter()
        .scan(ALWAYS, |max, (_, w)| {
            *max = w.last_call.max(*max);
            Some(*max)
        })
        .collect();

    // Значение -> чтения, которые обязаны были его увидеть и не увидели.
    let mut missing: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, read) in kept.iter().enumerate() {
        let n = facts.partition_point(|(_, w)| w.since < read.call);
        // Регистр: пропажа — значение, которое появилось не раньше прочитанного и жило после его появления. Из двух
        // значений в цикле новее то, что увидено позже: так одна аномалия называется один раз. Список: всё, что уже есть.
        let after = match read.values.first() {
            Some(v) if !list => writes[v].since,
            _ => ALWAYS,
        };
        if n == 0 || (!list && latest[n - 1] <= after) {
            continue;
        }
        let present: HashSet<&str> = read.values.iter().copied().collect();
        for (v, w) in &facts[..n] {
            if !present.contains(v) && (list || (w.since >= after && w.last_call > after)) {
                missing.entry(v).or_default().push(i);
            }
        }
    }

    for (&v, lacking) in &missing {
        let w = &writes[v];
        let held = holders.get(v).map_or(&[][..], Vec::as_slice);
        let gone = lacking.iter().map(|&i| kept[i].ret).min().unwrap_or(NEVER);
        let gone_again = lacking.iter().map(|&i| kept[i].call).max().unwrap_or(ALWAYS);
        let mut back = held.iter().map(|&i| &kept[i]).filter(|h| h.call > gone).peekable();
        let kind = if back.peek().is_none() {
            if held.is_empty() { Kind::LostWrite } else { Kind::Rollback }
        } else if back.any(|h| h.ret < gone_again) {
            Kind::SplitBrain
        } else {
            Kind::StaleRead
        };
        let in_window = matches!(kind, Kind::LostWrite | Kind::Rollback) && failures.excused(w.call, gone);
        report.violations.push(Violation { acked: w.ack != NEVER, in_window, ..violation(kind, key, v) });
    }

    if list && let Some(value) = disorder(&writes, &kept, &missing) {
        report.violations.push(violation(Kind::NotLinearizable, key, value));
    }
    Ok(())
}

/// Порядок списка без уже названных пропаж: чтения — префиксы одного списка, и он не спорит с часами.
fn disorder<'a>(
    writes: &HashMap<&'a str, Write>,
    reads: &[Read<'a>],
    missing: &BTreeMap<&str, Vec<usize>>,
) -> Option<&'a str> {
    let lists: Vec<Vec<&str>> =
        reads.iter().map(|r| r.values.iter().copied().filter(|v| !missing.contains_key(v)).collect()).collect();
    let longest = lists.iter().max_by_key(|l| l.len())?;
    // (место в очереди, вызов, ответ, значение): дописывание i-го — 2i, чтение длины n — между n-м и следующим.
    let mut order = Vec::new();
    for (read, l) in reads.iter().zip(&lists) {
        if let Some((v, _)) = l.iter().zip(longest).find(|(a, b)| a != b) {
            return Some(v);
        }
        order.push((2 * l.len(), read.call, read.ret, l.last().copied().unwrap_or_default()));
    }
    let place: HashMap<&str, usize> = longest.iter().enumerate().map(|(i, v)| (*v, 2 * i + 1)).collect();
    for (&v, w) in writes.iter().filter(|(v, _)| !missing.contains_key(*v)) {
        match place.get(v) {
            Some(&p) => order.push((p, w.call, w.since, v)),
            None if w.ack != NEVER => order.push((2 * longest.len() + 1, w.call, w.ack, v)),
            None => {}
        }
    }
    order.sort_unstable();
    let (mut before, mut here, mut place) = (ALWAYS, ALWAYS, 0);
    for (p, call, ret, v) in order {
        if p != place {
            (before, place) = (before.max(here), p);
        }
        if ret < before {
            return Some(v);
        }
        here = here.max(call);
    }
    None
}

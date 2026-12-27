//! Верификатор. Регистр — кластеры «запись и её чтения» (Gibbons, Korach), список — порядок, вынужденный чтениями; счета —
//! равенство суммы. Всё точно и без перебора, потому что значения уникальны.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::fate::{ALWAYS, Fate, Lists, Look, NEVER, Register, Write};
use crate::history::{Op, Outcome, Record};
use crate::summary::{Client, UPTIME_BACK};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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
    /// Живая сессия стала другой: PID, boot_id или uptime. Не из истории, а из сводки нагрузки.
    Changed,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Violation {
    pub kind: Kind,
    pub key: String,
    /// Потерянное, выдуманное или повторённое значение; у суммы — увиденная.
    pub value: String,
    /// Запись этого значения была подтверждена клиенту.
    pub acked: bool,
    /// Подтверждённой записи нет в последнем чтении, которое обязано было её увидеть, как бы ни называлось нарушение.
    pub lost: bool,
    /// Объясняется отказом внутри окна компактификации.
    pub in_window: bool,
    /// Потеря в главной строке только из-за неясности (часы, неизвестная базовая точка): среди возможных виновников есть
    /// неясный и нет точно не извиняющего.
    pub unclear: bool,
}

/// Где отказ относительно окон. `Inside` и `Outside` — только если это верно при любой ошибке часов.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Class {
    Inside,
    Outside,
    Unclear,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Report {
    pub violations: Vec<Violation>,
    /// Подтверждённые записи (и начальные суммы), после которых или после последнего отказа ключ ни разу не прочитан: про
    /// их сохранность отчёт ничего не говорит.
    pub unverified: usize,
    /// Класс каждого отказа, в порядке `Failures::faults`.
    pub faults: Vec<Class>,
}

impl Report {
    /// Нарушения главной строки (`false`) или извинённые окнами (`true`): в общую сумму они не складываются.
    pub fn violations_in(&self, window: bool) -> impl Iterator<Item = &Violation> {
        self.violations.iter().filter(move |v| v.in_window == window)
    }

    /// Потерянные подтверждённые записи главной строки (`false`) или извинённые окнами (`true`).
    pub fn lost_acked(&self, window: bool) -> usize {
        self.violations_in(window).filter(|v| v.lost).count()
    }
}

/// Отказ случился где-то в этом промежутке по часам bench.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Fault {
    pub from_us: i64,
    pub to_us: i64,
}

/// Окно без гарантии по часам контроллера; `to_us: None` — не закрыто.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Window {
    pub from_us: i64,
    pub to_us: Option<i64>,
    pub keeps: Keeps,
}

/// Что обязано пережить отказ внутри окна.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Keeps {
    /// Полная компактификация: отказ вправе стереть всё.
    Nothing,
    /// Откат к базовой точке: в ней всё, что клиент видел до этого мига по часам контроллера.
    Until(i64),
    /// Откат к базовой точке, а миг её выпуска неизвестен.
    Unknown,
}

/// Расхождение часов: «контроллер минус bench» лежит в `min_us..=max_us`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Failures<'a> {
    pub faults: &'a [Fault],
    pub windows: &'a [Window],
    pub offset: Offset,
}

/// Файл отказов для `lazarus-bench check`: сериализованный [`Failures`].
#[derive(Debug, Default, Deserialize)]
pub struct FailuresFile {
    pub faults: Vec<Fault>,
    pub windows: Vec<Window>,
    pub offset: Offset,
}

impl FailuresFile {
    pub fn failures(&self) -> Failures<'_> {
        Failures { faults: &self.faults, windows: &self.windows, offset: self.offset }
    }
}

impl Failures<'_> {
    /// Ключ, не прочитанный после последнего отказа, не проверен целиком: отказ мог стереть и прочитанное раньше.
    fn unverified(&self, ack: i64, last_read: i64) -> bool {
        last_read <= self.faults.iter().map(|f| f.to_us).fold(ack, i64::max)
    }

    /// Отказ по часам контроллера: от и до при любой их ошибке.
    fn span(&self, f: Fault) -> (i64, i64) {
        (f.from_us.saturating_add(self.offset.min_us), f.to_us.saturating_add(self.offset.max_us))
    }

    /// Окна, в которых отказ лежит целиком.
    fn around(&self, f: Fault) -> impl Iterator<Item = &Window> {
        let (first, last) = self.span(f);
        self.windows.iter().filter(move |w| w.from_us <= first && w.to_us.is_none_or(|to| last <= to))
    }

    fn class(&self, f: Fault) -> Class {
        let (first, last) = self.span(f);
        if self.around(f).next().is_some() {
            Class::Inside
        } else if self.windows.iter().all(|w| last < w.from_us || w.to_us.is_some_and(|to| to < first)) {
            Class::Outside
        } else {
            Class::Unclear
        }
    }

    /// Извиняет ли отказ потерю того, что клиент видел с мига `since`: `Inside` — да, `Outside` — нет. Из нескольких окон
    /// вокруг отказа берётся самое строгое.
    fn excuse(&self, f: Fault, since: i64) -> Class {
        let mut verdict = self.class(f);
        for w in self.around(f) {
            match w.keeps {
                Keeps::Nothing => {}
                Keeps::Until(base) if since.saturating_add(self.offset.min_us) > base => {}
                Keeps::Until(base) if since.saturating_add(self.offset.max_us) < base => return Class::Outside,
                Keeps::Until(_) | Keeps::Unknown => verdict = Class::Unclear,
            }
        }
        verdict
    }

    /// Суд над пропажей между `alive` и `gone` того, что клиент видел с мига `since`, по отказам, которые могли её вызвать.
    /// Первое — извиняет каждый из них; второе — среди них есть неясный и нет точно не извиняющего.
    fn judge(&self, alive: i64, gone: i64, since: i64) -> (bool, bool) {
        let between = self.faults.iter().filter(|f| f.to_us >= alive && f.from_us <= gone);
        let suspects: Vec<Class> = between.map(|f| self.excuse(*f, since)).collect();
        let inside = !suspects.is_empty() && suspects.iter().all(|c| *c == Class::Inside);
        (inside, suspects.contains(&Class::Unclear) && !suspects.contains(&Class::Outside))
    }

    /// Нарушение «сессия клиента стала другой»; `None` — не становилась. Откат к базовой точке возвращает ту же оболочку той
    /// же загрузки и объясняет только uptime назад — с мига прежнего ответа. Других PID и boot_id он не даёт никогда: сессии,
    /// которой в точке нет, он рвёт соединение.
    pub fn changed(&self, history: &[Record], client: &Client) -> Option<Violation> {
        let changed = client.changed.as_ref()?;
        let mine = || history.iter().filter(|r| r.client == client.client && !matches!(r.op, Op::Closed(_)));
        // Вызов операции, на которую пришёл этот ответ; прежний ответ — последний из операций до неё, а если их не было,
        // то ответ при открытии.
        let asked = mine().map(|r| r.call_us).filter(|t| *t <= changed.at_us).max().unwrap_or(changed.at_us);
        let before = mine().filter(|r| r.call_us < asked && r.outcome == Outcome::Ok);
        let alive = before.filter_map(|r| r.return_us).max().or(client.opened_us).unwrap_or(asked);
        let since = if changed.why == UPTIME_BACK { alive } else { ALWAYS };
        let (in_window, unclear) = self.judge(alive, changed.at_us, since);
        let found = violation(Kind::Changed, &format!("клиент {}", client.client), &changed.why);
        Some(Violation { in_window, unclear: unclear && !in_window, ..found })
    }
}

struct Read<'a> {
    /// Не раньше вызова любой записи, которую чтение вернуло.
    call: i64,
    ret: i64,
    values: Vec<&'a str>,
}

/// Проверяет историю. `Err` — история составлена неверно, судить по ней нельзя.
pub fn check(history: &[Record], failures: Failures) -> Result<Report, String> {
    let mut keys: BTreeMap<&str, Vec<&Record>> = BTreeMap::new();
    for r in history.iter().filter(|r| !matches!(r.op, Op::Closed(_))) {
        if r.outcome == Outcome::Ok && r.return_us.is_none() {
            return Err(format!("ключ {}: операция ok без времени ответа", r.key));
        }
        // Часы нагрузки монотонные: такой строки она не пишет, файл испорчен.
        if r.return_us.is_some_and(|at| at < r.call_us) {
            return Err(format!("ключ {}: ответ раньше вызова в {}", r.key, r.call_us));
        }
        keys.entry(&r.key).or_default().push(r);
    }
    let faults = failures.faults.iter().map(|f| failures.class(*f)).collect();
    let mut report = Report { faults, ..Report::default() };
    for (key, ops) in keys {
        let family = |op: &Op| match op {
            Op::Write(_) | Op::Read(_) => 0,
            Op::Append(_) | Op::List(_) => 1,
            Op::Fund(_) | Op::Total(_) => 2,
            Op::Closed(_) => unreachable!("отброшено выше"),
        };
        let first = family(&ops[0].op);
        if ops.iter().any(|r| family(&r.op) != first) {
            return Err(format!("ключ {key}: смешаны разные виды операций"));
        }
        match first {
            2 => check_sum(key, &ops, failures, &mut report)?,
            f => check_values(key, &ops, f == 1, failures, &mut report)?,
        }
    }
    Ok(report)
}

fn violation(kind: Kind, key: &str, value: &str) -> Violation {
    Violation {
        kind,
        key: key.into(),
        value: value.into(),
        acked: false,
        lost: false,
        in_window: false,
        unclear: false,
    }
}

fn check_sum(key: &str, ops: &[&Record], failures: Failures, report: &mut Report) -> Result<(), String> {
    let mut funds = ops.iter().filter_map(|r| match r.op {
        Op::Fund(sum) if r.outcome != Outcome::Fail => Some((sum, r.outcome, r.return_us)),
        _ => None,
    });
    let (Some((funded, Outcome::Ok, Some(ack))), None) = (funds.next(), funds.next()) else {
        return Err(format!("ключ {key}: нужно ровно одно подтверждённое начальное значение суммы"));
    };
    let mut last_read = ALWAYS;
    for r in ops.iter().filter(|r| r.outcome == Outcome::Ok) {
        if let Op::Total(sum) = r.op {
            last_read = last_read.max(r.call_us);
            if sum != funded {
                report.violations.push(violation(Kind::SumMismatch, key, &sum.to_string()));
            }
        }
    }
    report.unverified += usize::from(failures.unverified(ack, last_read));
    Ok(())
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
                let write = Write { call: r.call_us, ack, failed, since: ack, last_call: r.call_us, last_ret: ALWAYS };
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
    let last_read = reads.iter().map(|r| r.call).fold(ALWAYS, i64::max);
    report.unverified += writes.values().filter(|w| w.ack != NEVER && failures.unverified(w.ack, last_read)).count();

    // Убираем из чтений выдуманное и повторы; остальное отмечаем, кем и когда увидено.
    let mut bad: BTreeSet<(&str, bool)> = BTreeSet::new();
    let mut kept: Vec<Read> = Vec::new();
    for read in reads {
        let mut seen = HashSet::new();
        let (mut call, mut values) = (read.call, Vec::new());
        for &v in &read.values {
            match writes.get_mut(v) {
                Some(w) if !w.failed && w.call <= read.ret => {
                    if !seen.insert(v) {
                        bad.insert((v, true));
                        continue;
                    }
                    w.since = w.since.min(read.ret);
                    w.last_call = w.last_call.max(read.call);
                    w.last_ret = w.last_ret.max(read.ret);
                    call = call.max(w.call);
                    values.push(v);
                }
                _ => {
                    bad.insert((v, false));
                }
            }
        }
        // Регистр, вернувший выдуманное, не читается как пустой.
        if list || values.len() == read.values.len() {
            kept.push(Read { call, values, ..read });
        }
    }
    kept.sort_by_key(|r| r.call);
    let named = |kind, v: &str| {
        let acked = writes.get(v).is_some_and(|w| w.ack != NEVER);
        Violation { acked, ..violation(kind, key, v) }
    };
    for (v, duplicate) in bad {
        report.violations.push(named(if duplicate { Kind::Duplicate } else { Kind::Fabricated }, v));
    }

    let mut facts: Vec<(&str, &Write)> =
        writes.iter().filter(|(_, w)| w.since != NEVER).map(|(v, w)| (*v, w)).collect();
    facts.sort_by_key(|(v, w)| (w.since, *v));
    // Значения, которых нет хотя бы в одном чтении, обязанном их увидеть.
    let missing = if list { list_fates(&facts, &kept) } else { register_fates(&facts, &kept) };
    for (&v, fate) in &missing {
        let w = &writes[v];
        let kind = if fate.between {
            Kind::SplitBrain
        } else if fate.again {
            Kind::StaleRead
        } else if w.last_ret == ALWAYS {
            Kind::LostWrite
        } else {
            Kind::Rollback
        };
        // Раз больше не возвращалось, по каждому из этих чтений запись была ещё цела.
        let from = w.last_call.max(fate.alive);
        let from = if list { from } else { newer_before(fate.first_lack, from, &writes, &kept, w) };
        // Потерю извиняют, только если её извиняет каждый возможный виновник.
        let (inside, doubtful) = failures.judge(from, fate.gone, w.since);
        let in_window = matches!(kind, Kind::LostWrite | Kind::Rollback) && inside;
        let found = named(kind, v);
        let lost = found.acked && !fate.returned;
        let unclear = lost && !in_window && doubtful;
        report.violations.push(Violation { lost, in_window, unclear, ..found });
    }

    if list && let Some(value) = disorder(&writes, &kept, &missing) {
        report.violations.push(named(Kind::NotLinearizable, value));
    }
    Ok(())
}

/// Пропавшие значения регистра. От новых к старым: будущее старого значения чаще всего уже разобрано на новом.
fn register_fates<'a>(facts: &[(&'a str, &Write)], reads: &[Read<'a>]) -> BTreeMap<&'a str, Fate> {
    let place: HashMap<&str, usize> = facts.iter().enumerate().map(|(i, (v, _))| (*v, i)).collect();
    let writes: Vec<&Write> = facts.iter().map(|(_, w)| *w).collect();
    let look = |r: &Read| Look { call: r.call, ret: r.ret, value: r.values.first().map(|v| place[v]) };
    let looks: Vec<Look> = reads.iter().map(look).collect();
    let mut register = Register::new(&writes, &looks);
    (0..facts.len()).rev().filter_map(|i| Some((facts[i].0, register.fate(i)?))).collect()
}

fn list_fates<'a>(facts: &[(&'a str, &Write)], reads: &[Read<'a>]) -> BTreeMap<&'a str, Fate> {
    let mut holders: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, read) in reads.iter().enumerate() {
        read.values.iter().for_each(|v| holders.entry(v).or_default().push(i));
    }
    let looks: Vec<(i64, i64)> = reads.iter().map(|r| (r.call, r.ret)).collect();
    let mut lists = Lists::new(&looks);
    let own = |v| holders.get(v).map_or(&[][..], Vec::as_slice);
    facts.iter().enumerate().filter_map(|(i, (v, w))| Some((*v, lists.fate(i, w.since, own(*v))?))).collect()
}

/// Регистр цел и тогда, когда до первого пропуска вернул записанное заведомо позже `w`: вызов последнего такого чтения, если
/// он позже `from`. Отказ, который запись пережила, в виновники не попадает.
fn newer_before(first_lack: i64, from: i64, writes: &HashMap<&str, Write>, reads: &[Read], w: &Write) -> i64 {
    // Чтения отсортированы по вызову: идём назад только до уже найденной границы.
    let before = &reads[..reads.partition_point(|r| r.call < first_lack)];
    before
        .iter()
        .rev()
        .take_while(|r| r.call > from)
        .find(|r| r.ret < first_lack && r.values.first().is_some_and(|x| writes[x].call > w.since))
        .map_or(from, |r| r.call)
}

/// Порядок списка без уже названных пропаж: чтения — префиксы одного списка, и он не спорит с часами.
fn disorder<'a>(
    writes: &HashMap<&'a str, Write>,
    reads: &[Read<'a>],
    missing: &BTreeMap<&str, Fate>,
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

//! Журнал контроллера (ADR-0014): события в памяти с местами с 1 без пропусков и то, что по ним и по словам исполнителей
//! известно о защищаемых машинах. У каждого запуска свой номер.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use contracts::lazarus::event::What;
use contracts::lazarus::{
    Alarm, Counters, Event, Missed, State, StateChanged, Unit, Window, WindowKind, failover_step,
};
use tokio::sync::watch;

use crate::fleet::lock;
use crate::past::Past;

/// Сколько последних событий помнится (ADR-0014).
const KEPT: usize = 65_536;
/// Столько событий отдаётся за одно чтение.
const BATCH: usize = 256;
/// Почему защита прошлого запуска сразу в `FAILED`.
const GIVEN_UP: &str = "the previous controller run gave up on this protection";

#[derive(Default)]
struct Inner {
    events: VecDeque<Event>,
    /// Место последнего события; 0 — событий ещё не было.
    last: u64,
    units: BTreeMap<String, Unit>,
    /// Незакрытые окна машин и вид, под которым они открыты: в `Unit` он меняется, когда окно становится полным.
    opened: BTreeMap<String, WindowKind>,
    /// Поднятые тревоги, в том числе защит, которых в `Status` нет: им отказали до подготовки.
    alarms: BTreeMap<String, String>,
}

pub struct Journal {
    run: String,
    kept: usize,
    inner: Mutex<Inner>,
    grown: watch::Sender<()>,
}

impl Default for Journal {
    fn default() -> Self {
        Self::keeping(KEPT)
    }
}

/// Часы control-узла, микросекунды Unix.
pub(crate) fn now_us() -> u64 {
    since_epoch().as_micros() as u64
}

fn since_epoch() -> std::time::Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("часы раньше 1970 года")
}

impl Journal {
    fn keeping(kept: usize) -> Self {
        // Два запуска в одну наносекунду часов не случаются.
        let run = format!("{:x}", since_epoch().as_nanos());
        Self { run, kept, inner: Mutex::default(), grown: watch::Sender::new(()) }
    }

    /// Номер этого запуска контроллера.
    pub fn run(&self) -> &str {
        &self.run
    }

    /// Место последнего события.
    pub fn last(&self) -> u64 {
        lock(&self.inner).last
    }

    /// Меняется с каждым новым событием.
    pub fn grown(&self) -> watch::Receiver<()> {
        self.grown.subscribe()
    }

    /// События после места `after`, не больше пачки. Вытесненное заменяет одно `Missed`.
    pub fn read(&self, after: u64) -> Vec<Event> {
        let inner = lock(&self.inner);
        let Some(first) = inner.events.front().map(|event| event.at) else { return Vec::new() };
        let mut read = Vec::new();
        if after + 1 < first {
            // Место перед первым уцелевшим: читающий продолжит с него без повторов.
            read.push(self.event(first - 1, "", What::Missed(Missed { first })));
        }
        let skip = usize::try_from((after + 1).saturating_sub(first)).unwrap_or(usize::MAX);
        read.extend(inner.events.iter().skip(skip).take(BATCH).cloned());
        read
    }

    /// Защищаемые машины; `filter` пуст — все, иначе по id защиты или текущей машины.
    pub fn units(&self, filter: &str) -> Vec<Unit> {
        let inner = lock(&self.inner);
        let asked = |unit: &&Unit| filter.is_empty() || unit.unit == filter || unit.machine == filter;
        inner.units.values().filter(asked).cloned().collect()
    }

    pub(crate) fn unit(&self, id: &str) -> Option<Unit> {
        lock(&self.inner).units.get(id).cloned()
    }

    /// Вид, под которым открыто окно этой защиты; закрывают тем же, даже если это уже новая защита после `FAILED`.
    pub(crate) fn opened(&self, id: &str) -> Option<WindowKind> {
        lock(&self.inner).opened.get(id).copied()
    }

    /// Поднятая тревога этой защиты.
    pub(crate) fn alarm(&self, id: &str) -> Option<String> {
        lock(&self.inner).alarms.get(id).cloned()
    }

    /// Защита прошлого запуска видна с первого мига, брошенная — сразу в `FAILED`. Событий о её незакрытом окне здесь не
    /// будет, а закроет его этот запуск.
    pub(crate) fn expect(&self, past: &Past) {
        let Past { unit, machine, name, worker, standby, term, window, points, failed, .. } = past;
        let (machine, name, worker, standby) = (machine.clone(), name.clone(), worker.clone(), standby.clone());
        let mut shown = Unit { machine, name, worker, standby, term: *term, ..unknown(unit) };
        shown.set_state(State::Arming);
        let mut inner = lock(&self.inner);
        if let Some(kind) = *window {
            inner.opened.insert(unit.clone(), kind);
            shown.window = Some(Window { kind: kind.into(), since_us: now_us(), ..Window::default() });
            shown.counters.get_or_insert_default().windows = 1;
        }
        if let Some(last) = points.last() {
            (shown.epoch, shown.point) = (last.epoch, last.point.0.clone());
        }
        inner.units.insert(unit.clone(), shown);
        drop(inner);
        if let Some(words) = failed {
            self.record(unit, What::Alarm(Alarm { text: words.clone(), raised: true }));
            let (from, to, why) = (State::Unspecified.into(), State::Failed.into(), GIVEN_UP.to_owned());
            self.record(unit, What::State(StateChanged { from, to, why }));
        }
    }

    /// Машина подготовлена. Счётчики идут с начала запуска и новую подготовку переживают.
    pub(crate) fn add(&self, id: &str, name: &str, term: u64) {
        let mut inner = lock(&self.inner);
        let unit = inner.units.entry(id.to_owned()).or_insert_with(|| unknown(id));
        unit.set_state(State::Arming);
        (unit.name, unit.term) = (name.to_owned(), term);
        (unit.epoch, unit.chain, unit.point) = (0, 0, String::new());
    }

    /// Защиту сняли: машины в `Status` больше нет, события о ней остаются.
    pub(crate) fn forget(&self, id: &str) {
        lock(&self.inner).units.remove(id);
    }

    /// То, о чём событий нет. Машину, которой в журнале нет, не заводит.
    pub(crate) fn update(&self, id: &str, change: impl FnOnce(&mut Unit, &mut Counters)) {
        if let Some(unit) = lock(&self.inner).units.get_mut(id) {
            let mut counters = unit.counters.take().unwrap_or_default();
            change(unit, &mut counters);
            unit.counters = Some(counters);
        }
    }

    pub(crate) fn record(&self, id: &str, what: What) {
        let mut inner = lock(&self.inner);
        inner.last += 1;
        let event = self.event(inner.last, id, what);
        match &event.what {
            Some(What::WindowOpened(window)) => drop(inner.opened.insert(id.to_owned(), window.kind())),
            Some(What::WindowClosed(_)) => drop(inner.opened.remove(id)),
            Some(What::Alarm(alarm)) if alarm.raised => drop(inner.alarms.insert(id.to_owned(), alarm.text.clone())),
            Some(What::Alarm(_)) => drop(inner.alarms.remove(id)),
            _ => {}
        }
        if let Some(unit) = inner.units.get_mut(id) {
            account(unit, &event);
        }
        inner.events.push_back(event);
        if inner.events.len() > self.kept {
            inner.events.pop_front();
        }
        drop(inner);
        self.grown.send_replace(());
    }

    fn event(&self, at: u64, unit: &str, what: What) -> Event {
        Event { at, time_us: now_us(), run: self.run.clone(), unit: unit.to_owned(), what: Some(what) }
    }
}

/// Машина, о которой пока известен только id.
fn unknown(id: &str) -> Unit {
    Unit { unit: id.to_owned(), machine: id.to_owned(), counters: Some(Counters::default()), ..Unit::default() }
}

/// Что событие меняет в машине и её счётчиках.
fn account(unit: &mut Unit, event: &Event) {
    let counters = unit.counters.get_or_insert_default();
    match &event.what {
        Some(What::State(change)) => unit.state = change.to,
        Some(What::Epoch(done)) => counters.packets_released += u64::from(done.packets),
        Some(What::PointFailed(_)) => counters.points_failed += 1,
        Some(What::WindowOpened(window)) => {
            counters.windows += 1;
            unit.window = Some(Window { kind: window.kind, reason: window.reason, since_us: event.time_us });
        }
        Some(What::WindowClosed(closed)) => {
            if let Some(window) = unit.window.take() {
                counters.window_us += event.time_us.saturating_sub(window.since_us);
            }
            let full = closed.kind() == WindowKind::Full;
            unit.generation = if full { 0 } else { unit.generation + 1 };
        }
        Some(What::Failover(step)) => {
            // Переезд — не отказ: счётчик и по нему отчёт о нём молчат (ADR-0023).
            if step.step() == failover_step::Step::Promoted && !step.planned {
                counters.failovers += 1;
            }
        }
        Some(What::Alarm(alarm)) => unit.alarm = if alarm.raised { alarm.text.clone() } else { String::new() },
        Some(What::Missed(_)) | None => {}
    }
}

#[cfg(test)]
mod tests {
    use contracts::lazarus::{WindowClosed, WindowOpened};

    use super::*;

    fn alarm(text: &str) -> What {
        What::Alarm(Alarm { text: text.into(), raised: true })
    }

    fn places(journal: &Journal, after: u64) -> Vec<u64> {
        journal.read(after).iter().map(|event| event.at).collect()
    }

    #[test]
    fn evicted_events_are_named_once_and_reading_goes_on() {
        let journal = Journal::keeping(3);
        assert!(journal.read(0).is_empty());
        for n in 1..=5 {
            journal.record("m", alarm(&n.to_string()));
        }
        let read = journal.read(0);
        assert_eq!(read[0].what, Some(What::Missed(Missed { first: 3 })));
        assert_eq!(places(&journal, 0), [2, 3, 4, 5]);
        assert_eq!(places(&journal, 2), [3, 4, 5]);
        assert_eq!(places(&journal, 4), [5]);
        assert!(places(&journal, 5).is_empty() && places(&journal, 9).is_empty());
    }

    #[test]
    fn windows_are_counted_with_their_length() {
        let journal = Journal::default();
        journal.add("m", "redis", 1);
        journal.record("m", What::WindowOpened(WindowOpened { kind: 1, reason: 2, base_epoch: 7 }));
        let open = journal.unit("m").expect("машина");
        assert_eq!(open.window.map(|window| (window.kind, window.reason)), Some((1, 2)));
        std::thread::sleep(std::time::Duration::from_millis(2));
        journal.record("m", What::WindowClosed(WindowClosed { kind: 1, base_epoch: 8 }));
        let closed = journal.unit("m").expect("машина");
        let counters = closed.counters.expect("счётчики");
        assert!(closed.window.is_none() && closed.generation == 1);
        assert!(counters.windows == 1 && counters.window_us >= 1000, "{counters:?}");
    }
}

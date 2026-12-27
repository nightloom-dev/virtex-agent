//! Случайный мир вокруг автомата: агент с учётом эпох, точки как снимки его машины, вызовы, которые исполняются и после
//! тайм-аута, повторы и перестановки событий, падения агента, перезагрузка машины, смерть узла. После потери машины мир
//! становится снимком `E_last`, а старые вызовы ещё в пути. Проверяется обещание целиком: всё, что вышло наружу, есть в
//! `E_last` той же загрузки, `Release` прошлого поколения не выдаётся, а когда сбои кончились, автомат ничего не держит.
//! Поколения короткие, чтобы окна компактификации случались часто. В окне нет `Release`, а гарантии нет только с удаления
//! точек: оно начинается, когда машина ответила уже в этом окне. Чистая копия диска (ADR-0023) — того содержимого, что
//! обещает её счёт записей, даже если агент изредка называет на одну меньше.

use std::collections::HashSet;
use std::time::Duration;

use lazarus_ctrl::machine::{Action, Event, Kind, Machine, PointId, Settings, State};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kept {
    Keeping,
    Ready,
    Failed,
    Removed,
}

/// Снимок памяти машины: пакеты, отданные к этому моменту, и то, что помнил её агент.
struct Point {
    id: PointId,
    term: u64,
    epoch: u64,
    packets: u64,
    memory: Memory,
    state: Kept,
}

/// Что в памяти машины, кроме числа пакетов.
#[derive(Clone, Copy)]
struct Memory {
    boot: u32,
    run: u32,
    /// Старшее поколение, которое видел агент.
    term: u64,
    /// Граница и номер запечатанной эпохи.
    sealed: Option<(u64, u64)>,
    /// Выпущено и потеряно вместе с упавшим агентом.
    gone: u64,
    /// Записей на диск с загрузки и что на нём теперь: у каждой записи содержимое своё.
    writes: u64,
    content: u64,
}

/// То, что ещё в пути; доставляется в случайном порядке.
#[derive(Clone)]
enum Item {
    /// Вызов дойдёт до исполнителя. `answered = false` — ответ потеряется.
    Call { term: u64, action: Action, answered: bool },
    /// Событие и поколение, в котором его послали.
    Event(u64, Event),
    /// Точка с этим номером досохранится или провалится.
    Kept(usize),
}

#[derive(Default, Debug, Clone, Copy)]
struct Seen {
    releases: u32,
    refused: u32,
    late_seals: u32,
    restored: u32,
    /// Новый отказ раньше новой базовой точки: поднята из той же `E_last`.
    again: u32,
    promoted: u32,
    /// Поднятая машина до ответа агента перезагрузилась или остановилась.
    rebooted_raised: u32,
    lost_raised: u32,
    /// Попытки вышли.
    given_up: u32,
    generation_windows: u32,
    full_windows: u32,
    /// Отказ в окне: точки уже удалены; ещё целы; удалены все, и поднимать не из чего.
    lost_in_window: u32,
    saved_in_window: u32,
    failed_in_window: u32,
    /// Точка не готова за срок: сколько раз о ней спросили и сколько из них виноваты слои.
    late: u32,
    layers: u32,
    /// Точек, которые не станут ни готовыми, ни проваленными: машина перезагрузилась до снимка.
    never: u32,
    /// Чистые копии; сколько раз машина потом стояла на том же счёте записей и сколько ответов со счётом были неверны.
    copies: u32,
    fits: u32,
    short: u32,
}

struct World {
    rng: fastrand::Rng,
    machine: Machine,
    now: u64,
    way: Vec<Item>,
    faults: bool,
    silent: bool,
    dead: bool,
    /// Старая машина удалена, новой ещё нет.
    removed: bool,
    memory: Memory,
    /// Пакетов с загрузки.
    packets: u64,
    /// Номера загрузок и запусков агента не повторяются.
    boots: u32,
    runs: u32,
    /// Поколение и точка последней поднятой машины.
    raised: Option<(u64, PointId)>,
    /// Последнее, что вышло наружу: загрузка и сколько её пакетов.
    out: Option<(u32, u64)>,
    /// Загрузки машины, ответившие в открытом окне: ответы на `Probe` приходят в любом порядке, и между двумя машина могла
    /// перезагрузиться.
    answered: HashSet<u32>,
    /// Точки окна удаляются: обещания нет до его конца или до подъёма из базовой.
    emptied: bool,
    points: Vec<Point>,
    /// Содержимое диска: номера не повторяются.
    contents: u64,
    /// Чистая копия: загрузка, счёт записей и содержимое.
    clean: Option<(u32, u64, u64)>,
}

impl World {
    fn new(seed: u64) -> Self {
        Self {
            rng: fastrand::Rng::with_seed(seed),
            machine: Machine::new(
                Settings {
                    generation: 3,
                    layers: 20,
                    full_every: 4,
                    full_idle: 3,
                    idle: Duration::from_millis(60),
                    idle_from: 2,
                    merge: Duration::from_millis(10),
                    ready: Duration::from_millis(200),
                    relocate: 1,
                    ..Settings::default()
                },
                7,
            ),
            now: 0,
            way: Vec::new(),
            faults: true,
            silent: false,
            dead: false,
            removed: false,
            memory: Memory { boot: 1, run: 1, term: 0, sealed: None, gone: 0, writes: 0, content: 0 },
            packets: 0,
            boots: 1,
            runs: 1,
            raised: None,
            out: None,
            answered: HashSet::new(),
            emptied: false,
            points: Vec::new(),
            contents: 0,
            clean: None,
        }
    }

    fn chance(&mut self, percent: u32) -> bool {
        self.faults && self.rng.u32(0..100) < percent
    }
    fn boot_id(&self) -> String {
        format!("boot-{}", self.memory.boot)
    }
    fn unsealed(&self) -> bool {
        self.packets > self.memory.sealed.map_or(0, |(_, upto)| upto).max(self.memory.gone)
    }
    fn failing(&self) -> bool {
        matches!(self.machine.state(), State::Fencing | State::Restoring)
    }
    /// Точка `E_last`.
    fn last(&self) -> Option<&Point> {
        let (_, last) = self.machine.e_last()?;
        self.points.iter().find(|point| point.id == *last)
    }
    /// Событие в путь с поколением этого момента.
    fn send(&mut self, event: Event) {
        self.way.push(Item::Event(self.machine.term(), event));
    }
    fn restart_agent(&mut self) {
        self.runs += 1;
        // Ядро отбросило очередь, учёт эпох пропал.
        self.memory = Memory { run: self.runs, term: 0, sealed: None, gone: self.packets, ..self.memory };
    }
    fn reboot(&mut self) {
        (self.boots, self.packets) = (self.boots + 1, 0);
        self.restart_agent();
        (self.memory.boot, self.memory.gone, self.memory.writes) = (self.boots, 0, 0);
    }
    fn write(&mut self) {
        self.contents += 1;
        (self.memory.writes, self.memory.content) = (self.memory.writes + 1, self.contents);
    }
    /// Счёт записей со слов агента. Два неверных ответа о базовой точке подряд — вне обещания: ошибается либо `Status`,
    /// либо `Recount`, смотря по эпохе.
    fn counted(&mut self, may_err: bool, seen: &mut Seen) -> Option<u64> {
        let short = may_err && self.memory.writes > 0 && self.chance(20);
        seen.short += u32::from(short);
        Some(self.memory.writes - u64::from(short))
    }

    /// Событие — автомату, его действия — в путь: часть вызовов не уложится в тайм-аут, но исполнится потом.
    fn feed(&mut self, event: Event, seen: &mut Seen) {
        let window = |machine: &Machine| machine.compaction().map(|window| window.kind);
        let (before, state) = (window(&self.machine), self.machine.state());
        let boot = self.last().map(|point| point.memory.boot);
        let closes = matches!(event, Event::Status { .. } | Event::Restored { .. });
        let actions = self.machine.handle(Duration::from_millis(self.now), event);
        let after = window(&self.machine);
        if after != before {
            match after {
                Some(Kind::Generation) => seen.generation_windows += 1,
                Some(Kind::Full) => seen.full_windows += 1,
                None => assert!(closes, "окно закрыли не новая базовая точка и не подъём машины"),
            }
            self.answered.clear();
            self.emptied &= after.is_some();
        } else if before.is_some() && self.machine.state() != state {
            match self.machine.state() {
                State::Failed => seen.failed_in_window += 1,
                State::Fencing if self.emptied => {
                    // Выпущенное после базовой точки теряется вместе с машиной (SPEC §4.4).
                    seen.lost_in_window += 1;
                    let base = self.last().expect("базовая точка есть");
                    self.out = self.out.map(|(_, upto)| (base.memory.boot, upto.min(base.packets)));
                    self.emptied = false;
                }
                State::Fencing if state != State::Restoring => seen.saved_in_window += 1,
                _ => {}
            }
        }
        if actions.iter().any(|action| matches!(action, Action::Compact { .. })) {
            let silent = boot.is_some_and(|boot| !self.answered.contains(&boot));
            assert!(!silent, "удаляют точки машины, которая в окне не отвечала");
            self.emptied = true;
        }
        self.check();
        if let Some((boot, writes, content)) = self.clean
            && (self.memory.boot, self.memory.writes) == (boot, writes)
        {
            seen.fits += 1;
            assert_eq!(self.memory.content, content, "на чистой копии не то, что на диске при том же счёте");
        }
        let term = self.machine.term();
        for action in actions {
            if let Action::RemovePoint(point) = &action {
                assert_ne!(self.machine.e_last().map(|(_, p)| p), Some(point), "удаляют E_last");
            }
            if let Action::Release { term: asked, .. } = action {
                assert_eq!(asked, term, "Release со старым term");
                assert_eq!(self.machine.compaction(), None, "Release внутри окна");
            }
            assert!(!(self.silent && matches!(action, Action::Release { .. })), "Release без heartbeat");
            let late = self.chance(25);
            if late {
                self.send(Event::Failed(action.clone()));
            }
            if !late || self.rng.bool() {
                let answered = !late || self.rng.bool();
                self.way.push(Item::Call { term, action, answered });
            }
        }
    }

    /// Воркер может умереть в любой момент, поэтому всё, что уже вышло, всегда есть в `E_last`.
    fn check(&self) {
        let Some((boot, upto)) = self.out else { return };
        if self.emptied {
            return;
        }
        let point = self.last().expect("наружу вышло, а E_last нет");
        assert!(
            point.state == Kept::Ready && point.memory.boot == boot && point.packets >= upto,
            "вышло {upto} пакетов загрузки {boot}, а в E_last {:?} загрузки {} их {}",
            point.id,
            point.memory.boot,
            point.packets
        );
    }

    fn deliver(&mut self, item: Item, seen: &mut Seen) {
        match item {
            Item::Event(term, event) => {
                if !self.machine.stale(term, &event) {
                    self.feed(event, seen);
                }
            }
            Item::Call { term, action, answered } => {
                if let Some(event) = self.call(term, action, seen)
                    && answered
                {
                    self.way.push(Item::Event(term, event));
                }
            }
            // Снимок не успел до перезагрузки: о такой точке не скажут ничего и никогда.
            Item::Kept(at) if self.points[at].memory.boot != self.memory.boot && self.rng.bool() => seen.never += 1,
            Item::Kept(at) if self.points[at].state == Kept::Keeping => {
                let failed = self.dead || self.chance(20);
                self.points[at].state = if failed { Kept::Failed } else { Kept::Ready };
                let point = &self.points[at];
                let (term, epoch, point) = (point.term, point.epoch, point.id.clone());
                let event =
                    if failed { Event::PointFailed { epoch, point } } else { Event::PointReady { epoch, point } };
                // Исполнитель берёт поколение с метки точки.
                self.way.push(Item::Event(term, event));
            }
            Item::Kept(_) => {}
        }
    }

    /// Исполнитель и агент. Правила агента — guard-guest-host-ctrl.proto.
    fn call(&mut self, term: u64, action: Action, seen: &mut Seen) -> Option<Event> {
        let boot_id = self.boot_id();
        // Вызов прошлого поколения: его машины уже нет, а у новой другой id, и до неё он не дойдёт.
        let past = term != self.machine.term();
        let to_agent = matches!(action, Action::Seal { .. } | Action::Release { .. });
        if let Action::RemovePoint(id) = &action {
            self.points.iter_mut().filter(|p| p.id == *id).for_each(|p| p.state = Kept::Removed);
            return None;
        }
        if let Action::Compact { keep, upto } = &action {
            // Исполняется и опоздавший: снятое после окна он не трогает.
            for point in self.points.iter_mut().filter(|p| p.term <= term && p.epoch <= *upto) {
                if keep.as_ref() != Some(&point.id) {
                    point.state = Kept::Removed;
                }
            }
            let last = self.machine.e_last().map(|(_, point)| point);
            assert!(self.points.iter().all(|p| Some(&p.id) != last || p.state != Kept::Removed), "удалили E_last");
            return (!past).then_some(Event::Compacted { epoch: *upto });
        }
        if let Action::Copy { point, writes } = &action {
            // Исполняется и опоздавшая; точки уже нет — копировать нечего.
            let kept = self.points.iter().find(|p| p.id == *point && p.state == Kept::Ready);
            let event = kept.map_or(Event::Failed(action.clone()), |kept| {
                assert_eq!(kept.memory.writes, *writes, "счёт не тот, при котором снята точка");
                seen.copies += 1;
                self.clean = Some((kept.memory.boot, *writes, kept.memory.content));
                Event::Copied { point: point.clone() }
            });
            return (!past).then_some(event);
        }
        if past || to_agent && (self.dead || self.removed) {
            return None;
        }
        Some(match action {
            Action::GiveUp => Event::GivenUp,
            Action::Prepare => Event::Prepared { boot_id },
            Action::Seal { term, epoch } => {
                self.memory.term = term;
                if self.points.iter().any(|p| (p.term, p.epoch) == (term, epoch)) {
                    seen.late_seals += 1;
                }
                if self.memory.sealed.is_some_and(|(sealed, _)| sealed > epoch) {
                    return Some(Event::Failed(action));
                }
                if self.memory.sealed.is_none_or(|(sealed, _)| sealed < epoch) {
                    self.memory.sealed = Some((epoch, self.packets));
                }
                let held = self.memory.sealed.map_or(0, |(_, upto)| upto).saturating_sub(self.memory.gone) as u32;
                Event::Sealed { epoch, held, boot_id, run: format!("run-{}", self.memory.run) }
            }
            Action::Capture { term, epoch } => {
                // Поиск по меткам иногда находит и проваленную точку: её ещё не удалили.
                let failed_too = self.rng.bool();
                let found = self.points.iter().position(|p| {
                    (p.term, p.epoch) == (term, epoch)
                        && p.state != Kept::Removed
                        && (failed_too || p.state != Kept::Failed)
                });
                if found.is_none() && (self.dead || self.removed) {
                    return None;
                }
                let at = found.unwrap_or(self.points.len());
                if found.is_none() {
                    let id = PointId(format!("e{epoch}-{at}"));
                    let (packets, memory) = (self.packets, self.memory);
                    self.points.push(Point { id, term, epoch, packets, memory, state: Kept::Keeping });
                    self.way.push(Item::Kept(at));
                }
                Event::Captured { epoch, point: self.points[at].id.clone() }
            }
            Action::Status { .. } | Action::Probe { .. } | Action::Recount { .. } if self.dead || self.removed => {
                return None;
            }
            Action::Status { epoch } => {
                Event::Status { epoch, boot_id, writes: self.counted(epoch.is_multiple_of(2), seen) }
            }
            Action::Recount { point, .. } => {
                let epoch = self.points.iter().find(|p| p.id == point).expect("базовая точка есть").epoch;
                Event::Recounted { point, boot_id, writes: self.counted(!epoch.is_multiple_of(2), seen) }
            }
            Action::Probe { upto } => {
                self.answered.insert(self.memory.boot);
                Event::Probed { upto, boot_id, writes: self.counted(true, seen) }
            }
            Action::Explain { point } => {
                // Исполнитель спрашивает и агента: другой `boot_id` — всё равно что `Dirty`.
                if !self.dead && !self.removed {
                    self.send(Event::Dirty { boot_id });
                }
                let layers = self.chance(50);
                (seen.late, seen.layers) = (seen.late + 1, seen.layers + u32::from(layers));
                Event::Explained { point, layers }
            }
            Action::Release { term, epoch, run } => match self.memory.sealed {
                Some((sealed, upto))
                    if run == format!("run-{}", self.memory.run) && sealed == epoch && term == self.memory.term =>
                {
                    if upto > self.memory.gone {
                        seen.releases += 1;
                        (self.memory.gone, self.out) = (upto, Some((self.memory.boot, upto)));
                        self.check();
                    }
                    Event::Released { epoch }
                }
                _ => {
                    seen.refused += 1;
                    Event::ReleaseRefused { epoch }
                }
            },
            // Опоздавший повтор: эту машину уже подняли.
            Action::Fence { term, .. } if self.raised.as_ref().is_some_and(|(raised, _)| *raised == term) => {
                Event::Fenced
            }
            Action::Fence { .. } => {
                // Незаписанное в пул пропадает вместе с машиной.
                for point in self.points.iter_mut().filter(|p| p.state == Kept::Keeping) {
                    point.state = Kept::Failed;
                }
                self.removed = true;
                Event::Fenced
            }
            Action::Restore { term, epoch, point } => {
                let remembered = self.points.iter().find(|p| p.id == point).expect("E_last есть").memory.boot;
                if self.raised.as_ref().is_none_or(|(raised, _)| *raised != term) {
                    let kept = self.points.iter().find(|p| p.id == point).expect("E_last есть");
                    assert_eq!(kept.state, Kept::Ready, "поднимают не из готовой точки");
                    seen.restored += 1;
                    seen.again += u32::from(self.raised.as_ref().is_some_and(|(_, from)| *from == point));
                    (self.memory, self.packets) = (kept.memory, kept.packets);
                    (self.dead, self.removed, self.silent) = (false, false, false);
                    self.raised = Some((term, point));
                    // До ответа агента с новой машиной может случиться то же, что с любой.
                    if self.chance(15) {
                        seen.rebooted_raised += 1;
                        self.reboot();
                    }
                    if self.chance(10) {
                        seen.lost_raised += 1;
                        self.removed = true;
                    }
                }
                if self.removed {
                    return Some(Event::RestoredLost);
                }
                if self.memory.boot != remembered {
                    return Some(Event::Restored { boot_id: self.boot_id() });
                }
                // Promote: выпускает только названную эпоху, если она запечатана последней.
                self.memory.term = self.memory.term.max(term);
                if let Some((_, upto)) = self.memory.sealed.filter(|(sealed, _)| *sealed == epoch)
                    && upto > self.memory.gone
                {
                    seen.promoted += 1;
                    (self.memory.gone, self.out) = (upto, Some((self.memory.boot, upto)));
                    self.check();
                }
                Event::Restored { boot_id: self.boot_id() }
            }
            Action::RemovePoint(_) | Action::Compact { .. } | Action::Copy { .. } => unreachable!("разобраны выше"),
        })
    }

    /// Сбой или событие, которых автомат не вызывал.
    fn happen(&mut self, seen: &mut Seen) {
        match self.rng.u32(0..2000) {
            0..1000 if !self.dead && !self.removed => {
                let first = !self.unsealed();
                self.packets += self.rng.u64(1..4);
                if first {
                    self.send(Event::Dirty { boot_id: self.boot_id() });
                }
            }
            1000..1200 => {
                self.silent = !self.failing();
                self.feed(Event::HeartbeatLost, seen);
            }
            1200..1600 => {
                self.silent = false;
                self.feed(Event::HeartbeatBack, seen);
            }
            1600..1700 if !self.dead && !self.removed => self.restart_agent(),
            1700 if !self.dead && !self.removed => self.reboot(),
            // Перезагрузка во время снимка.
            1710..1720 if self.machine.awaited().is_some() && self.last().is_some() && !self.dead && !self.removed => {
                self.reboot()
            }
            // Об этой смерти контроллер узнает позже.
            1704..1710 if !self.dead && !self.removed && !self.failing() => {
                self.dead = true;
                self.send(Event::NodeDead);
            }
            1720..1760 if !self.dead && !self.removed => self.write(),
            1701..1704 => {
                // Второй воркер во время failover мир не роняет: автомату это ничего не говорит.
                self.dead |= !self.failing();
                self.feed(Event::NodeDead, seen);
            }
            _ => {}
        }
    }

    fn tick(&mut self, seen: &mut Seen) -> bool {
        let due = self.machine.deadline();
        if let Some(at) = due {
            self.now = self.now.max(at.as_millis() as u64);
            self.feed(Event::Tick, seen);
        }
        due.is_some()
    }

    fn live(&mut self, seen: &mut Seen) {
        for _ in 0..600 {
            self.now += self.rng.u64(0..10);
            match self.rng.u32(0..10) {
                0..3 => self.happen(seen),
                3 => drop(self.tick(seen)),
                _ if self.way.is_empty() => drop(self.tick(seen)),
                _ => {
                    let at = self.rng.usize(..self.way.len());
                    let again = matches!(self.way[at], Item::Event(..)) && self.chance(12);
                    let item = if again { self.way[at].clone() } else { self.way.swap_remove(at) };
                    self.deliver(item, seen);
                }
            }
        }
        // Сбоев больше нет: всё доставляется, агент повторяет Dirty, пока есть незапечатанное.
        (self.faults, self.silent) = (false, false);
        self.feed(Event::HeartbeatBack, seen);
        for _ in 0..5000 {
            if !self.way.is_empty() {
                let at = self.rng.usize(..self.way.len());
                let item = self.way.swap_remove(at);
                self.deliver(item, seen);
            } else if !self.tick(seen) {
                if self.machine.state() == State::Failed || !self.unsealed() {
                    break;
                }
                self.feed(Event::Dirty { boot_id: self.boot_id() }, seen);
            }
        }
        match self.machine.state() {
            // Поднимать не из чего, или вышли попытки — тогда E_last и её точка на месте.
            State::Failed if self.machine.e_last().is_none() => {}
            State::Failed => {
                assert_eq!(self.machine.lost(), Settings::default().attempts, "{:?}", self.machine);
                assert_eq!(self.last().expect("E_last есть").state, Kept::Ready);
                seen.given_up += 1;
            }
            state => assert!(
                state == State::Protected
                    && !self.dead
                    && self.memory.gone == self.packets
                    && self.machine.awaited().is_none(),
                "застрял в {state:?}: {:?}",
                self.machine
            ),
        }
    }
}

#[test]
fn released_output_is_always_in_the_last_point() {
    let mut seen = Seen::default();
    for seed in 0..10_000 {
        let mut world = World::new(seed);
        world.live(&mut seen);
    }
    let Seen { releases, refused, late_seals, restored, again, promoted, rebooted_raised, lost_raised, .. } = seen;
    let Seen { generation_windows, full_windows, lost_in_window, .. } = seen;
    assert!(generation_windows > 500 && full_windows > 100 && lost_in_window > 20, "окна не испытаны: {seen:?}");
    let Seen { saved_in_window, failed_in_window, late, layers, never, .. } = seen;
    assert!(saved_in_window > 20 && failed_in_window > 20, "отказы в окнах не испытаны: {seen:?}");
    assert!(late - layers > 100 && layers > 100 && never > 20, "неготовые точки не испытаны: {seen:?}");
    assert!(releases > 20_000 && refused > 500 && late_seals > 100, "тест пустой: {seen:?}");
    assert!(restored > 500 && again > 10 && promoted > 100, "failover не испытан: {seen:?}");
    assert!(seen.given_up > 0, "предел попыток не испытан: {seen:?}");
    assert!(rebooted_raised > 100 && lost_raised > 50, "потеря новой машины не испытана: {seen:?}");
    assert!(seen.copies > 1000 && seen.fits > 1000 && seen.short > 1000, "чистые копии не испытаны: {seen:?}");
}

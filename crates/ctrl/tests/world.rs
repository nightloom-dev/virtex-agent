//! Случайный мир вокруг автомата: агент с учётом эпох, точки как снимки его машины, вызовы, которые исполняются и после
//! тайм-аута, повторы и перестановки событий, падения агента, перезагрузка машины, смерть узла. Проверяется обещание
//! целиком: всё, что вышло наружу, есть в `E_last` той же загрузки, а когда сбои кончились, автомат ничего не держит.

use std::time::Duration;

use lazarus_ctrl::machine::{Action, Event, Machine, PointId, Settings, State};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kept {
    Keeping,
    Ready,
    Failed,
    Removed,
}

/// Снимок: сколько пакетов машина успела отправить в очередь к этому моменту.
struct Point {
    id: PointId,
    epoch: u64,
    boot: u32,
    packets: u64,
    state: Kept,
}

/// То, что ещё в пути; доставляется в случайном порядке.
#[derive(Clone)]
enum Item {
    /// Вызов дойдёт до исполнителя. `answered = false` — ответ потеряется.
    Call {
        action: Action,
        answered: bool,
    },
    Event(Event),
    /// Точка с этим номером досохранится или провалится.
    Kept(usize),
}

#[derive(Default, Debug)]
struct Seen {
    releases: u32,
    refused: u32,
    late_seals: u32,
    fenced: u32,
}

struct World {
    rng: fastrand::Rng,
    machine: Machine,
    now: u64,
    way: Vec<Item>,
    faults: bool,
    silent: bool,
    dead: bool,
    boot: u32,
    run: u32,
    /// Пакетов с загрузки; граница и номер запечатанной эпохи; выпущено и потеряно вместе с упавшим агентом.
    packets: u64,
    sealed: Option<(u64, u64)>,
    gone: u64,
    /// Последнее, что вышло наружу: загрузка и сколько её пакетов.
    out: Option<(u32, u64)>,
    points: Vec<Point>,
}

impl World {
    fn new(seed: u64) -> Self {
        Self {
            rng: fastrand::Rng::with_seed(seed),
            machine: Machine::new(Settings::default(), 7),
            now: 0,
            way: Vec::new(),
            faults: true,
            silent: false,
            dead: false,
            boot: 1,
            run: 1,
            packets: 0,
            sealed: None,
            gone: 0,
            out: None,
            points: Vec::new(),
        }
    }

    fn chance(&mut self, percent: u32) -> bool {
        self.faults && self.rng.u32(0..100) < percent
    }
    fn boot_id(&self) -> String {
        format!("boot-{}", self.boot)
    }
    fn unsealed(&self) -> bool {
        self.packets > self.sealed.map_or(0, |(_, upto)| upto).max(self.gone)
    }

    /// Событие — автомату, его действия — в путь: часть вызовов не уложится в тайм-аут, но исполнится потом.
    fn feed(&mut self, event: Event) {
        let actions = self.machine.handle(Duration::from_millis(self.now), event);
        self.check();
        for action in actions {
            if let Action::RemovePoint(point) = &action {
                assert_ne!(self.machine.e_last().map(|(_, p)| p), Some(point), "удаляют E_last");
            }
            assert!(!(self.silent && matches!(action, Action::Release { .. })), "Release без heartbeat");
            let late = self.chance(25);
            if late {
                self.way.push(Item::Event(Event::Failed(action.clone())));
            }
            if !late || self.rng.bool() {
                let answered = !late || self.rng.bool();
                self.way.push(Item::Call { action, answered });
            }
        }
    }

    /// Воркер может умереть в любой момент, поэтому всё, что уже вышло, всегда есть в `E_last`.
    fn check(&self) {
        let Some((boot, upto)) = self.out else { return };
        let last = self.machine.e_last().map(|(_, point)| point);
        let point = self.points.iter().find(|p| Some(&p.id) == last).expect("наружу вышло, а E_last нет");
        assert!(
            point.state == Kept::Ready && point.boot == boot && point.packets >= upto,
            "вышло {upto} пакетов загрузки {boot}, а в E_last {:?} загрузки {} их {}",
            point.id,
            point.boot,
            point.packets
        );
    }

    fn deliver(&mut self, item: Item, seen: &mut Seen) {
        match item {
            Item::Event(event) => self.feed(event),
            Item::Call { action, answered } => {
                if let (false, Some(event)) = (self.dead, self.call(action, seen))
                    && answered
                {
                    self.way.push(Item::Event(event));
                }
            }
            Item::Kept(at) if self.points[at].state == Kept::Keeping => {
                let failed = self.dead || self.chance(20);
                self.points[at].state = if failed { Kept::Failed } else { Kept::Ready };
                let (epoch, point) = (self.points[at].epoch, self.points[at].id.clone());
                let event =
                    if failed { Event::PointFailed { epoch, point } } else { Event::PointReady { epoch, point } };
                self.way.push(Item::Event(event));
            }
            Item::Kept(_) => {}
        }
    }

    /// Исполнитель и агент. Правила агента — guard-guest-host-ctrl.proto.
    fn call(&mut self, action: Action, seen: &mut Seen) -> Option<Event> {
        let boot_id = self.boot_id();
        Some(match action {
            Action::Prepare => Event::Prepared { boot_id },
            Action::Seal { epoch, .. } => {
                if self.points.iter().any(|p| p.epoch == epoch) {
                    seen.late_seals += 1;
                }
                if self.sealed.is_some_and(|(sealed, _)| sealed > epoch) {
                    return Some(Event::Failed(action));
                }
                if self.sealed.is_none_or(|(sealed, _)| sealed < epoch) {
                    self.sealed = Some((epoch, self.packets));
                }
                let held = self.sealed.map_or(0, |(_, upto)| upto).saturating_sub(self.gone) as u32;
                Event::Sealed { epoch, held, boot_id, run: format!("run-{}", self.run) }
            }
            Action::Capture { epoch, .. } => {
                // Поиск по меткам иногда находит и проваленную точку: её ещё не удалили.
                let failed_too = self.rng.bool();
                let found = self.points.iter().position(|p| {
                    p.epoch == epoch && p.state != Kept::Removed && (failed_too || p.state != Kept::Failed)
                });
                let at = found.unwrap_or(self.points.len());
                if found.is_none() {
                    let id = PointId(format!("e{epoch}-{at}"));
                    let (boot, packets) = (self.boot, self.packets);
                    self.points.push(Point { id, epoch, boot, packets, state: Kept::Keeping });
                    self.way.push(Item::Kept(at));
                }
                Event::Captured { epoch, point: self.points[at].id.clone() }
            }
            Action::Status { epoch } => Event::Status { epoch, boot_id },
            Action::Release { epoch, run, .. } => match self.sealed {
                Some((sealed, upto)) if run == format!("run-{}", self.run) && sealed == epoch => {
                    if upto > self.gone {
                        seen.releases += 1;
                        (self.gone, self.out) = (upto, Some((self.boot, upto)));
                        self.check();
                    }
                    Event::Released { epoch }
                }
                _ => {
                    seen.refused += 1;
                    Event::ReleaseRefused { epoch }
                }
            },
            Action::RemovePoint(id) => {
                self.points.iter_mut().filter(|p| p.id == id).for_each(|p| p.state = Kept::Removed);
                return None;
            }
        })
    }

    /// Сбой или событие, которых автомат не вызывал.
    fn happen(&mut self) {
        match self.rng.u32(0..2000) {
            0..1000 => {
                let first = !self.unsealed();
                self.packets += self.rng.u64(1..4);
                if first {
                    self.way.push(Item::Event(Event::Dirty { boot_id: self.boot_id() }));
                }
            }
            1000..1200 => {
                self.silent = true;
                self.feed(Event::HeartbeatLost);
            }
            1200..1600 => {
                self.silent = false;
                self.feed(Event::HeartbeatBack);
            }
            // Агент упал: ядро отбросило очередь, учёт эпох пропал.
            1600..1700 => (self.run, self.sealed, self.gone) = (self.run + 1, None, self.packets),
            1700 => {
                (self.boot, self.run, self.sealed) = (self.boot + 1, self.run + 1, None);
                (self.packets, self.gone) = (0, 0);
            }
            1701..1704 => {
                self.dead = true;
                self.feed(Event::NodeDead);
            }
            _ => {}
        }
    }

    fn tick(&mut self) -> bool {
        let due = self.machine.deadline();
        if let Some(at) = due {
            self.now = self.now.max(at.as_millis() as u64);
            self.feed(Event::Tick);
        }
        due.is_some()
    }

    fn live(&mut self, seen: &mut Seen) {
        for _ in 0..600 {
            self.now += self.rng.u64(0..10);
            match self.rng.u32(0..10) {
                0..3 => self.happen(),
                3 => drop(self.tick()),
                _ if self.way.is_empty() => drop(self.tick()),
                _ => {
                    let at = self.rng.usize(..self.way.len());
                    let again = matches!(self.way[at], Item::Event(_)) && self.chance(12);
                    let item = if again { self.way[at].clone() } else { self.way.swap_remove(at) };
                    self.deliver(item, seen);
                }
            }
        }
        // Сбоев больше нет: всё доставляется, агент повторяет Dirty, пока есть незапечатанное.
        (self.faults, self.silent) = (false, false);
        self.feed(Event::HeartbeatBack);
        for _ in 0..5000 {
            if !self.way.is_empty() {
                let at = self.rng.usize(..self.way.len());
                let item = self.way.swap_remove(at);
                self.deliver(item, seen);
            } else if !self.tick() {
                if self.dead || !self.unsealed() || self.machine.state() == State::Fencing {
                    break;
                }
                self.feed(Event::Dirty { boot_id: self.boot_id() });
            }
        }
        match self.machine.state() {
            State::Fencing => seen.fenced += 1,
            State::Failed => assert!(self.machine.e_last().is_none()),
            state => assert!(!self.dead && self.gone == self.packets, "застрял в {state:?}: {:?}", self.machine),
        }
    }
}

#[test]
fn released_output_is_always_in_the_last_point() {
    let mut seen = Seen::default();
    for seed in 0..5000 {
        let mut world = World::new(seed);
        world.live(&mut seen);
    }
    let Seen { releases, refused, late_seals, fenced } = seen;
    assert!(releases > 20_000 && refused > 500 && late_seals > 100 && fenced > 500, "тест пустой: {seen:?}");
}

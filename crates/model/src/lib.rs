//! Модель протокола Lazarus на Stateright (SPEC §4.5, ADR-0011): перебирает порядок, потери и дубли сообщений, смерть узлов,
//! перезапуски агента, машины и контроллера. Проверяет протокол, а не код и не поведение virtax. Что упрощено и чего в
//! модели нет — docs/modules/model.md.
//!
//! Состояние одно на всех, а не акторы: машина из точки получает копию памяти гостя вместе с учётом агента.

mod ctrl;
mod guest;

use std::sync::atomic::{AtomicUsize, Ordering};

use stateright::{Model, Property};

pub use ctrl::{Ctrl, Kind, Step};
pub use guest::{Guest, REQUESTS};

/// SPEC §4.5, инвариант 1: машина, чей `Promote` принят, знает всё, что видел клиент.
pub const SYNCHRONY: &str = "1. External Synchrony";
/// Инвариант 2: пакеты одного `term` выпускает одна машина.
pub const ONE_WRITER: &str = "2. Single External Writer";
/// Инвариант 3: вне окна `E_last` не меньше любой выпущенной эпохи.
pub const MONOTONE: &str = "3. Монотонность E_last";
/// Не инварианты, а доказательства, что прогон не пустой: до такого состояния он дошёл.
pub const FAILED_OVER: &str = "поднятая машина ответила клиенту";
pub const WINDOW_LOSS: &str = "отказ в окне потерял виденное клиентом";
pub const FELL_BACK: &str = "подъём из предыдущей точки";

/// Поколений за прогон не больше: каждое, кроме первого, — отказ или вторая попытка из той же точки.
const TERMS: usize = 10;

/// Пределы прогона.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Наибольший номер эпохи; пропущенные новым запуском контроллера не в счёт.
    pub epochs: u8,
    /// Запросов клиента, не больше [`REQUESTS`].
    pub requests: u8,
    /// Отказов всех видов вместе.
    pub faults: u8,
    /// Опоздавших вызовов агенту в пути, кроме вызова текущего шага.
    pub calls: usize,
    /// То же для `Capture`: его исполняет кластер.
    pub captures: usize,
}

/// Правила протокола; порча — одно из них выключено.
#[derive(Clone, Copy, Debug)]
pub struct Rules {
    /// Граница эпохи — `Seal`. Нет — хук `before-capture`: номера в нём нет, и снимок делают и без ответа на него.
    pub sealed_by_call: bool,
    /// После готовности точки `boot` сверяют с ответом `Seal` (ADR-0013).
    pub boot_after_ready: bool,
    /// `Release` называет запуск агента, запечатавший эпоху (ADR-0016).
    pub run_in_release: bool,
    /// Точка несёт меткой `boot` из ответа `Seal`, и поднятая машина обязана назвать его же, иначе берут предыдущую готовую
    /// точку (ctrl-restart.md). Это условие и исключает принятую дыру ADR-0013: контроллер перезапустился, а в той же эпохе
    /// машина перезагрузилась до снимка, и воркер умер. Нет — новый запуск верит тому `boot`, что в памяти точки.
    pub boot_on_point: bool,
    /// Окно помнит последнюю запечатанную эпоху: точек, по которым её узнал бы новый запуск, уже нет (ADR-0026).
    pub window_keeps_epoch: bool,
    /// Новый запуск контроллера пропускает один номер: его мог занять вызов прежнего, который ещё в пути (ADR-0026).
    pub skips_epoch: bool,
    /// Пропускает и столько номеров, сколько пустых эпох подряд мог закрыть прежний: точек от них нет (ADR-0026).
    pub skips_empties: bool,
    /// Пустых эпох подряд не больше предела: следующую снимают, даже если держать нечего (ADR-0026).
    pub bounds_empties: bool,
    /// Рестарт посреди failover помнит и вторую готовую точку той же эпохи: точку с решением мог снять опоздавший `Capture`
    /// после перезагрузки (ADR-0026).
    pub twin_of_decision: bool,
    /// Failover начинает новое поколение (ADR-0006).
    pub term_per_failover: bool,
}

impl Rules {
    pub const LAZARUS: Self = Self {
        sealed_by_call: true,
        boot_after_ready: true,
        run_in_release: true,
        boot_on_point: true,
        window_keeps_epoch: true,
        skips_epoch: true,
        skips_empties: true,
        bounds_empties: true,
        twin_of_decision: true,
        term_per_failover: true,
    };

    /// Правила самого агента целы: по ним и видно, какие вызовы он уже не исполнит.
    fn strict(&self) -> bool {
        self.sealed_by_call && self.run_in_release
    }
}

pub struct Protocol {
    pub limits: Limits,
    pub rules: Rules,
    in_window: AtomicUsize,
}

impl Protocol {
    pub fn new(limits: Limits, rules: Rules) -> Self {
        assert!(usize::from(limits.requests) <= REQUESTS, "запросов не больше {REQUESTS}");
        Self { limits, rules, in_window: AtomicUsize::new(0) }
    }

    /// Состояний, где отказ пришёлся на окно: инварианты 1 и 3 в них не обещаны.
    pub fn in_window(&self) -> usize {
        self.in_window.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Machine {
    /// Номер создания: по нему, а не по поколению, судят, кто выпустил пакет.
    pub id: u8,
    /// Поколение, в котором её подняли. Что машина в нём одна, проверяет инвариант 2.
    pub term: u8,
    pub alive: bool,
    /// Доходит ли до неё связь. Отрезанную кластер может счесть мёртвой, а вызов до неё ещё дойдёт — с опозданием.
    pub linked: bool,
    /// `Promote` принят, и с тех пор машина не перезагружалась.
    pub promoted: bool,
    pub guest: Guest,
}

/// Машина, номер эпохи и которая это точка эпохи; [`NONE`] — точки нет.
pub type Key = (u8, u8, u8);
pub const NONE: Key = (0, 0, 0);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stage {
    /// Снимок сделан, машина работает дальше.
    Taken,
    Ready,
}

/// Метки, по которым контроллер узнаёт свою точку: их несёт сам `Capture`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Mark {
    pub term: u8,
    pub epoch: u8,
    /// `boot` из ответа `Seal`.
    pub boot: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Point {
    pub key: Key,
    pub stage: Stage,
    /// Из [`Mark`].
    pub boot: u8,
    /// Метка решения о failover: его поколение; 0 — решения нет.
    pub decided: u8,
    /// Снимок машины целиком.
    pub guest: Guest,
}

impl Point {
    fn is_of(&self, term: u8, epoch: u8) -> bool {
        (self.key.0, self.key.1) == (term, epoch)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Call {
    Seal { term: u8, epoch: u8 },
    Release { term: u8, epoch: u8, run: u8 },
    Promote { term: u8, epoch: u8 },
    Status,
}

/// Ответ на вызов текущего шага: на вызовы прошлых шагов контроллер не смотрит.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Sealed {
        held: bool,
        boot: u8,
        run: u8,
    },
    /// Выпущено или отказ: контроллер в обоих случаях идёт дальше.
    Released,
    /// Отказ `Promote` и следующий за ним `Status` слиты: `false` — у машины другой `boot`.
    Promoted(bool),
    Status {
        boot: u8,
        sealed: u8,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct World {
    /// Наибольший ответ, который видел клиент.
    pub seen: u8,
    /// Последняя — нынешняя, до неё отрезанные старые.
    pub machines: Vec<Machine>,
    /// Сколько машин создано.
    pub created: u8,
    pub points: Vec<Point>,
    pub ctrl: Ctrl,
    /// Вызовы прошлых шагов. Потерянный — тот, что не дойдёт никогда, дубль — дошедший ещё раз.
    pub late: Vec<(u8, Call)>,
    /// `Capture` прошлых шагов. Дошедший снимает точку, и его больше нет: повтор контроллера — уже другой вызов.
    pub captures: Vec<Mark>,
    pub faults: u8,
    /// Сколько выдано новых `boot` и `run`.
    pub fresh: u8,
    /// Сколько номеров эпох пропустили новые запуски контроллера.
    pub skipped: u8,
    /// Наибольшая выпущенная эпоха и машина, выпускавшая пакеты каждого `term`.
    pub released: u8,
    pub writers: [u8; TERMS],
    pub two_writers: bool,
    /// Поднимали не из последней готовой точки, а из предыдущей.
    pub fell_back: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Приложение исполнило запрос, и ответ в очереди: запрос новый или повторённый TCP, если память машины его не помнит.
    Reply(usize),
    Retransmit(usize),
    /// Вызов текущего шага исполнен агентом, в первый раз или повтором; `heard: false` — ответ потерян.
    Execute {
        call: Call,
        heard: bool,
    },
    /// Исполнен опоздавший вызов.
    ExecuteLate(usize),
    /// Агент сообщил о пакете: контроллер начинает эпоху, порой пустую.
    Dirty,
    /// Старая машина убрана, новая создана из `E_last`.
    Raise,
    OpenWindow(Kind),
    /// Узел признан мёртвым.
    Bury,
    /// Кластер исполнил `Capture`: текущего шага или опоздавший. `hook` — перед снимком сработал хук; граница от него —
    /// только в прогоне с порчей.
    Capture {
        late: Option<usize>,
        hook: bool,
    },
    PointReady(usize),
    PointFails(usize),
    AgentRestarts(usize),
    Reboots(usize),
    WorkerDies(usize),
    WorkerCutOff(usize),
    /// Две готовые точки последней эпохи кластер может назвать в любом порядке.
    CtrlRestarts {
        swap: Option<(usize, usize)>,
    },
}

impl World {
    fn current(&self) -> Option<usize> {
        self.machines.iter().rposition(|machine| machine.term == self.ctrl.term)
    }

    fn emit(&mut self, machine: usize, term: u8, out: guest::Output) {
        if out.value == 0 {
            return;
        }
        self.seen = self.seen.max(out.value);
        self.released = self.released.max(out.epoch);
        let (id, writer) = (self.machines[machine].id, &mut self.writers[usize::from(term)]);
        self.two_writers |= *writer != 0 && *writer != id;
        *writer = id;
    }

    /// Вызов исполнен. `None` — отказ: контроллер повторит.
    fn execute(&mut self, rules: &Rules, at: usize, call: Call) -> Option<Answer> {
        let guest = &mut self.machines[at].guest;
        match call {
            Call::Seal { term, epoch } => {
                let held = if rules.sealed_by_call {
                    guest.seal(term, epoch).then(|| guest.holds_sealed())?
                } else {
                    guest.term = term;
                    guest.holds()
                };
                Some(Answer::Sealed { held, boot: guest.boot, run: guest.run })
            }
            Call::Release { term, epoch, run } => {
                let out = guest.release(term, epoch, rules.run_in_release.then_some(run));
                self.emit(at, term, out);
                Some(Answer::Released)
            }
            Call::Promote { term, epoch } => {
                let out = guest.promote(term, epoch);
                let accepted = out.is_some() || guest.boot == self.ctrl.boot;
                if accepted && self.current() == Some(at) && self.ctrl.step == Step::Promote {
                    self.machines[at].promoted = true;
                    // Отказ пришёлся на окно: гарантии не было, счёт виденного и выпущенного — с этой точки.
                    let from = self.points.iter().find(|point| point.key == self.ctrl.last);
                    if let Some(from) = from.filter(|_| self.ctrl.window.is_some()) {
                        (self.seen, self.released) = (self.seen.min(from.guest.count), from.key.1);
                    }
                }
                self.emit(at, term, out.unwrap_or_default());
                Some(Answer::Promoted(accepted))
            }
            Call::Status => Some(Answer::Status { boot: guest.boot, sealed: guest.sealed }),
        }
    }

    /// Кластер снимает машину. Точек одной эпохи бывает две: по вызову и по его повтору.
    fn snapshot(&mut self, rules: &Rules, mark: Mark, hook: bool) -> Option<()> {
        let machine = self.machines.iter_mut().rfind(|machine| machine.term == mark.term && machine.alive)?;
        if hook {
            machine.guest.close(machine.guest.sealed + 1);
        }
        let guest = machine.guest;
        let boot = if rules.boot_on_point { mark.boot } else { guest.boot };
        let twins = self.points.iter().filter(|point| point.is_of(mark.term, mark.epoch)).map(|point| point.key.2);
        let key = (mark.term, mark.epoch, twins.max().map_or(0, |twin| twin + 1));
        self.points.push(Point { key, stage: Stage::Taken, boot, decided: 0, guest });
        self.points.sort_by_key(|point| point.key);
        Some(())
    }

    /// Убирает то, что уже ничего не изменит, когда бы ни дошло: состояний меньше, исходы те же. Сверх пределов теряются
    /// самые старые вызовы.
    fn forget(&mut self, model: &Protocol) {
        let (faults, term) = (model.limits.faults - self.faults, self.ctrl.term);
        self.late.retain(|(to, call)| {
            let to = self.machines.iter().find(|machine| machine.id == *to && machine.alive);
            to.is_some_and(|to| !model.rules.strict() || !to.guest.ignores(*call, faults > 0))
        });
        self.late.drain(..self.late.len().saturating_sub(model.limits.calls));
        // Машина, которую уже решено менять, без вызова в пути ничего не выпустит.
        self.machines.retain(|machine| machine.term == term || self.late.iter().any(|(to, _)| *to == machine.id));

        let Ctrl { step, epoch: now, base, last, .. } = self.ctrl;
        let current = self.current().map(|at| &self.machines[at]).filter(|machine| machine.alive);
        // Нынешний запуск этой эпохи ещё ждёт.
        let awaited = |epoch: u8| epoch > now || epoch == now && matches!(step, Step::Seal | Step::Capture);
        // Остальное прочтёт только новый запуск, и важно оно, только если машину потеряют: на это нужны отказы.
        let safe = current.is_some_and(|machine| machine.promoted && machine.guest.boot == self.ctrl.boot);
        let reread = faults > u8::from(safe);
        let needed = |epoch: u8| step != Step::Failed && (awaited(epoch) || reread && epoch >= last.1);
        // Точка снята после перезагрузки: понадобятся те, что старше.
        let unsound = self.points.iter().any(|point| point.key == last && point.boot != point.guest.boot);
        self.points.retain(|point| {
            let used = point.key == last || point.key == base || step == Step::Confirm(point.key);
            let older = unsound && point.key < last;
            used || older || needed(point.key.1)
        });
        self.captures.retain(|mark| current.is_some_and(|machine| machine.term == mark.term) && needed(mark.epoch));
        self.captures.drain(..self.captures.len().saturating_sub(model.limits.captures));
    }

    /// Состояние, в котором машину потеряли в окне, а новой ещё нет.
    fn lost_in_window(&self) -> bool {
        self.ctrl.window.is_some() && matches!(self.ctrl.step, Step::Raise | Step::Greet | Step::Promote | Step::Failed)
    }

    fn knows_seen(&self) -> bool {
        self.current().is_none_or(|at| !self.machines[at].promoted || self.machines[at].guest.count >= self.seen)
    }
}

impl Model for Protocol {
    type State = World;
    type Action = Action;

    fn init_states(&self) -> Vec<World> {
        // Первая машина под защитой: базовой точки ещё нет.
        let machine = Machine { id: 1, term: 1, alive: true, linked: true, promoted: true, guest: Guest::default() };
        vec![World {
            seen: 0,
            machines: vec![machine],
            created: 1,
            points: Vec::new(),
            ctrl: Ctrl::arming(),
            late: Vec::new(),
            captures: Vec::new(),
            faults: 0,
            fresh: 0,
            skipped: 0,
            released: 0,
            writers: [0; TERMS],
            two_writers: false,
            fell_back: false,
        }]
    }

    fn actions(&self, world: &World, actions: &mut Vec<Action>) {
        actions.extend([Action::Dirty, Action::Raise]);
        if let Some(call) = world.ctrl.call() {
            actions.push(Action::Execute { call, heard: true });
            actions.extend((call != Call::Status).then_some(Action::Execute { call, heard: false }));
        }
        let now = (world.ctrl.step == Step::Capture).then_some(None);
        for late in now.into_iter().chain((0..world.captures.len()).map(Some)) {
            actions.push(Action::Capture { late, hook: false });
            actions.extend((!self.rules.sealed_by_call).then_some(Action::Capture { late, hook: true }));
        }
        actions.extend((0..world.late.len()).map(Action::ExecuteLate));
        if world.ctrl.step == Step::Idle {
            actions.extend([Kind::Generation, Kind::Full].map(Action::OpenWindow));
        }
        actions.push(Action::Bury);
        let faults = world.faults < self.limits.faults;
        for (at, machine) in world.machines.iter().enumerate().filter(|(_, machine)| machine.alive) {
            actions.extend([Action::Reply(at), Action::Retransmit(at)]);
            if faults {
                actions.extend([Action::AgentRestarts(at), Action::Reboots(at), Action::WorkerDies(at)]);
                actions.extend(machine.linked.then_some(Action::WorkerCutOff(at)));
            }
        }
        for (at, point) in world.points.iter().enumerate() {
            if point.stage == Stage::Taken {
                actions.push(Action::PointReady(at));
                actions.extend(faults.then_some(Action::PointFails(at)));
            }
        }
        if faults {
            actions.push(Action::CtrlRestarts { swap: None });
            actions.extend(world.twins().map(|twins| Action::CtrlRestarts { swap: Some(twins) }));
        }
    }

    fn next_state(&self, last: &World, action: Action) -> Option<World> {
        let mut world = last.clone();
        let current = world.current();
        match action {
            Action::Reply(at) => {
                let guest = &mut world.machines[at].guest;
                if guest.count >= self.limits.requests {
                    return None;
                }
                guest.handle_request();
            }
            Action::Retransmit(at) => {
                if !world.machines[at].guest.retransmit(world.seen) {
                    return None;
                }
            }
            Action::Execute { call, heard } => {
                let at = current.filter(|&at| world.machines[at].alive)?;
                let answer = world.execute(&self.rules, at, call)?;
                if heard {
                    world.hear(self, answer);
                }
            }
            Action::ExecuteLate(which) => {
                let (to, call) = world.late[which];
                let at = world.machines.iter().position(|machine| machine.id == to && machine.alive)?;
                world.execute(&self.rules, at, call);
            }
            Action::Dirty => world.dirty(self)?,
            Action::Raise => world.raise()?,
            Action::OpenWindow(kind) => world.open_window(self, kind)?,
            Action::Bury => {
                let lost = current.is_some_and(|at| !world.machines[at].alive);
                if !lost || matches!(world.ctrl.step, Step::Raise | Step::Failed) {
                    return None;
                }
                world.lose(self);
            }
            Action::Capture { late: None, hook } => {
                // Повтор: точка с такими метками уже есть, и вторую не снимают.
                let mark = world.ctrl.mark();
                let own = world.points.iter().filter(|point| point.is_of(mark.term, mark.epoch));
                match own.max_by_key(|point| point.stage == Stage::Ready) {
                    Some(point) if point.stage == Stage::Ready => world.point_ready(self, point.key),
                    Some(_) => return None,
                    None => world.snapshot(&self.rules, mark, hook)?,
                }
            }
            Action::Capture { late: Some(which), hook } => {
                let mark = world.captures.remove(which);
                world.snapshot(&self.rules, mark, hook)?;
            }
            Action::PointReady(at) => {
                world.points[at].stage = Stage::Ready;
                world.point_ready(self, world.points[at].key);
            }
            Action::PointFails(at) => {
                // Проваленную точку удаляют; ту, которую ждали, снимают ещё раз, и эпоху заново не запечатывают.
                world.faults += 1;
                world.points.remove(at);
            }
            Action::AgentRestarts(at) => {
                (world.faults, world.fresh) = (world.faults + 1, world.fresh + 1);
                world.machines[at].guest.restart_agent(world.fresh);
            }
            Action::Reboots(at) => {
                (world.faults, world.fresh) = (world.faults + 1, world.fresh + 1);
                world.machines[at].guest = Guest::booted(world.fresh);
                world.machines[at].promoted = false;
            }
            Action::WorkerDies(at) => {
                world.faults += 1;
                let Machine { id, term, .. } = world.machines[at];
                world.machines[at] =
                    Machine { id, term, alive: false, linked: false, promoted: false, guest: Guest::default() };
            }
            Action::WorkerCutOff(at) => {
                world.faults += 1;
                world.machines[at].linked = false;
                if current == Some(at) && !matches!(world.ctrl.step, Step::Raise | Step::Failed) {
                    world.lose(self);
                }
            }
            Action::CtrlRestarts { swap } => {
                world.faults += 1;
                world.restart(self, swap)?;
            }
        }
        world.forget(self);
        Some(world)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always(SYNCHRONY, |model: &Self, world: &World| {
                model.in_window.fetch_add(usize::from(world.lost_in_window()), Ordering::Relaxed);
                world.knows_seen()
            }),
            Property::always(ONE_WRITER, |_, world: &World| !world.two_writers),
            Property::always(MONOTONE, |_, world: &World| {
                world.ctrl.window.is_some() || world.ctrl.last.1 >= world.released
            }),
            Property::sometimes(FAILED_OVER, |_, world: &World| {
                world
                    .current()
                    .is_some_and(|at| world.machines[at].id > 1 && world.writers[usize::from(world.ctrl.term)] != 0)
            }),
            Property::sometimes(WINDOW_LOSS, |_, world: &World| {
                let raised = world.current().map(|at| &world.machines[at]);
                world.lost_in_window() && raised.is_some_and(|raised| raised.guest.count < world.seen)
            }),
            Property::sometimes(FELL_BACK, |_, world: &World| world.fell_back && world.ctrl.step == Step::Promote),
        ]
    }
}

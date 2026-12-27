//! Контроллер: шаги эпохи, окна и failover и чтение меток после своего перезапуска.

use crate::{Answer, Call, Key, Machine, Mark, NONE, Point, Protocol, Rules, Stage, World};

/// Столько пустых эпох подряд контроллер закрывает без точки, следующую снимает всегда (ADR-0026). В коде их больше: модели
/// хватает одной, чтобы номер в пути не был соседом последнего известного.
const EMPTY: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Отказ откатывает к базовой точке.
    Generation,
    /// Базовой точки нет.
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    /// После перезапуска: та ли машина и какие номера эпох заняты.
    Prepare,
    Idle,
    Seal,
    /// Зовём `Capture` и ждём готовности точки.
    Capture,
    /// Эта точка готова: тот ли `boot`.
    Confirm(Key),
    Release,
    /// Окно решено, но, пока машина не ответит, точки целы.
    Probe(Kind),
    /// Решение о failover записано на `E_last`, старая машина ещё есть.
    Raise,
    /// Новая машина есть: тот ли у неё `boot`.
    Greet,
    Promote,
    /// Поднимать не из чего.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Ctrl {
    pub step: Step,
    pub term: u8,
    /// Номер последней начатой эпохи.
    pub epoch: u8,
    /// `boot`, который защищаем, и `run` из ответа `Seal`.
    pub boot: u8,
    pub run: u8,
    /// Сколько последних эпох подряд были пустыми: номер занят, а точки нет.
    pub empty: u8,
    pub base: Key,
    /// `E_last`.
    pub last: Key,
    /// Открытое окно без гарантии: с удаления точек, а не с решения. Записано меткой, перезапуск его помнит.
    pub window: Option<Kind>,
    /// Последняя запечатанная эпоха на миг открытия окна. Записана вместе с меткой окна (ADR-0026).
    pub window_epoch: u8,
    /// Точки прежнего запуска ещё не проверены: можно отступить к предыдущей.
    pub doubts: bool,
    /// Чужой `boot`, который назвала прошлая поднятая машина.
    pub wrong: u8,
}

impl Ctrl {
    pub(crate) fn arming() -> Self {
        Self {
            step: Step::Seal,
            term: 1,
            epoch: 1,
            boot: 0,
            run: 0,
            empty: 0,
            base: NONE,
            last: NONE,
            window: None,
            window_epoch: 0,
            doubts: false,
            wrong: 0,
        }
    }

    /// Вызов текущего шага: его контроллер шлёт и повторяет, пока не услышит ответ.
    pub(crate) fn call(&self) -> Option<Call> {
        let (term, epoch) = (self.term, self.epoch);
        match self.step {
            Step::Seal => Some(Call::Seal { term, epoch }),
            Step::Release => Some(Call::Release { term, epoch, run: self.run }),
            Step::Promote => Some(Call::Promote { term, epoch: self.last.1 }),
            Step::Prepare | Step::Confirm(_) | Step::Probe(_) | Step::Greet => Some(Call::Status),
            Step::Idle | Step::Capture | Step::Raise | Step::Failed => None,
        }
    }

    /// Метки точки, которую ждёт шаг `Capture`.
    pub(crate) fn mark(&self) -> Mark {
        Mark { term: self.term, epoch: self.epoch, boot: self.boot }
    }
}

impl World {
    /// Следующий шаг. Копия прежнего вызова остаётся в пути.
    fn go(&mut self, step: Step) {
        let to = self.current().map(|at| self.machines[at].id);
        let late = to.zip(self.ctrl.call().filter(|call| *call != Call::Status));
        self.late.extend(late.filter(|late| !self.late.contains(late)));
        if self.ctrl.step == Step::Capture {
            self.captures.push(self.ctrl.mark());
        }
        self.ctrl.step = step;
    }

    fn epochs_left(&self, model: &Protocol) -> bool {
        self.ctrl.epoch < model.limits.epochs + self.skipped
    }

    /// Новая эпоха; номера кончились — прогон дальше эпох не начинает.
    fn next_epoch(&mut self, model: &Protocol) {
        if !self.epochs_left(model) {
            return self.go(Step::Idle);
        }
        self.go(Step::Seal);
        self.ctrl.epoch += 1;
    }

    pub(crate) fn hear(&mut self, model: &Protocol, answer: Answer) {
        let own = self.ctrl.boot;
        match (self.ctrl.step, answer) {
            // Другой `boot` где угодно — машина перезагрузилась (ADR-0013).
            (Step::Seal, Answer::Sealed { boot, .. })
            | (Step::Prepare | Step::Confirm(_) | Step::Probe(_), Answer::Status { boot, .. })
                if boot != own =>
            {
                self.lose(model);
            }
            (Step::Seal, Answer::Sealed { held, run, .. }) => {
                self.ctrl.run = run;
                let full = self.ctrl.empty >= EMPTY && model.rules.bounds_empties;
                let needed = held || full || self.ctrl.base == NONE || self.ctrl.window.is_some();
                self.ctrl.empty = if needed { 0 } else { self.ctrl.empty + 1 };
                self.go(if needed { Step::Capture } else { Step::Idle });
            }
            (Step::Prepare, Answer::Status { sealed, .. }) => {
                self.ctrl.epoch = self.known(sealed);
                self.skip(model);
                self.ctrl.doubts = false;
                self.next_epoch(model);
            }
            (Step::Confirm(point), Answer::Status { .. }) => self.confirm(point),
            (Step::Release, Answer::Released) => {
                self.go(Step::Idle);
                self.ctrl.run = 0;
            }
            (Step::Probe(kind), Answer::Status { .. }) => {
                let base = if kind == Kind::Full { NONE } else { self.ctrl.base };
                self.ctrl.window_epoch = if model.rules.window_keeps_epoch { self.ctrl.epoch } else { 0 };
                self.points.retain(|point| point.key == base);
                (self.ctrl.window, self.ctrl.base, self.ctrl.last) = (Some(kind), base, base);
                self.next_epoch(model);
            }
            (Step::Greet, Answer::Status { boot, .. }) if boot != own => self.doubt(model, boot),
            (Step::Greet, Answer::Status { sealed, .. }) => {
                self.ctrl.epoch = self.known(sealed);
                self.skip(model);
                self.go(Step::Promote);
            }
            (Step::Promote, Answer::Promoted(false)) => self.lose(model),
            (Step::Promote, Answer::Promoted(true)) => {
                // Своей базовой точки ещё нет, `E_last` прежняя: новый отказ снова поднимет из неё.
                (self.ctrl.base, self.ctrl.window, self.ctrl.doubts, self.ctrl.wrong) = (NONE, None, false, 0);
                self.next_epoch(model);
            }
            _ => unreachable!("ответ не на вызов шага: {:?} {answer:?}", self.ctrl.step),
        }
    }

    /// Последний известный номер: его запечатал агент, под ним снимали точку, или его помнит окно (ADR-0016).
    fn known(&self, sealed: u8) -> u8 {
        let own = self.points.iter().filter(|point| point.key.0 == self.ctrl.term).map(|point| point.key.1);
        own.chain([self.ctrl.epoch, self.ctrl.last.1, self.ctrl.window_epoch]).fold(sealed, u8::max)
    }

    /// Новый запуск пропускает номера, которые прежний мог занять без следа: пустые эпохи и одну в пути (ADR-0026).
    fn skip(&mut self, model: &Protocol) {
        self.ctrl.epoch += if self.ctrl.doubts { Self::unseen(model) } else { 0 };
    }

    fn unseen(model: &Protocol) -> u8 {
        let Rules { skips_epoch, skips_empties, .. } = model.rules;
        u8::from(skips_epoch) + if skips_empties { EMPTY } else { 0 }
    }

    /// Пакет, о котором сообщил агент, мог уйти ещё в прошлую эпоху: тогда новая пуста, и отказа для этого не нужно.
    pub(crate) fn dirty(&mut self, model: &Protocol) -> Option<()> {
        let now = self.current().map(|at| &self.machines[at]).filter(|now| now.alive);
        let due = now.is_some() && self.ctrl.step == Step::Idle && self.epochs_left(model);
        due.then(|| self.next_epoch(model))
    }

    /// Контроллер ждёт любую точку своей эпохи: свою он узнаёт по меткам.
    pub(crate) fn point_ready(&mut self, model: &Protocol, point: Key) {
        if self.ctrl.step == Step::Capture && (point.0, point.1) == (self.ctrl.term, self.ctrl.epoch) {
            if model.rules.boot_after_ready { self.go(Step::Confirm(point)) } else { self.confirm(point) }
        }
    }

    /// Новая машина из `E_last`; `Stop` и `Remove` до отрезанной старой не дошли, и она живёт дальше.
    pub(crate) fn raise(&mut self) -> Option<()> {
        let from = self.points.iter().find(|point| point.key == self.ctrl.last && self.ctrl.step == Step::Raise)?;
        self.created += 1;
        let (id, term, guest) = (self.created, self.ctrl.term, from.guest);
        let new = Machine { id, term, alive: true, linked: true, promoted: false, guest };
        self.machines.retain(|machine| machine.alive && !machine.linked);
        self.machines.iter_mut().for_each(|machine| machine.promoted = false);
        self.machines.push(new);
        self.go(Step::Greet);
        Some(())
    }

    pub(crate) fn open_window(&mut self, model: &Protocol, kind: Kind) -> Option<()> {
        // Окну нужна ещё одна эпоха: её точка окно и закроет.
        let ready = self.ctrl.base != NONE && self.ctrl.window.is_none() && self.epochs_left(model);
        ready.then(|| self.go(Step::Probe(kind)))
    }

    /// Точка готова, и машина та же: она `E_last`, а первая без базовой — базовая. Окно она закрывает. Точки старше неё
    /// больше не нужны.
    fn confirm(&mut self, new: Key) {
        if self.ctrl.window.take().is_some() || self.ctrl.base == NONE {
            (self.ctrl.base, self.ctrl.window_epoch) = (new, 0);
        }
        self.ctrl.last = new;
        let base = self.ctrl.base;
        self.points.retain(|point| point.key == base || point.key.1 >= new.1);
        self.go(Step::Release);
    }

    /// Поднятая машина назвала чужой `boot`. Дважды один и тот же — он в памяти точки: её сняли после перезагрузки, и
    /// годится только предыдущая. Нет её — попытки кончатся ничем.
    fn doubt(&mut self, model: &Protocol, boot: u8) {
        if self.ctrl.wrong == boot {
            let older = self.points.iter().filter(|point| point.stage == Stage::Ready && point.key < self.ctrl.last);
            let Some(point) = older.max_by_key(|point| point.key).filter(|_| self.ctrl.doubts) else {
                return self.go(Step::Failed);
            };
            (self.ctrl.last, self.ctrl.boot, self.fell_back) = (point.key, point.boot, true);
        }
        self.ctrl.wrong = boot;
        self.lose(model);
    }

    /// Памяти машины больше нет: новое поколение из `E_last` (ADR-0006).
    pub(crate) fn lose(&mut self, model: &Protocol) {
        if self.ctrl.last == NONE {
            return self.go(Step::Failed);
        }
        self.go(Step::Raise);
        self.ctrl.term += u8::from(model.rules.term_per_failover);
        (self.ctrl.epoch, self.ctrl.window_epoch, self.ctrl.empty) = (self.ctrl.last.1, 0, 0);
        let (last, term) = (self.ctrl.last, self.ctrl.term);
        // Точка новее, ставшая готовой позже решения, не используется.
        self.points.retain(|point| point.key == last || point.stage == Stage::Ready && point.key < last);
        self.points.iter_mut().filter(|point| point.key == last).for_each(|point| point.decided = term);
    }

    /// Две последние готовые точки, если они одной эпохи: в каком порядке их назовёт кластер, неизвестно. Точку с решением
    /// называет само решение.
    pub(crate) fn twins(&self) -> Option<(usize, usize)> {
        let mut ready = (0..self.points.len()).rev().filter(|&at| self.points[at].stage == Stage::Ready);
        let (last, other) = (ready.next()?, ready.next()?);
        let epoch = |at: usize| (self.points[at].key.0, self.points[at].key.1);
        let decided = self.points[last].decided > 0 || self.points[other].decided > 0;
        (epoch(last) == epoch(other) && !decided).then_some((other, last))
    }

    /// Память контроллера пропала: состояние — из меток точек и машин (ctrl-restart.md). `swap` — две готовые точки
    /// последней эпохи кластер назвал в обратном порядке.
    pub(crate) fn restart(&mut self, model: &Protocol, swap: Option<(usize, usize)>) -> Option<()> {
        if self.ctrl.step == Step::Failed {
            return None;
        }
        self.go(Step::Prepare);
        if let Some((one, other)) = swap {
            let keys = (self.points[one].key, self.points[other].key);
            (self.points[other].key, self.points[one].key) = keys;
            self.points.swap(one, other);
        }
        self.skipped += Self::unseen(model);
        let ready = |point: &&Point| point.stage == Stage::Ready;
        let decision = self.points.iter().filter(|point| point.decided > 0).max_by_key(|point| point.decided).cloned();
        let midway = decision.filter(|made| !self.points.iter().filter(ready).any(|point| point.key.0 == made.decided));
        let machine = self.machines.last().map_or(0, |machine| machine.term);
        let mut ctrl = Ctrl {
            step: Step::Prepare,
            epoch: 0,
            run: 0,
            empty: 0,
            base: NONE,
            doubts: true,
            wrong: 0,
            ..self.ctrl.clone()
        };
        if let Some(made) = midway {
            // Решение есть, а своей готовой точки у новой машины нет: failover идёт дальше тем же поколением. Отступить от
            // точки с решением можно к её двойнику, потом к прошлым эпохам (ADR-0026).
            let twin = |point: &Point| model.rules.twin_of_decision && point.key.1 == made.key.1;
            self.points.retain(|point| point.key == made.key || point.key.1 < made.key.1 || twin(point));
            (ctrl.term, ctrl.last, ctrl.boot) = (made.decided, made.key, made.boot);
            ctrl.step = if machine == made.decided { Step::Greet } else { Step::Raise };
        } else {
            // Последняя готовая точка; подтвердил ли её прошлый запуск, неизвестно.
            ctrl.term = machine;
            let newest = self.points.iter().rfind(ready);
            ctrl.last = newest.map_or(NONE, |point| point.key);
            ctrl.boot = newest.map_or(ctrl.boot, |point| point.boot);
            ctrl.base = if ctrl.window == Some(Kind::Generation) { ctrl.last } else { NONE };
        }
        self.ctrl = ctrl;
        self.ctrl.epoch = self.known(0);
        Some(())
    }
}

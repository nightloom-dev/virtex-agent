//! Контроллер: шаги эпохи, окна и failover и чтение меток после своего перезапуска.

use crate::{Answer, Call, Guest, Key, Machine, NONE, Point, Protocol, Stage, World};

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
    /// `Capture` принят, ждём готовности точки.
    Capture,
    /// Точка готова: тот ли `boot`.
    Confirm,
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
    pub base: Key,
    /// `E_last`.
    pub last: Key,
    /// Открытое окно без гарантии: с удаления точек, а не с решения. Записано меткой, перезапуск его помнит.
    pub window: Option<Kind>,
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
            base: NONE,
            last: NONE,
            window: None,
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
            Step::Prepare | Step::Confirm | Step::Probe(_) | Step::Greet => Some(Call::Status),
            Step::Idle | Step::Capture | Step::Raise | Step::Failed => None,
        }
    }
}

impl World {
    /// Следующий шаг. Копия прежнего вызова остаётся в пути; сверх предела теряется самая старая.
    fn go(&mut self, model: &Protocol, step: Step) {
        if let Some(call) = self.ctrl.call().filter(|call| *call != Call::Status) {
            let late = (self.ctrl.term, call);
            if !self.late.contains(&late) {
                self.late.push(late);
            }
        }
        self.late.drain(..self.late.len().saturating_sub(model.limits.calls));
        self.ctrl.step = step;
    }

    /// Новая эпоха; номера кончились — прогон дальше эпох не начинает.
    fn next_epoch(&mut self, model: &Protocol) {
        if self.ctrl.epoch >= model.limits.epochs {
            return self.go(model, Step::Idle);
        }
        self.go(model, Step::Seal);
        self.ctrl.epoch += 1;
    }

    pub(crate) fn hear(&mut self, model: &Protocol, answer: Answer) {
        let own = self.ctrl.boot;
        match (self.ctrl.step, answer) {
            // Другой `boot` где угодно — машина перезагрузилась (ADR-0013).
            (Step::Seal, Answer::Sealed { boot, .. })
            | (Step::Prepare | Step::Confirm | Step::Probe(_), Answer::Status { boot, .. })
                if boot != own =>
            {
                self.lose(model);
            }
            (Step::Seal, Answer::Sealed { held, run, .. }) => {
                self.ctrl.run = run;
                let needed = held || self.ctrl.base == NONE || self.ctrl.window.is_some();
                self.go(model, if needed { Step::Capture } else { Step::Idle });
                if needed {
                    self.capture();
                }
            }
            (Step::Prepare, Answer::Status { sealed, .. }) => {
                (self.ctrl.doubts, self.ctrl.epoch) = (false, self.taken(sealed));
                self.next_epoch(model);
            }
            (Step::Confirm, Answer::Status { .. }) => self.confirm(model),
            (Step::Release, Answer::Released) => {
                // Прошлую точку удаляют, только когда новая подтверждена и её вывод выпущен.
                let (base, last) = (self.ctrl.base, self.ctrl.last);
                self.points.retain(|point| point.key == base || point.key == last);
                self.go(model, Step::Idle);
                self.ctrl.run = 0;
            }
            (Step::Probe(kind), Answer::Status { .. }) => {
                let base = if kind == Kind::Full { NONE } else { self.ctrl.base };
                self.points.retain(|point| point.key == base);
                (self.ctrl.window, self.ctrl.base, self.ctrl.last) = (Some(kind), base, base);
                self.next_epoch(model);
            }
            (Step::Greet, Answer::Status { boot, .. }) if boot != own => self.doubt(model, boot),
            (Step::Greet, Answer::Status { sealed, .. }) => {
                self.ctrl.epoch = self.taken(sealed).max(self.ctrl.last.1);
                self.go(model, Step::Promote);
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

    /// Последний занятый номер: для него уже звали `Capture` или его запечатал агент (ADR-0016).
    fn taken(&self, sealed: u8) -> u8 {
        let own = self.points.iter().filter(|point| point.key.0 == self.ctrl.term);
        own.map(|point| point.key.1).fold(sealed, u8::max)
    }

    pub(crate) fn dirty(&mut self, model: &Protocol) -> Option<()> {
        let now = self.current().map(|at| &self.machines[at]).filter(|now| now.alive && now.guest.holds());
        let due = now.is_some() && self.ctrl.step == Step::Idle && self.ctrl.epoch < model.limits.epochs;
        due.then(|| self.next_epoch(model))
    }

    fn capture(&mut self) {
        let (key, boot) = ((self.ctrl.term, self.ctrl.epoch), self.ctrl.boot);
        self.points.push(Point { key, stage: Stage::Asked, boot, decided: 0, guest: Guest::default() });
    }

    pub(crate) fn point_ready(&mut self, model: &Protocol, at: usize) {
        if self.ctrl.step != Step::Capture || self.points[at].key != (self.ctrl.term, self.ctrl.epoch) {
            return;
        }
        if model.rules.boot_after_ready { self.go(model, Step::Confirm) } else { self.confirm(model) }
    }

    /// Проваленную точку удаляют; ту, которую ждали, снимают ещё раз, и эпоху заново не запечатывают.
    pub(crate) fn point_failed(&mut self, at: usize) {
        let failed = self.points.remove(at);
        if self.ctrl.step == Step::Capture && failed.key == (self.ctrl.term, self.ctrl.epoch) {
            self.capture();
        }
    }

    /// Новая машина из `E_last`; `Stop` и `Remove` до отрезанной старой не дошли, и она живёт дальше.
    pub(crate) fn raise(&mut self, model: &Protocol) -> Option<()> {
        let from = self.points.iter().find(|point| point.key == self.ctrl.last && self.ctrl.step == Step::Raise)?;
        let new = Machine { id: self.ctrl.term, alive: true, linked: true, promoted: false, guest: from.guest };
        self.machines.retain(|machine| machine.alive && !machine.linked);
        self.machines.iter_mut().for_each(|machine| machine.promoted = false);
        self.machines.push(new);
        self.go(model, Step::Greet);
        Some(())
    }

    pub(crate) fn open_window(&mut self, model: &Protocol, kind: Kind) -> Option<()> {
        // Окну нужна ещё одна эпоха: её точка окно и закроет.
        let ready = self.ctrl.base != NONE && self.ctrl.window.is_none() && self.ctrl.epoch < model.limits.epochs;
        ready.then(|| self.go(model, Step::Probe(kind)))
    }

    /// Точка готова, и машина та же: она `E_last`, а первая без базовой — базовая. Окно она закрывает.
    fn confirm(&mut self, model: &Protocol) {
        let new = (self.ctrl.term, self.ctrl.epoch);
        if self.ctrl.window.take().is_some() {
            let old = std::mem::replace(&mut self.ctrl.base, NONE);
            self.points.retain(|point| point.key != old);
        }
        if self.ctrl.base == NONE {
            self.ctrl.base = new;
        }
        self.ctrl.last = new;
        self.go(model, Step::Release);
    }

    /// Поднятая машина назвала чужой `boot`. Дважды один и тот же — он в памяти точки: её сняли после перезагрузки, и
    /// годится только предыдущая. Нет её — попытки кончатся ничем.
    fn doubt(&mut self, model: &Protocol, boot: u8) {
        if self.ctrl.wrong == boot {
            let older =
                self.points.iter().filter(|point| point.stage == Stage::Ready && point.key.1 < self.ctrl.last.1);
            let Some(point) = older.max_by_key(|point| point.key.1).filter(|_| self.ctrl.doubts) else {
                return self.go(model, Step::Failed);
            };
            (self.ctrl.last, self.ctrl.boot, self.fell_back) = (point.key, point.boot, true);
        }
        self.ctrl.wrong = boot;
        self.lose(model);
    }

    /// Памяти машины больше нет: новое поколение из `E_last` (ADR-0006).
    pub(crate) fn lose(&mut self, model: &Protocol) {
        if self.ctrl.last == NONE {
            return self.go(model, Step::Failed);
        }
        self.go(model, Step::Raise);
        self.ctrl.term += 1;
        let (last, term) = (self.ctrl.last, self.ctrl.term);
        // Точка новее, ставшая готовой позже решения, не используется.
        self.points.retain(|point| point.key == last || point.stage == Stage::Ready && point.key.1 < last.1);
        self.points.iter_mut().filter(|point| point.key == last).for_each(|point| point.decided = term);
    }

    /// Память контроллера пропала: состояние — из меток точек и машин (ctrl-restart.md).
    pub(crate) fn restart(&mut self, model: &Protocol) -> Option<()> {
        if self.ctrl.step == Step::Failed {
            return None;
        }
        self.go(model, Step::Prepare);
        let ready = |point: &&Point| point.stage == Stage::Ready;
        let decision = self.points.iter().filter(|point| point.decided > 0).max_by_key(|point| point.decided).cloned();
        let midway = decision.filter(|made| !self.points.iter().filter(ready).any(|point| point.key.0 == made.decided));
        let machine = self.machines.last().map_or(0, |machine| machine.id);
        let mut ctrl =
            Ctrl { step: Step::Prepare, epoch: 0, run: 0, base: NONE, doubts: true, wrong: 0, ..self.ctrl.clone() };
        if let Some(made) = midway {
            // Решение есть, а своей готовой точки у новой машины нет: failover идёт дальше тем же поколением.
            (ctrl.term, ctrl.last, ctrl.boot) = (made.decided, made.key, made.boot);
            ctrl.step = if machine == made.decided { Step::Greet } else { Step::Raise };
        } else {
            // Последняя готовая точка; подтвердил ли её прошлый запуск, неизвестно.
            ctrl.term = machine;
            let newest = self.points.iter().filter(ready).max_by_key(|point| point.key.1);
            ctrl.last = newest.map_or(NONE, |point| point.key);
            ctrl.boot = newest.map_or(ctrl.boot, |point| point.boot);
            ctrl.base = if ctrl.window == Some(Kind::Generation) { ctrl.last } else { NONE };
        }
        self.ctrl = ctrl;
        Some(())
    }
}

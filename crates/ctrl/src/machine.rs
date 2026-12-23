//! Автомат одной защищаемой машины (SPEC §3.5, ADR-0004, ADR-0013): «состояние + событие + время → состояние +
//! действия». Ни часов, ни сети: время даёт вызывающий, действия он выполняет сам и отвечает событиями. События могут
//! приходить с опозданием, не по порядку и повторно: то, что не относится к текущему шагу, автомат пропускает.

use std::time::Duration;

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// Окно коалесцинга: от первого OutputDirty до Seal.
    pub window: Duration,
    /// Пауза перед повтором отказавшего вызова. Значение по умолчанию — догадка, не замер.
    pub retry: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self { window: Duration::from_millis(20), retry: Duration::from_millis(100) }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointId(pub String);

/// Состояния SPEC §3.5. В Compacting и Restoring автомат пока не входит, в Fencing входит и стоит.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Arming,
    Protected,
    Compacting,
    Suspect,
    Fencing,
    Restoring,
    Failed,
}

/// Что сделать вызывающему. Каждое действие идемпотентно: вызывающий сначала читает, потом меняет.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Проверить, что машина `oci` и агент отвечает, включить удержание.
    Prepare,
    Seal {
        term: u64,
        epoch: u64,
    },
    Capture {
        term: u64,
        epoch: u64,
    },
    /// Status агента после PointReady; ответ помечается той же эпохой.
    Status {
        epoch: u64,
    },
    Release {
        term: u64,
        epoch: u64,
    },
    RemovePoint(PointId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Наступил срок из [`Machine::deadline`].
    Tick,
    Prepared {
        boot_id: String,
    },
    /// Машину защитить нельзя: не `oci` и тому подобное.
    Rejected,
    /// OutputDirty.
    Dirty {
        boot_id: String,
    },
    Sealed {
        epoch: u64,
        held: u32,
        boot_id: String,
    },
    /// Capture принят.
    Captured {
        epoch: u64,
        point: PointId,
    },
    PointReady {
        epoch: u64,
        point: PointId,
    },
    PointFailed {
        epoch: u64,
        point: PointId,
    },
    Status {
        epoch: u64,
        boot_id: String,
    },
    Released {
        epoch: u64,
    },
    /// Release отклонён с FAILED_PRECONDITION: агент упал и эпохи не помнит, точка при этом годна (ADR-0013).
    ReleaseRefused {
        epoch: u64,
    },
    /// Отказ или тайм-аут вызова.
    Failed(Action),
    /// Три heartbeat подряд пропущены; считает их приёмник потока Link.
    HeartbeatLost,
    HeartbeatBack,
    NodeDead,
}

#[derive(Debug)]
enum Step {
    Prepare,
    Idle,
    Window { until: Duration },
    Seal { epoch: u64 },
    Capture { epoch: u64 },
    Ready { epoch: u64, point: PointId },
    Confirm { epoch: u64, point: PointId },
    Release { epoch: u64, previous: Option<PointId> },
}

#[derive(Debug)]
pub struct Machine {
    settings: Settings,
    term: u64,
    /// Номер последней начатой эпохи.
    epoch: u64,
    /// Одна незавершённая эпоха: шаг у машины один.
    step: Step,
    boot_id: Option<String>,
    base: Option<PointId>,
    last: Option<(u64, PointId)>,
    /// Был вывод, который текущая эпоха могла не захватить.
    dirty: bool,
    silent: bool,
    halted: Option<State>,
    retry_at: Option<Duration>,
    failed_point: Option<PointId>,
    removals: Vec<PointId>,
    remove_at: Option<Duration>,
}

impl Machine {
    /// Новая машина в ARMING; первое действие выдаст первый [`Event::Tick`].
    pub fn new(settings: Settings, term: u64) -> Self {
        Self {
            settings,
            term,
            epoch: 0,
            step: Step::Prepare,
            boot_id: None,
            base: None,
            last: None,
            dirty: false,
            silent: false,
            halted: None,
            retry_at: Some(Duration::ZERO),
            failed_point: None,
            removals: Vec::new(),
            remove_at: None,
        }
    }

    pub fn state(&self) -> State {
        match self.halted {
            Some(state) => state,
            None if self.base.is_none() => State::Arming,
            None if self.silent => State::Suspect,
            None => State::Protected,
        }
    }

    /// E_last: последняя готовая и подтверждённая эпоха и её точка.
    pub fn e_last(&self) -> Option<(u64, &PointId)> {
        self.last.as_ref().map(|(epoch, point)| (*epoch, point))
    }

    /// Когда прислать [`Event::Tick`]; `None` — ждать только событий.
    pub fn deadline(&self) -> Option<Duration> {
        if self.halted.is_some() {
            return None;
        }
        let window = match self.step {
            Step::Window { until } => Some(until),
            _ => None,
        };
        [window, self.retry_at, self.remove_at].into_iter().flatten().min()
    }

    /// `now` — монотонное время от любой точки отсчёта.
    pub fn handle(&mut self, now: Duration, event: Event) -> Vec<Action> {
        if self.halted.is_some() {
            return Vec::new();
        }
        match event {
            Event::Tick => return self.tick(now),
            Event::Prepared { boot_id } if matches!(self.step, Step::Prepare) => {
                self.boot_id = Some(boot_id);
                return self.seal();
            }
            Event::Rejected if matches!(self.step, Step::Prepare) => self.halted = Some(State::Failed),
            Event::Dirty { boot_id } => {
                if self.rebooted(&boot_id) {
                    return Vec::new();
                }
                match self.step {
                    Step::Idle => self.step = Step::Window { until: now + self.settings.window },
                    Step::Window { .. } => {}
                    _ => self.dirty = true,
                }
            }
            Event::Sealed { epoch, held, boot_id } => {
                if !self.rebooted(&boot_id) && matches!(self.step, Step::Seal { epoch: e } if e == epoch) {
                    // Базовая точка нужна и при пустой очереди; пустая эпоха в цикле закрывается без снимка.
                    return if held == 0 && self.base.is_some() {
                        self.next_epoch(now)
                    } else {
                        self.go(Step::Capture { epoch })
                    };
                }
            }
            Event::Captured { epoch, point } => {
                let current = matches!(self.step, Step::Capture { epoch: e } if e == epoch);
                if current && self.failed_point.as_ref() != Some(&point) {
                    return self.go(Step::Ready { epoch, point });
                }
            }
            // PointReady может обогнать ответ Capture.
            Event::PointReady { epoch, point } => {
                let current = match &self.step {
                    Step::Capture { epoch: e } => *e == epoch,
                    Step::Ready { epoch: e, point: p } => *e == epoch && *p == point,
                    _ => false,
                };
                if current {
                    return self.go(Step::Confirm { epoch, point });
                }
            }
            Event::PointFailed { epoch, point } => {
                let current = match &self.step {
                    Step::Capture { epoch: e } => *e == epoch,
                    Step::Ready { epoch: e, point: p } => *e == epoch && *p == point,
                    _ => false,
                };
                if current && self.failed_point.as_ref() != Some(&point) {
                    self.failed_point = Some(point.clone());
                    self.step = Step::Capture { epoch };
                    self.retry_at = Some(now + self.settings.retry);
                    return vec![Action::RemovePoint(point)];
                }
            }
            Event::Status { epoch, boot_id } => {
                if !self.rebooted(&boot_id)
                    && let Step::Confirm { epoch: e, point } = &self.step
                    && *e == epoch
                {
                    let point = point.clone();
                    self.base.get_or_insert_with(|| point.clone());
                    let previous = self.last.replace((epoch, point)).map(|(_, p)| p);
                    return self.go(Step::Release { epoch, previous });
                }
            }
            Event::Released { epoch } | Event::ReleaseRefused { epoch } => {
                if let Step::Release { epoch: e, previous } = &mut self.step
                    && *e == epoch
                {
                    let old = previous.take().filter(|p| Some(p) != self.base.as_ref());
                    let mut actions: Vec<_> = old.map(Action::RemovePoint).into_iter().collect();
                    actions.extend(self.next_epoch(now));
                    return actions;
                }
            }
            Event::Failed(Action::RemovePoint(point)) => {
                if !self.removals.contains(&point) {
                    self.removals.push(point);
                }
                self.remove_at.get_or_insert(now + self.settings.retry);
            }
            Event::Failed(action) => {
                if self.call() == Some(action) {
                    self.retry_at = Some(now + self.settings.retry);
                }
            }
            Event::HeartbeatLost => self.silent = true,
            Event::HeartbeatBack => {
                // Повторяем только придержанный Release: остальные вызовы уже в пути или ждут срока повтора.
                if std::mem::replace(&mut self.silent, false) && matches!(self.step, Step::Release { .. }) {
                    self.retry_at = None;
                    return self.call().into_iter().collect();
                }
            }
            Event::NodeDead => self.halted = Some(State::Fencing),
            Event::Prepared { .. } | Event::Rejected => {}
        }
        Vec::new()
    }

    /// Другой boot_id где угодно — машина перезагрузилась, памяти эпохи больше нет (ADR-0013).
    fn rebooted(&mut self, boot_id: &str) -> bool {
        let rebooted = self.boot_id.as_deref().is_some_and(|known| known != boot_id);
        if rebooted {
            self.halted = Some(State::Fencing);
        }
        rebooted
    }

    /// Вызов текущего шага. В SUSPECT вызова Release нет.
    fn call(&self) -> Option<Action> {
        let term = self.term;
        match self.step {
            Step::Prepare => Some(Action::Prepare),
            Step::Seal { epoch } => Some(Action::Seal { term, epoch }),
            Step::Capture { epoch } => Some(Action::Capture { term, epoch }),
            Step::Confirm { epoch, .. } => Some(Action::Status { epoch }),
            Step::Release { epoch, .. } if !self.silent => Some(Action::Release { term, epoch }),
            _ => None,
        }
    }

    fn go(&mut self, step: Step) -> Vec<Action> {
        self.step = step;
        self.retry_at = None;
        self.call().into_iter().collect()
    }

    fn seal(&mut self) -> Vec<Action> {
        self.epoch += 1;
        self.dirty = false;
        self.go(Step::Seal { epoch: self.epoch })
    }

    fn next_epoch(&mut self, now: Duration) -> Vec<Action> {
        let step = if self.dirty { Step::Window { until: now + self.settings.window } } else { Step::Idle };
        self.dirty = false;
        self.go(step)
    }

    fn tick(&mut self, now: Duration) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.remove_at.is_some_and(|at| at <= now) {
            self.remove_at = None;
            actions.extend(self.removals.drain(..).map(Action::RemovePoint));
        }
        if matches!(self.step, Step::Window { until } if until <= now) {
            actions.extend(self.seal());
        } else if self.retry_at.is_some_and(|at| at <= now) {
            self.retry_at = None;
            actions.extend(self.call());
        }
        actions
    }
}

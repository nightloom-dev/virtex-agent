//! Автомат одной защищаемой машины (SPEC §3.5, ADR-0004, ADR-0013, ADR-0016): «состояние + событие + время → состояние +
//! действия». Ни часов, ни сети: время даёт вызывающий, действия он выполняет сам и отвечает событиями. События могут
//! приходить с опозданием, не по порядку и повторно: то, что не относится к текущему шагу, автомат пропускает.

use std::time::Duration;

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// Окно коалесцинга: от первого OutputDirty до Seal. Dirty пришёл во время эпохи — Seal следующей не раньше её
    /// конца, а если окно к тому времени вышло, то сразу.
    pub window: Duration,
    /// Пауза перед повтором отказавшего вызова. Значение по умолчанию — догадка, не замер.
    pub retry: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self { window: Duration::from_millis(20), retry: Duration::from_millis(100) }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PointId(pub String);

/// Состояния SPEC §3.5. В Compacting и Restoring автомат пока не входит, в Fencing входит и стоит.
/// Fencing — только когда есть готовая подтверждённая точка, иначе вместо него Failed.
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
        /// Запуск агента, который запечатал эпоху: другой её не выпустит (ADR-0016).
        run: String,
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
        run: String,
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
    /// Release отклонён с FAILED_PRECONDITION: агент упал, это другой его запуск. Точка при этом годна (ADR-0013).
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
    /// Кто запечатал текущую эпоху.
    run: String,
    base: Option<PointId>,
    last: Option<(u64, PointId)>,
    /// Первый OutputDirty за время эпохи: этот вывод она могла не захватить.
    dirty: Option<Duration>,
    silent: bool,
    halted: Option<State>,
    retry_at: Option<Duration>,
    /// Все проваленные точки текущей эпохи: их ответы и отказы могут прийти в любом порядке.
    failed_points: Vec<PointId>,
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
            run: String::new(),
            base: None,
            last: None,
            dirty: None,
            silent: false,
            halted: None,
            retry_at: Some(Duration::ZERO),
            failed_points: Vec::new(),
            removals: Vec::new(),
            remove_at: None,
        }
    }

    /// Что стало известно при подготовке, до [`Event::Prepared`]: поколение машины и номер, выше которого начинать эпохи, —
    /// прошлый запуск контроллера мог оставить точки и запечатанные агентом эпохи (ADR-0016).
    pub fn resume(&mut self, term: u64, epoch: u64) {
        self.term = term;
        self.epoch = epoch;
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
                    _ => drop(self.dirty.get_or_insert(now)),
                }
            }
            Event::Sealed { epoch, held, boot_id, run } => {
                if !self.rebooted(&boot_id) && matches!(self.step, Step::Seal { epoch: e } if e == epoch) {
                    self.run = run;
                    // Базовая точка нужна и при пустой очереди; пустая эпоха в цикле закрывается без снимка.
                    return if held == 0 && self.base.is_some() {
                        self.next_epoch(now)
                    } else {
                        self.go(Step::Capture { epoch })
                    };
                }
            }
            Event::Captured { epoch, point } => {
                if matches!(self.step, Step::Capture { epoch: e } if e == epoch) {
                    if !self.failed_points.contains(&point) {
                        return self.go(Step::Ready { epoch, point });
                    }
                    // Названа уже проваленная точка: снимка нет, а этот вызов закончен — нужен следующий.
                    self.retry_at.get_or_insert(now + self.settings.retry);
                }
            }
            // PointReady может обогнать ответ Capture. Годится любая точка эпохи, и не та, что назвал Capture: все сняты
            // после одного Seal, а второго PointReady о ней может не быть.
            Event::PointReady { epoch, point } => {
                let current =
                    matches!(self.step, Step::Capture { epoch: e } | Step::Ready { epoch: e, .. } if e == epoch);
                if current && !self.failed_points.contains(&point) {
                    return self.go(Step::Confirm { epoch, point });
                }
            }
            Event::PointFailed { epoch, point } => {
                if epoch != self.epoch || self.failed_points.contains(&point) {
                    return Vec::new();
                }
                // Запоминаем и ту, что сейчас не ждём: ответ Capture о ней может прийти позже.
                self.failed_points.push(point.clone());
                if self.awaits(epoch, &point) {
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
            Event::NodeDead => self.lose_machine(),
            Event::Prepared { .. } | Event::Rejected => {}
        }
        Vec::new()
    }

    /// Ждёт ли текущий шаг готовности этой точки. Пока ответа Capture нет, годится любая точка эпохи.
    fn awaits(&self, epoch: u64, point: &PointId) -> bool {
        match &self.step {
            Step::Capture { epoch: e } => *e == epoch,
            Step::Ready { epoch: e, point: p } => *e == epoch && p == point,
            _ => false,
        }
    }

    /// Другой boot_id где угодно — машина перезагрузилась, памяти эпохи больше нет (ADR-0013).
    fn rebooted(&mut self, boot_id: &str) -> bool {
        let rebooted = self.boot_id.as_deref().is_some_and(|known| known != boot_id);
        if rebooted {
            self.lose_machine();
        }
        rebooted
    }

    /// Памяти машины больше нет. Поднимать есть из чего — FENCING; нет готовой точки — FAILED: FENCING удалил бы
    /// единственную машину.
    fn lose_machine(&mut self) {
        self.halted = Some(if self.last.is_some() { State::Fencing } else { State::Failed });
    }

    /// Вызов текущего шага. В SUSPECT вызова Release нет.
    fn call(&self) -> Option<Action> {
        let term = self.term;
        match self.step {
            Step::Prepare => Some(Action::Prepare),
            Step::Seal { epoch } => Some(Action::Seal { term, epoch }),
            Step::Capture { epoch } => Some(Action::Capture { term, epoch }),
            Step::Confirm { epoch, .. } => Some(Action::Status { epoch }),
            Step::Release { epoch, .. } if !self.silent => Some(Action::Release { term, epoch, run: self.run.clone() }),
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
        self.dirty = None;
        self.failed_points.clear();
        self.go(Step::Seal { epoch: self.epoch })
    }

    fn next_epoch(&mut self, now: Duration) -> Vec<Action> {
        match self.dirty.take().map(|first| first + self.settings.window) {
            Some(until) if until <= now => self.seal(),
            Some(until) => self.go(Step::Window { until }),
            None => self.go(Step::Idle),
        }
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

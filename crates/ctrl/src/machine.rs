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
    /// Эпох после базовой точки до окна компактификации (ADR-0005).
    pub generation: u32,
    /// Предел слоёв памяти у virtax (A-36).
    pub layers: u32,
    /// Столько поколений — и следующее окно полное. В простое полное открывают уже с `full_idle`-го.
    pub full_every: u32,
    pub full_idle: u32,
    /// Простой: столько после конца эпохи без `Dirty` — окно раньше срока. Значение — догадка; меньше интервала
    /// keepalive клиентов его делать незачем (A-43). `Duration::MAX` — по простою окон нет.
    pub idle: Duration,
    /// Столько подтверждённых точек после базовой — и простой открывает окно. Раньше ждём: в простое слои не растут и
    /// отказ ничего не теряет, а окно эту гарантию снимает (поправка к ADR-0005).
    pub idle_from: u32,
    /// Выдержка на слияние слоёв после удаления точек. Чем снаружи виден его конец, неизвестно: догадка.
    pub merge: Duration,
    /// Срок готовности точки (A-36). Значение — догадка.
    pub ready: Duration,
    /// Столько новых машин подряд потеряно до их базовой точки — и следующую не поднимаем (ADR-0006).
    pub attempts: u32,
    /// Через сколько эпох машине пора на диск с короткой цепочкой (ADR-0023). 0 — выключено: чистых копий нет.
    pub relocate: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            window: Duration::from_millis(20),
            retry: Duration::from_millis(100),
            generation: 40,
            layers: 64,
            full_every: 12,
            full_idle: 10,
            idle: Duration::from_secs(2),
            idle_from: 20,
            merge: Duration::from_secs(2),
            ready: Duration::from_secs(10),
            attempts: 5,
            relocate: 0,
        }
    }
}

/// Цепочку не длиннее этой воркер не сливает (`longest` по умолчанию, virtax-0.1.18.md).
const LONGEST: u32 = 8;

/// Почему нет переезда, когда счёт записей у базовой точки до снимка и после него разный.
const WRITTEN: &str = "на диск писали, пока снимали базовую точку, или агент не знает счёта записей";
/// Столько пустых эпох подряд закрывают без точки, следующую снимают всегда: номер, от которого нет следа, новый запуск
/// контроллера не узнает (ADR-0026).
const EMPTY: u64 = 8;
/// Столько номеров мог занять без следа прежний запуск: пустые эпохи и одна, чей `Capture` ещё в пути. Новый их пропускает.
pub(crate) const UNSEEN: u64 = EMPTY + 1;

/// Вид окна без гарантии (SPEC §4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Отказ откатывает к базовой точке.
    Generation,
    /// Базовой точки нет: отказ теряет память.
    Full,
}

/// Почему открыто окно.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Поколение кончилось: по числу эпох или по слоям — своему счёту либо словам кластера о неготовой точке.
    Epochs,
    Idle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compaction {
    pub kind: Kind,
    pub reason: Reason,
}

/// Подтверждённая точка и сколько под ней слоёв памяти, по счёту контроллера.
#[derive(Clone, Debug)]
struct Kept {
    epoch: u64,
    point: PointId,
    depth: u32,
}

/// Готовая точка прошлого запуска контроллера. Подтвердил ли он её, неизвестно.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Left {
    pub epoch: u64,
    pub point: PointId,
    /// `boot_id` из ответа на `Seal` этой эпохи.
    pub boot_id: String,
}

/// Чистая копия диска: счёт записей, при котором она снята, и поколение с эпохой её точки.
#[derive(Clone, Copy, Debug)]
struct Clean {
    writes: u64,
    term: u64,
    epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PointId(pub String);

/// Состояния SPEC §3.5.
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
    /// Точка не готова за срок: спросить кластер, почему.
    Explain {
        point: PointId,
    },
    /// Окно открыто: ответит ли агент. Не [`Action::Status`]: ответ на тот мог уйти ещё до окна.
    Probe {
        upto: u64,
    },
    /// Окно: удалить все точки машины, кроме `keep`. Снятые после эпохи `upto` не трогать: опоздавший повтор удалил бы
    /// новую базовую.
    Compact {
        keep: Option<PointId>,
        upto: u64,
    },
    /// Назвать счёт записей на диск ещё раз: изредка он на миг меньше настоящего, и одному ответу верить нельзя.
    Recount {
        point: PointId,
        writes: u64,
    },
    /// Чистая копия дисков этой точки вместо прежних (ADR-0023); `writes` — счёт записей, при котором они сняты.
    /// Копия с тем же счётом уже есть — убедиться, что цела.
    Copy {
        point: PointId,
        writes: u64,
    },
    /// Переезжать пора, а нельзя: почему — в журнал службы. Не чаще раза на окно.
    Stay(&'static str),
    /// Решение о failover на точке `E_last`, старая машина остановлена, порты на стоянке, машина удалена (ADR-0017).
    Fence {
        term: u64,
        epoch: u64,
        point: PointId,
    },
    /// Новая машина из `E_last`: диски, порты, агент, `Promote`.
    Restore {
        term: u64,
        epoch: u64,
        point: PointId,
    },
    /// Записать в кластер, что защита брошена: `FAILED` переживает контроллер.
    GiveUp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Наступил срок из [`Machine::deadline`].
    Tick,
    /// `e_last` — из какой эпохи подняли эту машину, если её поднимали; `writes` здесь и дальше — счёт записей на диск,
    /// `None` — агент его не знает.
    Prepared {
        boot_id: String,
        e_last: Option<u64>,
        writes: Option<u64>,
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
        writes: Option<u64>,
    },
    Released {
        epoch: u64,
    },
    /// Release отклонён с FAILED_PRECONDITION: агент упал, это другой его запуск. Точка при этом годна (ADR-0013).
    ReleaseRefused {
        epoch: u64,
    },
    /// Почему этой точки всё ещё нет: упёрлась ли память машины в предел слоёв.
    Explained {
        point: PointId,
        layers: bool,
    },
    /// Агент ответил на [`Action::Probe`].
    Probed {
        upto: u64,
        boot_id: String,
        writes: Option<u64>,
    },
    /// [`Action::Compact`] выполнено.
    Compacted {
        epoch: u64,
    },
    /// Агент ответил на [`Action::Recount`].
    Recounted {
        point: PointId,
        boot_id: String,
        writes: Option<u64>,
    },
    /// [`Action::Copy`] выполнено; `term` и `epoch` — точки, с которой копия снята: она могла быть и раньше `point`.
    Copied {
        point: PointId,
        term: u64,
        epoch: u64,
    },
    /// Отказ или тайм-аут вызова.
    Failed(Action),
    /// Три heartbeat подряд пропущены; считает их приёмник потока Link.
    HeartbeatLost,
    HeartbeatBack,
    NodeDead,
    /// [`Action::Fence`] выполнено.
    Fenced,
    /// [`Action::Restore`] кончилось: агент новой машины ответил с этим `boot_id`. Тот же, что у `E_last`, — удержанное
    /// выпущено; другой — машина перезагрузилась, и поднимать заново.
    Restored {
        boot_id: String,
        writes: Option<u64>,
    },
    /// Поднятая машина остановилась, не дождавшись ответа агента.
    RestoredLost,
    /// [`Action::GiveUp`] выполнено.
    GivenUp,
}

/// `Ready.late` — срок вышел, а почему, ещё не знаем. `Probe` — окно открыто, но, пока машина не ответит, точки целы.
/// `GiveUp.shown` — состояние, в котором машину потеряли: `FAILED` видно, только когда он записан.
/// `Leave` ждёт проверки чистой копии, чтобы переехать.
#[derive(Debug)]
enum Step {
    Prepare,
    Idle,
    Window { until: Duration },
    Seal { epoch: u64 },
    Capture { epoch: u64 },
    Ready { epoch: u64, point: PointId, until: Option<Duration>, late: bool },
    Probe { upto: u64 },
    Compact { upto: u64 },
    Merge { until: Duration },
    Confirm { epoch: u64, point: PointId },
    Release { epoch: u64, previous: Option<PointId> },
    Leave,
    Fence,
    Restore,
    GiveUp { shown: State },
}

#[derive(Debug)]
pub struct Machine {
    settings: Settings,
    term: u64,
    /// Номер последней начатой эпохи.
    epoch: u64,
    /// Пустых эпох подряд, закрытых без точки.
    empties: u64,
    /// Одна незавершённая эпоха: шаг у машины один.
    step: Step,
    boot_id: Option<String>,
    /// Кто запечатал текущую эпоху.
    run: String,
    base: Option<Kept>,
    last: Option<Kept>,
    /// `base` снял прошлый запуск контроллера: первая же подтверждённая точка её сменит.
    inherited: bool,
    /// Готовые точки прошлого запуска старше `last`, пока `last` не подтверждена.
    older: Vec<Left>,
    /// Не тот `boot_id`, что назвала прошлая поднятая машина.
    wrong: Option<String>,
    /// Номер, выше которого начинать эпохи и поднятой машине.
    taken: u64,
    compaction: Option<Compaction>,
    /// Слоёв памяти у машины, по подтверждённым точкам: virtax глубину не говорит, а failover её не обнуляет.
    depth: u32,
    /// Подтверждённых точек после базовой.
    chain: u32,
    /// Поколений после полной компактификации.
    generations: u32,
    /// Точек подряд не стали готовыми за срок из-за слоёв.
    stuck: u32,
    /// Машина поднята из точки (или поднимается), а своей подтверждённой базовой точки у неё ещё нет.
    raised: bool,
    /// Сколько таких машин потеряно подряд.
    lost: u32,
    /// Когда простой кончит поколение.
    idle_at: Option<Duration>,
    /// Первый OutputDirty за время эпохи: этот вывод она могла не захватить.
    dirty: Option<Duration>,
    /// Когда пропал heartbeat; `None` — он есть.
    silent: Option<Duration>,
    failed: bool,
    retry_at: Option<Duration>,
    /// Все проваленные точки текущей эпохи: их ответы и отказы могут прийти в любом порядке.
    failed_points: Vec<PointId>,
    removals: Vec<PointId>,
    remove_at: Option<Duration>,
    /// Счёт записей на диск до снимка базовой точки: его назвала машина в открытом окне или до своей первой точки.
    writes: Option<u64>,
    /// Вызов ради чистой копии, который сейчас идёт: `Recount` или `Copy`. Не вышел — копию сделает следующее окно.
    copying: Option<Action>,
    /// Чистая копия, какой её видели в последний раз.
    clean: Option<Clean>,
    /// Последняя эпоха до того, как машина оказалась на своём диске; `None` — неизвестно, а подтверждённых ещё не было.
    since: Option<u64>,
    /// После этой эпохи переезд, если проверка копии не найдёт, почему нельзя.
    leaving: bool,
    /// Есть ли куда увести порты машины; неизвестно — нет.
    parked: bool,
    /// Нынешнее поколение начал переезд, а не отказ, и своей базовой точки ещё нет.
    moving: bool,
}

impl Machine {
    /// Новая машина в ARMING; первое действие выдаст первый [`Event::Tick`].
    pub fn new(settings: Settings, term: u64) -> Self {
        Self {
            settings,
            term,
            epoch: 0,
            empties: 0,
            step: Step::Prepare,
            boot_id: None,
            run: String::new(),
            base: None,
            last: None,
            inherited: false,
            older: Vec::new(),
            wrong: None,
            taken: 0,
            compaction: None,
            depth: 0,
            chain: 0,
            generations: 0,
            stuck: 0,
            raised: false,
            lost: 0,
            idle_at: None,
            dirty: None,
            silent: None,
            failed: false,
            retry_at: Some(Duration::ZERO),
            failed_points: Vec::new(),
            removals: Vec::new(),
            remove_at: None,
            writes: None,
            copying: None,
            clean: None,
            since: None,
            leaving: false,
            parked: false,
            moving: false,
        }
    }

    /// Машина, которую защищал прошлый запуск контроллера: её готовые точки от старых к новым, загрузка, которую он
    /// защищал, и окно, которого он не закрыл. Последняя точка — `E_last`; подтвердит её тот же `boot_id` в
    /// [`Event::Prepared`]. Точек нет — другой `boot_id` значит, что машина потеряна.
    pub fn inherit(
        settings: Settings,
        term: u64,
        left: Vec<Left>,
        boot_id: Option<String>,
        window: Option<Kind>,
    ) -> Self {
        let mut machine = Self { older: left, boot_id, ..Self::new(settings, term) };
        machine.compaction = window.map(|kind| Compaction { kind, reason: Reason::Epochs });
        machine.inherited = machine.fall_back();
        if window != Some(Kind::Full) {
            machine.base.clone_from(&machine.last);
        }
        machine
    }

    /// Прошлый запуск не довёл failover этого поколения; `fenced` — старой машины уже нет, `lost` — сколько новых подряд
    /// он потерял до неё.
    pub fn fail_over(&mut self, fenced: bool, lost: u32) {
        (self.raised, self.lost) = (true, lost);
        self.step = if fenced { Step::Restore } else { Step::Fence };
    }

    /// Что стало известно до [`Event::Prepared`] или [`Event::Restored`]: поколение машины и номер, выше которого начинать
    /// эпохи, — прошлый запуск контроллера мог занять и те, от которых следа нет (ADR-0026).
    pub fn resume(&mut self, term: u64, epoch: u64) {
        self.term = term;
        (self.epoch, self.taken) = (epoch, epoch);
    }

    /// Чем кончилась последняя проверка стоянки портов (ADR-0017). После отказа машину поднимают и без неё, а здоровая
    /// подождёт следующего окна.
    pub fn parked(&mut self, parked: bool) {
        self.parked = parked;
    }

    pub fn state(&self) -> State {
        match self.step {
            _ if self.failed => State::Failed,
            Step::GiveUp { shown } => shown,
            Step::Fence => State::Fencing,
            Step::Restore => State::Restoring,
            _ if self.compaction.is_some() && self.silent.is_some() => State::Suspect,
            _ if self.compaction.is_some() => State::Compacting,
            _ if self.base.is_none() || self.inherited => State::Arming,
            _ if self.silent.is_some() => State::Suspect,
            _ => State::Protected,
        }
    }

    /// Пропал ли heartbeat; состояние это показывает не всегда: в `ARMING` молчание не видно.
    pub fn silent(&self) -> bool {
        self.silent.is_some()
    }

    /// `PROTECTED`, и ни эпоха, ни окно не идут.
    pub fn resting(&self) -> bool {
        matches!(self.step, Step::Idle) && self.state() == State::Protected
    }

    /// Защита брошена, но это ещё не записано.
    pub fn giving_up(&self) -> bool {
        matches!(self.step, Step::GiveUp { .. }) && !self.failed
    }

    /// Номер последней начатой эпохи.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Поколение: растёт с каждым решением о failover.
    pub fn term(&self) -> u64 {
        self.term
    }

    /// Ответ на вызов прошлого поколения: он о машине, которой уже нет, и автомату его не отдают. Отказ удалить точку
    /// годен всегда — её всё равно надо удалить.
    pub fn stale(&self, term: u64, event: &Event) -> bool {
        term != self.term && !matches!(event, Event::Failed(Action::RemovePoint(_)))
    }

    /// E_last: последняя готовая и подтверждённая эпоха и её точка.
    pub fn e_last(&self) -> Option<(u64, &PointId)> {
        self.last.as_ref().map(|kept| (kept.epoch, &kept.point))
    }

    /// Загрузка машины: сейчас, а до подготовки и во время failover — та, что в `E_last`.
    pub fn boot_id(&self) -> Option<&String> {
        self.boot_id.as_ref()
    }

    /// Эпоха базовой точки: к ней откатит отказ, когда окно удалит остальные.
    pub fn base(&self) -> Option<u64> {
        self.base.as_ref().map(|kept| kept.epoch)
    }

    /// Открытое окно без гарантии. Отказ его не закрывает: гарантия вернётся с поднятой машиной.
    pub fn compaction(&self) -> Option<Compaction> {
        self.compaction
    }

    /// Идёт плановый переезд: счёт записей чистой копии, на которую переезжает машина.
    pub fn moving(&self) -> Option<u64> {
        self.clean.filter(|_| self.moving).map(|clean| clean.writes)
    }

    /// Сколько новых машин подряд потеряно до подтверждения их базовой точки.
    pub fn lost(&self) -> u32 {
        self.lost
    }

    /// Подтверждённых точек после базовой.
    pub fn chain(&self) -> u32 {
        self.chain
    }

    /// Поколений после полной компактификации.
    pub fn generations(&self) -> u32 {
        self.generations
    }

    /// Точка, готовности которой сейчас ждём.
    pub fn awaited(&self) -> Option<&PointId> {
        match &self.step {
            Step::Ready { point, .. } => Some(point),
            _ => None,
        }
    }

    /// Когда прислать [`Event::Tick`]; `None` — ждать только событий.
    pub fn deadline(&self) -> Option<Duration> {
        if self.failed {
            return None;
        }
        let step = match self.step {
            Step::Window { until } => Some(until),
            // Без heartbeat окно стоит, и новое не открывается (A-22).
            _ if self.silent.is_some() => None,
            Step::Merge { until } => Some(until),
            Step::Ready { until, late: false, .. } => until,
            Step::Idle if self.idle_counts() => self.idle_at,
            _ => None,
        };
        [step, self.retry_at, self.remove_at].into_iter().flatten().min()
    }

    /// `now` — монотонное время от любой точки отсчёта.
    pub fn handle(&mut self, now: Duration, event: Event) -> Vec<Action> {
        let failing = matches!(self.step, Step::Fence | Step::Restore | Step::GiveUp { .. });
        // О потерянной машине слушать нечего: только сроки и ответы на свои действия.
        let own = matches!(
            event,
            Event::Tick
                | Event::Failed(_)
                | Event::Fenced
                | Event::Restored { .. }
                | Event::RestoredLost
                | Event::GivenUp
        );
        if self.failed || failing && !own {
            return Vec::new();
        }
        match event {
            Event::Tick => return self.tick(now),
            Event::Prepared { boot_id, e_last, writes } if matches!(self.step, Step::Prepare) => {
                // Перезагрузилась, пока контроллера не было.
                if let Some(lost) = self.rebooted(&boot_id) {
                    return lost;
                }
                self.boot_id = Some(boot_id);
                (self.since, self.writes) = (e_last, writes);
                self.older.clear();
                return self.seal();
            }
            Event::Rejected if matches!(self.step, Step::Prepare) => self.failed = true,
            Event::Dirty { boot_id } => {
                if let Some(lost) = self.rebooted(&boot_id) {
                    return lost;
                }
                match self.step {
                    Step::Idle => self.step = Step::Window { until: now + self.settings.window },
                    Step::Window { .. } => {}
                    _ => drop(self.dirty.get_or_insert(now)),
                }
            }
            Event::Sealed { epoch, held, boot_id, run } => {
                if let Some(lost) = self.rebooted(&boot_id) {
                    return lost;
                }
                if matches!(self.step, Step::Seal { epoch: e } if e == epoch) {
                    self.run = run;
                    // Базовая точка нужна и при пустой очереди; пустая эпоха в цикле закрывается без снимка.
                    let empty = held == 0 && self.base.is_some() && !self.inherited && self.compaction.is_none();
                    if empty && self.empties < EMPTY {
                        self.empties += 1;
                        return self.next_epoch(now);
                    }
                    self.empties = 0;
                    return self.go(Step::Capture { epoch });
                }
            }
            Event::Captured { epoch, point } => {
                if matches!(self.step, Step::Capture { epoch: e } if e == epoch) {
                    if !self.failed_points.contains(&point) {
                        // Первой точки новой защиты просто ждут: ни окна, ни failover без неё нет.
                        let timed = self.last.is_some() || self.compaction.is_some();
                        let until = now.checked_add(self.settings.ready).filter(|_| timed);
                        return self.go(Step::Ready { epoch, point, until, late: false });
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
            Event::Status { epoch, boot_id, writes } => {
                if let Some(lost) = self.rebooted(&boot_id) {
                    return lost;
                }
                if let Step::Confirm { epoch: e, point } = &self.step
                    && *e == epoch
                {
                    let point = point.clone();
                    return self.confirm(epoch, point, writes);
                }
            }
            Event::Released { epoch } | Event::ReleaseRefused { epoch } => {
                if let Step::Release { epoch: e, previous } = &mut self.step
                    && *e == epoch
                {
                    let base = self.base.as_ref().map(|kept| &kept.point);
                    let old = previous.take().filter(|p| Some(p) != base);
                    // Отказ: запечатанное так и заперто, а `Dirty` о нём агент не повторит. Следующую эпоху начинаем сами.
                    if matches!(event, Event::ReleaseRefused { .. }) {
                        self.dirty.get_or_insert(now);
                    }
                    let next = self.leave(now);
                    // Открылось окно — прошлую точку удалит оно, когда машина ответит.
                    let old = old.filter(|_| self.compaction.is_none()).map(Action::RemovePoint);
                    return old.into_iter().chain(next).collect();
                }
            }
            Event::Explained { point, layers } if self.silent.is_none() => {
                if let Step::Ready { point: awaited, until, late: late @ true, .. } = &mut self.step
                    && *awaited == point
                {
                    // Без базовой точки и вне окна удалять нечего, а E_last старой машины трогать нельзя.
                    if layers && (self.base.is_some() || self.compaction.is_some()) {
                        return self.overdue();
                    }
                    (*until, *late) = (now.checked_add(self.settings.ready), false);
                }
            }
            Event::Probed { upto, boot_id, writes } => {
                if let Some(lost) = self.rebooted(&boot_id) {
                    return lost;
                }
                if matches!(self.step, Step::Probe { upto: asked } if asked == upto) && self.silent.is_none() {
                    // Базовую точку ещё копируют, а окно её удалит: спросим снова.
                    if self.copying.is_some() {
                        self.retry_at = Some(now + self.settings.retry);
                        return Vec::new();
                    }
                    self.writes = writes;
                    return self.compact();
                }
            }
            Event::Recounted { point, boot_id, writes: counted } => {
                if let Some(lost) = self.rebooted(&boot_id) {
                    return lost;
                }
                if let Some(Action::Recount { point: asked, writes }) = &self.copying
                    && *asked == point
                {
                    if counted != Some(*writes) {
                        return self.checked(now, Some(WRITTEN));
                    }
                    let copy = Action::Copy { point, writes: *writes };
                    self.copying = Some(copy.clone());
                    return vec![copy];
                }
            }
            Event::Copied { point, term, epoch } => {
                if let Some(Action::Copy { point: copied, writes }) = &self.copying
                    && *copied == point
                {
                    let writes = *writes;
                    self.clean = Some(Clean { writes, term, epoch });
                    let stays = self.stays(Some(writes));
                    return self.checked(now, stays);
                }
            }
            Event::Compacted { epoch } => {
                if matches!(self.step, Step::Compact { upto } if upto == epoch) {
                    return self.go(Step::Merge { until: now + self.settings.merge });
                }
            }
            Event::Failed(Action::RemovePoint(point)) => {
                if !self.removals.contains(&point) {
                    self.removals.push(point);
                }
                self.remove_at.get_or_insert(now + self.settings.retry);
            }
            Event::Failed(action) if self.copying.as_ref() == Some(&action) => {
                return self.checked(now, Some("чистую копию не проверить: вызов не прошёл"));
            }
            Event::Failed(action) => {
                if self.call() == Some(action) {
                    self.retry_at = Some(now + self.settings.retry);
                }
            }
            Event::HeartbeatLost => {
                self.silent.get_or_insert(now);
            }
            Event::HeartbeatBack => {
                let Some(since) = self.silent.take() else { return Vec::new() };
                // Молчание связи — не простой машины и не медленная точка: оба срока отодвигаются на его длину.
                let quiet = now.saturating_sub(since);
                self.idle_at = self.idle_at.map(|at| at.saturating_add(quiet));
                if let Step::Ready { until, late, .. } = &mut self.step {
                    // Ответ о причине мог прийти в тишине и пропасть: спросим снова.
                    (*until, *late) = (until.map(|at| at.saturating_add(quiet)), false);
                }
                // Повторяем только придержанное: Release и шаг окна. Остальные вызовы уже в пути или ждут срока повтора.
                if matches!(self.step, Step::Release { .. }) || self.compaction.is_some() {
                    self.retry_at = None;
                    return self.call().into_iter().collect();
                } else if matches!(self.step, Step::Idle) && self.due() {
                    return self.open(Reason::Epochs);
                }
            }
            Event::NodeDead => return self.lose_machine(),
            Event::Fenced if matches!(self.step, Step::Fence) => return self.go(Step::Restore),
            Event::Restored { boot_id, writes } if matches!(self.step, Step::Restore) => {
                if self.boot_id.as_ref() != Some(&boot_id) {
                    self.doubt(boot_id);
                    return self.lose_machine();
                }
                // Новой базовой точки ещё нет, а `last` — прежняя E_last: новый отказ снова поднимет из неё (A-21). Поэтому
                // кончилось и окно, в котором машину потеряли.
                (self.base, self.compaction, self.inherited) = (None, None, false);
                self.older.clear();
                self.writes = writes;
                if let Some(kept) = &self.last {
                    (self.epoch, self.depth, self.since) = (kept.epoch.max(self.taken), kept.depth, Some(kept.epoch));
                }
                return self.seal();
            }
            Event::RestoredLost if matches!(self.step, Step::Restore) => return self.lose_machine(),
            Event::GivenUp if self.giving_up() => self.failed = true,
            Event::Fenced | Event::Restored { .. } | Event::RestoredLost | Event::GivenUp => {}
            Event::Prepared { .. } | Event::Rejected | Event::Explained { .. } => {}
        }
        Vec::new()
    }

    /// Ждёт ли текущий шаг готовности этой точки. Пока ответа Capture нет, годится любая точка эпохи.
    fn awaits(&self, epoch: u64, point: &PointId) -> bool {
        match &self.step {
            Step::Capture { epoch: e } => *e == epoch,
            Step::Ready { epoch: e, point: p, .. } => *e == epoch && p == point,
            _ => false,
        }
    }

    /// Другой boot_id где угодно — машина перезагрузилась, памяти эпохи больше нет (ADR-0013). `Some` — что делать.
    fn rebooted(&mut self, boot_id: &str) -> Option<Vec<Action>> {
        let rebooted = self.boot_id.as_deref().is_some_and(|known| known != boot_id);
        rebooted.then(|| self.lose_machine())
    }

    /// Поднятая машина назвала не тот `boot_id`. Другой каждый раз — она перезагружалась сама. Дважды один и тот же — он в
    /// памяти точки: машина перезагрузилась между `Seal` и снимком. Подтвердить такую точку не могли, и эпоху её никто не
    /// выпускал: поднимаем из предыдущей готовой.
    fn doubt(&mut self, boot_id: String) {
        if self.wrong.as_ref() != Some(&boot_id) || !self.fall_back() {
            self.wrong = Some(boot_id);
        }
    }

    /// `E_last` — последняя из готовых точек прошлого запуска, что ещё не пробовали.
    fn fall_back(&mut self) -> bool {
        let Some(Left { epoch, point, boot_id }) = self.older.pop() else { return false };
        (self.last, self.boot_id) = (Some(Kept { epoch, point, depth: 0 }), Some(boot_id));
        true
    }

    /// Памяти машины больше нет. Поднимать есть из чего — FENCING с новым поколением; нет готовой точки — FAILED:
    /// FENCING удалил бы единственную машину. FAILED и когда вышли попытки: эту машину, её диски и E_last не трогаем.
    fn lose_machine(&mut self) -> Vec<Action> {
        let shown = self.state();
        if self.last.is_none() {
            return self.go(Step::GiveUp { shown });
        }
        if self.raised {
            self.lost += 1;
            if self.lost >= self.settings.attempts {
                return self.go(Step::GiveUp { shown });
            }
        }
        self.fence(false)
    }

    /// Новое поколение: дальше поднимают из `E_last` — после отказа или ради короткого диска (`planned`).
    fn fence(&mut self, planned: bool) -> Vec<Action> {
        (self.raised, self.moving, self.leaving) = (true, planned, false);
        self.term += 1;
        // Молчал воркер старой машины. Окно остаётся открытым, пока не поднята новая.
        (self.silent, self.chain, self.stuck) = (None, 0, 0);
        (self.writes, self.copying) = (None, None);
        self.go(Step::Fence)
    }

    /// Почему переезжать на чистую копию нельзя, когда счёт записей у базовой точки такой; `None` — можно (ADR-0023).
    fn stays(&self, writes: Option<u64>) -> Option<&'static str> {
        let Some(writes) = writes else { return Some(WRITTEN) };
        let Some(clean) = self.clean else { return Some("чистой копии ещё нет") };
        if clean.writes != writes {
            return Some("на диск писали после чистой копии");
        }
        // Копия точки прежней машины годится, если нынешнюю подняли из точки не раньше.
        let own = if clean.term == self.term { self.settings.relocate / 2 } else { 0 };
        if clean.epoch > self.since.unwrap_or_default().saturating_add(own) {
            return Some("чистая копия снята поздно: цепочка у неё немногим короче");
        }
        (!self.parked).then_some("стоянки портов нет: переезд оборвал бы соединения")
    }

    /// Проверка чистой копии кончилась; `stays` — почему после неё не переехать.
    fn checked(&mut self, now: Duration, stays: Option<&'static str>) -> Vec<Action> {
        self.copying = None;
        let stay = stays.filter(|_| std::mem::take(&mut self.leaving)).map(Action::Stay);
        let next = if matches!(self.step, Step::Leave) { self.leave(now) } else { Vec::new() };
        stay.into_iter().chain(next).collect()
    }

    /// Эпоха выпущена: переезд, если его время, или следующая. Пока чистую копию проверяют, новой эпохи нет: переезжают
    /// из этой точки, и более поздней быть не должно.
    fn leave(&mut self, now: Duration) -> Vec<Action> {
        if self.leaving && self.copying.is_some() {
            return self.go(Step::Leave);
        }
        if !std::mem::take(&mut self.leaving) {
            return self.next_epoch(now);
        }
        if self.silent.is_some() {
            let next = self.next_epoch(now);
            return [Action::Stay("воркер машины молчит")].into_iter().chain(next).collect();
        }
        self.fence(true)
    }

    /// Точка этой эпохи готова, и машина та же: она E_last. Первая без базовой — базовая, в окне она закрывает его.
    /// `counted` — счёт записей на диск после снимка.
    fn confirm(&mut self, epoch: u64, point: PointId, counted: Option<u64>) -> Vec<Action> {
        self.depth = self.depth.saturating_add(1);
        (self.stuck, self.lost, self.raised, self.moving) = (0, 0, false, false);
        // До снимка и после него счёт один: что на дисках точки, известно точно (ADR-0023).
        let known = self.writes.take().filter(|writes| self.settings.relocate > 0 && counted == Some(*writes));
        let recount = known.map(|writes| Action::Recount { point: point.clone(), writes });
        let kept = Kept { epoch, point, depth: self.depth };
        let closing = self.compaction.take();
        if std::mem::take(&mut self.inherited) && closing.is_none() {
            self.base = None;
        }
        let mut actions = Vec::new();
        let stands = epoch.saturating_sub(*self.since.get_or_insert(epoch.saturating_sub(1)));
        if closing.is_some() && self.settings.relocate > 0 && stands >= self.settings.relocate {
            let stays = self.stays(known);
            self.leaving = stays.is_none();
            actions.extend(stays.map(Action::Stay));
        }
        if let Some(window) = closing {
            self.generations = if window.kind == Kind::Full { 0 } else { self.generations + 1 };
            // Удаление старой базовой уходит вместе с Release и его не ждёт: новая уже подтверждена.
            actions.extend(self.base.take().map(|old| Action::RemovePoint(old.point)));
            self.last = None;
        }
        if self.base.is_none() {
            (self.base, self.chain) = (Some(kept.clone()), 0);
        } else {
            self.chain += 1;
        }
        let previous = self.last.replace(kept).map(|old| old.point);
        actions.extend(self.go(Step::Release { epoch, previous }));
        if let Some(recount) = recount {
            self.copying = Some(recount.clone());
            actions.push(recount);
        }
        actions
    }

    /// Набралось ли в поколении столько точек, чтобы простой его кончил. Пустое не кончает никогда.
    fn idle_counts(&self) -> bool {
        self.chain >= self.settings.idle_from.max(1)
    }

    /// Поколение кончилось: по эпохам или по слоям — после failover на следующей машине нужен ещё один.
    fn due(&self) -> bool {
        self.chain >= self.settings.generation || self.depth.saturating_add(2) >= self.settings.layers
    }

    /// Полное окно — по счёту поколений или когда следующему поколению над новой базовой не хватит слоёв.
    fn kind(&self, reason: Reason) -> Kind {
        let Some(base) = &self.base else { return Kind::Full };
        let worn = match reason {
            Reason::Epochs => self.settings.full_every,
            Reason::Idle => self.settings.full_idle,
        };
        let next = base.depth.saturating_add(2).saturating_add(self.settings.generation);
        let full = self.generations + 1 >= worn || next >= self.settings.layers;
        if full { Kind::Full } else { Kind::Generation }
    }

    fn open(&mut self, reason: Reason) -> Vec<Action> {
        let kind = self.kind(reason);
        self.compaction = Some(Compaction { kind, reason });
        self.probe()
    }

    /// Машина могла умереть прямо перед окном: пока не ответит, все точки целы (ADR-0005).
    fn probe(&mut self) -> Vec<Action> {
        self.go(Step::Probe { upto: self.epoch })
    }

    /// Удаляет точки. E_last отступает к базовой, а в полном окне её нет.
    fn compact(&mut self) -> Vec<Action> {
        if self.compaction.is_some_and(|window| window.kind == Kind::Full) {
            (self.base, self.last) = (None, None);
        } else {
            self.last.clone_from(&self.base);
        }
        self.chain = 0;
        self.go(Step::Compact { upto: self.epoch })
    }

    /// Точка не готова за срок из-за слоёв: окно, а вторая такая подряд — полное.
    fn overdue(&mut self) -> Vec<Action> {
        self.stuck += 1;
        match &mut self.compaction {
            Some(window) => {
                if self.stuck >= 2 {
                    window.kind = Kind::Full;
                }
                self.probe()
            }
            None => self.open(Reason::Epochs),
        }
    }

    /// Выдержка на слияние вышла: всё выше базовой точки теперь один слой, если воркеру было что сливать.
    fn merged(&mut self) -> Vec<Action> {
        if self.depth >= LONGEST {
            self.depth = self.base.as_ref().map_or(0, |base| base.depth) + 1;
        }
        self.seal()
    }

    /// Вызов текущего шага. В SUSPECT нет вызова Release и новых шагов окна.
    fn call(&self) -> Option<Action> {
        let term = self.term;
        match self.step {
            Step::GiveUp { .. } => Some(Action::GiveUp),
            _ if self.silent.is_some() && self.compaction.is_some() => None,
            Step::Ready { ref point, late: true, .. } => Some(Action::Explain { point: point.clone() }),
            Step::Probe { upto } => Some(Action::Probe { upto }),
            Step::Compact { upto } => {
                Some(Action::Compact { keep: self.base.as_ref().map(|base| base.point.clone()), upto })
            }
            Step::Prepare => Some(Action::Prepare),
            Step::Seal { epoch } => Some(Action::Seal { term, epoch }),
            Step::Capture { epoch } => Some(Action::Capture { term, epoch }),
            Step::Confirm { epoch, .. } => Some(Action::Status { epoch }),
            Step::Release { epoch, .. } if self.silent.is_none() => {
                Some(Action::Release { term, epoch, run: self.run.clone() })
            }
            Step::Fence => self.last.clone().map(|Kept { epoch, point, .. }| Action::Fence { term, epoch, point }),
            Step::Restore => self.last.clone().map(|Kept { epoch, point, .. }| Action::Restore { term, epoch, point }),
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
        if self.silent.is_none() && self.due() {
            return self.open(Reason::Epochs);
        }
        self.idle_at = now.checked_add(self.settings.idle);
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
        let past = |at: Duration| at <= now;
        if matches!(self.step, Step::Window { until } if past(until)) {
            actions.extend(self.seal());
        } else if matches!(self.step, Step::Merge { until } if past(until)) && self.silent.is_none() {
            actions.extend(self.merged());
        } else if self.silent.is_none()
            && let Step::Ready { until: Some(until), late: late @ false, .. } = &mut self.step
            && past(*until)
        {
            *late = true;
            self.retry_at = None;
            actions.extend(self.call());
        } else if matches!(self.step, Step::Idle)
            && self.idle_counts()
            && self.silent.is_none()
            && self.idle_at.is_some_and(past)
        {
            actions.extend(self.open(Reason::Idle));
        } else if self.retry_at.is_some_and(|at| at <= now) {
            self.retry_at = None;
            actions.extend(self.call());
        }
        actions
    }
}

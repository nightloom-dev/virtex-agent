//! Шаги failover одной машины (SPEC §3.3, ADR-0006, ADR-0017) поверх действий [`crate::failover`]. Любой шаг повторяется с
//! начала: прочитанное о старой машине помнится, события `FailoverStep` пишутся по разу на поколение.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use contracts::lazarus::event::What;
use contracts::lazarus::failover_step::Step;
use contracts::lazarus::{FailoverStep, PromoteRequest, StatusAnswer, StatusRequest, WindowKind};
use tokio::time::Instant;
use tonic::{Code, Status};
use virtax::{DiskId, Phase, PublicPort};

use crate::alarms::{Alarms, Cause};
use crate::cloud::{self, Failure, STANDBY, WORKER};
use crate::failover::{Clean, Decision, Raise, UNIT};
use crate::fleet::{Common, Place, lock};
use crate::machine::UNSEEN;
use crate::past::{self, Midway};
use crate::unit::{ask, taken, within};

/// Один failover: что решено и что уже сделано.
pub(crate) struct Recovery {
    pub(crate) unit: String,
    /// Старая машина.
    pub(crate) old: String,
    /// Воркер, на котором поднимать.
    pub(crate) to: String,
    /// Резервный воркер после подъёма.
    pub(crate) standby: String,
    /// `boot_id` машины в `E_last`: поднятая из неё помнит тот же.
    pub(crate) boot_id: String,
    pub(crate) term: u64,
    /// E_last и её точка.
    pub(crate) epoch: u64,
    pub(crate) point: String,
    /// Незакрытое окно, в котором потеряли машину.
    pub(crate) window: Option<WindowKind>,
    /// Плановый переезд (ADR-0023), а не отказ: прежний воркер, и поднимают на нём один раз. Не вышло — машина потеряна, и
    /// следующее поколение идёт по ADR-0006.
    pub(crate) planned: bool,
    pub(crate) place: Arc<Mutex<Place>>,
    pub(crate) alarms: Alarms,
    pub(crate) memo: Mutex<Memo>,
}

#[derive(Default)]
pub(crate) struct Memo {
    /// Что было у старой машины.
    record: Option<Record>,
    /// Новая машина.
    made: String,
    /// Её старт отменил кластер, и удаляем её мы: пропажа — не конец защиты.
    removing: bool,
    /// Последний записанный в журнал шаг.
    told: i32,
    /// С какого момента шаг не выходит.
    failing: Option<Instant>,
    /// С какого момента остановленную машину не удалить: она ещё не остановилась.
    lingers: Option<Instant>,
    /// Старая машина не удалена, а отделена (ADR-0022).
    detached: bool,
    /// Чистая копия с содержимым этой точки. Только на первую попытку: дальше диски самой точки, они верны всегда.
    clean: Option<Clean>,
    /// Этот failover начал прошлый запуск: он мог уже начать и эпохи новой машины.
    inherited: bool,
}

impl Memo {
    /// Failover прошлого запуска: прочитанное о старой машине — в метках решения. Приговор он записал раньше, чем тронул
    /// старую машину; пока она есть, мог и не успеть, и тогда приговор повторяется.
    pub(crate) fn of(midway: Midway) -> Self {
        let record = Record { disks: midway.disks, ports: midway.ports };
        let told = if midway.fenced { Step::Verdict } else { Step::Unspecified };
        let (detached, made) = (midway.detached, midway.made.unwrap_or_default());
        Self { record: Some(record), told: told.into(), made, detached, inherited: true, ..Self::default() }
    }

    /// Переезд на чистую копию `clean`; `before` — прошлый, который новую машину так и не создал: старой уже нет, и что
    /// у неё было, помнит он.
    pub(crate) fn new(clean: Option<Clean>, before: Option<&Recovery>) -> Self {
        let record = before.and_then(|before| lock(&before.memo).record.clone());
        Self { clean, record, ..Self::default() }
    }
}

#[derive(Clone, Default)]
struct Record {
    /// По именам блоков.
    disks: BTreeMap<String, DiskId>,
    ports: Vec<PublicPort>,
}

/// Поднятая машина.
pub(crate) struct Raised {
    pub(crate) machine: String,
    /// Диски машины, на смену которой она поднята; отделённая удаляется вместе со своими, и здесь их нет.
    /// Не создана, и `machine` прежняя — копии, что для неё сделали.
    pub(crate) disks: Vec<DiskId>,
    /// Ответ её агента; `None` — машина остановилась или пропала, не дождавшись его.
    pub(crate) status: Option<StatusAnswer>,
    /// Выше этого номера начинать её эпохи.
    pub(crate) epoch: u64,
}

impl Recovery {
    /// Пишет шаг в журнал, если его там ещё нет.
    pub(crate) fn tell(&self, common: &Common, step: Step) {
        let mut memo = lock(&self.memo);
        if memo.told >= step as i32 {
            return;
        }
        memo.told = step as i32;
        let machine = if step >= Step::Created { memo.made.clone() } else { String::new() };
        let told =
            FailoverStep { step: step.into(), term: self.term, epoch: self.epoch, machine, planned: self.planned };
        common.journal.record(&self.unit, What::Failover(told));
    }

    /// Кончился шаг автомата. Отказ, который не проходит дольше срока вызова или не пройдёт сам, — тревога.
    pub(crate) fn settle<T>(&self, common: &Common, done: &Result<T, Failure>) {
        let mut memo = lock(&self.memo);
        let Err(failure) = done else {
            memo.failing = None;
            self.alarms.set(Cause::Failover, None);
            return;
        };
        let since = *memo.failing.get_or_insert_with(Instant::now);
        let (Failure::Retry(why) | Failure::Refused(why)) = failure;
        if matches!(failure, Failure::Refused(_)) || since.elapsed() >= common.settings.cloud_timeout {
            self.alarms.set(Cause::Failover, Some(why.clone()));
        }
    }

    /// Уводит порты на стоянку, если она есть. Не вышло — тревога и дальше: потерять соединения лучше, чем машину.
    async fn park(&self, common: &Common, ports: &[PublicPort]) {
        if ports.is_empty() {
            return;
        }
        let (cloud, limit) = (common.cloud.failover(), common.settings.cloud_timeout);
        let nets: Vec<_> = ports.iter().filter_map(|port| port.to.as_ref()).map(|to| to.net.clone()).collect();
        let moved = async {
            let Some(parking) = within(limit, cloud.parked(&nets)).await? else {
                return Err(Failure::Refused("no parking machine".to_owned()));
            };
            for port in ports {
                within(limit, cloud.move_port(port, &parking)).await?;
            }
            Ok(())
        };
        if let Err(Failure::Retry(why) | Failure::Refused(why)) = moved.await {
            let text = format!("ports are not parked, client connections will be reset: {why}");
            self.alarms.set(Cause::Parking, Some(text));
        }
    }

    /// Старая машина осталась в кластере, но без карт.
    pub(crate) fn detached(&self) -> bool {
        lock(&self.memo).detached
    }

    /// Решение, `Stop`, порты на стоянку, `Remove`, а не выходит — снятые карты (ADR-0022). `Some` — защиту кончили раньше
    /// решения, и ничего из этого не сделано: это общая проверка всех причин failover (ADR-0021). Запись старой машины
    /// помнится с решения: после переводов и удаления портов у машины уже нет.
    pub(crate) async fn fence(&self, common: &Common) -> Result<Option<&'static str>, Failure> {
        let (cloud, limit) = (common.cloud.failover(), common.settings.cloud_timeout);
        let known = lock(&self.memo).record.clone();
        let record = match known {
            Some(record) => record,
            None => {
                let machine = within(limit, common.cloud.machine(&self.old)).await?;
                // Решение этого поколения могло записаться, а ответ потеряться.
                if let Some(why) = cloud::unprotected(machine.as_ref())
                    && within(limit, cloud.decision(&self.point)).await? < Some(self.term)
                {
                    return Ok(Some(why));
                }
                let blocks = machine.iter().flat_map(|now| now.shape.blocks());
                let disks = blocks.map(|block| (block.name.clone(), block.disk.clone())).collect();
                let ports = within(limit, cloud.ports(&self.old)).await?;
                Record { disks, ports }
            }
        };
        // Приговор показывают уже записанным: убитый между ними оставил бы его без решения, и новый запуск выбрал бы точку
        // новее названной.
        within(limit, cloud.decide(&self.point, &self.decision(&record.ports))).await?;
        self.tell(common, Step::Verdict);
        lock(&self.memo).record = Some(record.clone());
        within(limit, cloud.stop(&self.old)).await?;
        self.park(common, &record.ports).await;
        if self.expel(common, &self.old).await? {
            lock(&self.memo).detached = true;
        }
        self.tell(common, Step::Fenced);
        Ok(None)
    }

    /// Удаляет машину после `Stop`, а долго не выходит — снимает с неё карты (ADR-0022): тогда `true`.
    async fn expel(&self, common: &Common, machine: &str) -> Result<bool, Failure> {
        let (cloud, limit) = (common.cloud.failover(), common.settings.cloud_timeout);
        if within(limit, cloud.remove(machine)).await? {
            return Ok(false);
        }
        let since = *lock(&self.memo).lingers.get_or_insert_with(Instant::now);
        if since.elapsed() < common.settings.remove_within {
            return Err(Failure::Retry("the old machine has not stopped yet".to_owned()));
        }
        within(limit, cloud.detach(machine, &self.unit)).await?;
        common.detached.notify_one();
        Ok(true)
    }

    /// Переезд отступается от `Create`, который повтором не исправить: отказ окончательный, не проходит дольше срока
    /// вызова или воркер умер. Машина до переезда была здорова, и ждать, как после отказа, ей незачем.
    fn abandons(&self, common: &Common, why: &Failure) -> bool {
        let since = lock(&self.memo).failing;
        let long = since.is_some_and(|since| since.elapsed() >= common.settings.cloud_timeout);
        self.planned && (long || matches!(why, Failure::Refused(_)) || common.gone(&self.to))
    }

    fn decision(&self, ports: &[PublicPort]) -> Decision {
        let ports = ports.iter().filter_map(|port| {
            let to = port.to.as_ref()?;
            Some((port.id.to_string(), (to.net.clone(), to.port)))
        });
        Decision {
            term: self.term,
            unit: self.unit.clone(),
            to: self.to.clone(),
            standby: self.standby.clone(),
            window: self.window,
            ports: ports.collect(),
            end: None,
        }
    }

    /// Окно, в котором потеряли машину, закрыто: журнал об этом сказал, и новый запуск второй раз не скажет.
    pub(crate) async fn close_window(&self, common: &Common) -> Result<(), Failure> {
        let cloud = common.cloud.failover();
        let record = lock(&self.memo).record.clone().unwrap_or_default();
        if cloud.decision(&self.point).await? != Some(self.term) {
            return Ok(());
        }
        cloud.decide(&self.point, &Decision { window: None, ..self.decision(&record.ports) }).await
    }

    /// Новая машина, если её уже создали.
    pub(crate) fn made(&self) -> Option<String> {
        Some(lock(&self.memo).made.clone()).filter(|made| !made.is_empty())
    }

    /// Почему поднимать больше незачем: новую машину человек снял с защиты или удалил (ADR-0021).
    pub(crate) async fn called_off(&self, common: &Common) -> Result<Option<&'static str>, Failure> {
        let Some(made) = self.made() else { return Ok(None) };
        let now = within(common.settings.cloud_timeout, common.cloud.machine(&made)).await?;
        let mut memo = lock(&self.memo);
        if now.is_none() && std::mem::take(&mut memo.removing) {
            memo.made.clear();
            return Ok(None);
        }
        Ok(cloud::unprotected(now.as_ref()))
    }

    /// Диски, машина, порты, агент, `Promote`. Поднятая машина, потерянная до конца, тоже результат: что с ней делать,
    /// решает автомат.
    pub(crate) async fn restore(&self, common: &Common) -> Result<Raised, Failure> {
        let (cloud, limit) = (common.cloud.failover(), common.settings.cloud_timeout);
        let record = lock(&self.memo).record.clone();
        let record = record.ok_or_else(|| Failure::Refused("restore without a failover decision".to_owned()))?;
        // Старую машину мог удалить прошлый запуск, не успев об этом сказать.
        self.tell(common, Step::Fenced);
        let clean = lock(&self.memo).clean.take();
        let copying = cloud.copy_disks(&self.point, self.term, &record.disks, clean.as_ref());
        let copies = within(limit, copying).await?;
        self.tell(common, Step::Disks);
        // `Create`, от которого отступился переезд, мог исполниться и потом: пока та машина есть, адрес занят.
        for late in within(limit, cloud.raised(&self.point)).await? {
            if past::unit(&late) == self.unit && cloud::term(&late.labels) < self.term {
                within(limit, cloud.stop(late.id.as_ref())).await?;
                self.expel(common, late.id.as_ref()).await?;
            }
        }
        let marks = [(STANDBY, self.standby.as_str()), (WORKER, self.to.as_str()), (UNIT, self.unit.as_str())];
        let how = Raise { on: &self.to, term: self.term, e_last: self.epoch, marks: &marks };
        // Созданную узнаём по id: метки, по которым её нашёл бы кластер, человек мог заменить.
        let raised = async {
            match self.made() {
                Some(made) => Ok(made),
                None => within(limit, cloud.raise(&self.point, &copies, &how)).await,
            }
        };
        let machine = match raised.await {
            Err(why) if self.abandons(common, &why) => {
                tracing::warn!(unit = self.unit, ?why, "переезд: новую машину не создать");
                // Она могла и появиться, а пропал только ответ.
                let raised = within(limit, cloud.raised(&self.point)).await?;
                let Some(made) = raised.iter().find(|made| cloud::term(&made.labels) == self.term) else {
                    // Копии остались без машины: уйдут вместе с дисками старой.
                    let disks = copies.into_values().collect();
                    return Ok(Raised { machine: self.old.clone(), disks, status: None, epoch: 0 });
                };
                made.id.to_string()
            }
            made => made?,
        };
        lock(&self.memo).made.clone_from(&machine);
        lock(&self.place).machine.clone_from(&machine);
        // В `Status` машина, её воркер и будущий резервный меняются вместе (ADR-0006).
        common.journal.update(&self.unit, |unit, _| {
            unit.machine.clone_from(&machine);
            unit.worker.clone_from(&self.to);
            unit.standby.clone_from(&self.standby);
        });
        self.tell(common, Step::Created);
        for port in &record.ports {
            within(limit, cloud.move_port(port, &machine)).await?;
        }
        self.tell(common, Step::Ports);
        let raised = |status, epoch| {
            let disks = record.disks.values().filter(|_| !self.detached()).cloned().collect();
            Raised { machine: machine.clone(), disks, status, epoch }
        };
        let up = async {
            match self.start(common, &machine, &record.ports).await? {
                true => self.agent(common, &machine).await,
                false => Ok(None),
            }
        };
        let up = tokio::select! {
            up = up => up,
            () = self.dies(common) => Ok(None),
        };
        if let (Err(why), true) = (&up, self.planned) {
            tracing::warn!(unit = self.unit, machine, ?why, "переезд: новую машину не поднять");
            return Ok(raised(None, 0));
        }
        let Some(status) = up? else { return Ok(raised(None, 0)) };
        if status.boot_id != self.boot_id {
            return Ok(raised(Some(status), 0));
        }
        self.tell(common, Step::Running);
        if let Some(rebooted) = self.promote(common, &machine).await? {
            return Ok(raised(Some(rebooted), 0));
        }
        self.tell(common, Step::Promoted);
        let points = within(limit, common.cloud.points(&machine)).await?;
        let unseen = if lock(&self.memo).inherited { UNSEEN } else { 0 };
        let epoch = taken(&points, &status, self.epoch) + unseen;
        Ok(raised(Some(status), epoch))
    }

    /// Ждёт `running`. `false` — машина остановилась: её не запускают и не запустят. Отменённый кластером старт — машину
    /// удалить: иначе повтор найдёт её же.
    async fn start(&self, common: &Common, machine: &str, ports: &[PublicPort]) -> Result<bool, Failure> {
        let (cloud, limit) = (common.cloud.failover(), common.settings.cloud_timeout);
        let start_within = common.settings.start_within;
        let started = within(start_within + limit, cloud.running(machine, start_within)).await;
        // Машину переезда не удаляем: по её записи следующее поколение узнаёт, что защиту не кончили.
        if self.planned {
            return started.map(|()| true);
        }
        let why = started.as_ref().err().map(|(Failure::Retry(why) | Failure::Refused(why))| why.clone());
        // Срок уже выждан: тревога сразу.
        if why.is_some() {
            self.alarms.set(Cause::Failover, why);
        }
        if matches!(started, Err(Failure::Refused(_))) {
            // Снятую с защиты или удалённую человеком увидит повтор шага.
            let now = within(limit, common.cloud.machine(machine)).await?;
            if cloud::unprotected(now.as_ref()).is_none() {
                lock(&self.memo).removing = true;
                // Удаление сняло бы у портов цель.
                self.park(common, ports).await;
                within(limit, cloud.remove(machine)).await?;
            }
        } else if started.is_err() {
            // Ещё не запущенная тоже `stopped`, но хотят от неё `running`.
            let now = within(limit, common.cloud.machine(machine)).await?;
            if now.is_some_and(|now| now.phase == Phase::Stopped && now.wanted == Phase::Stopped) {
                return Ok(false);
            }
        }
        started.map(|()| true)
    }

    /// Кончается, когда кластер счёл мёртвым воркер, на котором поднимают машину переезда.
    async fn dies(&self, common: &Common) {
        while !self.planned || !common.gone(&self.to) {
            tokio::time::sleep(common.settings.poll).await;
        }
    }

    /// Даёт новой машине агента и дожидается его ответа. `None` — на воркере её нет (ADR-0022).
    async fn agent(&self, common: &Common, machine: &str) -> Result<Option<StatusAnswer>, Failure> {
        let mut last = "the cluster did not answer".to_owned();
        let answered = async {
            loop {
                let tried = async {
                    common.cloud.add_guest(machine).await?;
                    let asked = ask(common, &self.alarms, &self.to, machine, &StatusRequest {}).await;
                    asked.map_err(|e| {
                        Failure::Retry(format!("the agent of the new machine does not answer: {}", e.message()))
                    })
                };
                match tried.await {
                    Ok(status) => return Some(status),
                    Err(Failure::Retry(why) | Failure::Refused(why)) => last = why,
                }
                if self.alarms.absent(&self.to, common.settings.agent_gone).is_some() {
                    return None;
                }
                tokio::time::sleep(common.settings.machine.retry).await;
            }
        };
        let answered = tokio::time::timeout(common.settings.arm_within, answered).await;
        answered.map_err(|_| Failure::Retry(last))
    }

    /// Выпускает удержанное в `E_last`. Отказ «эпоха не та» при том же `boot_id` значит, что выпускать нечего: агента
    /// перезапускали между `Seal` и снимком, и очередь той эпохи пропала вместе с ним (ADR-0016). `Some` — ответ агента с
    /// другим `boot_id`: машина успела перезагрузиться.
    async fn promote(&self, common: &Common, machine: &str) -> Result<Option<StatusAnswer>, Failure> {
        let asked = PromoteRequest { term: self.term, epoch: self.epoch };
        let failed = |status: Status| Failure::Retry(format!("Promote failed: {}", status.message()));
        match ask(common, &self.alarms, &self.to, machine, &asked).await {
            Ok(_) => Ok(None),
            Err(refusal) if refusal.code() == Code::FailedPrecondition => {
                let now = ask(common, &self.alarms, &self.to, machine, &StatusRequest {}).await.map_err(failed)?;
                Ok((now.boot_id != self.boot_id).then_some(now))
            }
            Err(status) => Err(failed(status)),
        }
    }
}

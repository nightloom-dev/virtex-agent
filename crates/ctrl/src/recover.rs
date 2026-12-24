//! Шаги failover одной машины (SPEC §3.3, ADR-0006, ADR-0017) поверх действий [`crate::failover`]. Любой шаг повторяется с
//! начала: прочитанное о старой машине помнится, события `FailoverStep` пишутся по разу на поколение.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use contracts::lazarus::event::What;
use contracts::lazarus::failover_step::Step;
use contracts::lazarus::{FailoverStep, PromoteRequest, StatusAnswer, StatusRequest};
use tokio::time::Instant;
use tonic::Code;
use virtax::{DiskId, PublicPort};

use crate::alarms::{Alarms, Cause};
use crate::cloud::{Failure, STANDBY};
use crate::failover::{Raise, UNIT};
use crate::fleet::{Common, Place, lock};
use crate::unit::within;

/// Один failover: что решено и что уже сделано.
pub(crate) struct Recovery {
    pub(crate) unit: String,
    /// Старая машина и её воркер.
    pub(crate) old: String,
    pub(crate) from: String,
    /// Резервный воркер.
    pub(crate) to: String,
    pub(crate) term: u64,
    /// E_last и её точка.
    pub(crate) epoch: u64,
    pub(crate) point: String,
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
    /// Последний записанный в журнал шаг.
    told: i32,
    /// С какого момента шаг не выходит.
    failing: Option<Instant>,
}

#[derive(Clone)]
struct Record {
    disks: Vec<DiskId>,
    ports: Vec<PublicPort>,
}

/// Поднятая машина.
pub(crate) struct Raised {
    pub(crate) machine: String,
    pub(crate) status: StatusAnswer,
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
        let told = FailoverStep { step: step.into(), term: self.term, epoch: self.epoch, machine };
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

    /// Запись старой машины, прочитанная до решения. Общий шаг всех причин failover: проверке, не остановили ли машину
    /// намеренно (ADR-0021), место здесь. Читается один раз: после переводов и удаления портов у машины уже нет.
    async fn lost(&self, common: &Common) -> Result<Record, Failure> {
        if let Some(record) = lock(&self.memo).record.clone() {
            return Ok(record);
        }
        let limit = common.settings.cloud_timeout;
        let machine = within(limit, common.cloud.machine(&self.old)).await?;
        let disks = machine.iter().flat_map(|now| now.shape.blocks().map(|block| block.disk.clone())).collect();
        let ports = within(limit, common.cloud.failover().ports(&self.old)).await?;
        let record = Record { disks, ports };
        lock(&self.memo).record = Some(record.clone());
        Ok(record)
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
                return Err(Failure::Refused("стоянки нет".to_owned()));
            };
            for port in ports {
                within(limit, cloud.move_port(port, &parking)).await?;
            }
            Ok(())
        };
        if let Err(Failure::Retry(why) | Failure::Refused(why)) = moved.await {
            let text = format!("порты без стоянки, соединения оборвутся: {why}");
            self.alarms.set(Cause::Parking, Some(text));
        }
    }

    /// Решение, `Stop`, порты на стоянку, `Remove`.
    pub(crate) async fn fence(&self, common: &Common) -> Result<(), Failure> {
        let (cloud, limit) = (common.cloud.failover(), common.settings.cloud_timeout);
        let record = self.lost(common).await?;
        within(limit, cloud.decide(&self.point, self.term)).await?;
        within(limit, cloud.stop(&self.old)).await?;
        self.park(common, &record.ports).await;
        within(limit, cloud.remove(&self.old)).await?;
        self.tell(common, Step::Fenced);
        Ok(())
    }

    /// Диски, машина, порты, агент, `Promote`, старые диски.
    pub(crate) async fn restore(&self, common: &Common) -> Result<Raised, Failure> {
        let (cloud, limit) = (common.cloud.failover(), common.settings.cloud_timeout);
        let record = self.lost(common).await?;
        let copies: BTreeMap<_, _> = within(limit, cloud.copy_disks(&self.point, self.term)).await?;
        self.tell(common, Step::Disks);
        let marks = [(STANDBY, self.from.as_str()), (UNIT, self.unit.as_str())];
        let how = Raise { on: &self.to, term: self.term, e_last: self.epoch, marks: &marks };
        let raised = cloud.raise(&self.point, &copies, &how);
        let machine = within(limit, raised).await?;
        lock(&self.memo).made.clone_from(&machine);
        lock(&self.place).machine.clone_from(&machine);
        common.journal.update(&self.unit, |unit, _| unit.machine.clone_from(&machine));
        self.tell(common, Step::Created);
        for port in &record.ports {
            within(limit, cloud.move_port(port, &machine)).await?;
        }
        self.tell(common, Step::Ports);
        self.start(common, &machine, &record.ports).await?;
        let status = self.agent(common, &machine).await?;
        self.tell(common, Step::Running);
        self.promote(common, &machine).await?;
        self.tell(common, Step::Promoted);
        for disk in &record.disks {
            within(limit, cloud.remove_disk(disk.as_ref())).await?;
        }
        Ok(Raised { machine, status })
    }

    /// Ждёт `running`. Отменённый кластером старт — машину удалить: иначе повтор найдёт её же.
    async fn start(&self, common: &Common, machine: &str, ports: &[PublicPort]) -> Result<(), Failure> {
        let (cloud, limit) = (common.cloud.failover(), common.settings.cloud_timeout);
        let start_within = common.settings.start_within;
        let started = within(start_within + limit, cloud.running(machine, start_within)).await;
        let why = started.as_ref().err().map(|(Failure::Retry(why) | Failure::Refused(why))| why.clone());
        // Срок уже выждан: тревога сразу.
        if why.is_some() {
            self.alarms.set(Cause::Failover, why);
        }
        if matches!(started, Err(Failure::Refused(_))) {
            // Удаление сняло бы у портов цель.
            self.park(common, ports).await;
            within(limit, cloud.remove(machine)).await?;
        }
        started
    }

    /// Даёт новой машине агента и дожидается его ответа.
    async fn agent(&self, common: &Common, machine: &str) -> Result<StatusAnswer, Failure> {
        let mut last = "кластер не ответил".to_owned();
        let answered = async {
            loop {
                let tried = async {
                    common.cloud.add_guest(machine).await?;
                    let limit = common.settings.agent_timeout;
                    let asked = common.link.call(&self.to, machine, &StatusRequest {}, limit).await;
                    asked.map_err(|e| Failure::Retry(format!("агент новой машины молчит: {}", e.message())))
                };
                match tried.await {
                    Ok(status) => return status,
                    Err(Failure::Retry(why) | Failure::Refused(why)) => last = why,
                }
                tokio::time::sleep(common.settings.machine.retry).await;
            }
        };
        let answered = tokio::time::timeout(common.settings.arm_within, answered).await;
        answered.map_err(|_| Failure::Retry(last))
    }

    /// Выпускает удержанное в `E_last`. Отказ «эпоха не та» значит, что выпускать нечего: агента перезапускали между
    /// `Seal` и снимком, и очередь той эпохи пропала вместе с ним (ADR-0016). Точка при этом годна.
    async fn promote(&self, common: &Common, machine: &str) -> Result<(), Failure> {
        let asked = PromoteRequest { term: self.term, epoch: self.epoch };
        match common.link.call(&self.to, machine, &asked, common.settings.agent_timeout).await {
            Err(status) if status.code() != Code::FailedPrecondition => {
                Err(Failure::Retry(format!("Promote не прошёл: {}", status.message())))
            }
            _ => Ok(()),
        }
    }
}

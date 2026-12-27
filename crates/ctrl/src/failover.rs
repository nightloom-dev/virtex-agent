//! Действия failover над кластером (ADR-0006, ADR-0017); порядок задаёт вызывающий. Правила те же, что в [`crate::cloud`]:
//! сначала читаем, потом меняем, «уже сделано» — успех. Сроков у действий нет, кроме [`Failover::running`]: их ставит
//! вызывающий. Метки и догадки о virtax — docs/modules/ctrl.md.

use std::collections::BTreeMap;
use std::time::Duration;

use contracts::lazarus::WindowKind;
use virtax::{
    Bytes, Conflict, Device, Disk, DiskId, DiskState, Doing, Egress, Error, Machine, Net, Phase, Point, PublicPort,
    Size, Target,
};

use crate::cloud::{self, BOOT_ID, EPOCH, Failure, TERM, Virtax, fitting, found, own};

/// Эпоха `E_last` на машине, поднятой из её точки.
pub(crate) const E_LAST: &str = "lazarus.e_last";
/// Решение на точке `E_last`: поколение, ради которого её выбрали. С этого же начинаются метки остального [`Decision`].
pub(crate) const DECIDED: &str = "lazarus.failover";
/// Из какой точки сделаны копия диска и новая машина: `term` у разных защищаемых машин совпадает.
pub(crate) const FROM: &str = "lazarus.point";
/// Номер блока точки у копии его диска; у чистой копии — имя блока.
const BLOCK: &str = "lazarus.block";
/// Id защиты на поднятой машине: у неё самой id уже другой.
pub const UNIT: &str = "lazarus.unit";
/// Метка машины-стоянки, её диска и сети.
const PARKING: (&str, &str) = ("lazarus", "parking");
/// Метка старой машины без карт, которую осталось удалить (ADR-0022).
const DETACHED: (&str, &str) = ("lazarus", "detached");
/// Метка чистой копии диска (ADR-0023).
const CLEAN: (&str, &str) = ("lazarus", "clean");
/// Счёт записей на диск, при котором снята чистая копия.
const WRITES: &str = "lazarus.writes";
/// Имя машин-стоянок и их сети.
const PARKING_NAME: &str = "lazarus-parking";

/// Поколение, с которым на точке записано решение о failover; `None` — решения нет.
pub fn decided(labels: &BTreeMap<String, String>) -> Option<u64> {
    labels.get(DECIDED)?.parse().ok()
}

/// Отделена ли машина с этими метками ([`Failover::detach`]): для защиты её больше нет.
pub(crate) fn detached(labels: &BTreeMap<String, String>) -> bool {
    let (key, value) = DETACHED;
    labels.get(key).is_some_and(|mark| mark == value)
}

/// Чистая копия дисков машины: чья она и что на ней (ADR-0023).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clean {
    /// Id защиты.
    pub unit: String,
    /// Счёт записей живёт с памятью машины: у другой загрузки то же число — другое содержимое.
    pub boot_id: String,
    pub writes: u64,
}

impl Clean {
    /// Id защиты, чья это чистая копия.
    pub(crate) fn of(disk: &Disk) -> Option<&String> {
        let (key, value) = CLEAN;
        disk.labels.get(UNIT).filter(|_| disk.labels.get(key).is_some_and(|mark| mark == value))
    }

    fn labels(&self) -> [(&'static str, String); 4] {
        let (key, value) = CLEAN;
        let writes = self.writes.to_string();
        [(key, value.to_owned()), (UNIT, self.unit.clone()), (BOOT_ID, self.boot_id.clone()), (WRITES, writes)]
    }

    fn matches(&self, disk: &Disk) -> bool {
        let same = |(key, value): &(&str, String)| disk.labels.get(*key) == Some(value);
        !matches!(disk.state, DiskState::Failed { .. }) && self.labels().iter().all(same)
    }

    /// Копия диска этого блока среди `disks`.
    fn of_block<'a>(&self, disks: &'a [Disk], block: &str) -> Option<&'a Disk> {
        let named = |disk: &&Disk| disk.labels.get(BLOCK).is_some_and(|name| name == block);
        disks.iter().filter(|disk| self.matches(disk)).find(named)
    }
}

/// Поколение и эпоха точки, с которой снята чистая копия, или самой точки.
fn taken_at(labels: &BTreeMap<String, String>) -> Option<(u64, u64)> {
    Some((cloud::term(labels), labels.get(EPOCH)?.parse().ok()?))
}

/// Чем кончился failover, если не своей базовой точкой.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    /// Попытки вышли, защита в `FAILED`: слова тревоги.
    Failed(String),
    /// После этого человек снова защитил последнюю поднятую машину такой, какая она есть.
    Protected,
}

/// Решение о failover. Кроме точки, на которой оно записано, помнить его некому: старую машину удалят, а порты уведут.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decision {
    pub term: u64,
    /// Id защиты.
    pub unit: String,
    /// Воркер, на котором поднимать, и резервный после подъёма.
    pub to: String,
    pub standby: String,
    /// Незакрытое окно, в котором потеряли машину.
    pub window: Option<WindowKind>,
    /// Порты старой машины: по id порта — её карта и номер.
    pub ports: BTreeMap<String, (String, u16)>,
    /// `None` — ещё идёт или кончился базовой точкой новой машины.
    pub end: Option<End>,
}

impl Decision {
    /// `None` — решения нет. Метки точки переходят на машину, поднятую из неё человеком, и на точки той машины: чужую
    /// копию выдаёт id точки.
    pub fn read(point: &Point) -> Option<Self> {
        let text = |key: &str| point.labels.get(&format!("{DECIDED}.{key}")).cloned();
        text("point").filter(|written| *written == point.id.to_string())?;
        let ports = point.labels.iter().filter_map(|(key, to)| {
            let id = key.strip_prefix(DECIDED)?.strip_prefix(".port.")?;
            let (net, port) = to.rsplit_once(':')?;
            Some((id.to_owned(), (net.to_owned(), port.parse().ok()?)))
        });
        Some(Self {
            term: decided(&point.labels)?,
            unit: text("unit")?,
            to: text("to")?,
            standby: text("standby")?,
            window: text("window").and_then(|kind| WindowKind::from_str_name(&kind)),
            ports: ports.collect(),
            end: text("protected").map(|_| End::Protected).or_else(|| text("failed").map(End::Failed)),
        })
    }

    fn labels(&self, point: &str) -> BTreeMap<String, String> {
        let texts = [("point", point), ("unit", &self.unit), ("to", &self.to), ("standby", &self.standby)];
        let window = self.window.map(|kind| ("window", kind.as_str_name()));
        let end = self.end.as_ref().map(|end| match end {
            End::Failed(words) => ("failed", fitting(words)),
            End::Protected => ("protected", "again"),
        });
        let texts = texts.into_iter().chain(window).chain(end);
        let texts = texts.map(|(key, text)| (format!("{DECIDED}.{key}"), text.to_owned()));
        let ports =
            self.ports.iter().map(|(id, (net, port))| (format!("{DECIDED}.port.{id}"), format!("{net}:{port}")));
        [(DECIDED.to_owned(), self.term.to_string())].into_iter().chain(texts).chain(ports).collect()
    }
}

/// Как поднимать машину из точки.
pub struct Raise<'a> {
    /// Воркер.
    pub on: &'a str,
    pub term: u64,
    /// Эпоха точки.
    pub e_last: u64,
    /// Метки защиты поверх унаследованных.
    pub marks: &'a [(&'a str, &'a str)],
}

#[tonic::async_trait]
pub trait Failover: Send + Sync {
    /// Пишет решение на точку `E_last` одним вызовом, поверх прежнего. Решение с большим `term` и кончившееся не
    /// переписываются.
    async fn decide(&self, point: &str, decision: &Decision) -> Result<(), Failure>;
    /// Дописывает к решению этого поколения, чем оно кончилось. Нет точки или решения — писать не о чем, успех.
    async fn end(&self, point: &str, term: u64, end: End) -> Result<(), Failure>;
    /// Поколение решения, записанного на точке; нет точки или решения — `None`.
    async fn decision(&self, point: &str) -> Result<Option<u64>, Failure>;
    /// Просит остановить машину силой и не ждёт: на мёртвом воркере фаза так и останется `running`.
    async fn stop(&self, machine: &str) -> Result<(), Failure>;
    /// `false` — `WrongPhase`: живой воркер машину ещё не остановил. Диски остаются.
    async fn remove(&self, machine: &str) -> Result<bool, Failure>;
    /// Снимает с машины все сетевые карты и помечает её отделённой от защиты `unit` (ADR-0022): адрес свободен, а удалить
    /// её можно и потом.
    async fn detach(&self, machine: &str, unit: &str) -> Result<(), Failure>;
    /// Отделённые машины, которые ещё не удалены.
    async fn detached(&self) -> Result<Vec<Machine>, Failure>;
    /// Диск старой машины. Звать, когда из её точек поднимать больше нечего.
    async fn remove_disk(&self, disk: &str) -> Result<(), Failure>;
    /// Готовые копии всех дисков точки по именам блоков. `old` — диски старой машины по тем же именам: имя и метки
    /// пользователя копия берёт у них, замороженный диск точки их не несёт.
    /// `clean` — чистая копия с тем же содержимым: берут с неё, а чего в ней нет — с самой точки.
    async fn copy_disks(
        &self,
        point: &str,
        term: u64,
        old: &BTreeMap<String, DiskId>,
        clean: Option<&Clean>,
    ) -> Result<BTreeMap<String, DiskId>, Failure>;
    /// Чистая копия каждого диска точки: уже сделанная или новая.
    /// Отдаёт поколение и эпоху точки, с которой снята самая поздняя из них.
    async fn copy_clean(&self, point: &str, clean: &Clean) -> Result<(u64, u64), Failure>;
    /// Удаляет чистые копии этой защиты, кроме `but`.
    async fn drop_clean(&self, unit: &str, but: Option<&Clean>) -> Result<(), Failure>;
    /// Машины всех поколений, поднятые из этой точки, кроме отделённых. Среди них может быть и поднятая человеком.
    async fn raised(&self, point: &str) -> Result<Vec<Machine>, Failure>;
    /// Id новой машины из точки и копий её дисков на воркере `on`, с именем точки, прежними адресами и закрытым
    /// выходом. Ответ не значит, что она работает.
    async fn raise(&self, point: &str, disks: &BTreeMap<String, DiskId>, how: &Raise<'_>) -> Result<String, Failure>;
    /// Ждёт фазу `running` не дольше `within`. Кластер отменил старт — сразу `Refused` с его причиной, машину остановили —
    /// сразу `Retry`.
    async fn running(&self, machine: &str, within: Duration) -> Result<(), Failure>;
    /// Публичные порты, ведущие на машину.
    async fn ports(&self, machine: &str) -> Result<Vec<PublicPort>, Failure>;
    /// Ведёт порт на `machine` с картой и номером порта из `port.to` — того, что вернул [`Failover::ports`] до переводов.
    async fn move_port(&self, port: &PublicPort, machine: &str) -> Result<(), Failure>;
    /// Id готовой машины-стоянки с картами под всеми этими именами, если такая есть; ничего не меняет.
    async fn parked(&self, nets: &[String]) -> Result<Option<String>, Failure>;
    /// Id остановленной машины-стоянки с картами под всеми этими именами; такой нет — заводит ещё одну.
    async fn parking(&self, nets: &[String]) -> Result<String, Failure>;
}

#[tonic::async_trait]
impl Failover for Virtax {
    async fn decide(&self, point: &str, decision: &Decision) -> Result<(), Failure> {
        let _turn = self.turn(point).await;
        let now = self.client.point(point).get().await?;
        if let Some(written) = decided(&now.labels).filter(|written| *written > decision.term) {
            return Err(Failure::Refused(format!("point {point} already holds the decision of term {written}")));
        }
        if Decision::read(&now).is_some_and(|written| written.term == decision.term && written.end.is_some()) {
            return Ok(());
        }
        Ok(self.write(&now, decision).await?)
    }

    async fn end(&self, point: &str, term: u64, end: End) -> Result<(), Failure> {
        let _turn = self.turn(point).await;
        let Some(now) = found(self.client.point(point).get().await)? else { return Ok(()) };
        let Some(decision) = Decision::read(&now).filter(|decision| decision.term == term) else { return Ok(()) };
        found(self.write(&now, &Decision { end: Some(end), ..decision }).await).map(drop)
    }

    async fn decision(&self, point: &str) -> Result<Option<u64>, Failure> {
        Ok(found(self.client.point(point).get().await)?.and_then(|now| decided(&now.labels)))
    }

    async fn stop(&self, machine: &str) -> Result<(), Failure> {
        let Some(now) = found(self.client.machines().get(machine).await)? else { return Ok(()) };
        if now.phase == Phase::Stopped && now.wanted == Phase::Stopped {
            return Ok(());
        }
        match self.client.machine(machine).stop().force().await {
            Err(Error::Conflict(Conflict::WrongPhase { .. })) => Ok(()),
            answer => found(answer).map(drop),
        }
    }

    async fn remove(&self, machine: &str) -> Result<bool, Failure> {
        if found(self.client.machines().get(machine).await)?.is_none() {
            return Ok(true);
        }
        match self.client.machine(machine).remove().await {
            Err(Error::Conflict(Conflict::WrongPhase { .. })) => Ok(false),
            answer => found(answer).map(|_| true),
        }
    }

    async fn detach(&self, machine: &str, unit: &str) -> Result<(), Failure> {
        let Some(now) = found(self.client.machines().get(machine).await)? else { return Ok(()) };
        for net in now.shape.nets() {
            found(self.client.machine(machine).unplug(&net.name).await)?;
        }
        // Метка — последней: по ней новый запуск контроллера карты уже не проверяет.
        let marks = [DETACHED, (UNIT, unit)].map(|(key, value)| (key.to_owned(), value.to_owned()));
        self.relabel(machine, |_, labels| labels.extend(marks)).await.map(drop)
    }

    async fn detached(&self) -> Result<Vec<Machine>, Failure> {
        let (key, value) = DETACHED;
        Ok(self.client.machines().list().label(key, value).await?)
    }

    async fn remove_disk(&self, disk: &str) -> Result<(), Failure> {
        if found(self.client.disk(disk).get().await)?.is_some() {
            found(self.client.disk(disk).remove().await)?;
        }
        Ok(())
    }

    async fn copy_disks(
        &self,
        point: &str,
        term: u64,
        old: &BTreeMap<String, DiskId>,
        clean: Option<&Clean>,
    ) -> Result<BTreeMap<String, DiskId>, Failure> {
        let kept = self.client.point(point).get().await?;
        let short = match clean {
            Some(clean) => self.clean(&clean.unit).await?,
            None => Vec::new(),
        };
        let mut copies = BTreeMap::new();
        for (number, held) in kept.disks.iter().enumerate() {
            let labels = [(TERM, term.to_string()), (FROM, point.to_owned()), (BLOCK, number.to_string())];
            let list = self.client.disks().list();
            let listed = labels.iter().fold(list, |list, (key, value)| list.label(*key, value)).await?;
            // Замороженные — диски точек, снятых уже с новой машины: метки перешли к ним от копии.
            let made = listed.into_iter().find(|d| !d.frozen && !matches!(d.state, DiskState::Failed { .. }));
            let copy = match made {
                Some(copy) => copy.id,
                None => {
                    let before = match old.get(&held.name) {
                        Some(disk) => found(self.client.disk(disk).get().await)?,
                        None => None,
                    };
                    // Старого диска уже нет — берём что есть у замороженного.
                    let before = match before {
                        Some(disk) => disk,
                        None => self.client.disk(&held.disk).get().await?,
                    };
                    let mut all = before.labels;
                    // Наши метки прошлого failover заменяются, а не копятся.
                    all.retain(|key, _| !key.starts_with("lazarus."));
                    all.extend(labels.map(|(key, value)| (key.to_owned(), value)));
                    let source = clean.and_then(|clean| clean.of_block(&short, &held.name)).map(|disk| &disk.id);
                    let mut copy = self.client.disk(source.unwrap_or(&held.disk)).copy();
                    if !before.name.is_empty() {
                        copy = copy.name(before.name);
                    }
                    all.into_iter().fold(copy, |copy, (key, value)| copy.label(key, value)).await?.id
                }
            };
            self.usable(&copy).await?;
            copies.insert(held.name.clone(), copy);
        }
        Ok(copies)
    }

    async fn copy_clean(&self, point: &str, clean: &Clean) -> Result<(u64, u64), Failure> {
        let kept = self.client.point(point).get().await?;
        let (term, epoch) =
            taken_at(&kept.labels).ok_or_else(|| Failure::Refused(format!("point {point} has no epoch labels")))?;
        let made = self.clean(&clean.unit).await?;
        let mut latest = (0, 0);
        for held in kept.disks {
            let (copy, taken) = match clean.of_block(&made, &held.name) {
                Some(disk) => (disk.id.clone(), taken_at(&disk.labels).unwrap_or((term, epoch))),
                None => {
                    let mark = [(BLOCK, held.name), (TERM, term.to_string()), (EPOCH, epoch.to_string())];
                    let labels = clean.labels().into_iter().chain(mark);
                    let copy = self.client.disk(&held.disk).copy();
                    (labels.fold(copy, |copy, (key, value)| copy.label(key, value)).await?.id, (term, epoch))
                }
            };
            self.usable(&copy).await?;
            latest = latest.max(taken);
        }
        Ok(latest)
    }

    async fn drop_clean(&self, unit: &str, but: Option<&Clean>) -> Result<(), Failure> {
        for disk in self.clean(unit).await? {
            if !but.is_some_and(|clean| clean.matches(&disk)) {
                self.remove_disk(disk.id.as_ref()).await?;
            }
        }
        Ok(())
    }

    async fn raised(&self, point: &str) -> Result<Vec<Machine>, Failure> {
        let mut raised = self.client.machines().list().label(FROM, point).await?;
        raised.retain(|machine| !detached(&machine.labels));
        Ok(raised)
    }

    async fn raise(&self, point: &str, disks: &BTreeMap<String, DiskId>, how: &Raise<'_>) -> Result<String, Failure> {
        let &Raise { on, term, e_last, marks } = how;
        if let Some(made) = self.raised(point).await?.iter().find(|made| cloud::term(&made.labels) == term) {
            return Ok(made.id.to_string());
        }
        let kept: Point = self.client.point(point).get().await?;
        let copy = |name: &str| {
            let missing = || Failure::Refused(format!("no copy of disk {name} of point {point}"));
            disks.get(name).cloned().ok_or_else(missing)
        };
        let mut create = self.client.machines().create_from_point(point, copy("boot")?).on(on);
        for device in kept.shape.devices {
            create = match device {
                Device::Block(block) if block.is_boot() => create,
                Device::Block(mut block) => {
                    block.disk = copy(&block.name)?;
                    create.block(block)
                }
                Device::Net(mut net) => {
                    net.egress = Egress::Nothing;
                    create.net(net)
                }
            };
        }
        // Заданные метки заменяют унаследованные целиком. Решение остаётся на точке.
        let mut labels = kept.labels;
        labels.retain(|key, _| !own(key));
        let ours = [(TERM, term.to_string()), (E_LAST, e_last.to_string()), (FROM, point.to_owned())];
        labels.extend(ours.map(|(key, value)| (key.to_owned(), value)));
        labels.extend(marks.iter().map(|&(key, value)| (key.to_owned(), value.to_owned())));
        let mut create = labels.into_iter().fold(create, |create, (key, value)| create.label(key, value));
        if !kept.name.is_empty() {
            create = create.name(kept.name);
        }
        Ok(create.await?.id.to_string())
    }

    async fn running(&self, machine: &str, within: Duration) -> Result<(), Failure> {
        let handle = self.client.machine(machine);
        let watched = async {
            let mut changes = handle.watch();
            while let Some(now) = changes.next().await {
                let now = now?;
                if now.phase == Phase::Running && now.wanted != Phase::Stopped {
                    return Ok(());
                }
                if let Some(off) = now.called_off.filter(|off| off.doing == Doing::Start) {
                    return Err(Failure::Refused(format!(
                        "the cluster called off the start of the new machine: {}",
                        off.why
                    )));
                }
                if now.wanted == Phase::Stopped {
                    return Err(Failure::Retry("the new machine was stopped before it was ready".to_owned()));
                }
            }
            Err(Failure::Refused(format!("no such machine: {machine}")))
        };
        if let Ok(answer) = tokio::time::timeout(within, watched).await {
            return answer;
        }
        let now: Machine = handle.get().await?;
        let on = now.on.map_or_else(String::new, |on| format!(" on {on}"));
        let waiting = now.waiting.map_or_else(String::new, |why| format!(": {why}"));
        Err(Failure::Retry(format!("the new machine does not start{on}{waiting}")))
    }

    async fn ports(&self, machine: &str) -> Result<Vec<PublicPort>, Failure> {
        Ok(self.client.ports().list().machine(machine).await?)
    }

    async fn move_port(&self, port: &PublicPort, machine: &str) -> Result<(), Failure> {
        let Some(to) = &port.to else {
            return Err(Failure::Refused(format!("port {} had no target", port.id)));
        };
        let target = Target::new(machine, &to.net, to.port);
        let handle = self.client.port(&port.id);
        if handle.get().await?.to.as_ref() != Some(&target) {
            handle.point(Some(target)).await?;
        }
        Ok(())
    }

    async fn parked(&self, nets: &[String]) -> Result<Option<String>, Failure> {
        let (key, value) = PARKING;
        let listed = self.client.machines().list().label(key, value).await?;
        let fits = |parked: &&Machine| nets.iter().all(|name| parked.shape.nets().any(|net| net.name == *name));
        Ok(listed.iter().find(fits).map(|parked| parked.id.to_string()))
    }

    async fn parking(&self, nets: &[String]) -> Result<String, Failure> {
        // Две защищаемые машины разом не должны завести две одинаковые стоянки.
        let _one = self.parking.lock().await;
        let (key, value) = PARKING;
        if let Some(id) = self.parked(nets).await? {
            self.stop(&id).await?;
            return Ok(id);
        }
        let network = match self.client.networks().list().label(key, value).await?.into_iter().next() {
            Some(network) => network.id,
            None => self.client.networks().create().name(PARKING_NAME).label(key, value).await?.id,
        };
        let listed = self.client.machines().list().label(key, value).await?;
        // Диск мог остаться от попытки, не дошедшей до машины.
        let taken: Vec<_> = listed.iter().flat_map(|parked| parked.shape.blocks().map(|block| &block.disk)).collect();
        let disks = self.client.disks().list().label(key, value).await?;
        let disk = match disks.into_iter().find(|d| !d.frozen && !taken.contains(&&d.id)) {
            Some(disk) => disk.id,
            None => self.client.disks().create(Bytes::gib(1)).label(key, value).await?.id,
        };
        self.usable(&disk).await?;
        // Запускать её незачем: команда любая, память самая малая из проверенных.
        let size = Size::default().memory(Bytes::mib(128));
        let create = self.client.machines().create_oci(&disk, size).command(["/none"]);
        let create = create.name(PARKING_NAME).label(key, value);
        let create = nets.iter().fold(create, |create, net| create.net(Net::new(net, network.clone())));
        let id = create.await?.id.to_string();
        self.stop(&id).await?;
        Ok(id)
    }
}

impl Virtax {
    /// Решение на точке вместо прежнего.
    async fn write(&self, now: &Point, decision: &Decision) -> Result<(), Error> {
        // Заданные метки заменяют прежние целиком.
        let mut labels = now.labels.clone();
        labels.retain(|key, _| !key.starts_with(DECIDED));
        labels.extend(decision.labels(now.id.as_ref()));
        if labels == now.labels {
            return Ok(());
        }
        let update = self.client.point(&now.id).update();
        labels.into_iter().fold(update, |update, (key, value)| update.label(key, value)).await?;
        Ok(())
    }

    /// Чистые копии дисков этой защиты.
    async fn clean(&self, unit: &str) -> Result<Vec<Disk>, Failure> {
        let (key, value) = CLEAN;
        Ok(self.client.disks().list().label(key, value).label(UNIT, unit).await?)
    }

    /// Ждёт, пока диск станет готов.
    async fn usable(&self, disk: &DiskId) -> Result<(), Failure> {
        match self.client.disk(disk).ready().await?.state {
            DiskState::Failed { why } => Err(Failure::Refused(format!("disk {disk} cannot be made ready: {why}"))),
            _ => Ok(()),
        }
    }
}

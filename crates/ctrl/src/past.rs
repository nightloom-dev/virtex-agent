//! Что прошлый запуск контроллера оставил в кластере (ADR-0007): по меткам машин и точек — какие защиты продолжать и с какого
//! места, а чьи точки и диски остались без хозяина. Только разбор прочитанного, сам ничего не меняет.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use contracts::lazarus::WindowKind;
use virtax::{Disk, DiskId, Machine, Point, PointState, PublicPort, Target};

use crate::cloud::{self, BOOT_ID, Everything, FAILED, Mark, STANDBY, WORKER};
use crate::failover::{Clean, Decision, End, FROM, UNIT, detached};
use crate::machine::{Left, PointId};

/// Машина, которой больше нет, и диски, оставшиеся от неё.
pub(crate) type Gone = (String, Vec<DiskId>);

/// Одна защита.
pub(crate) struct Past {
    pub(crate) unit: String,
    /// Машина сейчас; посреди failover — та, на смену которой поднимают.
    pub(crate) machine: String,
    pub(crate) name: String,
    pub(crate) worker: String,
    pub(crate) standby: String,
    pub(crate) term: u64,
    /// Готовые точки от старых к новым.
    pub(crate) points: Vec<Left>,
    /// Загрузка, которую защищали: без точек больше не с чем сверить, та ли машина.
    pub(crate) boot_id: Option<String>,
    pub(crate) window: Option<WindowKind>,
    /// Точка, из которой подняли эту машину.
    pub(crate) from: Option<String>,
    /// Что удалить, когда новая базовая точка выпущена: от старых машин к новым.
    pub(crate) old: Vec<Gone>,
    pub(crate) midway: Option<Midway>,
    /// Прошлый запуск бросил защиту: слова тревоги. Её только показывают.
    pub(crate) failed: Option<String>,
}

/// Failover, который не довели.
pub(crate) struct Midway {
    pub(crate) decision: Decision,
    /// Уже созданная новая машина.
    pub(crate) made: Option<String>,
    /// Старой машины уже нет, или она отделена.
    pub(crate) fenced: bool,
    /// `disks` держит отделённая машина: с ней они и уйдут.
    pub(crate) detached: bool,
    /// Сколько новых машин подряд потеряно до этого решения.
    pub(crate) lost: u32,
    /// Диски старой машины по именам блоков и порты с целями, какими они были до переводов.
    pub(crate) disks: BTreeMap<String, DiskId>,
    pub(crate) ports: Vec<PublicPort>,
}

/// Защиты и то, что осталось от законченных.
pub(crate) fn read(all: &Everything) -> (Vec<Past>, Vec<Gone>) {
    let seen = Seen::of(all);
    // У каждой защиты действует последнее решение.
    let latest: BTreeMap<_, _> = seen.decisions.iter().map(|(point, d)| (d.unit.as_str(), (*point, d))).collect();

    let mut units: Vec<Past> = latest.values().filter_map(|(point, decision)| seen.midway(point, decision)).collect();
    let current = |m: &&Machine| cloud::unprotected(Some(m)).is_none() && is_marked(m) && !detached(&m.labels);
    for machine in all.machines.iter().filter(current) {
        if !units.iter().any(|past| past.unit == unit(machine)) {
            units.push(seen.whole(machine));
        }
    }

    // Точки с нашими метками, чью машину человек удалил или снял с защиты (ADR-0021), а мы отделили.
    let kept: HashSet<_> = units.iter().flat_map(|p| p.old.iter().map(|(id, _)| id).chain([&p.machine])).collect();
    let mut ended = Vec::new();
    for (unit, (_, decision)) in latest {
        if !units.iter().any(|past| past.unit == unit) {
            join(&mut ended, seen.old(unit, decision.term));
        }
    }
    for (point, _) in &seen.marked {
        let of = point.of.to_string();
        let done = |machine: &Machine| cloud::unprotected(Some(machine)).is_some() || detached(&machine.labels);
        let ours = seen.machine(&of).is_none_or(done);
        if ours && !kept.contains(&of) {
            join(&mut ended, [(of, Vec::new())]);
        }
    }
    (units, ended)
}

/// Защиты, чьи чистые копии больше не нужны: среди продолженных `units` их нет.
pub(crate) fn stray_copies(all: &Everything, units: &[Past]) -> BTreeSet<String> {
    let owners = all.disks.iter().filter_map(Clean::of);
    owners.filter(|owner| !units.iter().any(|past| past.unit == **owner)).cloned().collect()
}

/// Что осталось в кластере от прошлых поколений этой защиты; диски поколения `term` — нынешней машины.
pub(crate) fn leftovers(all: &Everything, unit: &str, term: u64) -> Vec<Gone> {
    Seen::of(all).old(unit, term)
}

/// Копии дисков, с которыми теряли машины брошенной защиты, кроме последней: руками поднимают из точки, а не из них.
pub(crate) fn spent(all: &Everything, unit: &str) -> Vec<DiskId> {
    let seen = Seen::of(all);
    let own = seen.decisions.iter().filter(|(_, decision)| decision.unit == unit);
    let Some((last, Decision { term, .. })) = own.clone().next_back() else { return Vec::new() };
    // Поднимали их из точек одной машины; саму её подняли из другой, и её диск — не копия.
    let from: Vec<_> = own.filter(|(point, _)| point.of == last.of).map(|(point, _)| *point).collect();
    let held = seen.held();
    let spent = all.disks.iter().filter(|disk| {
        let copy = !disk.frozen && cloud::term(&disk.labels) < *term;
        copy && !held.contains(&disk.id) && from.iter().any(|point| raised_from(&disk.labels, point))
    });
    spent.map(|disk| disk.id.clone()).collect()
}

struct Seen<'a> {
    all: &'a Everything,
    marked: Vec<(&'a Point, Mark)>,
    /// От старых к новым.
    decisions: Vec<(&'a Point, Decision)>,
}

impl<'a> Seen<'a> {
    fn of(all: &'a Everything) -> Self {
        let marked = all.points.iter().filter_map(|point| Some((point, Mark::read(&point.labels)?))).collect();
        let mut decisions: Vec<_> = all.points.iter().filter_map(|p| Some((p, Decision::read(p)?))).collect();
        decisions.sort_by_key(|(_, decision)| decision.term);
        Self { all, marked, decisions }
    }

    fn machine(&self, id: &str) -> Option<&Machine> {
        self.all.machines.iter().find(|machine| machine.id.as_ref() == id)
    }

    /// Машина, поднятая по этому решению. Метки человек мог заменить своими, а копии дисков под ней помечены сами.
    fn made(&self, point: &Point, term: u64) -> Option<&Machine> {
        let ours = |labels: &BTreeMap<String, String>| raised_from(labels, point) && cloud::term(labels) == term;
        let copies: HashSet<_> = self.all.disks.iter().filter(|disk| ours(&disk.labels)).map(|disk| &disk.id).collect();
        let made = |machine: &&Machine| {
            ours(&machine.labels) && is_marked(machine)
                || !detached(&machine.labels) && machine.shape.blocks().any(|block| copies.contains(&block.disk))
        };
        self.all.machines.iter().find(made)
    }

    /// Готовые точки машины от старых к новым.
    fn ready(&self, machine: &str) -> Vec<Left> {
        let own = self.marked.iter().filter(|(p, _)| p.of.as_ref() == machine && p.state == PointState::Ready);
        let mut ready: Vec<_> = own.map(|(point, mark)| left(point, mark)).collect();
        ready.sort_by_key(|left| left.epoch);
        ready
    }

    /// Failover, не доведённый до своей базовой точки или брошенный; `None` — доведён или защиту сняли с новой машины.
    fn midway(&self, point: &Point, decision: &Decision) -> Option<Past> {
        let term = decision.term;
        let made = self.made(point, term);
        if made.is_some_and(|made| cloud::unprotected(Some(made)).is_some()) {
            return None;
        }
        match &decision.end {
            // Последнюю машину человек мог и удалить, и поднять из точки другую: из FAILED это не выводит.
            Some(End::Failed(words)) => return self.failed(point, decision, made, words),
            Some(End::Protected) => return None,
            None => {}
        }
        let done = match made {
            // Окно открывают только после базовой точки.
            Some(made) => cloud::window(&made.labels).is_some() || !self.ready(made.id.as_ref()).is_empty(),
            None => self.marked.iter().any(|(p, mark)| mark.term == term && raised_from(&p.labels, point)),
        };
        // Точку мог пережить и более поздний failover: её машину кластер не даёт убрать.
        let newer = |m: &Machine| {
            is_marked(m) && !detached(&m.labels) && unit(m) == decision.unit && cloud::term(&m.labels) > term
        };
        if done || self.all.machines.iter().any(newer) {
            return None;
        }
        let (of, mark) = (point.of.to_string(), Mark::read(&point.labels)?);
        let is_old = |m: &&Machine| {
            // Отделённая прошлыми поколениями — не та, что меняют сейчас.
            let earlier = detached(&m.labels) && cloud::term(&m.labels) + 1 < term;
            let ours = m.id == point.of || is_marked(m) && unit(m) == decision.unit && cloud::term(&m.labels) < term;
            ours && !earlier
        };
        let old = self.all.machines.iter().find(is_old);
        let (labels, shape) = old.map_or((&point.labels, &point.shape), |old| (&old.labels, &old.shape));
        let worker = labels.get(WORKER).unwrap_or(&decision.standby).clone();
        let standby = if decision.to == worker { &decision.standby } else { &decision.to }.clone();
        // `E_last` выбирают один раз (ADR-0006): это точка с решением. Её саму могли снять после перезагрузки, поэтому
        // вторую готовую той же эпохи помним: отступают сначала к ней (ADR-0026).
        let (decided, mut points) = (left(point, &mark), self.ready(&of));
        points.retain(|left| left.epoch <= mark.epoch && left.point != decided.point);
        points.push(decided);
        let ports = self.all.ports.iter().filter_map(|port| {
            let (net, number) = decision.ports.get(port.id.as_ref())?;
            let mut port = port.clone();
            port.to = Some(Target::new(old.map_or(&point.of, |old| &old.id), net, *number));
            Some(port)
        });
        Some(Past {
            unit: decision.unit.clone(),
            machine: old.map_or(of, |old| old.id.to_string()),
            name: point.name.clone(),
            worker,
            standby,
            term,
            points,
            boot_id: None,
            window: decision.window,
            from: None,
            old: self.old(&decision.unit, term),
            failed: None,
            midway: Some(Midway {
                decision: decision.clone(),
                made: made.map(|made| made.id.to_string()),
                fenced: old.is_none_or(|old| detached(&old.labels)),
                detached: old.or_else(|| self.machine(point.of.as_ref())).is_some_and(|old| detached(&old.labels)),
                lost: u32::try_from(term.saturating_sub(mark.term + 1)).unwrap_or(u32::MAX),
                disks: shape.blocks().map(|block| (block.name.clone(), block.disk.clone())).collect(),
                ports: ports.collect(),
            }),
        })
    }

    /// Защита, у которой вышли попытки; `made` — последняя поднятая машина, если она ещё есть.
    fn failed(&self, point: &Point, decision: &Decision, made: Option<&Machine>, words: &str) -> Option<Past> {
        Some(Past {
            unit: decision.unit.clone(),
            machine: made.map_or(&point.of, |made| &made.id).to_string(),
            name: point.name.clone(),
            worker: decision.to.clone(),
            standby: decision.standby.clone(),
            term: decision.term,
            points: vec![left(point, &Mark::read(&point.labels)?)],
            boot_id: None,
            window: decision.window,
            from: None,
            old: self.old(&decision.unit, decision.term),
            midway: None,
            failed: Some(words.to_owned()),
        })
    }

    /// Защита, у которой failover не идёт.
    fn whole(&self, machine: &Machine) -> Past {
        let (labels, id) = (&machine.labels, machine.id.to_string());
        let (unit, term, window) = (unit(machine), cloud::term(labels), cloud::window(labels));
        let standby = labels.get(STANDBY).cloned().unwrap_or_default();
        let mut points = self.ready(&id);
        // Базовая точка поднятой машины могла остаться неподтверждённой: тогда `E_last` — та, из которой её подняли.
        let from = self.decisions.iter().find(|(p, d)| d.term == term && raised_from(labels, p));
        if let Some((point, _)) = from.filter(|_| window.is_none() && !points.is_empty()) {
            points.splice(0..0, Mark::read(&point.labels).map(|mark| left(point, &mark)));
        }
        let (boot_id, failed, midway) = (labels.get(BOOT_ID).cloned(), labels.get(FAILED).cloned(), None);
        // Точки прежней защиты этой машины, брошенной без `E_last`: готовыми они могли стать и потом, а память в них не та.
        let earlier = |left: &&Left| failed.is_some() || boot_id.as_ref().is_some_and(|known| left.boot_id != *known);
        points.drain(..points.iter().take_while(earlier).count());
        let worker = labels.get(WORKER).unwrap_or(&standby).clone();
        let (name, from, old) = (machine.name.clone(), labels.get(FROM).cloned(), self.old(&unit, term));
        Past { unit, machine: id, name, worker, standby, term, points, boot_id, window, from, old, midway, failed }
    }

    /// Диски машин, которые ещё есть: их не удалить.
    fn held(&self) -> HashSet<&DiskId> {
        self.all.machines.iter().flat_map(|machine| machine.shape.blocks()).map(|block| &block.disk).collect()
    }

    /// Удалённые и отделённые машины защиты от старых к новым с их дисками: их называют точки с решениями и метки копий.
    /// Диски поколения `term` — нынешней машины. Диск машины, которая ещё есть, не удалить, и точки ждали бы её: отделённая
    /// уйдёт вместе со своими, а диски той, что меняют сейчас, помнит [`Midway`].
    fn old(&self, unit: &str, term: u64) -> Vec<Gone> {
        let mut old = Vec::new();
        let held = self.held();
        for (point, _) in self.decisions.iter().filter(|(_, decision)| decision.unit == unit) {
            let past = |disk: &&Disk| raised_from(&disk.labels, point) && cloud::term(&disk.labels) != term;
            let copies = self.all.disks.iter().filter(past).map(|disk| disk.id.clone());
            // Замороженные уходят со своей точкой.
            let left = |disk: &DiskId| {
                !held.contains(disk) && self.all.disks.iter().any(|known| known.id == *disk && !known.frozen)
            };
            let own = point.shape.blocks().map(|block| block.disk.clone());
            let lost = self.marked.iter().filter(|(p, _)| raised_from(&p.labels, point));
            join(&mut old, [(point.of.to_string(), own.chain(copies).filter(left).collect())]);
            join(&mut old, lost.map(|(p, _)| (p.of.to_string(), Vec::new())));
        }
        old.retain(|(id, _)| self.machine(id).is_none_or(|machine| detached(&machine.labels)));
        old
    }
}

fn left(point: &Point, mark: &Mark) -> Left {
    Left { epoch: mark.epoch, point: PointId(point.id.to_string()), boot_id: mark.boot_id.clone() }
}

fn raised_from(labels: &BTreeMap<String, String>, point: &Point) -> bool {
    labels.get(FROM).is_some_and(|from| from == point.id.as_ref())
}

fn is_marked(machine: &Machine) -> bool {
    machine.labels.contains_key(STANDBY)
}

/// Id защиты: свой у первой машины, меткой у поднятых.
pub(crate) fn unit(machine: &Machine) -> String {
    machine.labels.get(UNIT).cloned().unwrap_or_else(|| machine.id.to_string())
}

/// Дополняет список, не повторяя машин.
pub(crate) fn join(all: &mut Vec<Gone>, more: impl IntoIterator<Item = Gone>) {
    for (id, disks) in more {
        match all.iter_mut().find(|(known, _)| *known == id) {
            Some((_, known)) => disks.into_iter().for_each(|disk| {
                if !known.contains(&disk) {
                    known.push(disk);
                }
            }),
            None => all.push((id, disks)),
        }
    }
}

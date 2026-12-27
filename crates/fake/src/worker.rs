//! Отказы: смерть воркера и процесса машины, стоящий пул. Здесь же слои памяти: их лимит и слияние.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use tonic::Status;
use virtax_cluster_proto::{Doing, LastCalledOff};
use virtax_control_api::cluster::{self as events, event::What, node_health::To};
use virtax_machine::proto::Phase;

use crate::{CONTROL, Fake, State, WORKERS, World, now, refusal};

/// Слоёв памяти в цепочке не больше (`freeze.zig`, A-36).
const MOST_LAYERS: u32 = 64;
/// Цепочку не длиннее этой воркер не сливает (`longest` по умолчанию).
const LONGEST: u32 = 8;

/// Как говорит о пределе слоёв `Machine.waiting`: начало и конец.
const NOT_GONE_THROUGH: &str = "has not gone through yet, and is tried again: its memory on this worker has";
const LAYERS: &str = "layers, as many as a region may have, and cannot be frozen once more";

/// Воркер без связи с узлом управления.
#[derive(Clone, Copy)]
pub(crate) struct Down {
    /// Без питания: процессов машин на нём нет.
    off: bool,
    /// Молчит дольше `dead_after`.
    dead: bool,
    /// Какой это отказ по счёту: таймер прошлого не должен объявить мёртвым.
    since: u64,
}

/// Цепочка слоёв памяти машины: замороженные и один живой сверху.
#[derive(Clone, Default)]
pub(crate) struct Chain {
    frozen: u32,
    /// Сколько нижних замороженных слоёв держит каждая точка.
    points: BTreeMap<String, u32>,
}

#[derive(Default)]
pub(crate) struct Faults {
    down: BTreeMap<String, Down>,
    failures: u64,
    /// Удалённые, пока их воркер был без связи: что на нём от них осталось, он уберёт, вернувшись.
    pub(crate) orphans: BTreeMap<String, String>,
    /// Машины, слой диска которых не доехал до пула: воркер их больше не запустит.
    stranded: BTreeSet<String>,
    pub(crate) chains: BTreeMap<String, Chain>,
    /// Цепочка на момент снимка, по точкам.
    pub(crate) kept: BTreeMap<String, Chain>,
    /// Точки, срок готовности которых прошёл, а помеха осталась.
    due: BTreeSet<String>,
    /// Точки, упёршиеся в лимит слоёв.
    stuck: BTreeSet<String>,
    merging: BTreeSet<String>,
    /// Точки, которые остановка и `Remove` их машины не проваливают.
    pub(crate) outliving: BTreeSet<String>,
    /// Точки, начатые до перезагрузки гостя: готовыми не станут и проваленными не называются.
    lost: BTreeSet<String>,
    pool_stopped: bool,
}

/// Номер из id вида `pnt-12`: по порядку заведения.
fn number(id: &str) -> Option<u64> {
    id.rsplit('-').next()?.parse().ok()
}

impl State {
    /// Воркер, объявленный мёртвым.
    pub(crate) fn dead(&self, worker: Option<&str>) -> bool {
        worker.and_then(|name| self.faults.down.get(name)).is_some_and(|down| down.dead)
    }

    pub(crate) fn unreachable(&self, worker: Option<&str>) -> bool {
        worker.is_some_and(|name| self.faults.down.contains_key(name))
    }

    pub(crate) fn powered_off(&self, worker: &str) -> bool {
        self.faults.down.get(worker).is_some_and(|down| down.off)
    }

    /// Связь с воркером машины потеряна.
    pub(crate) fn cut_off(&self, machine: &str) -> bool {
        self.unreachable(self.machines.get(machine).and_then(|machine| machine.on.as_deref()))
    }

    pub(crate) fn stranded(&self, machine: &str) -> bool {
        self.faults.stranded.contains(machine)
    }

    /// Застрявшая машина говорит в `waiting`, почему не запускается. Событий об этом нет.
    fn explain_stranded(&mut self, id: &str) {
        let unready = self.points.values().filter(|p| p.of == id && !p.ready && p.failed.is_none());
        let unready: Vec<_> = unready.map(|p| p.id.as_str()).collect();
        let why = format!(
            "the storage server refused it while waiting for its disks to be ready: disk layer lyr_{id} is not whole \
             in the pool; its captures as points {} have not gone through yet, and are tried once it runs here again",
            unready.join(", ")
        );
        if let Some(machine) = self.machines.get_mut(id) {
            machine.waiting = Some(why);
        }
    }

    /// Снимает память машины в точку, если этого ещё не сделано и ничто не мешает. Каждый снимок — ещё один слой.
    pub(crate) fn snapshot(&mut self, point: &str) -> bool {
        if self.faults.lost.contains(point) {
            return false;
        }
        if self.faults.kept.contains_key(point) {
            return true;
        }
        let Some(of) = self.points.get(point).filter(|p| p.failed.is_none()).map(|p| p.of.clone()) else {
            return false;
        };
        if self.faults.stuck.contains(point) || self.faults.merging.contains(&of) || self.cut_off(&of) {
            return false;
        }
        let Some(memory) = self.memory.get(&of).cloned() else { return false };
        // Содержимое дисков точки — того же момента, что и память: записи до снимка в ней и на них.
        let held = self.points.get(point).into_iter().flat_map(|p| &p.disks);
        let carried: Vec<(String, String)> = held
            .filter_map(|held| {
                let (_, disk) = self.blocks(&of).find(|(name, _)| *name == held.name)?;
                Some((disk.to_owned(), held.disk.clone()))
            })
            .collect();
        let chain = self.faults.chains.entry(of.clone()).or_default();
        // Замороженные и живой: цепочка уже в предельной длине.
        if chain.frozen + 1 >= MOST_LAYERS {
            self.faults.stuck.insert(point.to_owned());
            self.explain_layers(&of);
            return false;
        }
        chain.frozen += 1;
        chain.points.insert(point.to_owned(), chain.frozen);
        self.faults.kept.insert(point.to_owned(), chain.clone());
        self.snapshots.insert(point.to_owned(), memory);
        for (from, to) in carried {
            self.carry(&from, &to);
        }
        true
    }

    /// Точка записана в пул. Проваленная или удалённая остаётся как есть, а помеха откладывает.
    pub(crate) fn keep(&mut self, id: &str) {
        self.faults.due.remove(id);
        let unready = self.points.get(id).filter(|p| !p.ready && p.failed.is_none());
        let Some(of) = unready.map(|p| p.of.clone()) else { return };
        if self.faults.lost.contains(id) {
            return;
        }
        if !self.snapshot(id) || self.faults.pool_stopped || self.cut_off(&of) || self.stranded(&of) {
            // Упёршуюся в лимит слоёв в `due` вернёт слияние.
            if !self.faults.stuck.contains(id) {
                self.faults.due.insert(id.to_owned());
            }
            return;
        }
        self.ready_point(id);
    }

    /// Пока у машины есть точка, упёршаяся в предел слоёв, она говорит об этом в `waiting` и даёт `Changed`.
    pub(crate) fn explain_layers(&mut self, of: &str) {
        let stuck = self.faults.stuck.iter().filter_map(|id| self.points.get(id));
        let latest = stuck.filter(|p| p.of == of && !p.ready && p.failed.is_none()).max_by_key(|p| number(&p.id));
        let why =
            latest.map(|point| format!("its capture as point {} {NOT_GONE_THROUGH} {MOST_LAYERS} {LAYERS}", point.id));
        let Some(machine) = self.machines.get_mut(of) else { return };
        // Чужую причину не стираем.
        let ours = machine.waiting.as_ref().is_some_and(|said| said.contains(LAYERS));
        if machine.waiting != why && (machine.waiting.is_none() || ours) {
            machine.waiting = why;
            self.changed(of);
        }
    }

    /// Слои машины слились: упёршиеся в предел точки пробуют снова.
    fn unstick(&mut self, machine: &str) {
        let of_machine = |id: &&String| self.points.get(*id).is_some_and(|point| point.of == machine);
        for point in self.faults.stuck.iter().filter(of_machine).cloned().collect::<Vec<_>>() {
            self.faults.stuck.remove(&point);
            self.faults.due.insert(point);
        }
    }

    /// Помеха ушла: отложенные точки пробуют снова.
    fn settle(&mut self) {
        for point in self.faults.due.clone() {
            self.keep(&point);
        }
    }

    /// Память машины пропала: вместе с ней и цепочка.
    pub(crate) fn forget_memory(&mut self, machine: &str) {
        self.memory.remove(machine);
        self.unstarted.remove(machine);
        self.faults.chains.remove(machine);
    }

    /// Сколько замороженных слоёв останется после слияния; `None` — сливать нечего. Слои, которые держит живая точка,
    /// не сливаются (`mergeable()`), всё выше них — в один.
    fn merged(&self, chain: &Chain) -> Option<u32> {
        let live = chain.points.iter().filter(|(point, _)| self.points.contains_key(*point));
        let held = live.map(|(_, &held)| held).max().unwrap_or(0);
        // Слитое — один слой, и без живых точек тоже: «слитый и свежий» (SPEC §4.4).
        let target = held + 1;
        (chain.frozen + 1 > LONGEST && chain.frozen > target).then_some(target)
    }
}

impl World {
    /// Начинает слияния, для которых после удаления точки есть что сливать.
    pub(crate) fn merge(self: &Arc<Self>, state: &mut State) {
        let ready = state
            .faults
            .chains
            .iter()
            .filter(|(machine, chain)| !state.faults.merging.contains(*machine) && state.merged(chain).is_some());
        let ready: Vec<String> = ready.map(|(machine, _)| machine.clone()).collect();
        for machine in ready {
            state.faults.merging.insert(machine.clone());
            self.later(state.delays.merge, move |state| {
                state.faults.merging.remove(&machine);
                let target = state.faults.chains.get(&machine).and_then(|chain| state.merged(chain));
                if let (Some(target), Some(chain)) = (target, state.faults.chains.get_mut(&machine)) {
                    chain.frozen = target;
                    state.unstick(&machine);
                }
                state.settle();
                state.explain_layers(&machine);
            });
        }
    }

    /// Воркер пропал из виду; `off` — вместе с процессами своих машин.
    fn lose(self: &Arc<Self>, worker: &str, off: bool) {
        assert!(WORKERS.contains(&worker), "нет воркера {worker}");
        let (dead_after, since) = self.change(|state| {
            state.faults.failures += 1;
            let new = Down { off, dead: false, since: state.faults.failures };
            let down = state.faults.down.entry(worker.to_owned()).or_insert(new);
            down.off |= off;
            let since = down.since;
            if off {
                let own = state.machines.values().filter(|m| m.on.as_deref() == Some(worker)).map(|m| &m.id);
                let orphans = state.faults.orphans.iter().filter(|(_, on)| *on == worker).map(|(id, _)| id);
                for machine in own.chain(orphans).cloned().collect::<Vec<_>>() {
                    state.memory.remove(&machine);
                }
            }
            (state.delays.dead, since)
        });
        let worker = worker.to_owned();
        self.count_down(worker, since, dead_after);
    }

    /// Через `dead_after` объявляет воркер мёртвым, если это всё тот же отказ.
    fn count_down(self: &Arc<Self>, worker: String, since: u64, dead_after: Duration) {
        self.later(dead_after, move |state| {
            let down = state.faults.down.get_mut(&worker).filter(|down| down.since == since && !down.dead);
            if let Some(down) = down {
                down.dead = true;
                state.happen(What::NodeHealth(events::NodeHealth { node: worker, to: To::Dead.into() }));
            }
        });
    }

    /// Воркер снова на связи: убирает удалённое без него, доводит машины до желаемого и поднимает со своих дисков
    /// те, у которых не осталось процесса.
    fn regain(self: &Arc<Self>, worker: &str) {
        self.change(|state| {
            let Some(down) = state.faults.down.remove(worker) else { return };
            if down.dead {
                let health = events::NodeHealth { node: worker.to_owned(), to: To::Alive.into() };
                state.happen(What::NodeHealth(health));
            }
            let orphans = state.faults.orphans.iter().filter(|(_, on)| *on == worker);
            for machine in orphans.map(|(id, _)| id.clone()).collect::<Vec<_>>() {
                state.faults.orphans.remove(&machine);
                state.forget_memory(&machine);
            }
            let own = state.machines.values().filter(|m| m.on.as_deref() == Some(worker));
            let own: Vec<_> = own.map(|m| (m.id.clone(), m.phase, m.wanted)).collect();
            for (id, phase, wanted) in own {
                if state.stranded(&id) {
                    state.explain_stranded(&id);
                    continue;
                }
                let hook = if phase != wanted {
                    state.arrive(&id)
                } else if phase == i32::from(Phase::Running) && !state.memory.contains_key(&id) {
                    state.faults.chains.remove(&id);
                    state.fail_points(&id, crate::machine::STOPPED);
                    state.boot(&id)
                } else {
                    None
                };
                if let Some(hook) = hook {
                    self.greet(state, id, hook);
                }
            }
            state.settle();
        });
    }
}

impl Fake {
    /// Воркер остался без питания: процессы и память машин пропали, узел управления этого не знает, пока не пройдёт
    /// `dead_after` ([`Delays::dead`](crate::Delays)).
    ///
    /// # Panics
    ///
    /// Нет такого воркера.
    pub fn kill_worker(&self, worker: &str) {
        self.world.lose(worker, true);
    }

    /// Воркер остался без сети: машины на нём идут дальше, но наружу от них ничего не уходит.
    ///
    /// # Panics
    ///
    /// Нет такого воркера.
    pub fn isolate_worker(&self, worker: &str) {
        self.world.lose(worker, false);
    }

    /// Питание и сеть вернулись. Сразу после [`Fake::kill_worker`] — это перезагрузка быстрее `dead_after`.
    pub fn return_worker(&self, worker: &str) {
        self.world.regain(worker);
    }

    /// Слой диска машины не доехал до пула (воркер упал посреди `Capture`): после [`Fake::return_worker`] она не
    /// запустится никогда, хотя узел управления считает её работающей.
    ///
    /// # Errors
    ///
    /// Нет работающей машины с таким id на обесточенном воркере.
    pub fn strand(&self, machine: &str) -> Result<(), Status> {
        self.world.change(|state| {
            state.running(machine)?;
            let on = state.machines.get(machine).and_then(|found| found.on.as_deref());
            if !on.is_some_and(|on| state.powered_off(on)) {
                return Err(Status::failed_precondition("сначала kill_worker: слой теряется вместе с питанием"));
            }
            state.faults.stranded.insert(machine.to_owned());
            Ok(())
        })
    }

    /// Убит только процесс VMM, воркер жив: машина становится `stopped`, и virtax её не поднимает.
    ///
    /// # Errors
    ///
    /// Машины нет, она не работает или её воркер без связи.
    pub fn kill_vmm(&self, machine: &str) -> Result<(), Status> {
        self.world.change(|state| {
            state.running(machine)?;
            if state.cut_off(machine) {
                return Err(Status::failed_precondition(
                    "воркер машины без связи: о процессе узел управления не узнает",
                ));
            }
            if state.stranded(machine) {
                return Err(Status::failed_precondition("машина застряла: процесса у неё нет"));
            }
            let found = state.machines.get_mut(machine).ok_or_else(|| refusal::no_machine(machine))?;
            found.wanted = Phase::Stopped.into();
            // Не `Changed`, как у остановки по просьбе, а сразу фаза.
            state.arrive(machine);
            Ok(())
        })
    }

    /// Есть ли где-нибудь процесс машины — и у удалённой на воркере без связи тоже.
    pub fn alive(&self, machine: &str) -> bool {
        self.world.lock().memory.contains_key(machine)
    }

    /// Пул не принимает записи: точки не становятся готовыми.
    pub fn stop_pool(&self) {
        self.world.change(|state| state.faults.pool_stopped = true);
    }

    pub fn start_pool(&self) {
        self.world.change(|state| {
            state.faults.pool_stopped = false;
            state.settle();
        });
    }

    /// Узел управления перезапустился: соединения и потоки рвутся, мир остаётся, история событий пропадает (номера
    /// `at` продолжаются, первым идёт `LeaderElected`). Молчащие воркеры снова `alive`, а `dead` — только через новый
    /// `dead_after`.
    pub fn restart_control(&self) {
        // Сначала разрыв: старые потоки не должны получить ничего из новой жизни.
        self.cut();
        let (silent, dead_after) = self.world.change(|state| {
            state.happen(What::LeaderElected(events::LeaderElected { node: CONTROL.to_owned() }));
            state.events.drain(..state.events.len() - 1);
            let mut silent = Vec::new();
            for (worker, down) in &mut state.faults.down {
                state.faults.failures += 1;
                (down.dead, down.since) = (false, state.faults.failures);
                silent.push((worker.clone(), down.since));
            }
            (silent, state.delays.dead)
        });
        for (worker, since) in silent {
            self.world.count_down(worker, since, dead_after);
        }
    }

    /// Точка записана: снимается сейчас, если ещё не снята, и остановка или `Remove` её машины больше не проваливают
    /// её — готовой она станет в свой срок.
    ///
    /// # Errors
    ///
    /// Такой точки нет, она уже провалена или снять её сейчас нельзя.
    pub fn outlive_machine(&self, point: &str) -> Result<(), Status> {
        self.world.change(|state| {
            let found = state.points.get(point).ok_or_else(|| refusal::no_point(point))?;
            if let Some(why) = &found.failed {
                return Err(refusal::point_failed(point, why));
            }
            if !state.snapshot(point) {
                return Err(Status::failed_precondition("память точки сейчас не снять"));
            }
            state.faults.outliving.insert(point.to_owned());
            Ok(())
        })
    }

    /// Воркер отменил старт ещё не запустившейся машины: `wanted` снова `stopped`, причина — в `called_off`.
    ///
    /// # Errors
    ///
    /// Машины нет или она не ждёт запуска.
    pub fn call_off_start(&self, machine: &str, why: &str) -> Result<(), Status> {
        self.world.change(|state| {
            let found = state.machines.get_mut(machine).ok_or_else(|| refusal::no_machine(machine))?;
            if found.phase() != Phase::Stopped || found.wanted() == Phase::Stopped {
                return Err(Status::failed_precondition("машина не ждёт запуска"));
            }
            let doing = Doing::Start.into();
            (found.wanted, found.on) = (Phase::Stopped.into(), None);
            found.called_off = Some(LastCalledOff { doing, why: why.to_owned(), at: now() });
            let told = events::MachineCalledOff { machine: machine.to_owned(), doing, why: why.to_owned() };
            state.happen(What::MachineCalledOff(told));
            Ok(())
        })
    }

    /// Гость перезагрузился сам: машина остаётся `running`, память и `boot_id` новые, начатые точки не готовы
    /// никогда. Ни событий, ни `waiting`.
    ///
    /// # Errors
    ///
    /// Машины нет, она не работает или процесса у неё нет.
    pub fn reboot_guest(&self, machine: &str) -> Result<(), Status> {
        self.world.change(|state| {
            state.running(machine)?;
            if !state.memory.contains_key(machine) {
                return Err(Status::failed_precondition("процесса машины нет: перезагружаться нечему"));
            }
            let unready = state.points.values().filter(|p| p.of == machine && !p.ready && p.failed.is_none());
            state.faults.lost.extend(unready.map(|point| point.id.clone()));
            state.memory.remove(machine);
            if let Some(hook) = state.boot(machine) {
                self.world.greet(state, machine.to_owned(), hook);
            }
            Ok(())
        })
    }

    /// Следующий вызов Control API, кроме `Cluster/*`, получает отказ и ничего не делает.
    pub fn refuse_next(&self) {
        self.world.lock().refuse = true;
    }
}

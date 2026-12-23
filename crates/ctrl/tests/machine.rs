//! Автомат без часов и сети: время — число, окружение — сам тест.

use std::collections::HashSet;
use std::time::Duration;

use lazarus_ctrl::machine::{Action, Event, Machine, PointId, Settings, State};

const TERM: u64 = 7;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
fn point(name: &str) -> PointId {
    PointId(name.into())
}
fn boot() -> String {
    "boot-1".into()
}
fn seal(epoch: u64) -> Action {
    Action::Seal { term: TERM, epoch }
}
fn capture(epoch: u64) -> Action {
    Action::Capture { term: TERM, epoch }
}
fn release(epoch: u64) -> Action {
    Action::Release { term: TERM, epoch }
}
fn sealed(epoch: u64, held: u32) -> Event {
    Event::Sealed { epoch, held, boot_id: boot() }
}
fn ready(epoch: u64, name: &str) -> Event {
    Event::PointReady { epoch, point: point(name) }
}
fn status(epoch: u64) -> Event {
    Event::Status { epoch, boot_id: boot() }
}
fn dirty() -> Event {
    Event::Dirty { boot_id: boot() }
}

/// Машина после Prepare, ждёт ответа на Seal базовой эпохи.
fn arming() -> Machine {
    let mut m = Machine::new(Settings::default(), TERM);
    assert_eq!(m.deadline(), Some(ms(0)));
    assert_eq!(m.handle(ms(0), Event::Tick), [Action::Prepare]);
    assert_eq!(m.handle(ms(0), Event::Prepared { boot_id: boot() }), [seal(1)]);
    m
}

/// PROTECTED с базовой точкой `base`, очередь пуста.
fn protected() -> Machine {
    let mut m = arming();
    // Базовая точка снимается и при пустой очереди.
    assert_eq!(m.handle(ms(0), sealed(1, 0)), [capture(1)]);
    assert_eq!(m.handle(ms(0), Event::Captured { epoch: 1, point: point("base") }), []);
    assert_eq!(m.handle(ms(0), ready(1, "base")), [Action::Status { epoch: 1 }]);
    assert_eq!((m.state(), m.e_last()), (State::Arming, None));
    assert_eq!(m.handle(ms(0), status(1)), [release(1)]);
    assert_eq!(m.state(), State::Protected);
    assert_eq!(m.handle(ms(0), Event::Released { epoch: 1 }), []);
    m
}

/// Dirty → окно → Seal эпохи `epoch`.
fn open_epoch(m: &mut Machine, at: u64, epoch: u64) {
    assert_eq!(m.handle(ms(at), dirty()), []);
    assert_eq!(m.deadline(), Some(ms(at + 20)));
    assert_eq!(m.handle(ms(at + 19), Event::Tick), []);
    assert_eq!(m.handle(ms(at + 20), Event::Tick), [seal(epoch)]);
}

/// От Sealed до выданного Release.
fn confirm(m: &mut Machine, epoch: u64, name: &str) {
    assert_eq!(m.handle(ms(0), sealed(epoch, 3)), [capture(epoch)]);
    assert_eq!(m.handle(ms(0), ready(epoch, name)), [Action::Status { epoch }]);
    assert_eq!(m.handle(ms(0), status(epoch)), [release(epoch)]);
}

#[test]
fn protected_runs_epochs_and_keeps_base_and_last_points() {
    let mut m = protected();
    assert_eq!(m.deadline(), None, "пустая очередь: ни Seal, ни Capture");
    open_epoch(&mut m, 100, 2);
    confirm(&mut m, 2, "p2");
    assert_eq!(m.handle(ms(0), Event::Released { epoch: 2 }), [], "базовую не удаляем");
    open_epoch(&mut m, 200, 3);
    confirm(&mut m, 3, "p3");
    assert_eq!(m.handle(ms(0), Event::Released { epoch: 3 }), [Action::RemovePoint(point("p2"))]);
    assert_eq!(m.e_last(), Some((3, &point("p3"))));
}

#[test]
fn one_epoch_at_a_time_and_empty_seal_takes_no_point() {
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    assert_eq!(m.handle(ms(30), dirty()), []);
    assert_eq!(m.deadline(), None);
    confirm(&mut m, 2, "p2");
    // Окно идёт от первого Dirty (30 мс), а не от конца эпохи.
    assert_eq!(m.handle(ms(35), dirty()), []);
    assert_eq!(m.handle(ms(40), Event::Released { epoch: 2 }), []);
    assert_eq!(m.deadline(), Some(ms(50)));
    assert_eq!(m.handle(ms(50), Event::Tick), [seal(3)]);
    assert_eq!(m.handle(ms(50), sealed(3, 0)), []);
    assert_eq!((m.deadline(), m.e_last()), (None, Some((2, &point("p2")))));
}

#[test]
fn window_that_ran_out_during_epoch_seals_at_once() {
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    assert_eq!(m.handle(ms(30), dirty()), []);
    confirm(&mut m, 2, "p2");
    assert_eq!(m.handle(ms(70), Event::Released { epoch: 2 }), [seal(3)]);
}

#[test]
fn failed_call_is_repeated() {
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    let repeats = |m: &mut Machine, call: Action| {
        assert_eq!(m.handle(ms(100), Event::Failed(call.clone())), []);
        assert_eq!(m.deadline(), Some(ms(200)));
        assert_eq!(m.handle(ms(200), Event::Tick), [call]);
    };
    repeats(&mut m, seal(2));
    m.handle(ms(0), sealed(2, 1));
    repeats(&mut m, capture(2));
    m.handle(ms(0), ready(2, "p2"));
    repeats(&mut m, Action::Status { epoch: 2 });
    m.handle(ms(0), status(2));
    repeats(&mut m, release(2));
    m.handle(ms(0), Event::Released { epoch: 2 });
    let remove = Action::RemovePoint(point("x"));
    assert_eq!(m.handle(ms(100), Event::Failed(remove.clone())), []);
    assert_eq!(m.handle(ms(200), Event::Tick), [remove]);
}

#[test]
fn failed_point_is_removed_and_captured_again() {
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    m.handle(ms(0), sealed(2, 1));
    let failed = Event::PointFailed { epoch: 2, point: point("bad") };
    assert_eq!(m.handle(ms(0), failed.clone()), [Action::RemovePoint(point("bad"))]);
    // Опоздавший ответ Capture с этой же точкой и повтор отказа ничего не меняют.
    assert_eq!(m.handle(ms(0), Event::Captured { epoch: 2, point: point("bad") }), []);
    assert_eq!(m.handle(ms(0), failed), []);
    assert_eq!(m.handle(ms(100), Event::Tick), [capture(2)]);
}

#[test]
fn late_answer_about_failed_point_does_not_stop_retries() {
    let failed = |name| Event::PointFailed { epoch: 2, point: point(name) };
    let captured = |name| Event::Captured { epoch: 2, point: point(name) };
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    m.handle(ms(0), sealed(2, 1));
    m.handle(ms(0), failed("a"));
    assert_eq!(m.handle(ms(100), Event::Tick), [capture(2)]);
    assert_eq!(m.handle(ms(100), failed("b")), [Action::RemovePoint(point("b"))]);
    assert_eq!(m.handle(ms(100), captured("a")), []);
    assert_eq!(m.handle(ms(100), ready(2, "a")), []);
    assert_eq!(m.deadline(), Some(ms(200)));
    assert_eq!(m.handle(ms(200), Event::Tick), [capture(2)]);

    // Отказ второй точки пришёл, пока ждали первую.
    assert_eq!(m.handle(ms(200), captured("c")), []);
    assert_eq!(m.handle(ms(200), failed("d")), []);
    assert_eq!(m.handle(ms(200), failed("c")), [Action::RemovePoint(point("c"))]);
    assert_eq!(m.handle(ms(200), captured("d")), []);
    assert_eq!(m.handle(ms(300), Event::Tick), [capture(2)]);
}

#[test]
fn any_ready_point_of_the_epoch_is_taken() {
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    m.handle(ms(0), sealed(2, 1));
    m.handle(ms(0), Event::Captured { epoch: 2, point: point("a") });
    assert_eq!(m.handle(ms(0), ready(2, "b")), [Action::Status { epoch: 2 }]);
    assert_eq!(m.handle(ms(0), status(2)), [release(2)]);
    assert_eq!(m.e_last(), Some((2, &point("b"))));
}

#[test]
fn suspect_holds_release_until_heartbeat_returns() {
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    assert_eq!(m.handle(ms(30), Event::HeartbeatLost), []);
    assert_eq!(m.state(), State::Suspect);
    assert_eq!(m.handle(ms(0), sealed(2, 1)), [capture(2)]);
    m.handle(ms(0), ready(2, "p2"));
    assert_eq!(m.handle(ms(0), status(2)), []);
    assert_eq!(m.handle(ms(0), Event::Failed(release(2))), []);
    assert_eq!(m.deadline(), None);
    assert_eq!(m.handle(ms(0), Event::HeartbeatBack), [release(2)]);
    assert_eq!(m.state(), State::Protected);
    assert_eq!(m.handle(ms(0), Event::HeartbeatBack), [], "повтор события");
}

#[test]
fn dead_node_and_reboot_lead_to_fencing() {
    let mut m = protected();
    m.handle(ms(0), Event::HeartbeatLost);
    m.handle(ms(0), Event::NodeDead);
    assert_eq!((m.state(), m.handle(ms(0), Event::HeartbeatBack)), (State::Fencing, vec![]));

    // Новый boot_id в Status после Capture: точка не становится E_last.
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    m.handle(ms(0), sealed(2, 1));
    m.handle(ms(0), ready(2, "p2"));
    assert_eq!(m.handle(ms(0), Event::Status { epoch: 2, boot_id: "boot-2".into() }), []);
    assert_eq!((m.state(), m.e_last(), m.deadline()), (State::Fencing, Some((1, &point("base"))), None));
}

#[test]
fn lost_machine_without_ready_point_fails() {
    let new_boot = || "boot-2".to_string();
    for event in [
        Event::NodeDead,
        Event::Dirty { boot_id: new_boot() },
        Event::Sealed { epoch: 1, held: 1, boot_id: new_boot() },
    ] {
        let mut m = arming();
        assert_eq!(m.handle(ms(0), event), []);
        assert_eq!((m.state(), m.deadline()), (State::Failed, None));
    }

    // Базовая точка готова, но не подтверждена — поднимать всё ещё не из чего.
    let mut m = arming();
    m.handle(ms(0), sealed(1, 1));
    m.handle(ms(0), ready(1, "base"));
    m.handle(ms(0), Event::NodeDead);
    assert_eq!(m.state(), State::Failed);
}

#[test]
fn refused_release_goes_on_and_rejected_machine_fails() {
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    confirm(&mut m, 2, "p2");
    assert_eq!(m.handle(ms(0), Event::ReleaseRefused { epoch: 2 }), []);
    open_epoch(&mut m, 100, 3);

    let mut m = Machine::new(Settings::default(), TERM);
    m.handle(ms(0), Event::Rejected);
    assert_eq!((m.state(), m.deadline()), (State::Failed, None));
}

/// Окружение отвечает на действия; ответы приходят в случайном порядке, повторяются, вызовы отказывают,
/// heartbeat пропадает, машина иногда перезагружается. Затем тихая фаза: всё доставляется, отказов нет — автомат
/// обязан дойти до Idle, если не стоит в FENCING или FAILED.
#[test]
fn release_never_precedes_ready_and_confirmation() {
    let mut releases = 0;
    for seed in 0..2000 {
        let mut rng = fastrand::Rng::with_seed(seed);
        let mut m = Machine::new(Settings::default(), TERM);
        let (mut now, mut boot_id, mut silent) = (0, 1, false);
        let mut pool: Vec<Event> = Vec::new();
        let mut known = None;
        // Готовые и подтверждённые точки, каждая с номером своей эпохи.
        let (mut ready_seen, mut confirmed) = (HashSet::new(), HashSet::new());
        // Доля проваленных точек — от 0 до 50% в зависимости от seed.
        let failures = (seed % 6) as u32;
        let mut settled = false;
        for step in 0..1500 {
            let quiet = step >= 600;
            now += rng.u64(0..30);
            let current = format!("boot-{boot_id}");
            let event = match rng.u32(0..100) {
                _ if step == 600 => Event::HeartbeatBack,
                _ if quiet && !pool.is_empty() => pool.swap_remove(rng.usize(..pool.len())),
                _ if quiet => match m.deadline() {
                    Some(at) => {
                        now = now.max(at.as_millis() as u64);
                        Event::Tick
                    }
                    None => {
                        settled = true;
                        break;
                    }
                },
                0..8 => Event::Tick,
                8..16 => Event::Dirty { boot_id: current },
                16 => Event::HeartbeatLost,
                17..20 => Event::HeartbeatBack,
                20 if rng.u32(0..10) == 0 => {
                    boot_id += 1;
                    continue;
                }
                _ if pool.is_empty() => Event::Tick,
                _ => {
                    let i = rng.usize(..pool.len());
                    if rng.u32(0..4) == 0 { pool[i].clone() } else { pool.swap_remove(i) }
                }
            };
            match &event {
                Event::HeartbeatLost => silent = true,
                Event::HeartbeatBack => silent = false,
                Event::PointReady { epoch, point } => drop(ready_seen.insert((*epoch, point.clone()))),
                Event::Prepared { boot_id } => drop(known.get_or_insert_with(|| boot_id.clone())),
                // Подтверждение — только после PointReady и с тем boot_id, что узнали на Prepare.
                Event::Status { epoch, boot_id } if Some(boot_id) == known.as_ref() => {
                    confirmed.extend(ready_seen.iter().filter(|(e, _)| e == epoch).cloned());
                }
                _ => {}
            }
            for action in m.handle(ms(now), event) {
                if !quiet && rng.u32(0..10) == 0 {
                    pool.push(Event::Failed(action.clone()));
                    continue;
                }
                let boot_id = format!("boot-{boot_id}");
                match action {
                    Action::Prepare => pool.push(Event::Prepared { boot_id }),
                    Action::Seal { epoch, .. } => pool.push(Event::Sealed { epoch, held: rng.u32(0..3), boot_id }),
                    Action::Capture { epoch, .. } => {
                        let point = point(&format!("p{epoch}-{}", rng.u32(..)));
                        pool.push(Event::Captured { epoch, point: point.clone() });
                        pool.push(if !quiet && rng.u32(0..10) < failures {
                            Event::PointFailed { epoch, point }
                        } else {
                            Event::PointReady { epoch, point }
                        });
                    }
                    Action::Status { epoch } => pool.push(Event::Status { epoch, boot_id }),
                    Action::Release { epoch, .. } => {
                        assert!(!silent, "seed {seed}: Release без heartbeat");
                        assert!(
                            confirmed.iter().any(|(e, _)| *e == epoch),
                            "seed {seed}: Release({epoch}) без подтверждения"
                        );
                        releases += 1;
                        pool.push(Event::Released { epoch });
                    }
                    Action::RemovePoint(removed) => {
                        assert_ne!(m.e_last().map(|(_, p)| p), Some(&removed), "seed {seed}: удаляют E_last");
                    }
                }
            }
            if let Some((epoch, point)) = m.e_last() {
                let last = (epoch, point.clone());
                assert!(confirmed.contains(&last), "seed {seed}: E_last={last:?} без подтверждения");
            }
        }
        assert!(settled, "seed {seed}: тихая фаза не кончилась");
        if !matches!(m.state(), State::Fencing | State::Failed) {
            // Из Idle новый Dirty открывает окно; застрявшая эпоха срока не даст.
            m.handle(ms(now), Event::Dirty { boot_id: format!("boot-{boot_id}") });
            assert!(m.deadline().is_some() || m.state() == State::Fencing, "seed {seed}: застрял, {m:?}");
        }
    }
    assert!(releases > 5000, "тест пустой: {releases}");
}

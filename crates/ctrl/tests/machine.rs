//! Автомат без часов и сети: время — число, окружение — сам тест.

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
fn run() -> String {
    "run-1".into()
}
fn seal(epoch: u64) -> Action {
    Action::Seal { term: TERM, epoch }
}
fn capture(epoch: u64) -> Action {
    Action::Capture { term: TERM, epoch }
}
fn release(epoch: u64) -> Action {
    Action::Release { term: TERM, epoch, run: run() }
}
fn sealed(epoch: u64, held: u32) -> Event {
    Event::Sealed { epoch, held, boot_id: boot(), run: run() }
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

/// Эпоха 2 запечатана, ждём ответа на Capture.
fn waiting_capture() -> Machine {
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    assert_eq!(m.handle(ms(0), sealed(2, 1)), [capture(2)]);
    m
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
    // Повтор ответа прошлой эпохи шаг не закрывает.
    assert_eq!(m.handle(ms(0), Event::Released { epoch: 1 }), []);
    repeats(&mut m, release(2));
    m.handle(ms(0), Event::Released { epoch: 2 });
    let remove = Action::RemovePoint(point("x"));
    assert_eq!(m.handle(ms(100), Event::Failed(remove.clone())), []);
    assert_eq!(m.handle(ms(200), Event::Tick), [remove]);
}

#[test]
fn failed_point_is_removed_and_captured_again() {
    let mut m = waiting_capture();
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
    let mut m = waiting_capture();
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

/// Точку ещё не удалили, поэтому поиск по меткам нашёл её снова: повторы Capture на этом не кончаются.
#[test]
fn repeated_capture_that_names_the_failed_point_is_repeated() {
    let mut m = waiting_capture();
    m.handle(ms(0), Event::PointFailed { epoch: 2, point: point("bad") });
    assert_eq!(m.handle(ms(100), Event::Tick), [capture(2)]);
    assert_eq!(m.handle(ms(110), Event::Captured { epoch: 2, point: point("bad") }), []);
    assert_eq!(m.deadline(), Some(ms(210)));
    assert_eq!(m.handle(ms(210), Event::Tick), [capture(2)]);
}

/// Ответ на первый Seal пришёл, а повтор исполнил уже другой запуск агента: Release называет того, кто ответил.
#[test]
fn release_names_the_agent_run_that_answered_seal() {
    let answer = |run: &str| Event::Sealed { epoch: 2, held: 1, boot_id: boot(), run: run.into() };
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    assert_eq!(m.handle(ms(0), answer("run-1")), [capture(2)]);
    assert_eq!(m.handle(ms(0), answer("run-2")), []);
    m.handle(ms(0), ready(2, "p2"));
    assert_eq!(m.handle(ms(0), status(2)), [release(2)]);
}

#[test]
fn any_ready_point_of_the_epoch_is_taken() {
    let mut m = waiting_capture();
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
    let mut m = waiting_capture();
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
        Event::Sealed { epoch: 1, held: 1, boot_id: new_boot(), run: run() },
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

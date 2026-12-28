//! Автомат без часов и сети: время — число, окружение — сам тест.

use std::time::Duration;

use lazarus_ctrl::machine::{Action, Compaction, Event, Kind, Left, Machine, PointId, Reason, Settings, State};

const TERM: u64 = 7;
/// Записей на диск, со слов агента. Счёт один и тот же, а чистых копий без `relocate` нет (ADR-0023).
const WRITES: u64 = 5;

/// Окна по простою в этих тестах не открываются: про них свои тесты.
fn settings() -> Settings {
    Settings { idle: Duration::MAX, ..Settings::default() }
}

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
    Event::Status { epoch, boot_id: boot(), writes: Some(WRITES) }
}
fn dirty() -> Event {
    Event::Dirty { boot_id: boot() }
}

/// Машина после Prepare, ждёт ответа на Seal базовой эпохи.
fn arming() -> Machine {
    arming_with(settings())
}

fn arming_with(settings: Settings) -> Machine {
    let mut m = Machine::new(settings, TERM);
    assert_eq!(m.deadline(), Some(ms(0)));
    assert_eq!(m.handle(ms(0), Event::Tick), [Action::Prepare]);
    assert_eq!(m.handle(ms(0), Event::Prepared { boot_id: boot(), e_last: None, writes: None }), [seal(1)]);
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
fn second_dirty_does_not_move_the_coalescing_window() {
    let mut m = protected();
    assert_eq!(m.handle(ms(0), dirty()), []);
    assert_eq!(m.handle(ms(15), dirty()), []);
    assert_eq!(m.deadline(), Some(ms(20)));
}

#[test]
fn failed_removal_sets_the_deadline_of_its_retry() {
    let mut m = protected();
    assert_eq!(m.deadline(), None);
    assert_eq!(m.handle(ms(100), Event::Failed(Action::RemovePoint(point("x")))), []);
    assert_eq!(m.deadline(), Some(ms(200)));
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
    assert_eq!(
        m.handle(ms(0), Event::Status { epoch: 2, boot_id: "boot-2".into(), writes: None }),
        [fence(TERM + 1, 1, "base")]
    );
    assert_eq!((m.state(), m.e_last(), m.deadline()), (State::Fencing, Some((1, &point("base"))), None));
}

fn fence(term: u64, epoch: u64, name: &str) -> Action {
    Action::Fence { term, epoch, point: point(name) }
}
fn restore(term: u64, epoch: u64, name: &str) -> Action {
    Action::Restore { term, epoch, point: point(name) }
}
fn restored() -> Event {
    Event::Restored { boot_id: boot(), writes: None }
}

/// PROTECTED с `E_last` эпохи 2 и базовой `base`.
fn with_last() -> Machine {
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    confirm(&mut m, 2, "p2");
    m.handle(ms(0), Event::Released { epoch: 2 });
    m
}

/// Она же, потерянная и поднятая из этой `E_last` поколением `TERM + 1`.
fn raised() -> Machine {
    let mut m = with_last();
    m.handle(ms(0), Event::NodeDead);
    m.handle(ms(0), Event::Fenced);
    m.handle(ms(0), restored());
    m
}

#[test]
fn failover_takes_a_new_term_and_hears_nothing_about_the_old_machine() {
    let mut m = with_last();
    assert_eq!(m.handle(ms(0), Event::NodeDead), [fence(TERM + 1, 2, "p2")]);
    assert_eq!(m.term(), TERM + 1);
    let old = [
        dirty(),
        Event::Dirty { boot_id: "boot-2".into() },
        sealed(3, 1),
        ready(3, "late"),
        Event::NodeDead,
        Event::HeartbeatLost,
        Event::HeartbeatBack,
        restored(),
    ];
    for (state, action) in [(State::Fencing, fence(TERM + 1, 2, "p2")), (State::Restoring, restore(TERM + 1, 2, "p2"))]
    {
        for event in old.iter().filter(|event| state == State::Fencing || **event != restored()) {
            assert_eq!(m.handle(ms(0), event.clone()), [], "{event:?}");
        }
        assert_eq!((m.state(), m.term(), m.e_last()), (state, TERM + 1, Some((2, &point("p2")))));
        assert_eq!(m.deadline(), None);
        // Отказ действия — повтор после паузы.
        assert_eq!(m.handle(ms(100), Event::Failed(action.clone())), []);
        assert_eq!(m.handle(ms(200), Event::Tick), [action]);
        if state == State::Fencing {
            assert_eq!(m.handle(ms(200), Event::Fenced), [restore(TERM + 1, 2, "p2")]);
        }
    }
    let next = Action::Seal { term: TERM + 1, epoch: 3 };
    assert_eq!(m.handle(ms(200), restored()), [next]);
    assert_eq!((m.state(), m.e_last()), (State::Arming, Some((2, &point("p2")))));
}

#[test]
fn until_the_new_base_point_a_loss_raises_from_the_same_e_last() {
    let mut m = raised();
    assert_eq!(m.handle(ms(0), Event::NodeDead), [fence(TERM + 2, 2, "p2")]);
    m.handle(ms(0), Event::Fenced);
    m.handle(ms(0), restored());

    // Новая базовая подтверждена и выпущена — прежняя E_last удаляется обычным путём (A-21).
    let term = TERM + 2;
    assert_eq!(m.handle(ms(0), sealed(3, 0)), [Action::Capture { term, epoch: 3 }]);
    m.handle(ms(0), ready(3, "new"));
    assert_eq!(m.handle(ms(0), status(3)), [Action::Release { term, epoch: 3, run: run() }]);
    assert_eq!(m.handle(ms(0), Event::Released { epoch: 3 }), [Action::RemovePoint(point("p2"))]);
    assert_eq!((m.state(), m.e_last()), (State::Protected, Some((3, &point("new")))));
}

#[test]
fn raised_machine_that_rebooted_or_stopped_is_failed_over_from_the_same_e_last() {
    for lost in [Event::Restored { boot_id: "boot-2".into(), writes: None }, Event::RestoredLost] {
        let mut m = with_last();
        m.handle(ms(0), Event::NodeDead);
        // Пока новой машины нет, терять нечего.
        assert_eq!(m.handle(ms(0), Event::RestoredLost), []);
        m.handle(ms(0), Event::Fenced);
        assert_eq!(m.handle(ms(0), lost), [fence(TERM + 2, 2, "p2")]);
        assert_eq!((m.state(), m.e_last()), (State::Fencing, Some((2, &point("p2")))));
        m.handle(ms(0), Event::Fenced);
        assert_eq!(m.handle(ms(0), restored()), [Action::Seal { term: TERM + 2, epoch: 3 }], "boot_id тот же");
    }
}

#[test]
fn fifth_new_machine_lost_in_a_row_is_not_replaced() {
    let mut m = with_last();
    assert_eq!(m.handle(ms(0), Event::NodeDead), [fence(TERM + 1, 2, "p2")]);
    assert_eq!(m.lost(), 0, "исходная машина — не попытка");
    // Теряем по-разному: до ответа агента и после него, но до базовой точки.
    for lost in 1..5 {
        // Отказ вызова и его повтор — не потеря.
        m.handle(ms(0), Event::Failed(fence(TERM + u64::from(lost), 2, "p2")));
        m.handle(ms(100), Event::Tick);
        m.handle(ms(100), Event::Fenced);
        let next = [fence(TERM + 1 + u64::from(lost), 2, "p2")];
        if lost % 2 == 0 {
            m.handle(ms(100), restored());
            assert_eq!(m.handle(ms(100), Event::NodeDead), next);
        } else {
            assert_eq!(m.handle(ms(100), Event::RestoredLost), next);
        }
        assert_eq!(m.lost(), lost);
    }
    m.handle(ms(100), Event::Fenced);
    gives_up(&mut m, Event::RestoredLost, State::Restoring);
    assert_eq!((m.lost(), m.term(), m.e_last()), (5, TERM + 5, Some((2, &point("p2")))));
}

/// Событие, после которого поднимать нечего или незачем: `FAILED` видно, только когда он записан.
fn gives_up(m: &mut Machine, lost: Event, shown: State) {
    assert_eq!(m.handle(ms(200), lost), [Action::GiveUp]);
    assert_eq!(m.handle(ms(200), Event::Failed(Action::GiveUp)), []);
    // О потерянной машине слушать нечего.
    assert_eq!((m.handle(ms(200), dirty()), m.handle(ms(200), Event::NodeDead)), (vec![], vec![]));
    assert_eq!((m.state(), m.deadline()), (shown, Some(ms(300))));
    assert_eq!(m.handle(ms(300), Event::Tick), [Action::GiveUp]);
    assert_eq!(m.handle(ms(300), Event::GivenUp), []);
    assert_eq!((m.state(), m.deadline()), (State::Failed, None));
}

#[test]
fn confirmed_base_point_starts_the_count_of_lost_machines_anew() {
    let mut m = raised();
    m.handle(ms(0), Event::NodeDead);
    m.handle(ms(0), Event::Fenced);
    m.handle(ms(0), restored());
    assert_eq!(m.lost(), 1);
    m.handle(ms(0), sealed(3, 0));
    m.handle(ms(0), ready(3, "new"));
    assert_eq!(m.lost(), 1, "готовая, но не подтверждённая точка счёт не обнуляет");
    m.handle(ms(0), status(3));
    assert_eq!(m.lost(), 0);
    // Потеря машины со своей базовой точкой — не попытка.
    m.handle(ms(0), Event::NodeDead);
    assert_eq!((m.state(), m.lost()), (State::Fencing, 0));
}

#[test]
fn answers_of_the_old_term_are_stale_except_a_failed_removal() {
    let mut m = with_last();
    m.handle(ms(0), Event::NodeDead);
    assert!(m.stale(TERM, &sealed(3, 1)) && m.stale(TERM, &restored()));
    assert!(!m.stale(TERM + 1, &restored()));
    assert!(!m.stale(TERM, &Event::Failed(Action::RemovePoint(point("x")))));
}

#[test]
fn lost_machine_without_ready_point_fails() {
    let new_boot = || "boot-2".to_string();
    for event in [
        Event::NodeDead,
        Event::Dirty { boot_id: new_boot() },
        Event::Sealed { epoch: 1, held: 1, boot_id: new_boot(), run: run() },
    ] {
        gives_up(&mut arming(), event, State::Arming);
    }

    // Базовая точка готова, но не подтверждена — поднимать всё ещё не из чего.
    let mut m = arming();
    m.handle(ms(0), sealed(1, 1));
    m.handle(ms(0), ready(1, "base"));
    gives_up(&mut m, Event::NodeDead, State::Arming);
}

#[test]
fn refused_release_goes_on_and_rejected_machine_fails() {
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    confirm(&mut m, 2, "p2");
    assert_eq!(m.handle(ms(50), Event::ReleaseRefused { epoch: 2 }), []);
    // Без единого Dirty: про уже запечатанное агент его не повторит.
    assert_eq!(m.deadline(), Some(ms(70)));
    assert_eq!(m.handle(ms(70), Event::Tick), [seal(3)]);

    let mut m = Machine::new(settings(), TERM);
    m.handle(ms(0), Event::Rejected);
    assert_eq!((m.state(), m.deadline()), (State::Failed, None));
}

/// PROTECTED с базовой точкой `base` под своими настройками.
fn based(settings: Settings) -> Machine {
    let mut m = arming_with(settings);
    confirm(&mut m, 1, "base");
    m.handle(ms(0), Event::Released { epoch: 1 });
    m
}

/// Поколение из двух эпох; идёт вторая, ждём ответа на её Release.
fn last_epoch_of_generation(more: Settings) -> Machine {
    let mut m = based(Settings { generation: 2, ..more });
    for (epoch, name) in [(2, "p2"), (3, "p3")] {
        open_epoch(&mut m, 0, epoch);
        confirm(&mut m, epoch, name);
        if epoch == 2 {
            m.handle(ms(0), Event::Released { epoch });
        }
    }
    m
}

fn compact(keep: Option<&str>, upto: u64) -> Action {
    Action::Compact { keep: keep.map(point), upto }
}
fn probe(upto: u64) -> Action {
    Action::Probe { upto }
}
fn probed(upto: u64) -> Event {
    Event::Probed { upto, boot_id: boot(), writes: Some(WRITES) }
}
fn explain(name: &str) -> Action {
    Action::Explain { point: point(name) }
}
fn explained(name: &str, layers: bool) -> Event {
    Event::Explained { point: point(name), layers }
}

/// Машина в открытом окне ответила, и точки удалены.
fn emptied(m: &mut Machine, at: u64, upto: u64) {
    assert!(matches!(m.handle(ms(at), probed(upto))[..], [Action::Compact { .. }]));
    assert_eq!(m.handle(ms(at), Event::Compacted { epoch: upto }), []);
}

/// Точка `name` эпохи `epoch` снята в `at` и за срок не готова из-за слоёв.
fn out_of_layers(m: &mut Machine, at: u64, epoch: u64, name: &str) {
    m.handle(ms(at), sealed(epoch, 1));
    m.handle(ms(at), Event::Captured { epoch, point: point(name) });
    assert_eq!(m.deadline(), Some(ms(at + 10_000)));
    assert_eq!(m.handle(ms(at + 10_000), Event::Tick), [explain(name)]);
    assert_eq!(m.handle(ms(at + 10_000), explained(name, true)), [probe(epoch)]);
}

#[test]
fn generation_window_runs_its_steps_in_order_and_releases_only_after_the_new_base() {
    let mut m = last_epoch_of_generation(settings());
    assert_eq!((m.compaction(), m.chain()), (None, 2));
    // Release последней эпохи подтверждён — окно. Пока машина не ответила, целы все точки, и прошлая тоже.
    assert_eq!(m.handle(ms(0), Event::Released { epoch: 3 }), [probe(3)]);
    assert_eq!(m.compaction(), Some(Compaction { kind: Kind::Generation, reason: Reason::Epochs }));
    assert_eq!((m.state(), m.e_last(), m.chain()), (State::Compacting, Some((3, &point("p3"))), 2));
    assert_eq!(m.handle(ms(0), probed(3)), [compact(Some("base"), 3)]);
    // E_last отступила к базовой: остальное удаляется.
    assert_eq!((m.state(), m.e_last(), m.chain()), (State::Compacting, Some((1, &point("base"))), 0));
    assert_eq!(m.handle(ms(5), dirty()), []);
    assert_eq!(m.deadline(), None, "пока точки не удалены, ждать нечего");
    assert_eq!(m.handle(ms(10), Event::Compacted { epoch: 3 }), []);
    assert_eq!(m.deadline(), Some(ms(2010)));
    assert_eq!(m.handle(ms(2009), Event::Tick), []);
    assert_eq!(m.handle(ms(2010), Event::Tick), [seal(4)]);
    // Очередь пуста, а базовая точка всё равно нужна.
    assert_eq!(m.handle(ms(2010), sealed(4, 0)), [capture(4)]);
    assert_eq!(m.handle(ms(2010), ready(4, "new")), [Action::Status { epoch: 4 }]);
    assert_eq!(m.handle(ms(2010), status(4)), [Action::RemovePoint(point("base")), release(4)]);
    assert_eq!((m.state(), m.compaction(), m.chain(), m.generations()), (State::Protected, None, 0, 1));
    assert_eq!(m.e_last(), Some((4, &point("new"))));
}

#[test]
fn window_waits_for_the_heartbeat() {
    let mut m = last_epoch_of_generation(settings());
    m.handle(ms(0), Event::Released { epoch: 3 });
    m.handle(ms(0), probed(3));
    assert_eq!(m.handle(ms(0), Event::HeartbeatLost), []);
    assert_eq!(m.state(), State::Suspect);
    assert_eq!(m.handle(ms(10), Event::Compacted { epoch: 3 }), []);
    assert_eq!((m.deadline(), m.handle(ms(5000), Event::Tick)), (None, vec![]));
    assert_eq!(m.handle(ms(5000), Event::HeartbeatBack), []);
    assert_eq!(m.handle(ms(5000), Event::Tick), [seal(4)]);
    m.handle(ms(5000), Event::HeartbeatLost);
    assert_eq!(m.handle(ms(5000), sealed(4, 1)), [], "новых шагов окна без heartbeat нет");
    assert_eq!(m.handle(ms(6000), Event::HeartbeatBack), [capture(4)]);
    assert_eq!(m.state(), State::Compacting);
}

#[test]
fn point_overdue_opens_a_window_and_the_second_one_makes_it_full() {
    let mut m = protected();
    open_epoch(&mut m, 0, 2);
    out_of_layers(&mut m, 20, 2, "stuck");
    assert_eq!(m.compaction().map(|window| window.kind), Some(Kind::Generation));
    emptied(&mut m, 10_020, 2);
    assert_eq!(m.handle(ms(12_020), Event::Tick), [seal(3)]);
    out_of_layers(&mut m, 12_020, 3, "again");
    // Базовая цела, пока машина не ответит и в ставшем полным окне.
    assert_eq!(m.compaction().map(|window| window.kind), Some(Kind::Full));
    assert_eq!(m.e_last(), Some((1, &point("base"))));
    assert_eq!(m.handle(ms(22_020), probed(3)), [compact(None, 3)]);
    assert_eq!(m.e_last(), None);
}

/// Пул закрыт: на каждом сроке причину спрашивают заново, точек не трогают и ждут ту же.
#[test]
fn overdue_point_with_another_reason_is_only_waited_for() {
    let mut m = waiting_capture();
    m.handle(ms(0), Event::Captured { epoch: 2, point: point("slow") });
    for at in [10_000, 20_000, 30_000] {
        assert_eq!(m.deadline(), Some(ms(at)));
        assert_eq!(m.handle(ms(at), Event::Tick), [explain("slow")]);
        assert_eq!(m.deadline(), None, "ответа ещё нет");
        assert_eq!(m.handle(ms(at), explained("other", true)), [], "опоздавший ответ о другой точке");
        assert_eq!(m.handle(ms(at), explained("slow", false)), []);
        assert_eq!((m.state(), m.compaction()), (State::Protected, None));
        assert_eq!(m.e_last(), Some((1, &point("base"))));
    }
    assert_eq!(m.handle(ms(30_001), explained("slow", true)), [], "ответ на прошлый вопрос");
    assert_eq!(m.handle(ms(30_001), ready(2, "slow")), [Action::Status { epoch: 2 }]);
    assert_eq!(m.handle(ms(30_001), status(2)), [release(2)]);
}

/// Машину не прочитали — спросить снова; в тишине окно не открыть, и после неё причину спрашивают заново.
#[test]
fn reason_of_an_overdue_point_is_asked_until_it_is_known() {
    let mut m = waiting_capture();
    m.handle(ms(0), Event::Captured { epoch: 2, point: point("slow") });
    m.handle(ms(10_000), Event::Tick);
    assert_eq!(m.handle(ms(10_000), Event::Failed(explain("slow"))), []);
    assert_eq!(m.handle(ms(10_100), Event::Tick), [explain("slow")]);
    m.handle(ms(10_100), Event::HeartbeatLost);
    assert_eq!(m.handle(ms(10_200), explained("slow", true)), []);
    assert_eq!((m.compaction(), m.deadline()), (None, None));
    assert_eq!(m.handle(ms(10_300), Event::HeartbeatBack), []);
    assert_eq!(m.deadline(), Some(ms(10_200)), "срок отодвинут на длину тишины");
    assert_eq!(m.handle(ms(10_300), Event::Tick), [explain("slow")]);
    assert_eq!(m.handle(ms(10_300), explained("slow", true)), [probe(2)]);
}

/// Без базовой точки удалять нечего, а срок не крутит вхолостую.
#[test]
fn overdue_base_point_of_a_new_protection_is_only_waited_for() {
    let mut m = arming();
    m.handle(ms(0), sealed(1, 0));
    m.handle(ms(0), Event::Captured { epoch: 1, point: point("base") });
    assert_eq!((m.deadline(), m.handle(ms(60_000), Event::Tick)), (None, vec![]));
}

/// После failover срок есть и у базовой точки, но окна нет: удалять нечего, а `E_last` старой машины трогать нельзя.
#[test]
fn overdue_base_point_after_a_failover_opens_no_window() {
    let mut m = raised();
    m.handle(ms(0), sealed(3, 0));
    m.handle(ms(0), Event::Captured { epoch: 3, point: point("new") });
    assert_eq!(m.handle(ms(10_000), Event::Tick), [explain("new")]);
    assert_eq!(m.handle(ms(10_000), explained("new", true)), []);
    assert_eq!((m.state(), m.compaction(), m.deadline()), (State::Arming, None, Some(ms(20_000))));
    // Точки не будет никогда: машина перезагрузилась во время снимка.
    let rebooted = Event::Dirty { boot_id: "boot-2".into() };
    assert_eq!(m.handle(ms(20_000), rebooted), [fence(TERM + 2, 2, "p2")]);
}

#[test]
fn idle_ends_the_generation_early_but_not_an_empty_one() {
    let mut m = based(Settings { idle_from: 1, ..Settings::default() });
    assert_eq!(m.deadline(), None, "кроме базовой, точек нет");
    open_epoch(&mut m, 0, 2);
    confirm(&mut m, 2, "p2");
    m.handle(ms(100), Event::Released { epoch: 2 });
    assert_eq!(m.deadline(), Some(ms(2100)));
    assert_eq!(m.handle(ms(2100), Event::Tick), [probe(2)]);
    assert_eq!(m.compaction(), Some(Compaction { kind: Kind::Generation, reason: Reason::Idle }));
}

/// От Sealed базовой эпохи окна до выпуска.
fn close_window(m: &mut Machine, epoch: u64) {
    m.handle(ms(0), sealed(epoch, 0));
    m.handle(ms(0), ready(epoch, &format!("p{epoch}")));
    assert_eq!(m.handle(ms(0), status(epoch)).last(), Some(&release(epoch)));
    m.handle(ms(0), Event::Released { epoch });
}

/// Настоящий размер: 15 поколений по 40 эпох. Двенадцатому над базовой не хватило бы слоя на резерв, и тринадцатое
/// начинается без базовой точки прежних.
#[test]
fn twelfth_window_of_forty_epoch_generations_is_full() {
    let mut m = protected();
    let (mut epoch, mut at, mut seen) = (1, 0, Vec::new());
    let mut epochs = 0;
    while seen.len() < 15 {
        epoch += 1;
        open_epoch(&mut m, at, epoch);
        confirm(&mut m, epoch, &format!("p{epoch}"));
        m.handle(ms(at), Event::Released { epoch });
        epochs += 1;
        at += 100;
        let Some(window) = m.compaction() else { continue };
        seen.push((window.kind, std::mem::take(&mut epochs)));
        emptied(&mut m, at, epoch);
        at += 2000;
        epoch += 1;
        assert_eq!(m.handle(ms(at), Event::Tick), [seal(epoch)]);
        close_window(&mut m, epoch);
    }
    for (n, window) in seen.iter().enumerate() {
        let expected = if n == 11 { (Kind::Full, 39) } else { (Kind::Generation, 40) };
        assert_eq!(*window, expected, "{n}");
    }
    assert_eq!(m.generations(), 3);
}

#[test]
fn every_full_every_window_drops_the_base_point() {
    let mut m = based(Settings { generation: 1, full_every: 3, ..settings() });
    let mut kinds = Vec::new();
    let mut epoch = 1;
    for round in 0..6 {
        let at = round * 10_000;
        epoch += 1;
        open_epoch(&mut m, at, epoch);
        confirm(&mut m, epoch, &format!("p{epoch}"));
        m.handle(ms(at), Event::Released { epoch });
        kinds.push(m.compaction().expect("окно").kind);
        emptied(&mut m, at, epoch);
        epoch += 1;
        assert_eq!(m.handle(ms(at + 2000), Event::Tick), [seal(epoch)]);
        close_window(&mut m, epoch);
    }
    use Kind::{Full, Generation};
    assert_eq!(kinds, [Generation, Generation, Full, Generation, Generation, Full]);
}

#[test]
fn machine_lost_in_a_window_goes_back_to_the_base_and_without_it_fails() {
    let mut m = last_epoch_of_generation(settings());
    m.handle(ms(0), Event::Released { epoch: 3 });
    emptied(&mut m, 0, 3);
    let window = m.compaction();
    assert!(window.is_some());
    // Воркер замолчал раньше, чем его признали мёртвым: новой машины это не касается.
    m.handle(ms(0), Event::HeartbeatLost);
    assert_eq!(m.handle(ms(0), Event::NodeDead), [fence(TERM + 1, 1, "base")]);
    assert_eq!(m.handle(ms(0), Event::Fenced), [restore(TERM + 1, 1, "base")]);
    // И поднятая потеряна: окно всё ещё открыто.
    assert_eq!(m.handle(ms(0), Event::RestoredLost), [fence(TERM + 2, 1, "base")]);
    m.handle(ms(0), Event::Fenced);
    assert_eq!(m.compaction(), window);
    assert_eq!(m.handle(ms(0), restored()), [Action::Seal { term: TERM + 2, epoch: 2 }]);
    assert_eq!((m.state(), m.compaction(), m.generations()), (State::Arming, None, 0));

    let mut m = last_epoch_of_generation(Settings { full_every: 1, ..settings() });
    m.handle(ms(0), Event::Released { epoch: 3 });
    emptied(&mut m, 0, 3);
    let window = m.compaction();
    m.handle(ms(0), Event::HeartbeatLost);
    gives_up(&mut m, Event::NodeDead, State::Suspect);
    assert_eq!(m.compaction(), window, "окно закрыть нечем");
}

/// Машина умерла или перезагрузилась до открытия окна, а узнали об этом после: ни одной точки не удалено.
#[test]
fn window_removes_nothing_until_the_same_machine_answers() {
    for full_every in [12, 1] {
        let opened = || {
            let mut m = last_epoch_of_generation(Settings { full_every, ..settings() });
            assert_eq!(m.handle(ms(0), Event::Released { epoch: 3 }), [probe(3)]);
            m
        };
        let mut m = opened();
        assert_eq!(m.handle(ms(0), status(3)), [], "этот ответ мог уйти до окна");
        assert_eq!(m.handle(ms(0), Event::Failed(probe(3))), []);
        assert_eq!(m.handle(ms(100), Event::Tick), [probe(3)]);
        m.handle(ms(100), Event::HeartbeatLost);
        assert_eq!(m.handle(ms(100), probed(3)), [], "новых шагов окна без heartbeat нет");
        assert_eq!(m.handle(ms(200), Event::HeartbeatBack), [probe(3)]);
        assert_eq!(m.handle(ms(200), Event::NodeDead), [fence(TERM + 1, 3, "p3")]);

        let another = Event::Probed { upto: 3, boot_id: "boot-2".into(), writes: None };
        assert_eq!(opened().handle(ms(0), another), [fence(TERM + 1, 3, "p3")]);
    }
}

/// Окно поколения с чистыми копиями до ответа на `Status` его базовой точки `new`; `writes` — счёт из ответа на `Probe`.
fn window_counting(writes: Option<u64>) -> Machine {
    let mut m = last_epoch_of_generation(Settings { relocate: 80, ..settings() });
    m.handle(ms(0), Event::Released { epoch: 3 });
    window_closes(m, writes)
}
/// То же, когда окно после третьей эпохи уже открыто.
fn window_closes(mut m: Machine, writes: Option<u64>) -> Machine {
    m.handle(ms(0), Event::Probed { upto: 3, boot_id: boot(), writes });
    m.handle(ms(0), Event::Compacted { epoch: 3 });
    m.handle(ms(2000), Event::Tick);
    m.handle(ms(2000), sealed(4, 0));
    assert_eq!(m.handle(ms(2000), ready(4, "new")), [Action::Status { epoch: 4 }]);
    m
}
fn recount() -> Action {
    Action::Recount { point: point("new"), writes: WRITES }
}
fn recounted(writes: Option<u64>) -> Event {
    Event::Recounted { point: point("new"), boot_id: boot(), writes }
}
fn copy() -> Action {
    Action::Copy { point: point("new"), writes: WRITES }
}

/// Чистая копия — только когда содержимое диска точки известно: счёт до снимка и два ответа после него одинаковы.
#[test]
fn base_point_of_a_window_is_copied_only_if_three_counts_of_disk_writes_agree() {
    let same = Some(WRITES);
    let closed = [Action::RemovePoint(point("base")), release(4)];
    for (before, after) in [(same, Some(6)), (same, Some(4)), (same, None), (None, same), (None, None)] {
        let mut m = window_counting(before);
        let status = Event::Status { epoch: 4, boot_id: boot(), writes: after };
        assert_eq!(m.handle(ms(2000), status), closed, "{before:?}, {after:?}");
    }
    for (again, then) in [(same, vec![copy()]), (Some(6), vec![]), (None, vec![])] {
        let mut m = window_counting(same);
        // Выпуска копия не ждёт.
        assert_eq!(m.handle(ms(2000), status(4)), [&closed[..], &[recount()]].concat());
        assert_eq!(m.handle(ms(2000), recounted(again)), then, "{again:?}");
        assert_eq!(m.handle(ms(2000), recounted(same)), [], "повтор того же ответа");
    }
    // Базовая точка не из окна: до её снимка счёта не спрашивали.
    let mut m = arming_with(Settings { relocate: 80, ..settings() });
    confirm(&mut m, 1, "base");
}

/// Эпохи идут, пока базовую точку копируют, а следующее окно до конца копии ничего не удаляет.
#[test]
fn window_removes_nothing_while_its_base_point_is_being_copied() {
    let ends = [Event::Copied { point: point("new"), term: TERM, epoch: 4 }, Event::Failed(copy())];
    for end in ends.map(Some).into_iter().chain([None]) {
        let mut m = window_counting(Some(WRITES));
        m.handle(ms(2000), status(4));
        m.handle(ms(2000), Event::Released { epoch: 4 });
        let (last, ends) = match end {
            Some(end) => (m.handle(ms(2000), recounted(Some(WRITES))), end),
            None => (vec![copy()], Event::Failed(recount())),
        };
        assert_eq!(last, [copy()]);
        epoch_at(&mut m, 3000, 5);
        open_epoch(&mut m, 4000, 6);
        confirm(&mut m, 6, "p6");
        assert_eq!(m.handle(ms(4100), Event::Released { epoch: 6 }), [probe(6)]);
        assert_eq!(m.handle(ms(4100), probed(6)), []);
        assert_eq!((m.e_last(), m.deadline()), (Some((6, &point("p6"))), Some(ms(4200))));
        assert_eq!(m.handle(ms(4200), Event::Tick), [probe(6)], "спрашивает снова");
        let former = Event::Copied { point: point("base"), term: TERM, epoch: 1 };
        assert_eq!(m.handle(ms(4200), former), [], "ответ о прежней точке");
        assert_eq!(m.handle(ms(4200), probed(6)), []);
        assert_eq!(m.handle(ms(4250), ends), [], "второй попытки нет: её сделает это окно");
        assert_eq!(m.handle(ms(4300), Event::Tick), [probe(6)]);
        assert_eq!(m.handle(ms(4300), probed(6)), [compact(Some("new"), 6)]);
    }
}

/// Без стоянки портов переезд оборвал бы соединения здоровой машины: она остаётся, и эпохи идут дальше (ADR-0017). Стоянку
/// проверяют и у базовой точки, и ещё раз после чистой копии.
// Поломки: `stays` не смотрит на `parked`; новый автомат считает, что стоянка есть. Проверено.
#[test]
fn machine_does_not_move_without_a_parking_for_its_ports() {
    let ways = [(None, None), (Some(false), Some(true)), (Some(true), Some(false)), (Some(true), None)];
    for (before, later) in ways {
        let settings = Settings { relocate: 3, generation: 2, ..settings() };
        let mut m = Machine::new(settings, TERM);
        m.handle(ms(0), Event::Tick);
        m.handle(ms(0), Event::Prepared { boot_id: boot(), e_last: None, writes: Some(WRITES) });
        for event in [sealed(1, 0), ready(1, "base"), status(1), Event::Released { epoch: 1 }] {
            m.handle(ms(0), event);
        }
        m.handle(ms(0), Event::Recounted { point: point("base"), boot_id: boot(), writes: Some(WRITES) });
        m.handle(ms(0), Event::Copied { point: point("base"), term: TERM, epoch: 1 });
        epoch_at(&mut m, 0, 2);
        epoch_at(&mut m, 0, 3);
        let mut m = window_closes(m, Some(WRITES));

        before.into_iter().for_each(|parked| m.parked(parked));
        let mut done = m.handle(ms(2000), status(4));
        later.into_iter().for_each(|parked| m.parked(parked));
        for event in [Event::Released { epoch: 4 }, recounted(Some(WRITES))] {
            done.extend(m.handle(ms(2000), event));
        }
        done.extend(m.handle(ms(2000), Event::Copied { point: point("new"), term: TERM, epoch: 1 }));
        let stayed = |action: &&Action| matches!(action, Action::Stay(why) if why.contains("стоянки портов нет"));
        let moves = (before, later) == (Some(true), None);
        assert_eq!(done.iter().filter(stayed).count(), usize::from(!moves), "{before:?}, {later:?}: {done:?}");
        assert_eq!(done.contains(&fence(TERM + 1, 4, "new")), moves, "{before:?}, {later:?}: {done:?}");
        if !moves {
            open_epoch(&mut m, 3000, 5);
        }
    }
}

/// Копию прежней машины следующая не ждёт, а счёт, названный в окне, где её потеряли, к новой базовой не относится.
#[test]
fn loss_of_the_machine_forgets_the_copy_and_the_count() {
    let mut m = window_counting(Some(WRITES));
    assert_eq!(m.handle(ms(2000), Event::NodeDead), [fence(TERM + 1, 1, "base")]);
    m.handle(ms(2000), Event::Fenced);
    assert_eq!(m.handle(ms(2000), restored()), [Action::Seal { term: TERM + 1, epoch: 2 }]);
    m.handle(ms(2000), sealed(2, 0));
    m.handle(ms(2000), ready(2, "raised"));
    let release = Action::Release { term: TERM + 1, epoch: 2, run: run() };
    assert_eq!(m.handle(ms(2000), status(2)), [release], "поднятая своего счёта не назвала");

    let mut m = window_counting(Some(WRITES));
    m.handle(ms(2000), status(4));
    let rebooted = Event::Recounted { point: point("new"), boot_id: "boot-2".into(), writes: Some(WRITES) };
    assert_eq!(m.handle(ms(2000), rebooted), [fence(TERM + 1, 4, "new")]);
}

/// Эпоха с выпуском в момент `at`.
fn epoch_at(m: &mut Machine, at: u64, epoch: u64) {
    open_epoch(m, at, epoch);
    confirm(m, epoch, &format!("p{epoch}"));
    m.handle(ms(at + 20), Event::Released { epoch });
}

/// Базовая точка и `count` эпох после неё.
fn epochs_of(settings: Settings, count: u64) -> Machine {
    let mut m = based(settings);
    for epoch in 2..2 + count {
        epoch_at(&mut m, 0, epoch);
    }
    m
}

#[test]
fn idle_waits_for_half_a_generation() {
    for settings in [Settings::default(), Settings { full_idle: 1, ..Settings::default() }] {
        let mut m = epochs_of(settings, 19);
        assert_eq!((m.deadline(), m.handle(ms(3_600_000), Event::Tick)), (None, vec![]));
        assert_eq!(m.compaction(), None);

        let mut m = epochs_of(settings, 20);
        assert_eq!(m.deadline(), Some(ms(2020)));
        m.handle(ms(2020), Event::Tick);
        let kind = if settings.full_idle == 1 { Kind::Full } else { Kind::Generation };
        assert_eq!(m.compaction(), Some(Compaction { kind, reason: Reason::Idle }));
    }
}

/// Простой дольше `idle` после каждой эпохи: окно не после каждой, а раз в двадцать.
#[test]
fn rare_output_does_not_open_a_window_after_every_epoch() {
    let mut m = based(Settings::default());
    let (mut epoch, mut windows) = (1, 0);
    for n in 0..40 {
        let at = n * 5000;
        epoch += 1;
        epoch_at(&mut m, at, epoch);
        m.handle(ms(at + 2020), Event::Tick);
        if m.compaction().is_some() {
            windows += 1;
            emptied(&mut m, at + 2020, epoch);
            epoch += 1;
            assert_eq!(m.handle(ms(at + 4020), Event::Tick), [seal(epoch)]);
            close_window(&mut m, epoch);
        }
    }
    assert_eq!(windows, 2);
}

#[test]
fn silence_of_the_heartbeat_is_not_idle() {
    let mut m = based(Settings { idle_from: 1, ..Settings::default() });
    epoch_at(&mut m, 0, 2);
    assert_eq!(m.deadline(), Some(ms(2020)));
    m.handle(ms(100), Event::HeartbeatLost);
    // Повторная весть начала молчания не сдвигает.
    m.handle(ms(2000), Event::HeartbeatLost);
    assert_eq!(m.handle(ms(3100), Event::HeartbeatBack), []);
    assert_eq!(m.deadline(), Some(ms(5020)));
    assert_eq!(m.handle(ms(3100), Event::Tick), []);
    assert_eq!(m.compaction(), None);
}

#[test]
fn silence_of_the_heartbeat_does_not_count_against_the_point() {
    let mut m = waiting_capture();
    m.handle(ms(0), Event::Captured { epoch: 2, point: point("slow") });
    m.handle(ms(1000), Event::HeartbeatLost);
    assert_eq!(m.handle(ms(11_000), Event::HeartbeatBack), []);
    assert_eq!((m.deadline(), m.handle(ms(11_000), Event::Tick)), (Some(ms(20_000)), vec![]));
    assert_eq!(m.compaction(), None);

    // Внутри окна то же: иначе удалили бы и последнюю базовую.
    m.handle(ms(20_000), Event::Tick);
    m.handle(ms(20_000), explained("slow", true));
    emptied(&mut m, 20_000, 2);
    assert_eq!(m.handle(ms(22_000), Event::Tick), [seal(3)]);
    m.handle(ms(22_000), sealed(3, 1));
    m.handle(ms(22_000), Event::Captured { epoch: 3, point: point("again") });
    m.handle(ms(23_000), Event::HeartbeatLost);
    m.handle(ms(33_000), Event::HeartbeatBack);
    assert_eq!(m.handle(ms(33_000), Event::Tick), []);
    assert_eq!(m.compaction().map(|window| window.kind), Some(Kind::Generation));
    assert_eq!(m.e_last(), Some((1, &point("base"))));
}

/// Машина прошлого запуска: он оставил точки `p3` и `p4` этой загрузки и запечатанную эпоху 9.
fn inherited(window: Option<Kind>) -> Machine {
    let left = |epoch: u64| Left { epoch, point: point(&format!("p{epoch}")), boot_id: boot() };
    let mut m = Machine::inherit(settings(), TERM, vec![left(3), left(4)], Some(boot()), window);
    assert_eq!(m.handle(ms(0), Event::Tick), [Action::Prepare]);
    assert_eq!(m.e_last(), Some((4, &point("p4"))));
    m.resume(TERM, 9);
    m
}

#[test]
fn inherited_machine_takes_its_own_base_point_above_everything_sealed_before() {
    let mut m = inherited(None);
    assert_eq!(m.handle(ms(0), Event::Prepared { boot_id: boot(), e_last: None, writes: None }), [seal(10)]);
    assert_eq!(m.state(), State::Arming, "точку прошлого запуска этот не подтверждал");
    assert_eq!(m.handle(ms(0), sealed(10, 0)), [capture(10)], "и при пустой очереди");
    assert_eq!(m.handle(ms(0), ready(10, "p10")), [Action::Status { epoch: 10 }]);
    assert_eq!(m.handle(ms(0), status(10)), [release(10)]);
    assert_eq!((m.state(), m.base(), m.chain()), (State::Protected, Some(10), 0));
    assert_eq!(m.handle(ms(0), Event::Released { epoch: 10 }), [Action::RemovePoint(point("p4"))]);
}

#[test]
fn window_of_the_former_run_ends_with_the_new_base_point() {
    for kind in [Kind::Generation, Kind::Full] {
        let mut m = inherited(Some(kind));
        assert_eq!((m.state(), m.compaction().map(|window| window.kind)), (State::Compacting, Some(kind)));
        assert_eq!(m.handle(ms(0), Event::Prepared { boot_id: boot(), e_last: None, writes: None }), [seal(10)]);
        m.handle(ms(0), sealed(10, 0));
        m.handle(ms(0), ready(10, "p10"));
        assert!(m.handle(ms(0), status(10)).contains(&release(10)));
        assert_eq!((m.state(), m.compaction()), (State::Protected, None));
    }
}

/// Точек прошлый запуск не оставил: он был в полном окне или до первой точки. Ту ли машину он защищал, скажет загрузка.
#[test]
fn inherited_machine_without_points_is_lost_if_it_rebooted() {
    let shown = [(None, State::Arming), (Some(Kind::Full), State::Compacting)];
    for (window, shown) in shown {
        let inherit = || Machine::inherit(settings(), TERM, vec![], Some(boot()), window);
        assert_eq!(inherit().handle(ms(0), Event::Prepared { boot_id: boot(), e_last: None, writes: None }), [seal(1)]);
        gives_up(&mut inherit(), Event::Prepared { boot_id: "boot-2".into(), e_last: None, writes: None }, shown);
    }
}

/// Поднятая машина назвала загрузку `boot_id`, а не ту, что в метке точки.
fn restored_as(m: &mut Machine, boot_id: &str) -> Vec<Action> {
    m.handle(ms(0), Event::Fenced);
    m.handle(ms(0), Event::Restored { boot_id: boot_id.into(), writes: None })
}

#[test]
fn point_with_the_memory_of_another_boot_gives_way_to_the_previous_one() {
    let mut m = inherited(None);
    let rebooted = Event::Prepared { boot_id: "boot-2".into(), e_last: None, writes: None };
    assert_eq!(m.handle(ms(0), rebooted), [fence(TERM + 1, 4, "p4")]);
    // Один раз машина могла перезагрузиться и сама: такую поднимают из той же точки.
    assert_eq!(restored_as(&mut m, "boot-2"), [fence(TERM + 2, 4, "p4")]);
    assert_eq!(restored_as(&mut m, "boot-2"), [fence(TERM + 3, 3, "p3")]);
    assert_eq!(restored_as(&mut m, &boot()), [Action::Seal { term: TERM + 3, epoch: 10 }]);

    let mut m = inherited(None);
    m.handle(ms(0), Event::NodeDead);
    for (n, boot_id) in ["boot-2", "boot-3"].iter().enumerate() {
        let again = fence(TERM + 2 + n as u64, 4, "p4");
        assert_eq!(restored_as(&mut m, boot_id), [again], "загрузка каждый раз своя: точка годна");
    }
}

#[test]
fn failover_of_the_former_run_goes_on_in_its_term_and_keeps_the_count_of_lost_machines() {
    for fenced in [false, true] {
        let left = vec![Left { epoch: 4, point: point("p4"), boot_id: boot() }];
        let mut m = Machine::inherit(settings(), TERM, left, None, None);
        m.fail_over(fenced, 2);
        let step = if fenced { restore(TERM, 4, "p4") } else { fence(TERM, 4, "p4") };
        assert_eq!(m.handle(ms(0), Event::Tick), [step]);
        m.handle(ms(0), Event::Fenced);
        assert_eq!(m.handle(ms(0), Event::RestoredLost), [fence(TERM + 1, 4, "p4")]);
        assert_eq!(m.lost(), 3);
    }
}

/// Пустая эпоха занимает номер без следа, и больше восьми таких подряд не бывает (ADR-0026).
#[test]
fn ninth_empty_epoch_in_a_row_takes_a_point() {
    let mut m = protected();
    let mut epoch = 1;
    for _ in 0..2 {
        for _ in 0..8 {
            epoch += 1;
            open_epoch(&mut m, 100 * epoch, epoch);
            assert_eq!(m.handle(ms(0), sealed(epoch, 0)), [], "эпоха {epoch}");
        }
        epoch += 1;
        open_epoch(&mut m, 100 * epoch, epoch);
        assert_eq!(m.handle(ms(0), sealed(epoch, 0)), [capture(epoch)]);
        assert_eq!(m.handle(ms(0), ready(epoch, "empty")), [Action::Status { epoch }]);
        assert_eq!(m.handle(ms(0), status(epoch)), [release(epoch)]);
        m.handle(ms(0), Event::Released { epoch });
    }

    // Счёт начинает заново и обычная эпоха.
    for held in [0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0] {
        epoch += 1;
        open_epoch(&mut m, 100 * epoch, epoch);
        if held > 0 {
            confirm(&mut m, epoch, "full");
            m.handle(ms(0), Event::Released { epoch });
        } else {
            assert_eq!(m.handle(ms(0), sealed(epoch, 0)), [], "эпоха {epoch}");
        }
    }
}

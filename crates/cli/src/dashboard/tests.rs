//! Экран целиком на `TestBackend`: эталоны — обычная работа и отличия от неё по строкам.

use contracts::lazarus::{
    Alarm, Counters, EpochDone, FailoverStep, Missed, StateChanged, Window, WindowClosed, WindowOpened,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::widgets::Paragraph;

use super::*;

#[path = "../../tests/support/mod.rs"]
mod support;

fn unit(state: State) -> Unit {
    let counters = Counters { epochs: 4, packets_released: 12, windows: 1, window_us: 500_000, ..Counters::default() };
    Unit { term: 1, epoch: 4, chain: 23, counters: Some(counters), ..support::unit(state) }
}

fn status(unit: Unit) -> UnitsAnswer {
    let worker = |name: &str, silent_ms| Worker { name: name.into(), alive: true, linked: true, silent_ms };
    let workers = vec![worker("worker-1", 40), worker("worker-2", 60)];
    UnitsAnswer { units: vec![unit], workers, run: "r1".into(), now_us: 20_000_000 }
}

fn tell(model: &mut Model, time_us: u64, what: What) {
    let run = model.run.clone();
    model.event(&Event { at: model.at + 1, time_us, run, unit: "mch_a".into(), what: Some(what) });
}

fn epoch(ready_us: u32, base: bool) -> What {
    let done = EpochDone {
        seal_us: 1000,
        capture_us: 14_000,
        ready_us,
        confirm_us: 1000,
        release_us: 1000,
        base,
        ..EpochDone::default()
    };
    What::Epoch(done)
}

fn turned(to: State) -> What {
    What::State(StateChanged { to: to.into(), ..StateChanged::default() })
}

fn step(step: Step, term: u64) -> What {
    What::Failover(FailoverStep { step: step.into(), term, ..FailoverStep::default() })
}

/// Защищённая машина и четыре эпохи по 25, 55, 40 и 83 мс.
fn working() -> Model {
    let mut model = Model::new(String::new());
    model.status(status(unit(State::Protected)));
    for (n, (ready, base)) in [(8_000, true), (38_000, false), (23_000, false), (66_000, false)].into_iter().enumerate()
    {
        tell(&mut model, 10_000_000 + n as u64, epoch(ready, base));
    }
    model
}

fn drawn(model: &Model, size: (u16, u16), silent_s: u64, lost: Lost) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).unwrap();
    let silent = Duration::from_secs(silent_s);
    let lines = model.screen(size.0, size.1, silent, lost);
    terminal.draw(|frame| frame.render_widget(Paragraph::new(lines), frame.area())).unwrap();
    terminal.backend().buffer().clone()
}

fn text(buffer: &Buffer) -> Vec<String> {
    let cells = buffer.content.chunks(usize::from(buffer.area.width));
    cells.map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>().trim_end().to_owned()).collect()
}

fn screen(model: &Model) -> Vec<String> {
    text(&drawn(model, (120, 36), 0, None))
}

/// Эталон обычной работы с заменёнными строками: всё прочее обязано совпасть.
fn like_working(changes: &[(usize, &str)]) -> Vec<String> {
    let mut lines: Vec<String> = WORKING.lines().map(str::to_owned).collect();
    for &(at, line) in changes {
        lines[at] = line.to_owned();
    }
    lines
}

const WORKING: &str = "\
lazarus dashboard · q quits
WORKERS
worker-1        alive  stream up  silent     40 ms   machine
worker-2        alive  stream up  silent     60 ms   standby
MACHINE redis  mch_a
┏━━━━━━━━━━━━━━━━━━━━━━━┓
┃   P R O T E C T E D   ┃
┗━━━━━━━━━━━━━━━━━━━━━━━┛
term 1   epoch 4   generation 0
chain 23/64 ███████████████████████················┃························  mark at 40



OUTPUT DELAY  last 4 epochs · p50 40 ms · p99 83 ms · top 83 ms · ▲ base ■ window
   █
   █
   █
   █
 █ █
 █ █
 █▆█
 ███
▅███
████
████
████
▲

seal 1 · capture 14 · ready 66 · confirm 1 · release 1 ms
FAILOVER (controller clock)
none in this run

THIS RUN
epochs 4 · packets released 12, dropped 0 · capture refusals 0
windows 1 · protected 95.0 % of the time · failovers 0
Lost writes: —";

#[test]
fn working_screen_and_colors() {
    let buffer = drawn(&working(), (120, 36), 0, None);
    assert_eq!(text(&buffer), like_working(&[]));
    assert_eq!(buffer[(4, 6)].fg, Color::Green);
    for (state, fg, bg) in [
        (State::Arming, Color::Yellow, Color::Reset),
        (State::Compacting, Color::Yellow, Color::Reset),
        (State::Suspect, Color::Red, Color::Reset),
        (State::Fencing, Color::Red, Color::Reset),
        (State::Restoring, Color::Red, Color::Reset),
        (State::Failed, Color::White, Color::Red),
    ] {
        let mut model = working();
        model.status(status(unit(state)));
        let cell = drawn(&model, (120, 36), 0, None)[(4, 6)].clone();
        assert_eq!((cell.fg, cell.bg), (fg, bg), "{state:?}");
    }
}

#[test]
fn an_open_window_says_what_a_failure_does_now() {
    for (kind, then) in [(WindowKind::Generation, "rolls back to epoch 4"), (WindowKind::Full, "loses the memory")] {
        let mut model = working();
        let open = WindowOpened { kind: kind.into(), reason: 1, base_epoch: 4 };
        tell(&mut model, 18_600_000, What::WindowOpened(open));
        let window = Some(Window { kind: kind.into(), reason: 1, since_us: 18_600_000 });
        model.status(status(Unit { window, chain: 0, ..unit(State::Compacting) }));
        let line = format!("no guarantee for 1.4 s: a failure now {then}");
        let expected = like_working(&[
            (6, "┃   C O M P A C T I N G   ┃"),
            (5, "┏━━━━━━━━━━━━━━━━━━━━━━━━━┓"),
            (7, "┗━━━━━━━━━━━━━━━━━━━━━━━━━┛"),
            (9, "chain 0/64 ·······································┃························  mark at 40"),
            (10, &line),
            (27, "    ■"),
            (34, "windows 1 · protected 81.0 % of the time · failovers 0"),
        ]);
        assert_eq!(screen(&model), expected);
    }
    // Базовая точка после окна отмечена и окном, и базой.
    let mut model = working();
    tell(&mut model, 1, What::WindowOpened(WindowOpened { kind: 1, reason: 1, base_epoch: 4 }));
    tell(&mut model, 2, What::WindowClosed(WindowClosed { kind: 1, base_epoch: 5 }));
    tell(&mut model, 3, epoch(8_000, true));
    assert_eq!(screen(&model)[26..28], ["▲   ▲", "    ■"]);
}

#[test]
fn a_lost_machine_has_no_open_window() {
    let mut model = working();
    let window = Some(Window { kind: WindowKind::Full.into(), reason: 1, since_us: 18_600_000 });
    let alarm = "the machine is lost".to_owned();
    model.status(status(Unit { window, alarm, ..unit(State::Failed) }));
    let shown = screen(&model).join("\n");
    assert!(!shown.contains("no guarantee"), "{shown}");
    assert!(shown.contains("ALARM: the machine is lost"), "{shown}");
}

#[test]
fn a_failover_is_timed_and_then_summed_up() {
    let mut model = working();
    tell(&mut model, 4_800_000, turned(State::Suspect));
    model.status(status(unit(State::Suspect)));
    tell(&mut model, 16_900_000, turned(State::Fencing));
    tell(&mut model, 16_900_000, step(Step::Verdict, 2));
    tell(&mut model, 17_200_000, step(Step::Fenced, 2));
    model.status(status(Unit { term: 2, ..unit(State::Restoring) }));
    let midway = like_working(&[
        (5, "┏━━━━━━━━━━━━━━━━━━━━━━━┓"),
        (6, "┃   R E S T O R I N G   ┃"),
        (8, "term 2   epoch 4   generation 0"),
        (30, "in progress: 15.2 s"),
        (31, "verdict 12.1 · fenced 12.4 · disks …"),
    ]);
    assert_eq!(screen(&model), midway);

    tell(&mut model, 19_000_000, turned(State::Protected));
    tell(&mut model, 20_000_000, step(Step::Promoted, 2));
    let moved = Unit { term: 2, worker: "worker-2".into(), standby: "worker-1".into(), ..unit(State::Protected) };
    model.status(status(moved.clone()));
    let after = like_working(&[
        (2, "worker-1        alive  stream up  silent     40 ms   standby"),
        (3, "worker-2        alive  stream up  silent     60 ms   machine"),
        (8, "term 2   epoch 4   generation 0"),
        (30, "term 1 → 2, worker-1 → worker-2, 15.2 s"),
    ]);
    assert_eq!(screen(&model), after);

    // Открытый после failover не видел старого воркера и не выдумывает его.
    let mut late = Model::new(String::new());
    late.status(status(moved));
    tell(&mut late, 4_800_000, turned(State::Suspect));
    tell(&mut late, 16_900_000, step(Step::Verdict, 2));
    tell(&mut late, 20_000_000, step(Step::Promoted, 2));
    assert_eq!(screen(&late)[30], "term 1 → 2, — → worker-2, 15.2 s");

    // Ложное подозрение итог не заменяет.
    tell(&mut model, 21_000_000, turned(State::Suspect));
    tell(&mut model, 22_000_000, turned(State::Protected));
    assert_eq!(screen(&model), after);
}

#[test]
fn an_alarm_is_shown_as_sent_and_server_text_cannot_drive_the_terminal() {
    let mut model = working();
    let mut bad = unit(State::Protected);
    (bad.name, bad.alarm) = ("re\x1b[2Jdis".into(), "резервный\x1b]0;x\x07 воркер".into());
    let mut answer = status(bad);
    answer.workers[1].name = "w\r2".into();
    model.status(answer);
    tell(&mut model, 1, What::Alarm(Alarm { text: "t".into(), raised: true }));
    let buffer = drawn(&model, (120, 36), 0, None);
    let expected = like_working(&[
        (3, "w 2             alive  stream up  silent     60 ms"),
        (4, "MACHINE re [2Jdis  mch_a"),
        (11, "ALARM: резервный ]0;x  воркер"),
    ]);
    assert_eq!(text(&buffer), expected);
    assert_eq!(buffer[(0, 11)].fg, Color::Red);
    assert!(buffer.content.iter().all(|cell| !cell.symbol().contains(char::is_control)));
}

#[test]
fn a_long_alarm_takes_more_lines_and_shows_where_it_is_cut() {
    let alarmed = |length: usize| {
        let mut model = working();
        let alarm = format!("{}END", "x".repeat(length - 3));
        model.status(status(Unit { alarm, ..unit(State::Protected) }));
        model
    };
    let first = format!("ALARM: {}", "x".repeat(113));
    let second = format!("{}END", "x".repeat(34));
    assert_eq!(screen(&alarmed(150)), like_working(&[(11, &first), (12, &second)]));

    // Четыре причины: лишние строки берутся у графика, конец на месте.
    let shown = screen(&alarmed(301));
    assert_eq!(shown[13], format!("{}END", "x".repeat(65)));
    assert!(shown[14].starts_with("OUTPUT DELAY") && shown[35] == "Lost writes: —", "{shown:?}");

    let shown = text(&drawn(&alarmed(900), (100, 30), 0, None));
    assert_eq!(shown[15], format!("{}…", "x".repeat(99)));
    assert!(shown[16].starts_with("OUTPUT DELAY") && shown[29] == "Lost writes: —", "{shown:?}");
}

#[test]
fn the_workers_of_the_machine_are_never_hidden() {
    let mut model = working();
    // Воркер машины пятый, резервный — последний из шести: без закрепления обоих на экране нет.
    let mut answer = status(Unit { worker: "worker-5".into(), standby: "worker-6".into(), ..unit(State::Suspect) });
    for name in ["worker-3", "worker-4-long-name", "worker-5", "worker-6"] {
        answer.workers.push(Worker { name: name.into(), ..Worker::default() });
    }
    model.status(answer);
    let shown = screen(&model);
    assert_eq!(
        shown[2..7],
        [
            "worker-1        alive  stream up  silent     40 ms",
            "worker-5        DEAD   NO STREAM  silent      0 ms   machine",
            "worker-6        DEAD   NO STREAM  silent      0 ms   standby",
            "3 more",
            "MACHINE redis  mch_a",
        ]
    );

    // Ровно четыре помещаются все, без строки «N more».
    let mut answer = status(unit(State::Protected));
    for name in ["worker-3", "worker-4"] {
        answer.workers.push(Worker { name: name.into(), ..Worker::default() });
    }
    model.status(answer);
    assert_eq!(
        screen(&model)[4..7],
        [
            "worker-3        DEAD   NO STREAM  silent      0 ms",
            "worker-4        DEAD   NO STREAM  silent      0 ms",
            "MACHINE redis  mch_a",
        ]
    );

    let mut answer = status(unit(State::Protected));
    answer.workers[0].name = "worker-1-long-name".into();
    model.status(answer);
    assert_eq!(screen(&model)[2], "worker-1-long-name alive  stream up  silent     40 ms");
}

#[test]
fn a_lost_link_keeps_the_picture_and_the_report_gives_lost_writes() {
    let buffer = drawn(&working(), (120, 36), 3, Some((0, 7)));
    let expected = like_working(&[
        (0, "lazarus dashboard · q quits   no connection to the controller, 3 s"),
        (35, "Lost writes: 0 · inside windows, separately: 7"),
    ]);
    assert_eq!(text(&buffer), expected);
}

#[test]
fn without_a_machine_the_screen_waits_and_a_small_one_asks_for_room() {
    for (asked, what) in [("", "a protected machine"), ("mch_x", "machine mch_x")] {
        let mut model = Model::new(asked.into());
        let empty = UnitsAnswer { units: Vec::new(), ..status(unit(State::Protected)) };
        model.status(if asked.is_empty() { empty } else { status(unit(State::Protected)) });
        let waiting = format!("waiting for {what}…");
        let mut expected = vec![
            "lazarus dashboard · q quits",
            "WORKERS",
            "worker-1        alive  stream up  silent     40 ms",
            "worker-2        alive  stream up  silent     60 ms",
            "",
            &waiting,
        ];
        expected.resize(36, "");
        assert_eq!(screen(&model), expected);
    }
    for (width, height) in [(99, 30), (100, 29)] {
        let shown = text(&drawn(&working(), (width, height), 0, None));
        assert_eq!(shown[0], format!("Enlarge the window: at least 100×30, now {width}×{height}."));
        assert_eq!(shown[1], "q quits.");
        assert!(shown[2..].iter().all(String::is_empty));
    }
    let least = text(&drawn(&working(), (100, 30), 0, None));
    assert_eq!(least[29], "Lost writes: —");
}

#[test]
fn a_new_run_starts_the_graph_over_and_a_gap_hides_the_share() {
    let mut model = working();
    model.status(UnitsAnswer { run: "r2".into(), ..status(unit(State::Protected)) });
    assert_eq!((model.at, screen(&model)[13].as_str()), (0, "OUTPUT DELAY  no epochs yet"));
    tell(&mut model, 1, epoch(8_000, false));
    assert!(screen(&model)[13].starts_with("OUTPUT DELAY  last 1 epochs · p50 25 ms"));

    // Событие нового запуска приходит раньше `Status`.
    let event = Event { at: 1, run: "r3".into(), unit: "mch_a".into(), what: Some(epoch(9_000, false)), time_us: 2 };
    model.event(&event);
    assert!(screen(&model)[13].starts_with("OUTPUT DELAY  last 1 epochs · p50 26 ms"));

    tell(&mut model, 3, What::Missed(Missed { first: 9 }));
    tell(&mut model, 4, epoch(8_000, false));
    assert!(screen(&model)[34].contains("protected — of the time"));
}

#[test]
fn the_graph_keeps_the_last_120_epochs() {
    let mut model = working();
    for _ in 0..120 {
        tell(&mut model, 1, epoch(8_000, false));
    }
    let shown = screen(&model);
    assert!(shown[13].starts_with("OUTPUT DELAY  last 120 epochs · p50 25 ms · p99 25 ms · top 25 ms"));
    assert_eq!(shown[24], "█".repeat(120));
    assert!(text(&drawn(&model, (100, 30), 0, None))[13].starts_with("OUTPUT DELAY  last 100 epochs"));

    // Выброс левее края графика не входит ни в проценты, ни в верх шкалы.
    tell(&mut model, 1, epoch(5_000_000, false));
    for _ in 0..110 {
        tell(&mut model, 1, epoch(8_000, false));
    }
    assert!(screen(&model)[13].contains("last 120 epochs · p50 25 ms · p99 25 ms · top 5017 ms"));
    let narrow = text(&drawn(&model, (100, 30), 0, None));
    assert!(narrow[13].contains("last 100 epochs · p50 25 ms · p99 25 ms · top 25 ms"), "{}", narrow[13]);
    // Колонку занимает и окно, после которого эпох ещё не было.
    tell(&mut model, 2, What::WindowOpened(WindowOpened { kind: 1, reason: 1, base_epoch: 4 }));
    assert!(text(&drawn(&model, (100, 30), 0, None))[13].contains("last 99 epochs"));
}

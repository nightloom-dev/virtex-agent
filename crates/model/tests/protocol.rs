//! Прогоны модели протокола (AC-15). Отчёт идёт мимо перехвата вывода: его видно и у зелёного `cargo test`.

use std::io::Write;
use std::time::Instant;

use lazarus_model::{FAILED_OVER, FELL_BACK, Limits, MONOTONE, ONE_WRITER, Protocol, Rules, SYNCHRONY, WINDOW_LOSS};
use stateright::{Checker, HasDiscoveries, Model};

const MAIN: Limits = Limits { epochs: 3, requests: 2, faults: 2, calls: 1 };
const INVARIANTS: [&str; 3] = [SYNCHRONY, ONE_WRITER, MONOTONE];

/// Перебирает всё в этих пределах и возвращает нарушенные инварианты; прогон, не дошедший до failover, — провал.
fn explore(limits: Limits) -> Vec<&'static str> {
    let started = Instant::now();
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let checker = Protocol::new(limits, Rules::LAZARUS).checker().threads(threads).spawn_bfs().join();
    let mut found = checker.discoveries();
    let mut report = format!(
        "Модель проверяет протокол, а не код и не поведение virtax.\nПределы: {limits:?}\nСостояний: {}, глубина {}, \
         {:.0?}; из них отказ пришёлся на окно: {}\n",
        checker.unique_state_count(),
        checker.max_depth(),
        started.elapsed(),
        checker.model().in_window(),
    );
    let broken: Vec<_> = INVARIANTS.into_iter().filter(|name| found.contains_key(name)).collect();
    report += &format!("Контрпримеров к трём инвариантам: {}\n", broken.len());
    for name in &broken {
        let path = found.remove(name).expect("найден").into_actions();
        report += &format!("Упал «{name}»: {path:#?}\n");
    }
    write!(std::io::stdout(), "\n{report}").expect("stdout");
    for witness in [FAILED_OVER, WINDOW_LOSS, FELL_BACK] {
        assert!(found.contains_key(witness), "прогон пустой: не встретилось «{witness}»");
    }
    broken
}

/// Прогон с порчей обязан уронить именно этот инвариант; путь к нему — кратчайший.
fn breaks(what: &str, limits: Limits, rules: Rules, invariant: &'static str) {
    let until = HasDiscoveries::AnyOf([invariant].into());
    let checker = Protocol::new(limits, rules).checker().finish_when(until).spawn_bfs().join();
    let path = checker.discovery(invariant).unwrap_or_else(|| panic!("{what}: контрпримера к «{invariant}» нет"));
    let (states, steps) = (checker.unique_state_count(), path.into_actions());
    let report = format!("Порча «{what}», {limits:?}: состояний {states}, упал «{invariant}»: {steps:#?}\n");
    write!(std::io::stdout(), "\n{report}").expect("stdout");
}

#[test]
fn protocol_keeps_all_three_invariants() {
    assert_eq!(explore(MAIN), [""; 0], "упали инварианты, пути выше");
}

/// Большой прогон: три отказа. Команда и числа — docs/modules/model.md.
#[test]
#[ignore = "минуты и гигабайты: отдельной командой из docs/modules/model.md"]
fn protocol_keeps_all_three_invariants_with_three_faults() {
    assert_eq!(explore(Limits { faults: 3, ..MAIN }), [""; 0], "упали инварианты, пути выше");
}

#[test]
fn epoch_boundary_at_the_hook_loses_seen_output() {
    let rules = Rules { sealed_by_call: false, ..Rules::LAZARUS };
    breaks("граница эпохи — хук", Limits { epochs: 2, requests: 1, ..MAIN }, rules, SYNCHRONY);
}

#[test]
fn release_without_boot_check_loses_seen_output() {
    let rules = Rules { boot_after_ready: false, ..Rules::LAZARUS };
    breaks("Release без сверки boot", Limits { calls: 0, ..MAIN }, rules, SYNCHRONY);
}

#[test]
fn release_without_run_check_loses_seen_output() {
    let rules = Rules { run_in_release: false, ..Rules::LAZARUS };
    breaks("Release без сверки run", Limits { epochs: 2, requests: 1, ..MAIN }, rules, SYNCHRONY);
}

/// Принятая дыра ADR-0013: контроллер перезапустился, в той же эпохе машина перезагрузилась до снимка, и воркер умер.
#[test]
fn unlabelled_point_after_controller_restart_loses_seen_output() {
    let rules = Rules { boot_on_point: false, ..Rules::LAZARUS };
    breaks("точка без метки boot", Limits { epochs: 2, faults: 3, calls: 0, ..MAIN }, rules, SYNCHRONY);
}

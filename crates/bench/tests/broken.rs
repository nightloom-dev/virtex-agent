//! Заведомо сломанные истории пойманы и названы, правильные проходят, отказы в окнах — отдельно.

use lazarus_bench::check::{Failures, Fault, Kind, Offset, Report, Window, check};
use lazarus_bench::history::{Op, Outcome, Record, parse};

fn rec(op: Op, call: i64, ret: i64, outcome: Outcome) -> Record {
    Record { client: 1, conn: 1, op, key: "k".into(), call_us: call, return_us: Some(ret), outcome }
}

/// Операции строго друг за другом, все `ok`.
fn seq(ops: Vec<Op>) -> Vec<Record> {
    ops.into_iter().zip(0..).map(|(op, i)| rec(op, i * 10 + 1, i * 10 + 5, Outcome::Ok)).collect()
}

fn w(v: &str) -> Op {
    Op::Write(v.into())
}
fn r(v: &str) -> Op {
    Op::Read((!v.is_empty()).then(|| v.into()))
}
fn a(v: &str) -> Op {
    Op::Append(v.into())
}
fn l(v: &str) -> Op {
    Op::List(v.split_whitespace().map(String::from).collect())
}

fn run(history: &[Record], faults: &[Fault], windows: &[Window]) -> Report {
    check(history, Failures { faults, windows, offset: Offset { min_us: -2, max_us: 2 } }).unwrap()
}

fn found(ops: Vec<Op>) -> Vec<(Kind, String)> {
    run(&seq(ops), &[], &[]).violations.into_iter().map(|v| (v.kind, v.value)).collect()
}

#[test]
fn every_broken_history_is_caught_and_named() {
    let cases = [
        (vec![w("1"), w("2"), r("1")], Kind::LostWrite, "2"),
        (vec![w("1"), r("")], Kind::LostWrite, "1"),
        (vec![a("1"), a("2"), l("1")], Kind::LostWrite, "2"),
        (vec![w("1"), w("2"), r("2"), r("1")], Kind::Rollback, "2"),
        (vec![a("1"), a("2"), l("1 2"), l("1")], Kind::Rollback, "2"),
        (vec![w("1"), w("2"), r("2"), r("1"), r("2")], Kind::StaleRead, "2"),
        (vec![a("1"), a("2"), l("1"), l("1 2")], Kind::StaleRead, "2"),
        (vec![w("1"), r("7")], Kind::Fabricated, "7"),
        (vec![r("1"), w("1")], Kind::Fabricated, "1"),
        (vec![a("1"), l("1 7")], Kind::Fabricated, "7"),
        (vec![a("1"), l("1 1")], Kind::Duplicate, "1"),
        (vec![Op::Fund(100), Op::Total(100), Op::Total(90)], Kind::SumMismatch, "90"),
        (vec![w("1"), w("2"), r("2"), r("1"), r("2"), r("1")], Kind::SplitBrain, "2"),
        (vec![a("1"), a("2"), l("1 2"), a("3"), l("1 3"), l("1 2"), l("1 3")], Kind::SplitBrain, "2"),
        (vec![a("1"), a("2"), l("2 1")], Kind::NotLinearizable, "1"),
    ];
    for (ops, kind, value) in cases {
        let got = found(ops.clone());
        assert!(got.contains(&(kind, value.into())), "{ops:?}: ждали {kind:?} {value}, нашли {got:?}");
    }
}

#[test]
fn value_of_a_failed_write_is_fabricated() {
    let h = [rec(w("1"), 1, 2, Outcome::Fail), rec(r("1"), 3, 4, Outcome::Ok)];
    assert_eq!(run(&h, &[], &[]).violations[0].kind, Kind::Fabricated);
}

#[test]
fn correct_histories_pass() {
    assert_eq!(found(vec![w("1"), r("1"), w("2"), r("2")]), []);
    assert_eq!(found(vec![a("1"), l("1"), a("2"), l("1 2")]), []);
    assert_eq!(found(vec![Op::Fund(5), Op::Total(5)]), []);
    // Конкурентные записи и чтения, unknown: одна применилась поздно, другая не применилась вовсе.
    let h = [
        rec(w("1"), 1, 20, Outcome::Ok),
        rec(w("2"), 2, 3, Outcome::Unknown),
        rec(w("3"), 4, 5, Outcome::Unknown),
        rec(r(""), 6, 7, Outcome::Ok),
        rec(r("1"), 25, 26, Outcome::Ok),
        rec(r("2"), 30, 31, Outcome::Ok),
        rec(r("9"), 32, 33, Outcome::Unknown),
    ];
    assert_eq!(run(&h, &[], &[]).violations, []);
}

#[test]
fn unknown_write_once_seen_must_stay() {
    let mut h = seq(vec![w("1"), w("2"), r("2"), r("1")]);
    h[1].outcome = Outcome::Unknown;
    let report = run(&h, &[], &[]);
    assert_eq!((report.violations[0].kind, report.violations[0].acked), (Kind::Rollback, false));
    assert_eq!(report.lost_acked(false), 0);
}

#[test]
fn unread_acknowledged_writes_are_reported_as_unverified() {
    assert_eq!(run(&seq(vec![w("1"), r("1"), w("2")]), &[], &[]).unverified, 1);
}

#[test]
fn fault_surely_inside_a_window_goes_to_a_separate_line() {
    // w1 [1,5], w2 [11,15], чтение старого [21,25]; отказ между ними.
    let h = seq(vec![w("1"), w("2"), r("1")]);
    let fault = Fault { from_us: 17, to_us: 18 };
    let inside = run(&h, &[fault], &[Window { from_us: 15, to_us: Some(20) }]);
    assert_eq!((inside.lost_acked(true), inside.lost_acked(false)), (1, 0));
    // Погрешность часов ±2: окно, не накрывающее отказ с запасом, не извиняет.
    for window in [Window { from_us: 16, to_us: None }, Window { from_us: 10, to_us: Some(19) }] {
        let report = run(&h, &[fault], &[window]);
        assert_eq!((report.lost_acked(true), report.lost_acked(false)), (0, 1), "{window:?}");
    }
    // Второй возможный виновник вне окна — потеря не извиняется.
    let report = run(&h, &[fault, Fault { from_us: 20, to_us: 20 }], &[Window { from_us: 10, to_us: Some(20) }]);
    assert_eq!(report.lost_acked(false), 1);
}

#[test]
fn window_does_not_excuse_fabricated_values() {
    let report =
        run(&seq(vec![w("1"), r("7")]), &[Fault { from_us: 7, to_us: 7 }], &[Window { from_us: 0, to_us: None }]);
    assert_eq!(report.violations_in(false).count(), 1);
}

#[test]
fn offset_bounds_come_from_one_status_call() {
    let o = Offset::measure(100, 1000, 140);
    assert_eq!((o.min_us, o.max_us), (860, 900));
}

#[test]
fn history_lines_round_trip_and_broken_lines_are_errors() {
    let h = seq(vec![w("1"), r(""), a("2"), l("2"), Op::Fund(1), Op::Total(1)]);
    let text: String = h.iter().map(|r| serde_json::to_string(r).unwrap() + "\n").collect();
    assert!(text.starts_with(r#"{"client":1,"conn":1,"op":"write","value":"1","key":"k","#), "{text}");
    assert_eq!(parse(&text).unwrap(), h);
    assert!(parse(&text[..text.len() - 5]).unwrap_err().starts_with("строка 6"));
}

#[test]
fn malformed_histories_are_refused() {
    let none = Failures { faults: &[], windows: &[], offset: Offset { min_us: 0, max_us: 0 } };
    assert!(check(&seq(vec![w("1"), w("1")]), none).is_err());
    assert!(check(&seq(vec![w("1"), a("2")]), none).is_err());
    let mut h = seq(vec![w("1")]);
    h[0].return_us = None;
    assert!(check(&h, none).is_err());
}

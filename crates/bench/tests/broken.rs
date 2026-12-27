//! Заведомо сломанные истории пойманы и названы, правильные проходят, отказы в окнах — отдельно.

use lazarus_bench::check::{Class, Failures, Fault, Keeps, Kind, Offset, Report, Window, check};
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
        (vec![a("1"), a("2"), l("1 2"), l("1"), l("1 2"), l("1")], Kind::SplitBrain, "2"),
        (vec![a("1"), a("2"), l("2 1")], Kind::NotLinearizable, "1"),
    ];
    for (ops, kind, value) in cases {
        let got = found(ops.clone());
        assert_eq!(got, [(kind, value.to_string())], "{ops:?}");
    }
}

#[test]
fn two_primaries_appending_are_caught_on_both_sides() {
    let got = found(vec![a("1"), a("2"), l("1 2"), a("3"), l("1 3"), l("1 2"), l("1 3")]);
    assert_eq!(got, [(Kind::SplitBrain, "2".to_string()), (Kind::StaleRead, "3".to_string())]);
}

#[test]
fn one_old_answer_is_one_stale_read_and_no_loss() {
    let count = |ops: Vec<Op>| run(&seq(ops), &[], &[]).lost_acked(false);
    let mut ops: Vec<Op> = (1..=100).map(|i| w(&i.to_string())).collect();
    ops.extend([r("100"), r("1"), r("100")]);
    assert_eq!(found(ops.clone()), [(Kind::StaleRead, "100".to_string())]);
    assert_eq!(count(ops), 0);
    // Новое значение прочитано только после старого, но записано до него: состояние тоже цело.
    let late = vec![w("1"), w("2"), w("3"), r("1"), r("3")];
    assert_eq!(found(late.clone()), [(Kind::StaleRead, "3".to_string())]);
    assert_eq!(count(late), 0);
    let two = vec![w("1"), w("2"), w("3"), r("3"), r("1"), r("3"), r("1"), r("3")];
    assert_eq!(found(two.clone()), [(Kind::SplitBrain, "3".to_string())]);
    assert_eq!(count(two), 0);
}

/// Что названо и сколько подтверждённых записей потеряно.
fn judged(ops: Vec<Op>) -> (Vec<(Kind, String)>, usize) {
    let report = run(&seq(ops), &[], &[]);
    (report.violations.iter().map(|v| (v.kind, v.value.clone())).collect(), report.lost_acked(false))
}

fn names(list: &[(Kind, &str)]) -> Vec<(Kind, String)> {
    list.iter().map(|(kind, v)| (*kind, v.to_string())).collect()
}

#[test]
fn newer_value_written_after_the_loss_does_not_hide_it() {
    use Kind::{LostWrite, Rollback, SplitBrain};
    let got = judged(vec![w("1"), w("2"), r("1"), w("3"), r("3")]);
    assert_eq!(got, (names(&[(LostWrite, "2")]), 1));
    let got = judged(vec![w("1"), w("2"), w("3"), r("3"), r("1"), w("4"), r("4")]);
    assert_eq!(got, (names(&[(LostWrite, "2"), (Rollback, "3")]), 2));
    let got = judged(vec![w("1"), w("2"), w("3"), r("3"), r("1"), r("3"), r("1")]);
    assert_eq!(got, (names(&[(LostWrite, "2"), (SplitBrain, "3")]), 2));
}

#[test]
fn answer_of_the_old_primary_does_not_hide_what_the_new_one_lost() {
    use Kind::{LostWrite, SplitBrain, StaleRead};
    // Новый primary без записи 2 принял запись 3; старый ещё раз ответил двойкой: это не значит, что она цела.
    let got = judged(vec![w("1"), w("2"), r("1"), w("3"), r("3"), r("2"), r("3")]);
    assert_eq!(got, (names(&[(SplitBrain, "2"), (StaleRead, "3")]), 1));
    let got = judged(vec![w("1"), w("2"), w("3"), w("4"), w("5"), r("5"), r("1"), w("6"), r("6"), r("5"), r("6")]);
    let lost = [(LostWrite, "2"), (LostWrite, "3"), (LostWrite, "4"), (SplitBrain, "5"), (StaleRead, "6")];
    assert_eq!(got, (names(&lost), 4));
    let got = judged(vec![w("1"), w("2"), w("3"), r("3"), w("4"), w("5"), r("3"), w("6"), r("6"), r("5"), r("6")]);
    assert_eq!(got, (names(&[(LostWrite, "4"), (SplitBrain, "5"), (StaleRead, "6")]), 2));
    // Те же три истории списком: потерь столько же.
    let got = judged(vec![a("1"), a("2"), l("1"), a("3"), l("1 3"), l("1 2"), l("1 3")]);
    assert_eq!(got, (names(&[(SplitBrain, "2"), (StaleRead, "3")]), 1));
    let all = "1 2 3 4 5";
    let got = judged(vec![a("1"), a("2"), a("3"), a("4"), a("5"), l(all), l("1"), a("6"), l("1 6"), l(all), l("1 6")]);
    assert_eq!(got.1, 4);
    let got = judged(vec![
        a("1"),
        a("2"),
        a("3"),
        l("1 2 3"),
        a("4"),
        a("5"),
        l("1 2 3"),
        a("6"),
        l("1 2 3 6"),
        l(all),
        l("1 2 3 6"),
    ]);
    assert_eq!(got.1, 2);
}

#[test]
fn long_read_happened_after_the_write_it_returned() {
    let ok = |op, call, ret| rec(op, call, ret, Outcome::Ok);
    // Чтение четвёрки начато до записи 3, но случилось после неё: тройка записана поверх двойки, и двойка цела.
    let h = [
        ok(w("1"), 1, 5),
        ok(w("2"), 11, 15),
        ok(r("4"), 16, 55),
        ok(w("3"), 21, 25),
        ok(r("1"), 31, 35),
        ok(w("4"), 41, 45),
        ok(r("3"), 61, 65),
    ];
    let report = run(&h, &[], &[]);
    let got: Vec<_> = report.violations.iter().map(|v| (v.kind, v.value.clone())).collect();
    assert_eq!((got, report.lost_acked(false)), (names(&[(Kind::StaleRead, "3"), (Kind::Rollback, "4")]), 1));
    // Список с двойкой, записанной после единицы, обязан содержать и единицу, когда бы чтение ни началось.
    let report = run(&[ok(a("1"), 1, 5), ok(a("2"), 11, 15), ok(l("2"), 0, 55)], &[], &[]);
    assert_eq!((report.violations[0].kind, report.lost_acked(false)), (Kind::LostWrite, 1));
}

#[test]
fn read_that_overlaps_the_next_write_does_not_vouch_for_it() {
    // После старого ответа двойка прочитана снова. Если уже во время записи 3, то на чьём состоянии тройка — неизвестно.
    let h = |ret| {
        let mut h = seq(vec![w("1"), w("2"), r("1"), r("2"), w("3"), r("3")]);
        h[3].return_us = Some(ret);
        h
    };
    let report = run(&h(35), &[], &[]);
    assert_eq!((report.violations[0].kind, report.lost_acked(false)), (Kind::StaleRead, 0));
    let report = run(&h(43), &[], &[]);
    assert_eq!((report.violations[0].kind, report.lost_acked(false)), (Kind::SplitBrain, 1));
}

#[test]
fn window_of_the_second_fault_does_not_excuse_the_first() {
    // Отказ вне окна стёр 2 и 3; старый primary ответил тройкой; отказ в окне стёр остальное.
    let ops = vec![w("1"), w("2"), w("3"), r("3"), r("1"), w("4"), r("4"), r("3"), r("4"), r("")];
    let report = run(&seq(ops), &[at(38), at(88)], &[Window { from_us: 85, to_us: Some(91), keeps: Keeps::Nothing }]);
    let lost =
        |window| -> Vec<&str> { report.violations_in(window).filter(|v| v.lost).map(|v| v.value.as_str()).collect() };
    // Мимо четвёрки старый primary уже ответил: её пропажу от двух primary не отличить.
    assert_eq!((lost(false), lost(true)), (vec!["2", "3", "4"], vec!["1"]));
}

#[test]
fn long_history_with_many_losses_is_judged_at_once() {
    // Перебор всех чтений для каждой пропавшей записи считал бы это минутами.
    let (mut ops, mut state, mut lost) = (Vec::new(), Vec::new(), 0);
    for i in 0..12_000 {
        state.push(i.to_string());
        ops.extend([w(&state[state.len() - 1]), r(&state[state.len() - 1])]);
        match i % 3_000 {
            1_000 => ops.extend([r(&state[state.len() / 2]), r(&state[state.len() - 1])]),
            2_000 => {
                // Половина состояния потеряна, старый primary отвечает вперемешку с новым.
                let old = state[state.len() - 1].clone();
                lost += state.len() - state.len() / 2;
                state.truncate(state.len() / 2);
                ops.push(r(&state[state.len() - 1]));
                for j in 0..100 {
                    state.push(format!("{i}-{j}"));
                    ops.extend([
                        w(&state[state.len() - 1]),
                        r(&state[state.len() - 1]),
                        r(&old),
                        r(&state[state.len() - 1]),
                    ]);
                }
            }
            2_999 => {
                lost += state.len();
                state.clear();
                ops.push(r(""));
            }
            _ => {}
        }
    }
    assert_eq!(judged(ops).1, lost);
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
    assert_eq!(run(&seq(vec![Op::Fund(5)]), &[], &[]).unverified, 1);
    assert_eq!(run(&seq(vec![Op::Fund(5), Op::Total(5)]), &[], &[]).unverified, 0);
}

#[test]
fn acked_says_whether_the_client_got_an_answer() {
    let mut twice = seq(vec![a("1"), l("1 1")]);
    let mut swapped = seq(vec![a("1"), a("2"), l("2 1")]);
    for h in [&mut twice, &mut swapped] {
        assert!(run(h, &[], &[]).violations[0].acked);
        h[0].outcome = Outcome::Unknown;
    }
    assert!(!run(&twice, &[], &[]).violations[0].acked);
}

#[test]
fn fault_surely_inside_a_window_goes_to_a_separate_line() {
    // w1 [1,5], w2 [11,15], чтение старого [21,25]; отказ между ними.
    let h = seq(vec![w("1"), w("2"), r("1")]);
    let fault = Fault { from_us: 17, to_us: 18 };
    let inside = run(&h, &[fault], &[Window { from_us: 15, to_us: Some(20), keeps: Keeps::Nothing }]);
    assert_eq!((inside.lost_acked(true), inside.lost_acked(false)), (1, 0));
    // Погрешность часов ±2: окно, не накрывающее отказ с запасом, не извиняет.
    for window in [
        Window { from_us: 16, to_us: None, keeps: Keeps::Nothing },
        Window { from_us: 10, to_us: Some(19), keeps: Keeps::Nothing },
    ] {
        let report = run(&h, &[fault], &[window]);
        assert_eq!((report.lost_acked(true), report.lost_acked(false)), (0, 1), "{window:?}");
    }
    // Окно открыто, а отказа не было: потеря сама по себе, извинять нечем.
    let report = run(&h, &[], &[Window { from_us: 0, to_us: None, keeps: Keeps::Nothing }]);
    assert_eq!((report.lost_acked(true), report.lost_acked(false)), (0, 1));
    // Второй возможный виновник вне окна — потеря не извиняется.
    let report = run(
        &h,
        &[fault, Fault { from_us: 20, to_us: 20 }],
        &[Window { from_us: 10, to_us: Some(20), keeps: Keeps::Nothing }],
    );
    assert_eq!(report.lost_acked(false), 1);
}

#[test]
fn window_excuses_only_losses() {
    let cases = [
        vec![w("1"), r("7")],
        vec![w("1"), w("2"), r("2"), r("1"), r("2")],
        vec![w("1"), w("2"), r("2"), r("1"), r("2"), r("1")],
    ];
    for ops in cases {
        let faults: Vec<Fault> = (0..ops.len() as i64).map(|i| at(i * 10 + 8)).collect();
        let report = run(&seq(ops), &faults, &[Window { from_us: 0, to_us: None, keeps: Keeps::Nothing }]);
        assert_eq!((report.violations_in(false).count(), report.violations_in(true).count()), (1, 0));
    }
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
    assert!(parse(&text[..text.len() - 5]).unwrap_err().starts_with("line 6:"));
    let last = |call, ret| {
        let line = serde_json::to_string(&rec(w("2"), call, ret, Outcome::Fail)).unwrap();
        parse(&(text.clone() + &line)).map(|all| all.len())
    };
    assert_eq!((last(7, 7), last(7, 6)), (Ok(7), Err("line 7: response before the call".into())));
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

fn at(t: i64) -> Fault {
    Fault { from_us: t, to_us: t }
}

#[test]
fn only_faults_between_the_last_sighting_and_the_loss_are_suspects() {
    // w1 [101,105], чтение [111,115], w2 [121,125], чтение [131,135], пусто [141,145]. Отказы: до записей, пережитый,
    // виновный, после пропажи; в окне только виновный.
    let mut h = seq(vec![w("1"), r("1"), w("2"), r("2"), r("")]);
    for r in &mut h {
        r.call_us += 100;
        r.return_us = r.return_us.map(|t| t + 100);
    }
    let faults = [at(50), at(128), at(138), at(160)];
    let report = run(&h, &faults, &[Window { from_us: 136, to_us: Some(140), keeps: Keeps::Nothing }]);
    assert_eq!((report.lost_acked(true), report.lost_acked(false)), (2, 0));
    assert_eq!(report.faults, [Class::Outside, Class::Outside, Class::Inside, Class::Outside]);
}

#[test]
fn read_hanging_across_two_faults_does_not_hide_that_the_first_was_survived() {
    let ok = |op, call, ret| rec(op, call, ret, Outcome::Ok);
    // Первый отказ (вне окна) запись пережила: её прочитали. Долгое чтение началось ещё до этого, а вернуло пустоту.
    let h = [ok(w("1"), 1, 5), ok(r(""), 9, 40), ok(r("1"), 11, 15), ok(r(""), 35, 38)];
    let report = run(&h, &[at(7), at(30)], &[Window { from_us: 27, to_us: Some(33), keeps: Keeps::Nothing }]);
    assert_eq!((report.lost_acked(true), report.lost_acked(false)), (1, 0));
}

#[test]
fn survived_faults_do_not_drag_old_writes_out_of_the_window() {
    // Пятьдесят отказов, после каждого всё на месте; память стёр только последний, целиком в окне.
    for list in [false, true] {
        let mut ops = Vec::new();
        let mut all = Vec::new();
        for i in 0..50 {
            all.push(i.to_string());
            ops.push(if list { a(&all[i]) } else { w(&all[i]) });
            ops.push(if list { l(&all.join(" ")) } else { r(&all[i]) });
        }
        ops.push(if list { l("") } else { r("") });
        // Операция n занимает [10n+1, 10n+5]; отказ — после чтения каждой записи.
        let faults: Vec<Fault> = (0..50).map(|i| at(i * 20 + 18)).collect();
        let report = run(&seq(ops), &faults, &[Window { from_us: 990, to_us: Some(1000), keeps: Keeps::Nothing }]);
        assert_eq!((report.lost_acked(true), report.lost_acked(false)), (50, 0), "list={list}");
    }
}

#[test]
fn fault_classes_need_certainty_about_the_clocks() {
    use Class::{Inside, Outside, Unclear};
    let report = run(
        &[],
        &[at(15), at(7), at(8), at(22), at(23), at(19)],
        &[Window { from_us: 10, to_us: Some(20), keeps: Keeps::Nothing }],
    );
    assert_eq!(report.faults, [Inside, Outside, Unclear, Unclear, Outside, Unclear]);
}

#[test]
fn key_not_read_after_the_last_fault_is_unverified() {
    let mut h = seq(vec![w("1"), r("1"), r("1")]);
    h[2].outcome = Outcome::Unknown;
    assert_eq!(run(&h, &[], &[]).unverified, 0);
    assert_eq!(run(&h, &[at(17)], &[]).unverified, 1);
    h[2].outcome = Outcome::Ok;
    assert_eq!(run(&h, &[at(17)], &[]).unverified, 0);
    // Чтение между отказами не в счёт: последний мог стереть и прочитанное.
    assert_eq!(run(&h, &[at(17), at(28)], &[]).unverified, 1);
    let sum = seq(vec![Op::Fund(5), Op::Total(5), Op::Total(5)]);
    assert_eq!(run(&sum, &[at(17)], &[]).unverified, 0);
    assert_eq!(run(&sum, &[at(17), at(28)], &[]).unverified, 1);
    // Чтение без ответа ничего не проверило.
    let mut silent = sum;
    silent[2].outcome = Outcome::Unknown;
    assert_eq!(run(&silent, &[at(17)], &[]).unverified, 1);
}

#[test]
fn write_absent_from_the_last_read_is_lost_whatever_the_name() {
    let lost = |ops| run(&seq(ops), &[], &[]).lost_acked(false);
    assert_eq!(lost(vec![w("1"), w("2"), r("2"), r("1"), r("2"), r("1")]), 1);
    assert_eq!(lost(vec![a("1"), a("2"), l("1 2"), l("1"), l("1 2"), l("1")]), 1);
    assert_eq!(lost(vec![w("1"), w("2"), r("2"), r("1"), r("2")]), 0);
    assert_eq!(lost(vec![a("1"), a("2"), l("1"), l("1 2")]), 0);
}

#[test]
fn sum_needs_exactly_one_confirmed_fund() {
    let none = Failures { faults: &[], windows: &[], offset: Offset { min_us: 0, max_us: 0 } };
    let mut unknown = seq(vec![Op::Fund(5), Op::Total(5)]);
    unknown[0].outcome = Outcome::Unknown;
    assert!(check(&unknown, none).is_err());
    assert!(check(&seq(vec![Op::Total(5)]), none).is_err());
    assert!(check(&seq(vec![Op::Fund(5), Op::Fund(6)]), none).is_err());
    let mut retried = seq(vec![Op::Fund(6), Op::Fund(5), Op::Total(5)]);
    retried[0].outcome = Outcome::Fail;
    assert_eq!(check(&retried, none).unwrap().violations, []);
}

#[test]
fn generation_window_excuses_only_what_came_after_the_base_point() {
    // w1 [101,105], w2 [201,205], чтения обоих пусты; отказ в окне на 250. Часы ±2.
    let mut h = vec![rec(w("1"), 101, 105, Outcome::Ok), rec(w("2"), 201, 205, Outcome::Ok)];
    for (key, value) in [("k", "1"), ("j", "2")] {
        h.iter_mut().filter(|r| r.op == w(value)).for_each(|r| r.key = key.into());
        h.push(Record { key: key.into(), ..rec(r(""), 301, 305, Outcome::Ok) });
    }
    let judge = |keeps| {
        let report = run(&h, &[at(250)], &[Window { from_us: 240, to_us: Some(260), keeps }]);
        let of = |window| -> Vec<(String, bool)> {
            report.violations_in(window).map(|v| (v.value.clone(), v.unclear)).collect()
        };
        (of(false), of(true))
    };
    let one = |value: &str, unclear| (value.to_string(), unclear);
    let both = || vec![one("2", false), one("1", false)];
    assert_eq!(judge(Keeps::Nothing), (vec![], both()));
    assert_eq!(judge(Keeps::Until(150)), (vec![one("1", false)], vec![one("2", false)]));
    assert_eq!(judge(Keeps::Until(50)), (vec![], both()));
    assert_eq!(judge(Keeps::Until(400)), (both(), vec![]));
    // Подтверждение в пределах ошибки часов от границы: по обе её стороны и на краях.
    for base in [103, 105, 107] {
        assert_eq!(judge(Keeps::Until(base)), (vec![one("1", true)], vec![one("2", false)]), "{base}");
    }
    assert_eq!(judge(Keeps::Until(102)), (vec![], both()));
    assert_eq!(judge(Keeps::Until(108)), (vec![one("1", false)], vec![one("2", false)]));
    assert_eq!(judge(Keeps::Unknown), (vec![one("2", true), one("1", true)], vec![]));
}

#[test]
fn a_read_before_the_base_point_pins_the_value_too() {
    // Ответа на запись ещё нет, а значение уже прочитано до выпуска базовой точки: оно в ней.
    let h = [rec(w("1"), 101, 400, Outcome::Ok), rec(r("1"), 111, 115, Outcome::Ok), rec(r(""), 501, 505, Outcome::Ok)];
    let report = run(&h, &[at(450)], &[Window { from_us: 440, to_us: None, keeps: Keeps::Until(200) }]);
    assert_eq!((report.lost_acked(true), report.lost_acked(false)), (0, 1));
}

/// Окна вокруг отказа могут накладываться (конец прежнего пропал из журнала): судит самое строгое, в каком бы порядке они
/// ни шли.
#[test]
fn the_strictest_of_the_windows_around_a_fault_judges() {
    let h = [rec(w("1"), 101, 105, Outcome::Ok), rec(r(""), 301, 305, Outcome::Ok)];
    let (full, generation) = (
        Window { from_us: 0, to_us: None, keeps: Keeps::Nothing },
        Window { from_us: 0, to_us: None, keeps: Keeps::Until(400) },
    );
    for windows in [[full, generation], [generation, full]] {
        let report = run(&h, &[at(250)], &windows);
        assert_eq!((report.lost_acked(false), report.lost_acked(true)), (1, 0), "{windows:?}");
    }
}

/// Забытое `keeps` молча извинило бы всё.
#[test]
fn a_window_in_a_failures_file_has_to_say_what_it_keeps() {
    let window = |text| serde_json::from_str::<Window>(text).map(|w| w.keeps).ok();
    assert_eq!(window(r#"{"from_us":1,"to_us":2}"#), None);
    assert_eq!(window(r#"{"from_us":1,"to_us":2,"keeps":"nothing"}"#), Some(Keeps::Nothing));
}

/// Один возможный виновник неясен, а другой окно точно не извиняет: потеря в главной строке и без этой неясности.
#[test]
fn a_sure_culprit_leaves_nothing_unclear() {
    let h = [rec(w("1"), 101, 105, Outcome::Ok), rec(r(""), 201, 205, Outcome::Ok)];
    let judge = |faults: &[Fault]| {
        let report = run(&h, faults, &[Window { from_us: 150, to_us: Some(160), keeps: Keeps::Nothing }]);
        (report.lost_acked(false), report.violations[0].unclear)
    };
    assert_eq!(judge(&[at(150)]), (1, true));
    assert_eq!(judge(&[at(120), at(150)]), (1, false));
}

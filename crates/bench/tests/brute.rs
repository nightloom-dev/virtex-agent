//! Верификатор сверен с перебором всех порядков на случайных маленьких историях, а число потерь — с моделью, где откаты
//! известны заранее.

use lazarus_bench::check::{Failures, Fault, Offset, Window, check};
use lazarus_bench::history::{Op, Outcome, Record};

/// Есть ли порядок операций, не спорящий с часами, в котором каждое чтение видит то, что видело.
fn linearizable(left: &mut Vec<&Record>, state: &mut Vec<String>) -> bool {
    // Неподтверждённая запись вправе не случиться вовсе.
    if left.iter().all(|r| r.outcome != Outcome::Ok) {
        return true;
    }
    for i in 0..left.len() {
        let next = left[i];
        let too_early = left.iter().any(|r| r.outcome == Outcome::Ok && r.return_us.unwrap() < next.call_us);
        let fits = match &next.op {
            Op::Read(v) => state.last() == v.as_ref(),
            Op::List(v) => state == v,
            _ => true,
        };
        if too_early || !fits {
            continue;
        }
        left.remove(i);
        let pushed = if let Op::Write(v) | Op::Append(v) = &next.op {
            state.push(v.clone());
            true
        } else {
            false
        };
        let ok = linearizable(left, state);
        if pushed {
            state.pop();
        }
        left.insert(i, next);
        if ok {
            return true;
        }
    }
    false
}

fn random_history(rng: &mut fastrand::Rng, list: bool) -> Vec<Record> {
    let writes = rng.usize(1..=4);
    let name = |i: usize| format!("v{i}");
    let mut ops: Vec<Op> = (0..writes).map(|i| if list { Op::Append(name(i)) } else { Op::Write(name(i)) }).collect();
    for _ in 0..rng.usize(1..=3) {
        ops.push(if list {
            let mut all: Vec<String> = (0..writes).map(name).collect();
            rng.shuffle(&mut all);
            all.truncate(rng.usize(0..=writes));
            // Изредка повтор, и почти всегда порядок записей — чтобы правильные истории не были редкостью.
            if rng.u8(..4) != 0 {
                all.sort();
            }
            if rng.u8(..10) == 0 {
                all.extend(all.first().cloned());
            }
            Op::List(all)
        } else {
            Op::Read((rng.u8(..5) != 0).then(|| name(rng.usize(..writes))))
        });
    }
    ops.into_iter()
        .map(|op| {
            let call = rng.i64(0..30);
            let outcome = match (&op, rng.u8(..8)) {
                (Op::Write(_) | Op::Append(_), 0) => Outcome::Fail,
                (Op::Write(_) | Op::Append(_), 1 | 2) => Outcome::Unknown,
                _ => Outcome::Ok,
            };
            let ret = Some(call + rng.i64(0..12));
            Record { client: 0, conn: 0, op, key: "k".into(), call_us: call, return_us: ret, outcome }
        })
        .collect()
}

fn agrees_with_brute_force(list: bool) {
    let mut rng = fastrand::Rng::with_seed(7);
    let none = Failures { faults: &[], windows: &[], offset: Offset { min_us: 0, max_us: 0 } };
    let mut good = 0;
    for _ in 0..40_000 {
        let h = random_history(&mut rng, list);
        let mut left: Vec<&Record> = h.iter().filter(|r| r.outcome != Outcome::Fail).collect();
        let expected = linearizable(&mut left, &mut Vec::new());
        let report = check(&h, none).unwrap();
        assert_eq!(report.violations.is_empty(), expected, "{h:#?}\n{report:?}");
        good += usize::from(expected);
    }
    // Сверка пуста, если почти все истории одного сорта.
    assert!((4_000..36_000).contains(&good), "правильных {good}");
}

#[test]
fn register_checker_agrees_with_brute_force() {
    agrees_with_brute_force(false);
}

#[test]
fn list_checker_agrees_with_brute_force() {
    agrees_with_brute_force(true);
}

/// Записи, отказы с откатом, старые ответы по одному. Состояние известно, поэтому известно и число потерь.
fn agrees_with_known_rollbacks(list: bool) {
    let mut rng = fastrand::Rng::with_seed(11);
    let mut seen = [0; 3];
    for _ in 0..3_000 {
        let (mut ops, mut faults, mut windows) = (Vec::new(), Vec::new(), Vec::new());
        // Значение и был ли уже старый ответ мимо него: тогда потерю не отличить от двух primary, и окно не извиняет.
        let mut state: Vec<(String, bool)> = Vec::new();
        let read = |s: &[(String, bool)]| {
            let all: Vec<String> = s.iter().map(|(v, _)| v.clone()).collect();
            if list { Op::List(all) } else { Op::Read(all.last().cloned()) }
        };
        // Потеряно вне окон, потеряно в окнах, старых ответов.
        let mut expected = [0; 3];
        for i in 0..rng.usize(1..30) {
            match rng.u8(..8) {
                // Отказ и чтение сразу после него, как и обязан делать bench.
                0 => {
                    let (t, inside) = (ops.len() as i64 * 10 - 2, rng.bool());
                    faults.push(Fault { from_us: t, to_us: t });
                    if inside {
                        windows.push(Window { from_us: t - 1, to_us: Some(t + 1) });
                    }
                    let kept = if rng.bool() { state.len() } else { rng.usize(0..=state.len()) };
                    for (_, stale) in state.drain(kept..) {
                        expected[usize::from(inside && !stale)] += 1;
                    }
                    ops.push(read(&state));
                }
                // Старый ответ, а состояние цело: следом оно прочитано снова.
                1 if !state.is_empty() => {
                    let old = rng.usize(..state.len());
                    ops.push(read(&state[..old]));
                    ops.push(read(&state));
                    // Регистр показал новым только последнее значение, список — все.
                    let from = if list { old } else { state.len() - 1 };
                    state[from..].iter_mut().for_each(|(_, stale)| *stale = true);
                    expected[2] += 1;
                }
                _ => {
                    let v = format!("v{i}");
                    ops.push(if list { Op::Append(v.clone()) } else { Op::Write(v.clone()) });
                    state.push((v, false));
                }
            }
        }
        ops.push(read(&state));
        let h: Vec<Record> = ops
            .into_iter()
            .zip(0..)
            .map(|(op, i)| {
                let (key, call_us, return_us) = ("k".into(), i * 10 + 1, Some(i * 10 + 5));
                Record { client: 0, conn: 0, op, key, call_us, return_us, outcome: Outcome::Ok }
            })
            .collect();
        let failures = Failures { faults: &faults, windows: &windows, offset: Offset { min_us: 0, max_us: 0 } };
        let report = check(&h, failures).unwrap();
        let got = [report.lost_acked(false), report.lost_acked(true)];
        assert_eq!(got, expected[..2], "{h:#?}\n{faults:?}\n{windows:?}\n{report:#?}");
        assert_eq!(report.violations.is_empty(), expected == [0; 3], "{h:#?}\n{report:#?}");
        assert_eq!(report.unverified, 0);
        for (total, n) in seen.iter_mut().zip(expected) {
            *total += n;
        }
    }
    assert!(seen.iter().all(|n| *n > 1_000), "модель почти ничего не ломала: {seen:?}");
}

#[test]
fn register_losses_match_known_rollbacks() {
    agrees_with_known_rollbacks(false);
}

#[test]
fn list_losses_match_known_rollbacks() {
    agrees_with_known_rollbacks(true);
}

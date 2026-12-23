//! Верификатор сверен с перебором всех порядков на случайных маленьких историях.

use lazarus_bench::check::{Failures, Offset, check};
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

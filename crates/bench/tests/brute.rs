//! Верификатор сверен с перебором всех порядков на случайных маленьких историях, а число потерь — с моделью, где откаты
//! известны заранее.

use std::collections::{BTreeMap, BTreeSet};

use lazarus_bench::check::{Failures, Fault, Keeps, Kind, Offset, Window, check};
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

/// Имя значения с этим номером: по алфавиту — в порядке записи.
fn name(v: usize) -> String {
    format!("v{v:02}")
}

/// Что вернёт чтение такого состояния: список — всё, регистр — последнее.
fn seen_in(list: bool, state: &[usize]) -> Op {
    if list { Op::List(state.iter().map(|v| name(*v)).collect()) } else { Op::Read(state.last().map(|v| name(*v))) }
}

/// Записи, отказы с откатом, старые ответы — началом нынешнего состояния или состоянием до любого из прошлых отказов (это
/// старый primary: у него есть потерянное новым). Что где лежит, известно, поэтому известно и число потерь.
fn agrees_with_known_rollbacks(list: bool) {
    let mut rng = fastrand::Rng::with_seed(11);
    let mut seen = [0; 4];
    for _ in 0..3_000 {
        let (mut ops, mut faults, mut windows) = (Vec::new(), Vec::new(), Vec::new());
        // Значения — номера записей; `past` — состояния перед отказами, которые что-то стёрли.
        let (mut state, mut past): (Vec<usize>, Vec<Vec<usize>>) = (Vec::new(), Vec::new());
        // Кого уже видели то в ответе, то нет: потерю не отличить от двух primary, и окно её не извиняет.
        let mut blinked = BTreeSet::new();
        // Потерянное -> извиняет ли его окно.
        let mut lost: BTreeMap<usize, bool> = BTreeMap::new();
        let mut stale = 0;
        let read = |s: &[usize]| seen_in(list, s);
        for i in 0..rng.usize(1..30) {
            match rng.u8(..8) {
                // Отказ и чтение сразу после него, как и обязан делать bench.
                0 => {
                    let (t, inside) = (ops.len() as i64 * 10 - 2, rng.bool());
                    faults.push(Fault { from_us: t, to_us: t });
                    if inside {
                        windows.push(Window { from_us: t - 1, to_us: Some(t + 1), keeps: Keeps::Nothing });
                    }
                    let kept = if rng.bool() { state.len() } else { rng.usize(0..=state.len()) };
                    if kept < state.len() {
                        past.push(state.clone());
                    }
                    lost.extend(state.drain(kept..).map(|v| (v, inside && !blinked.contains(&v))));
                    ops.push(read(&state));
                }
                // Старый ответ, и следом нынешнее состояние прочитано снова.
                1 | 2 if !state.is_empty() => {
                    let old = match rng.usize(..=past.len()) {
                        0 => state[..rng.usize(..state.len())].to_vec(),
                        n => past[n - 1].clone(),
                    };
                    ops.extend([read(&old), read(&state)]);
                    // Потерянное, что есть у старого primary, вернулось и пропало снова.
                    lost.iter_mut().filter(|(v, _)| old.contains(v)).for_each(|(_, excused)| *excused = false);
                    // Пропажу в старом ответе регистр числит за самым новым из нынешних значений, список — за каждым.
                    let newer = |v: &&usize| if list { !old.contains(v) } else { old.last().is_none_or(|x| x < *v) };
                    let missed: Vec<usize> = state.iter().filter(newer).copied().collect();
                    stale += usize::from(!missed.is_empty());
                    blinked.extend(if list { missed } else { missed.last().copied().into_iter().collect() });
                }
                _ => {
                    ops.push(if list { Op::Append(name(i)) } else { Op::Write(name(i)) });
                    state.push(i);
                }
            }
        }
        ops.push(read(&state));
        let mut h: Vec<Record> = ops
            .into_iter()
            .zip(0..)
            .map(|(op, i)| {
                let (key, call_us, return_us) = ("k".into(), i * 10 + 1, Some(i * 10 + 5));
                Record { client: 0, conn: 0, op, key, call_us, return_us, outcome: Outcome::Ok }
            })
            .collect();
        // Клиенты пишут историю каждый сам: порядок строк ничего не значит.
        rng.shuffle(&mut h);
        let failures = Failures { faults: &faults, windows: &windows, offset: Offset { min_us: 0, max_us: 0 } };
        let report = check(&h, failures).unwrap();
        let of = |excused: bool| -> Vec<String> {
            lost.iter().filter(|(_, e)| **e == excused).map(|(v, _)| name(*v)).collect()
        };
        let got = |window| -> Vec<String> {
            report.violations_in(window).filter(|v| v.lost).map(|v| v.value.clone()).collect()
        };
        assert_eq!((got(false), got(true)), (of(false), of(true)), "{h:#?}\n{faults:?}\n{windows:?}\n{report:#?}");
        assert_eq!(report.violations.is_empty(), lost.is_empty() && stale == 0, "{h:#?}\n{report:#?}");
        assert_eq!(report.unverified, 0);
        let old_primary = usize::from(past.len() > 1 && stale > 0);
        for (total, n) in seen.iter_mut().zip([of(false).len(), of(true).len(), stale, old_primary]) {
            *total += n;
        }
    }
    assert!(seen.iter().all(|n| *n > 300), "модель почти ничего не ломала: {seen:?}");
}

#[test]
fn register_losses_match_known_rollbacks() {
    agrees_with_known_rollbacks(false);
}

#[test]
fn list_losses_match_known_rollbacks() {
    agrees_with_known_rollbacks(true);
}

/// Состояние одно, но операции перекрываются: один писатель, читатели вперемешку, часть чтений висит, пока идёт отказ. Не два
/// подряд: начатое до сверки после одного отказа не доживает до следующего. Когда каждая операция случилась, известно.
fn agrees_when_operations_overlap(list: bool) {
    let mut rng = fastrand::Rng::with_seed(13);
    let mut seen = [0; 2];
    for _ in 0..5_000 {
        let (mut h, mut faults, mut windows) = (Vec::new(), Vec::new(), Vec::new());
        let mut push = |op, call_us, ret, outcome| {
            let (key, return_us) = ("k".into(), Some(ret));
            h.push(Record { client: 0, conn: 0, op, key, call_us, return_us, outcome });
        };
        let read = |s: &[usize]| seen_in(list, s);
        // Состояния, каждое — с какого мига. Потерянное подтверждённое: вне окон и в окнах.
        let mut states: Vec<(i64, Vec<usize>)> = vec![(0, Vec::new())];
        let mut lost = [Vec::new(), Vec::new()];
        // Отказ и ответ на первое чтение писателя после него.
        let mut checked: Vec<(i64, i64)> = Vec::new();
        let (mut acked, mut t) = (BTreeSet::new(), 0);
        for i in 0..rng.usize(3..14) {
            // Запись случилась в миг `now` между вызовом и ответом; без ответа она могла и не случиться.
            let call = t + rng.i64(1..9);
            let now = call + rng.i64(0..9);
            let ret = now + rng.i64(0..20);
            let outcome = if rng.u8(..8) == 0 { Outcome::Unknown } else { Outcome::Ok };
            let mut state = states[states.len() - 1].1.clone();
            if outcome == Outcome::Ok || rng.bool() {
                state.push(i);
                states.push((now, state.clone()));
            }
            if outcome == Outcome::Ok {
                acked.insert(i);
            }
            push(if list { Op::Append(name(i)) } else { Op::Write(name(i)) }, call, ret, outcome);
            t = ret;
            let fault = rng.u8(..4) == 0;
            if fault {
                // Ответ на запись мог прийти и до отказа, и после.
                let (at, inside) = (now + rng.i64(1..20), rng.bool());
                faults.push(Fault { from_us: at, to_us: at });
                if inside {
                    windows.push(Window { from_us: at, to_us: Some(at), keeps: Keeps::Nothing });
                }
                let gone = state.split_off(if rng.bool() { state.len() } else { rng.usize(0..=state.len()) });
                lost[usize::from(inside)].extend(gone.into_iter().filter(|v| acked.contains(v)));
                states.push((at, state.clone()));
                t = t.max(at);
            }
            // После отказа писатель читает до новых записей, как и bench. После записи без ответа — тоже: иначе она вправе
            // случиться и позже следующих, и пропажу не доказать.
            if fault || outcome == Outcome::Unknown {
                let call = t + rng.i64(1..9);
                t = call + rng.i64(0..9);
                push(read(&state), call, t, Outcome::Ok);
                checked.extend(faults.last().filter(|_| fault).map(|f| (f.from_us, t)));
            }
        }
        for _ in 0..rng.usize(0..20) {
            let call = rng.i64(0..t);
            let long = if rng.u8(..3) == 0 { 120 } else { 9 };
            let second = checked.iter().filter(|(_, read)| *read >= call).nth(1).map_or(i64::MAX, |(fault, _)| *fault);
            let ret = (call + rng.i64(0..long)).min(second - 1);
            let now = rng.i64(call..=ret);
            push(read(&states.iter().rev().find(|s| s.0 <= now).unwrap().1), call, ret, Outcome::Ok);
        }
        rng.shuffle(&mut h);
        let failures = Failures { faults: &faults, windows: &windows, offset: Offset { min_us: 0, max_us: 0 } };
        let report = check(&h, failures).unwrap();
        for (window, lost) in lost.iter().enumerate() {
            let got = report.violations_in(window == 1).filter(|v| v.lost).map(|v| v.value.clone());
            let lost: Vec<String> = lost.iter().map(|v| name(*v)).collect();
            assert_eq!(
                got.collect::<BTreeSet<_>>(),
                BTreeSet::from_iter(lost),
                "{h:#?}\n{faults:?}\n{windows:?}\n{report:#?}"
            );
        }
        // Вернуться потерянному неоткуда.
        let back = report.violations.iter().any(|v| matches!(v.kind, Kind::StaleRead | Kind::SplitBrain));
        assert!(!back, "{h:#?}\n{report:#?}");
        seen[0] += lost[0].len();
        seen[1] += lost[1].len();
    }
    assert!(seen.iter().all(|n| *n > 1_000), "модель почти ничего не ломала: {seen:?}");
}

#[test]
fn register_losses_match_when_operations_overlap() {
    agrees_when_operations_overlap(false);
}

#[test]
fn list_losses_match_when_operations_overlap() {
    agrees_when_operations_overlap(true);
}

/// Старый primary отвечает пустотой, пока висит чтение самого нового. Отказ в окне был раньше этой записи, и она легла поверх
/// прежних: они его пережили, хотя сами после него не читаны, — извинять их потерю нечем.
#[test]
fn an_old_primary_answer_is_not_excused_by_a_survived_fault() {
    let mut rng = fastrand::Rng::with_seed(17);
    for _ in 0..1_000 {
        let mut h = Vec::new();
        let mut push = |op, call_us, ret| {
            let (key, return_us) = ("k".into(), Some(ret));
            h.push(Record { client: 0, conn: 0, op, key, call_us, return_us, outcome: Outcome::Ok });
        };
        let mut t = 0;
        let mut write = |i, t: &mut i64, rng: &mut fastrand::Rng| {
            let call = *t + rng.i64(1..9);
            *t = call + rng.i64(0..9);
            push(Op::Write(name(i)), call, *t);
        };
        let before = rng.usize(1..6);
        (0..before).for_each(|i| write(i, &mut t, &mut rng));
        let at = t + rng.i64(1..9);
        t = at;
        write(before, &mut t, &mut rng);
        let call = t + rng.i64(1..9);
        let old = call + rng.i64(1..9);
        let answered = old + rng.i64(0..9);
        push(Op::Read(Some(name(before))), call, answered + rng.i64(1..9));
        push(Op::Read(None), old, answered);
        let faults = [Fault { from_us: at, to_us: at }];
        let windows = [Window { from_us: at, to_us: Some(at), keeps: Keeps::Nothing }];
        let failures = Failures { faults: &faults, windows: &windows, offset: Offset { min_us: 0, max_us: 0 } };
        let report = check(&h, failures).unwrap();
        assert_eq!((report.lost_acked(true), report.lost_acked(false)), (0, before + 1), "{h:#?}\n{report:#?}");
    }
}

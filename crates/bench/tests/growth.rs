//! Время проверки растёт как история, а не как «пропавшие записи × чтения». Меряем процессорное время своего потока и
//! сравниваем его на истории и на вчетверо большей: занятая машина такому сравнению не мешает.

use lazarus_bench::check::{Failures, Offset, check};
use lazarus_bench::history::{Op, Outcome, Record};

fn w(i: usize) -> Op {
    Op::Write(i.to_string())
}
fn r(i: usize) -> Op {
    Op::Read(Some(i.to_string()))
}
const EMPTY: Op = Op::Read(None);

/// `parts` раз подряд: записи с чтениями, всего на `n` операций, потом отказ; что прочитали после него, решает `after` по
/// номерам первой и последней записи этой части.
fn faults(n: usize, parts: usize, after: impl Fn(usize, usize) -> Vec<Op>) -> Vec<Op> {
    let (mut ops, each) = (vec![w(0), r(0)], n / parts / 2);
    for part in 0..parts {
        let first = part * each + 1;
        ops.extend((first..first + each).flat_map(|i| [w(i), r(i)]));
        ops.extend(after(first, first + each - 1));
    }
    ops
}

/// Процессорное время проверки, лучшее из трёх, и сколько нарушений нашлось.
fn cost(ops: Vec<Op>) -> (f64, usize) {
    let record = |(op, i): (Op, i64)| {
        let (key, call_us, return_us) = ("k".into(), i * 10 + 1, Some(i * 10 + 5));
        Record { client: 1, conn: 1, op, key, call_us, return_us, outcome: Outcome::Ok }
    };
    let history: Vec<Record> = ops.into_iter().zip(0..).map(record).collect();
    let none = Failures { faults: &[], windows: &[], offset: Offset { min_us: 0, max_us: 0 } };
    let run = || {
        let start = cpu();
        let found = check(&history, none).unwrap().violations.len();
        (cpu() - start, found)
    };
    [run(), run(), run()].into_iter().min_by(|a, b| a.0.total_cmp(&b.0)).unwrap()
}

fn cpu() -> f64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `t` — живая структура нужного вида, ядро пишет только в неё.
    assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) }, 0);
    t.tv_sec as f64 + t.tv_nsec as f64 / 1e9
}

type Shape = (&'static str, fn(usize) -> Vec<Op>);

#[test]
fn work_grows_with_the_history_not_with_its_square() {
    let shapes: [Shape; 9] = [
        ("пустой ответ холодного старта и восстановление", |n| {
            faults(n, 10, |_, last| vec![EMPTY, r(last)])
        }),
        ("откаты к одному снимку", |n| faults(n, 10, |_, _| vec![r(0)])),
        ("откаты и один очень старый ответ в конце", |n| {
            let mut ops = faults(n, 10, |first, last| vec![r(first.midpoint(last))]);
            ops.push(r(0));
            ops
        }),
        ("после потери только читают", |n| {
            (0..n / 2).map(w).chain((0..n / 2).map(|_| EMPTY)).collect()
        }),
        ("дописывают новому primary, читают пустой список у старого", |n| {
            (0..n / 2).flat_map(|i| [Op::Append(i.to_string()), Op::List(Vec::new())]).collect()
        }),
        ("после восстановления только читают", |n| {
            (0..n / 2).map(w).chain([EMPTY]).chain((0..n / 2).map(|_| r(n / 2 - 1))).collect()
        }),
        ("пишут новому primary, читают у старого", |n| faults(n, n / 2, |_, _| vec![r(0)])),
        ("читают по очереди у старого и нового", |n| {
            faults(n, n / 2, |_, last| vec![r(0), r(last)])
        }),
        ("отставшие ответы и пустота в конце", |n| {
            let mut ops = faults(n, n / 2, |_, last| vec![r(last - 1), r(last)]);
            ops.push(EMPTY);
            ops
        }),
    ];
    for (name, shape) in shapes {
        let ((small, few), (big, many)) = (cost(shape(2_000)), cost(shape(8_000)));
        assert!(few > 0 && many > 0, "{name}: нарушений нет, мерить нечего");
        // Рост как у истории — около 4 раз, как у её квадрата — 16.
        assert!(big < small * 9.0, "{name}: {small:.4} с на 2 000 операций, {big:.4} с на 8 000");
    }
}

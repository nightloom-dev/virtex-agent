//! Машинный вывод для e2e, `just demo` и bench: имена и порядок полей — как в `operator-ctrl-cli-bench.proto`, нули и
//! пустые строки на месте, отсутствующее сообщение — null, перечисления — без приставки типа, числа — числами.
//! Разбор структур без `..`: новое поле контракта не пропадёт молча.

use contracts::lazarus::event::What;
use contracts::lazarus::{
    Counters, Event, ProtectAnswer, State, Unit, UnitsAnswer, Window, WindowKind, WindowReason, Worker, failover_step,
};

pub fn state_name(value: i32) -> &'static str {
    State::try_from(value).unwrap_or_default().as_str_name().trim_start_matches("STATE_")
}

pub fn kind_name(value: i32) -> &'static str {
    WindowKind::try_from(value).unwrap_or_default().as_str_name().trim_start_matches("WINDOW_KIND_")
}

pub fn reason_name(value: i32) -> &'static str {
    WindowReason::try_from(value).unwrap_or_default().as_str_name().trim_start_matches("WINDOW_REASON_")
}

/// Значения уже в виде JSON.
fn object(fields: &[(&str, String)]) -> String {
    let fields: Vec<String> = fields.iter().map(|(name, value)| format!("\"{name}\":{value}")).collect();
    format!("{{{}}}", fields.join(","))
}

fn text(value: &str) -> String {
    serde_json::Value::from(value).to_string()
}

fn list<T>(items: &[T], one: impl Fn(&T) -> String) -> String {
    format!("[{}]", items.iter().map(one).collect::<Vec<_>>().join(","))
}

pub fn protected(answer: &ProtectAnswer) -> String {
    let ProtectAnswer { unit: asked } = answer;
    object(&[("unit", asked.as_ref().map_or_else(|| "null".into(), unit))])
}

pub fn units(answer: &UnitsAnswer) -> String {
    let UnitsAnswer { units, workers, run, now_us } = answer;
    object(&[
        ("units", list(units, unit)),
        ("workers", list(workers, worker)),
        ("run", text(run)),
        ("now_us", now_us.to_string()),
    ])
}

fn unit(value: &Unit) -> String {
    let Unit {
        unit,
        machine,
        name,
        state,
        worker,
        standby,
        term,
        epoch,
        point,
        chain,
        generation,
        window: open,
        alarm,
        counters: counted,
    } = value;
    object(&[
        ("unit", text(unit)),
        ("machine", text(machine)),
        ("name", text(name)),
        ("state", text(state_name(*state))),
        ("worker", text(worker)),
        ("standby", text(standby)),
        ("term", term.to_string()),
        ("epoch", epoch.to_string()),
        ("point", text(point)),
        ("chain", chain.to_string()),
        ("generation", generation.to_string()),
        ("window", open.as_ref().map_or_else(|| "null".into(), window)),
        ("alarm", text(alarm)),
        ("counters", counted.as_ref().map_or_else(|| "null".into(), counters)),
    ])
}

fn window(value: &Window) -> String {
    let Window { kind, reason, since_us } = value;
    object(&[
        ("kind", text(kind_name(*kind))),
        ("reason", text(reason_name(*reason))),
        ("since_us", since_us.to_string()),
    ])
}

fn counters(value: &Counters) -> String {
    let Counters {
        epochs,
        captures_refused,
        points_failed,
        packets_released,
        packets_dropped,
        windows,
        window_us,
        failovers,
    } = value;
    object(&[
        ("epochs", epochs.to_string()),
        ("captures_refused", captures_refused.to_string()),
        ("points_failed", points_failed.to_string()),
        ("packets_released", packets_released.to_string()),
        ("packets_dropped", packets_dropped.to_string()),
        ("windows", windows.to_string()),
        ("window_us", window_us.to_string()),
        ("failovers", failovers.to_string()),
    ])
}

fn worker(value: &Worker) -> String {
    let Worker { name, alive, linked, silent_ms } = value;
    object(&[
        ("name", text(name)),
        ("alive", alive.to_string()),
        ("linked", linked.to_string()),
        ("silent_ms", silent_ms.to_string()),
    ])
}

pub fn event(value: &Event) -> String {
    let Event { at, time_us, run, unit, what } = value;
    let mut fields =
        vec![("at", at.to_string()), ("time_us", time_us.to_string()), ("run", text(run)), ("unit", text(unit))];
    // Вариант, которого не знает эта сборка, приходит пустым: строка остаётся без него.
    fields.extend(what.as_ref().map(variant));
    object(&fields)
}

/// Имя поля `oneof what` и его сообщение.
fn variant(what: &What) -> (&'static str, String) {
    match what {
        What::State(change) => (
            "state",
            object(&[
                ("from", text(state_name(change.from))),
                ("to", text(state_name(change.to))),
                ("why", text(&change.why)),
            ]),
        ),
        What::Epoch(done) => (
            "epoch",
            object(&[
                ("term", done.term.to_string()),
                ("epoch", done.epoch.to_string()),
                ("packets", done.packets.to_string()),
                ("seal_us", done.seal_us.to_string()),
                ("capture_us", done.capture_us.to_string()),
                ("ready_us", done.ready_us.to_string()),
                ("confirm_us", done.confirm_us.to_string()),
                ("release_us", done.release_us.to_string()),
                ("chain", done.chain.to_string()),
                ("base", done.base.to_string()),
            ]),
        ),
        What::WindowOpened(window) => (
            "window_opened",
            object(&[
                ("kind", text(kind_name(window.kind))),
                ("reason", text(reason_name(window.reason))),
                ("base_epoch", window.base_epoch.to_string()),
            ]),
        ),
        What::WindowClosed(window) => (
            "window_closed",
            object(&[("kind", text(kind_name(window.kind))), ("base_epoch", window.base_epoch.to_string())]),
        ),
        What::Failover(done) => {
            let step = failover_step::Step::try_from(done.step).unwrap_or_default();
            (
                "failover",
                object(&[
                    ("step", text(step.as_str_name().trim_start_matches("STEP_"))),
                    ("term", done.term.to_string()),
                    ("epoch", done.epoch.to_string()),
                    ("machine", text(&done.machine)),
                    ("planned", done.planned.to_string()),
                ]),
            )
        }
        What::PointFailed(failed) => (
            "point_failed",
            object(&[("epoch", failed.epoch.to_string()), ("point", text(&failed.point)), ("why", text(&failed.why))]),
        ),
        What::Alarm(alarm) => ("alarm", object(&[("text", text(&alarm.text)), ("raised", alarm.raised.to_string())])),
        What::Missed(missed) => ("missed", object(&[("first", missed.first.to_string())])),
    }
}

#[cfg(test)]
mod tests {
    use contracts::lazarus::{
        Alarm, EpochDone, FailoverStep, Missed, PointFailed, StateChanged, WindowClosed, WindowOpened,
    };

    use super::*;

    #[test]
    fn every_event_variant_is_one_exact_line() {
        let cases = [
            (
                What::State(StateChanged { from: 2, to: 3, why: "поколение \"кончилось\"\n".into() }),
                r#""state":{"from":"PROTECTED","to":"COMPACTING","why":"поколение \"кончилось\"\n"}"#,
            ),
            (
                What::Epoch(EpochDone {
                    term: 1,
                    epoch: 40,
                    packets: 3,
                    seal_us: 4,
                    capture_us: 5,
                    ready_us: 6,
                    confirm_us: 7,
                    release_us: 8,
                    chain: 9,
                    base: false,
                }),
                r#""epoch":{"term":1,"epoch":40,"packets":3,"seal_us":4,"capture_us":5,"ready_us":6,"confirm_us":7,"release_us":8,"chain":9,"base":false}"#,
            ),
            (
                What::WindowOpened(WindowOpened { kind: 1, reason: 1, base_epoch: 0 }),
                r#""window_opened":{"kind":"GENERATION","reason":"EPOCHS","base_epoch":0}"#,
            ),
            (
                What::WindowClosed(WindowClosed { kind: 2, base_epoch: 18_446_744_073_709_551_615 }),
                r#""window_closed":{"kind":"FULL","base_epoch":18446744073709551615}"#,
            ),
            (
                What::Failover(FailoverStep { step: 2, term: 2, epoch: 40, machine: String::new(), planned: true }),
                r#""failover":{"step":"FENCED","term":2,"epoch":40,"machine":"","planned":true}"#,
            ),
            (
                What::PointFailed(PointFailed { epoch: 5, point: "pnt_1".into(), why: "диск".into() }),
                r#""point_failed":{"epoch":5,"point":"pnt_1","why":"диск"}"#,
            ),
            (What::Alarm(Alarm { text: "t".into(), raised: false }), r#""alarm":{"text":"t","raised":false}"#),
            (What::Missed(Missed { first: 3 }), r#""missed":{"first":3}"#),
        ];
        for (what, tail) in cases {
            let line = event(&Event { at: 17, time_us: 5, run: "r".into(), unit: "mch_a".into(), what: Some(what) });
            assert_eq!(line, format!(r#"{{"at":17,"time_us":5,"run":"r","unit":"mch_a",{tail}}}"#));
        }
    }

    #[test]
    fn a_unit_is_written_with_every_field_with_and_without_a_window() {
        let mut value = Unit { unit: "mch_a".into(), state: 3, ..Unit::default() };
        let line = |window: &str, counters: &str| {
            format!(
                r#"{{"unit":"mch_a","machine":"","name":"","state":"COMPACTING","worker":"","standby":"","term":0,"epoch":0,"point":"","chain":0,"generation":0,"window":{window},"alarm":"","counters":{counters}}}"#
            )
        };
        assert_eq!(unit(&value), line("null", "null"));
        value.window = Some(Window { kind: 1, reason: 2, since_us: 9 });
        value.counters = Some(Counters { epochs: 1, failovers: 8, ..Counters::default() });
        let counters = r#"{"epochs":1,"captures_refused":0,"points_failed":0,"packets_released":0,"packets_dropped":0,"windows":0,"window_us":0,"failovers":8}"#;
        assert_eq!(unit(&value), line(r#"{"kind":"GENERATION","reason":"IDLE","since_us":9}"#, counters));
    }
}

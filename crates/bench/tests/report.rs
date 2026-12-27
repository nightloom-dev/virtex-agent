//! `lazarus-bench report` на папках прогонов, написанных руками: правда о каждом отказе и замере известна заранее.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};

/// Часы контроллера впереди ровно на 5 с; по двум опросам это «от 4 999 930 до 5 000 050 мкс».
fn c(bench_us: i64) -> i64 {
    bench_us + 5_000_000
}

fn lines(values: &[Value]) -> String {
    values.iter().map(|v| format!("{v}\n")).collect()
}

fn meta(protected: bool) -> Value {
    json!({"date": "2026-12-24", "commit": "abc", "virtax": "0.1.18", "hardware": ["control: 4 vCPU"],
        "dead_after_s": 12, "layout": "control, worker1, worker2", "protected": protected})
}

fn clock() -> String {
    lines(&[
        json!({"sent_us": 100, "now_us": 5_000_150, "received_us": 200}),
        json!({"sent_us": 1000, "now_us": 5_001_030, "received_us": 1100}),
    ])
}

fn fault(kind: &str, from: i64) -> Value {
    json!({"kind": kind, "node": "worker1", "from_us": from, "to_us": from + 10})
}

fn write(client: u32, key: &str, call: i64, ret: i64) -> Value {
    json!({"client": client, "conn": 1, "op": "write", "value": key, "key": key, "call_us": call, "return_us": ret,
        "outcome": "ok"})
}

/// Сверка отдельным читателем: ключа нет — запись потеряна.
fn gone(key: &str, at: i64) -> Value {
    json!({"client": 9, "conn": 1, "op": "read", "value": null, "key": key, "call_us": at, "return_us": at + 10,
        "outcome": "ok"})
}

fn closed(client: u32, at: i64) -> Value {
    json!({"client": client, "conn": 1, "op": "closed", "value": "reset", "key": "", "call_us": at, "return_us": at,
        "outcome": "ok"})
}

fn load(clients: &[(u32, &str, Option<i64>)], unread: usize) -> String {
    load_for(100.0, clients, unread)
}

fn load_for(seconds: f64, clients: &[(u32, &str, Option<i64>)], unread: usize) -> String {
    let clients: Vec<Value> = clients
        .iter()
        .map(|(client, group, at)| {
            let closed = at.map(|at| json!({"at_us": at, "why": "reset"}));
            json!({"client": client, "group": group, "acked": 1, "closed": closed, "longest_us": 1})
        })
        .collect();
    json!({"clients": clients, "acked": 1, "seconds": seconds, "rps": 1.0, "p50_us": 1, "p95_us": 1, "p99_us": 1,
        "capped_refused": null, "refused": {"count": 0, "first": null}, "unread": unread})
    .to_string()
}

fn event(run: &str, time: i64, what: &str, body: Value) -> Value {
    json!({"at": 1, "time_us": c(time), "run": run, "unit": "mch_a", what: body})
}

fn step(term: u64, name: &str, time: i64) -> Value {
    event("r1", time, "failover", json!({"step": name, "term": term, "epoch": 7, "machine": ""}))
}

fn of(unit: &str, mut event: Value) -> Value {
    event["unit"] = json!(unit);
    event
}

#[path = "common/english.rs"]
mod english;
use english::english;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lazarus-report-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn folder(&self, name: &str, files: &[(&str, String)]) -> PathBuf {
        let dir = self.0.join(name);
        fs::create_dir_all(&dir).unwrap();
        for (file, text) in files {
            fs::write(dir.join(file), text).unwrap();
        }
        dir
    }

    /// Код выхода, БАЗА.json и БАЗА.md, если записаны.
    fn report(&self, folders: &[PathBuf]) -> (i32, Option<(Value, String)>) {
        let out = self.0.join("series.v1");
        let done = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"))
            .arg("report")
            .args(folders)
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap();
        english("stdout", &String::from_utf8_lossy(&done.stdout));
        english("stderr", &String::from_utf8_lossy(&done.stderr));
        let read = |ext: &str| fs::read_to_string(format!("{}.{ext}", out.display())).ok();
        let written = read("json").zip(read("md")).map(|(j, m)| (serde_json::from_str(&j).unwrap(), m));
        for ext in ["json", "md"] {
            english(ext, &read(ext).unwrap_or_default());
        }
        (done.status.code().unwrap(), written)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn machine(events: &[Value], faults: &[Value], history: &[Value], load: String) -> Vec<(&'static str, String)> {
    vec![
        ("meta.json", meta(true).to_string()),
        ("clock.jsonl", clock()),
        ("faults.jsonl", lines(faults)),
        ("events.jsonl", lines(events)),
        ("history-redis.jsonl", lines(history)),
        ("load-redis.json", load),
    ]
}

fn first_machine() -> Vec<(&'static str, String)> {
    let history = [
        write(1, "a", 9_000_000, 9_100_000),
        // Ответы после первого failover.
        write(1, "after-a1", 24_150_000, 24_200_000),
        write(2, "after-a2", 24_150_000, 24_300_000),
        write(3, "after-a3", 24_150_000, 24_250_000),
        write(5, "after-a5", 24_150_000, 24_300_000),
        gone("a", 25_000_000),
        write(1, "b", 29_500_000, 29_600_000),
        closed(3, 30_500_000),
        gone("b", 35_000_000),
        write(1, "c", 39_500_000, 39_600_000),
        closed(5, 40_000_500),
        gone("c", 45_000_000),
        closed(2, 50_000_500),
        closed(4, 9_000_000),
        write(1, "after-d", 65_150_000, 65_400_000),
    ];
    let events = [
        step(2, "VERDICT", 22_000_000),
        step(2, "FENCED", 22_500_000),
        step(2, "DISKS", 23_000_000),
        step(2, "CREATED", 23_100_000),
        step(2, "RUNNING", 24_000_000),
        step(2, "PROMOTED", 24_100_000),
        event("r1", 29_000_000, "window_opened", json!({"kind": "FULL", "base_epoch": 0})),
        event("r1", 31_000_000, "window_closed", json!({"kind": "FULL", "base_epoch": 0})),
        event("r1", 40_000_000, "window_opened", json!({"kind": "FULL", "base_epoch": 0})),
        event("r1", 41_000_000, "window_closed", json!({"kind": "FULL", "base_epoch": 0})),
        step(3, "VERDICT", 63_000_000),
        step(3, "FENCED", 63_600_000),
        step(3, "DISKS", 64_000_000),
        step(3, "RUNNING", 65_000_000),
        step(3, "PROMOTED", 65_100_000),
        step(4, "VERDICT", 68_000_000),
    ];
    let faults = [
        fault("reboot", 10_000_000),
        fault("vmm", 30_000_000),
        fault("reboot-fast", 40_000_000),
        fault("reboot", 50_000_000),
    ];
    let clients = [
        (1, "plain", None),
        (2, "capped", Some(50_000_500)),
        (3, "no-keepalive", Some(30_500_000)),
        (4, "plain", Some(9_000_000)),
        (5, "capped", Some(40_000_500)),
    ];
    machine(&events, &faults, &history, load(&clients, 0))
}

/// Окно, оборванное сменой run, и окно, не закрытое до конца.
fn second_machine() -> Vec<(&'static str, String)> {
    let history = [
        write(1, "d", 5_500_000, 5_600_000),
        gone("d", 7_000_000),
        write(1, "e", 9_000_000, 9_100_000),
        gone("e", 12_000_000),
        write(1, "f", 30_000_000, 30_100_000),
    ];
    let events = [
        event("r1", 5_000_000, "window_opened", json!({"kind": "FULL", "base_epoch": 0})),
        event("r2", 7_500_000, "epoch", json!({"base": false})),
        event("r2", 8_000_000, "epoch", json!({"base": true})),
        event("r2", 20_000_000, "window_opened", json!({"kind": "FULL", "base_epoch": 0})),
    ];
    let faults = [fault("reboot", 6_000_000), fault("reboot", 10_000_000), fault("reboot", 25_000_000)];
    machine(&events, &faults, &history, load(&[(1, "plain", None)], 2))
}

#[test]
fn a_series_of_two_folders_is_told_truthfully() {
    let dir = Dir::new("series");
    let folders = [dir.folder("1", &first_machine()), dir.folder("2", &second_machine())];
    let (code, written) = dir.report(&folders);
    let (report, text) = written.unwrap();
    assert_eq!(code, 1);
    // a и e — вне окон, c — при неясном; b и d — внутри окон.
    let losses = &report["losses"];
    assert_eq!(
        (&losses["outside"], &losses["unclear"], &losses["in_window"], &losses["unread"]),
        (&json!(3), &json!(1), &json!(2), &json!(2))
    );
    let classes: Vec<&str> =
        report["faults"].as_array().unwrap().iter().map(|f| f["class"].as_str().unwrap()).collect();
    assert_eq!(classes, ["Outside", "Inside", "Unclear", "Outside", "Inside", "Outside", "Inside"]);
    assert_eq!(report["spontaneous"], json!([{"folder": 1, "term": 4}]));
    assert_eq!(report["unfinished"], 1);
    for line in [
        "**lost outside windows, older than the base point, or unclear: 3**",
        "| reboot | 2 | 3 | 0 |",
        "| reboot-fast | 0 | 0 | 1 |",
        "| vmm | 1 | 0 | 0 |",
        "faults without a failover: 5 vmm (folder 1, 30000000), reboot-fast (folder 1, 40000000)",
        "failovers without a fault: 1 term 4 (folder 1)",
        "| redis/plain | 2 | 1 | 0 |",
        "| redis/capped | 2 | 0 | reboot: 1, reboot-fast: 1 |",
        "| redis/no-keepalive | 1 | 0 | vmm: 1 |",
        "clients with keepalive, reboot-fast and vmm aside: dropped 1 of 4",
        "outside the criterion, reboot-fast: 1",
        "outside the criterion, vmm: 0",
        "Clock error width: 120 µs",
        "redis/capped: no answer after PROMOTED (reboot: 1)",
        "not in \"total\": vmm (folder 1, 30000000): no failover",
        "times the machine was re-created: 1",
        "folder 2: the window from 10000000 crossed a journal break and was closed by the first base point after it (13000000)",
        "folder 2: the window from 25000000 has no WindowClosed and lasts to the end of the series",
    ] {
        assert!(text.contains(line), "нет «{line}» в\n{text}");
    }

    let rows: Vec<String> = report["rto"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let clients = r["clients"].as_str().unwrap_or("-");
            format!(
                "{} {} {clients} {} {} {} {}",
                r["fault"], r["stage"], r["n"], r["p50_us"], r["p95_us"], r["p99_us"]
            )
            .replace('"', "")
        })
        .collect();
    assert_eq!(
        rows,
        [
            "reboot detection - 2 12000070 13000070 13000070",
            "reboot fencing - 2 500000 600000 600000",
            "reboot disks - 2 400000 500000 500000",
            "reboot start - 2 1000000 1000000 1000000",
            "reboot release - 2 100000 100000 100000",
            "reboot first answer after PROMOTED redis/capped 2 200050 200050 200050",
            "reboot first answer after PROMOTED redis/no-keepalive 1 150050 150050 150050",
            "reboot first answer after PROMOTED redis/plain 2 100050 300050 300050",
            "reboot total redis/capped 2 14300000 14300000 14300000",
            "reboot total redis/no-keepalive 1 14250000 14250000 14250000",
            "reboot total redis/plain 2 14200000 15400000 15400000",
        ]
    );
    // Окна по широким краям ошибки часов: 3 000 240 из 56,4 с и 12 600 120 из 24,6 с.
    let share = report["protected_share"].as_f64().unwrap();
    assert!((share - (1.0 - 15_600_360.0 / 81_000_000.0)).abs() < 1e-12, "{share}");
}

#[test]
fn a_control_run_needs_no_journal_and_shows_losses_and_cuts() {
    let dir = Dir::new("control");
    let history = [write(1, "a", 1_000, 2_000), closed(1, 6_000), gone("a", 9_000)];
    let files = [
        ("meta.json", meta(false).to_string()),
        ("faults.jsonl", lines(&[fault("reboot", 5_000)])),
        ("history-redis.jsonl", lines(&history)),
        ("load-redis.json", load(&[(1, "plain", Some(6_000))], 0)),
    ];
    let (code, written) = dir.report(&[dir.folder("1", &files)]);
    let (report, text) = written.unwrap();
    assert_eq!((code, &report["losses"]["outside"], &report["protected_share"]), (1, &json!(1), &Value::Null));
    assert_eq!(report["connections"]["redis/plain"]["closed"], json!({"reboot": 1}));
    assert!(text.contains("control run without protection") && !text.contains("RTO"), "{text}");
}

#[test]
fn a_clean_run_is_green() {
    let dir = Dir::new("clean");
    let files = [
        ("meta.json", meta(false).to_string()),
        ("faults.jsonl", String::new()),
        ("history-redis.jsonl", lines(&[write(1, "a", 1_000, 2_000)])),
        ("load-redis.json", load(&[(1, "plain", None)], 0)),
    ];
    assert_eq!(dir.report(&[dir.folder("1", &files)]).0, 0);
}

#[test]
fn an_empty_or_broken_input_writes_nothing() {
    let dir = Dir::new("broken");
    let good = first_machine();
    let mut empty_hardware = meta(true);
    empty_hardware["hardware"] = json!([]);
    let mut empty_commit = meta(true);
    empty_commit["commit"] = json!("");
    let mut no_layout = meta(true);
    no_layout.as_object_mut().unwrap().remove("layout");
    for (i, (file, text)) in [
        ("meta.json", empty_hardware.to_string()),
        ("meta.json", empty_commit.to_string()),
        ("meta.json", no_layout.to_string()),
        ("meta.json", meta(false).to_string()),
        ("events.jsonl", "не json\n".into()),
        ("events.jsonl", String::new()),
        // Две защищённые машины во время нагрузок.
        ("events.jsonl", lines(&[step(2, "VERDICT", 22_000_000), of("mch_b", step(2, "FENCED", 23_000_000))])),
        ("clock.jsonl", String::new()),
    ]
    .into_iter()
    .enumerate()
    {
        let bad = dir.folder(&format!("bad{i}"), &good);
        fs::write(bad.join(file), text).unwrap();
        // Первая папка цела: отчёта по половине серии тоже нет.
        let (code, written) = dir.report(&[dir.folder("ok", &good), bad]);
        assert_eq!((code, written), (2, None), "случай {i}");
    }
}

/// Обвязка заводит на отказ свою нагрузку: отказ не касается нагрузки, которая его не застала.
#[test]
fn loads_one_after_another_are_told_apart() {
    let dir = Dir::new("sequence");
    let mut files = machine(
        &[
            step(2, "VERDICT", 22_000_000),
            step(2, "PROMOTED", 24_000_000),
            step(3, "VERDICT", 72_000_000),
            step(3, "PROMOTED", 74_000_000),
        ],
        &[fault("vmm", 10_000_000), fault("reboot", 70_000_000)],
        &[],
        String::new(),
    );
    files.truncate(4);
    let first = [write(1, "a", 1_000_000, 1_100_000), write(1, "a2", 25_000_000, 25_100_000)];
    // Началась после vmm, соединение 2 порвалось само; reboot застала.
    let second = [
        write(1, "b", 60_000_000, 60_100_000),
        write(2, "c", 60_000_000, 60_100_000),
        closed(2, 65_000_000),
        write(1, "b2", 75_000_000, 75_100_000),
    ];
    files.extend([
        ("history-redis-1.jsonl", lines(&first)),
        ("load-redis-1.json", load_for(30.0, &[(1, "plain", None)], 0)),
        ("history-redis-2.jsonl", lines(&second)),
        ("load-redis-2.json", load_for(20.0, &[(1, "plain", None), (2, "plain", Some(65_000_000))], 0)),
    ]);
    let (code, written) = dir.report(&[dir.folder("1", &files)]);
    let (report, text) = written.unwrap();
    assert_eq!(code, 0, "{text}");
    assert_eq!(
        report["connections"]["redis/plain"],
        json!({"total": 3, "judged": 2, "never_connected": 0, "lost": 0, "closed": {"no fault": 1}})
    );
    assert!(text.contains("dropped 1 of 2"), "{text}");
    assert_eq!(report["unanswered"], json!({}));
    assert_eq!(report["excluded"], json!([]));
    let totals: Vec<(&str, i64, i64)> = report["rto"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["stage"] == "total")
        .map(|r| (r["fault"].as_str().unwrap(), r["n"].as_i64().unwrap(), r["p99_us"].as_i64().unwrap()))
        .collect();
    assert_eq!(totals, [("reboot", 1, 5_100_000), ("vmm", 1, 15_100_000)]);
}

/// Журнал, снятый после пересоздания машины тем же контроллером, помнит обе.
#[test]
fn a_journal_with_the_previous_machine_is_read_for_this_one() {
    let dir = Dir::new("journal");
    let history = [write(1, "a", 100_000_000, 100_100_000), gone("a", 110_000_000)];
    let events = [
        // Прежняя машина, до нагрузок: её незакрытое окно эту потерю не извиняет.
        of("mch_old", event("r1", 50_000_000, "window_opened", json!({"kind": "FULL", "base_epoch": 0}))),
        of("mch_old", step(2, "VERDICT", 60_000_000)),
        event("r1", 101_000_000, "epoch", json!({"base": false})),
    ];
    let second = machine(&events, &[fault("reboot", 105_000_000)], &history, load(&[(1, "plain", None)], 0));
    let folders = [dir.folder("1", &first_machine()), dir.folder("2", &second)];
    let (_, written) = dir.report(&folders);
    let (report, _) = written.unwrap();
    assert_eq!(report["faults"][4]["class"], "Outside");
    assert_eq!(report["spontaneous"], json!([{"folder": 1, "term": 4}]));
    assert_eq!(report["notes"], json!([]));
}

/// Пропуск журнала: конец окна мог пропасть, и его кончает базовая точка. Failover, не дошедший до PROMOTED, назван, а
/// ответ после следующего отказа за этот не считается.
#[test]
fn a_gap_and_an_unfinished_failover_are_named() {
    let dir = Dir::new("gap");
    let history = [
        write(1, "a", 1_000_000, 1_100_000),
        write(1, "b", 19_000_000, 19_100_000),
        gone("b", 25_000_000),
        // Первый ответ после обоих PROMOTED — уже после следующего отказа.
        write(1, "c", 45_000_000, 45_100_000),
    ];
    let missed = of("", event("r1", 5_000_000, "missed", json!({"first": 9})));
    let events = [
        event("r1", 3_000_000, "window_opened", json!({"kind": "FULL", "base_epoch": 0})),
        missed,
        event("r1", 8_000_000, "epoch", json!({"base": true})),
        step(2, "VERDICT", 22_000_000),
        step(2, "PROMOTED", 24_000_000),
        step(3, "VERDICT", 32_000_000),
        step(3, "FENCED", 33_000_000),
    ];
    let faults = [fault("reboot", 20_000_000), fault("vmm", 30_000_000), fault("reboot", 40_000_000)];
    let files = machine(&events, &faults, &history, load(&[(1, "plain", None)], 0));
    let (code, written) = dir.report(&[dir.folder("1", &files)]);
    let (report, text) = written.unwrap();
    assert_eq!((code, &report["losses"]["outside"], &report["losses"]["in_window"]), (1, &json!(1), &json!(0)));
    for line in [
        "closed by the first base point after it (13000000)",
        "not in \"total\": reboot (folder 1, 20000000): no client got an answer",
        "not in \"total\": vmm (folder 1, 30000000): did not reach PROMOTED",
        "redis/plain: no answer after PROMOTED (reboot: 1)",
    ] {
        assert!(text.contains(line), "нет «{line}» в\n{text}");
    }
}

/// После vmm соединение рвётся законно (A-25), а молчание после reboot портит RTO: это разные числа.
#[test]
fn clients_left_without_an_answer_are_counted_by_kind() {
    let dir = Dir::new("unanswered");
    let history = [
        write(1, "a", 1_000_000, 1_100_000),
        write(2, "b", 1_000_000, 1_100_000),
        write(2, "c", 25_000_000, 25_100_000),
        closed(2, 30_500_000),
        write(1, "d", 35_000_000, 35_100_000),
    ];
    let events = [
        step(2, "VERDICT", 22_000_000),
        step(2, "PROMOTED", 24_000_000),
        step(3, "VERDICT", 31_000_000),
        step(3, "PROMOTED", 32_000_000),
    ];
    let faults = [fault("reboot", 20_000_000), fault("vmm", 30_000_000)];
    let clients = load(&[(1, "capped", None), (2, "capped", Some(30_500_000))], 0);
    let (_, written) = dir.report(&[dir.folder("1", &machine(&events, &faults, &history, clients))]);
    let (report, text) = written.unwrap();
    assert_eq!(report["unanswered"], json!({"redis/capped": {"reboot": 1, "vmm": 1}}));
    assert!(
        text.contains("redis/capped: no answer after PROMOTED (reboot: 1, vmm: 1), these cases are not in RTO"),
        "{text}"
    );
}

/// Новый запуск контроллера продолжил failover с тем же term и повторил шаг.
#[test]
fn a_failover_resumed_by_a_new_run_is_one() {
    let dir = Dir::new("resumed");
    let history = [write(1, "a", 1_000_000, 1_100_000), write(1, "b", 30_000_000, 30_100_000)];
    let resumed = |name: &str, time| event("r2", time, "failover", json!({"step": name, "term": 2}));
    let events = [
        step(2, "VERDICT", 22_000_000),
        step(2, "FENCED", 23_000_000),
        resumed("FENCED", 26_000_000),
        resumed("DISKS", 27_000_000),
        resumed("PROMOTED", 28_000_000),
    ];
    let files = machine(&events, &[fault("reboot", 20_000_000)], &history, load(&[(1, "plain", None)], 0));
    let (_, written) = dir.report(&[dir.folder("1", &files)]);
    let (report, _) = written.unwrap();
    assert_eq!((&report["spontaneous"], &report["unfinished"]), (&json!([]), &json!(0)));
    let stage = |name: &str| report["rto"].as_array().unwrap().iter().find(|r| r["stage"] == name).unwrap().clone();
    assert_eq!((&stage("disks")["p50_us"], &stage("total")["n"]), (&json!(4_000_000), &json!(1)));
}

fn moved(term: u64, name: &str, time: i64) -> Value {
    let mut step = step(term, name, time);
    step["failover"]["planned"] = json!(true);
    step
}

/// Отчёт по одной папке с нагрузкой, пережившей все отказы и переезды.
fn after_moves(name: &str, events: &[Value], faults: &[Value]) -> (Value, String) {
    let dir = Dir::new(name);
    let history = [write(1, "a", 1_000_000, 1_100_000), write(1, "b", 50_000_000, 50_100_000)];
    let files = machine(events, faults, &history, load(&[(1, "plain", None)], 0));
    dir.report(&[dir.folder("1", &files)]).1.unwrap()
}

/// Плановый переезд (ADR-0023) — не отказ, даже сразу за отказом без своего failover.
#[test]
fn a_planned_move_is_not_a_failure() {
    let events = [
        moved(2, "VERDICT", 10_000_000),
        moved(2, "PROMOTED", 11_000_000),
        moved(3, "VERDICT", 20_100_000),
        moved(3, "PROMOTED", 21_000_000),
        step(4, "VERDICT", 32_000_000),
        step(4, "PROMOTED", 34_000_000),
    ];
    let (report, text) = after_moves("moves", &events, &[fault("vmm", 20_000_000), fault("reboot", 30_000_000)]);
    assert_eq!((&report["spontaneous"], &report["moves"]), (&json!([]), &json!(2)), "{text}");
    let failovers: Vec<&Value> = report["faults"].as_array().unwrap().iter().map(|f| &f["failover"]).collect();
    assert_eq!(failovers, [&Value::Null, &json!(4)]);
    let kinds: Vec<&Value> = report["rto"].as_array().unwrap().iter().map(|r| &r["fault"]).collect();
    assert!(!kinds.is_empty() && kinds.iter().all(|k| *k == "reboot"), "{text}");
    assert!(text.contains("- planned moves (not faults): 2\n"), "{text}");
}

/// Отказ посреди переезда — обычный failover следующего `term`; брошенный переезд незаконченным failover не считается.
#[test]
fn a_failure_in_the_middle_of_a_move_gets_its_failover() {
    let events = [
        moved(2, "VERDICT", 19_000_000),
        moved(2, "FENCED", 19_500_000),
        step(3, "VERDICT", 22_000_000),
        step(3, "PROMOTED", 24_000_000),
    ];
    let (report, text) = after_moves("move-cut", &events, &[fault("reboot", 20_000_000)]);
    assert_eq!(
        (&report["faults"][0]["failover"], &report["moves"], &report["unfinished"], &report["spontaneous"]),
        (&json!(3), &json!(1), &json!(0), &json!([])),
        "{text}"
    );
}

/// Перезапущенный контроллер доводит переезд тем же `term`, но уже без пометки.
#[test]
fn a_move_finished_by_a_new_run_is_still_a_move() {
    let resumed = |name: &str, time| event("r2", time, "failover", json!({"step": name, "term": 2, "planned": false}));
    let events = [moved(2, "VERDICT", 19_000_000), resumed("FENCED", 22_000_000), resumed("PROMOTED", 23_000_000)];
    let (report, text) = after_moves("move-resumed", &events, &[fault("reboot", 18_000_000)]);
    assert_eq!(
        (&report["faults"][0]["failover"], &report["moves"], &report["spontaneous"]),
        (&Value::Null, &json!(1), &json!([])),
        "{text}"
    );
}

/// Окно поколения обязано сохранить всё, что подтверждено до выпуска базовой точки (SPEC §4.4).
#[test]
fn a_generation_window_keeps_what_the_base_point_holds() {
    let dir = Dir::new("generation");
    let base = |time| event("r1", time, "epoch", json!({"epoch": 7, "base": true}));
    let opened = |kind: &str, base_epoch: u64| {
        event("r1", 30_000_000, "window_opened", json!({"kind": kind, "base_epoch": base_epoch}))
    };
    // old подтверждена в 10 с, new — в 25 с; отказ в окне, открытом в 30 с, на 40-й.
    let (old, new) = (("old", 9_900_000), ("new", 24_900_000));
    let cases = [
        // Обе записи, одна старая или одна новая; базовая точка; код, главная строка, unclear, в окнах.
        (vec![old, new], Some(20_000_000), "GENERATION", 7, (1, 1, 0, 1)),
        (vec![old], Some(20_000_000), "GENERATION", 7, (1, 1, 0, 0)),
        (vec![new], Some(20_000_000), "GENERATION", 7, (0, 0, 0, 1)),
        // Граница в пределах ошибки часов от подтверждения new.
        (vec![new], Some(25_000_000), "GENERATION", 7, (1, 1, 1, 0)),
        // EpochDone базовой эпохи в журнале нет.
        (vec![new], None, "GENERATION", 7, (1, 1, 1, 0)),
        (vec![old, new], Some(20_000_000), "FULL", 0, (0, 0, 0, 2)),
    ];
    // Открытое окно и закрытое, перед которым выпущена обычная эпоха: граница та же.
    let each = cases.iter().flat_map(|case| [(case, false), (case, true)]);
    for (i, ((keys, done, kind, base_epoch, expected), closed)) in each.enumerate() {
        let (done, base_epoch) = (*done, *base_epoch);
        let mut history = Vec::new();
        for &(key, call) in keys {
            history.extend([write(1, key, call, call + 100_000), gone(key, 50_000_000)]);
        }
        let mut events: Vec<Value> = done.map(base).into_iter().collect();
        if closed {
            events.push(event("r1", 28_000_000, "epoch", json!({"epoch": 8, "base": false})));
        }
        events.push(opened(kind, base_epoch));
        if closed {
            events.push(event("r1", 45_000_000, "window_closed", json!({"kind": kind, "base_epoch": base_epoch})));
        }
        let files = machine(&events, &[fault("reboot", 40_000_000)], &history, load(&[(1, "plain", None)], 0));
        let (code, written) = dir.report(&[dir.folder(&i.to_string(), &files)]);
        let losses = &written.unwrap().0["losses"];
        let count = |name: &str| losses[name].as_u64().unwrap();
        assert_eq!((code, count("outside"), count("unclear"), count("in_window")), *expected, "случай {i}");
    }
}

/// После отката в окне новая машина считает эпохи с `base + 1`, и номер новой базовой точки уже носит обычная эпоха
/// прежней. Без `EpochDone` самой точки граница неизвестна.
#[test]
fn a_plain_epoch_with_the_number_of_the_base_one_is_not_the_boundary() {
    let dir = Dir::new("renumbered");
    let epoch = |time, epoch: u64, base: bool| event("r1", time, "epoch", json!({"epoch": epoch, "base": base}));
    let window = |time, what: &str, base_epoch: u64| {
        event("r1", time, what, json!({"kind": "GENERATION", "base_epoch": base_epoch}))
    };
    let events = [
        epoch(1_000_000, 7, true),
        epoch(2_000_000, 8, false),
        window(3_000_000, "window_opened", 7),
        step(2, "VERDICT", 6_000_000),
        step(2, "PROMOTED", 7_000_000),
        window(8_000_000, "window_closed", 7),
        epoch(12_000_000, 9, false),
        window(30_000_000, "window_opened", 8),
    ];
    let history = [
        write(1, "a", 9_000_000, 9_100_000),
        json!({"client": 1, "conn": 1, "op": "read", "value": "a", "key": "a", "call_us": 9_200_000,
            "return_us": 9_300_000, "outcome": "ok"}),
        gone("a", 50_000_000),
    ];
    let faults = [fault("vmm", 5_000_000), fault("reboot", 40_000_000)];
    let files = machine(&events, &faults, &history, load(&[(1, "plain", None)], 0));
    let (code, written) = dir.report(&[dir.folder("1", &files)]);
    let losses = &written.unwrap().0["losses"];
    assert_eq!(
        (code, &losses["outside"], &losses["unclear"], &losses["in_window"]),
        (1, &json!(1), &json!(1), &json!(0))
    );
}

/// Причина перемены, журнал, отказы; код, внутри окна, неясно.
type Case<'a> = (&'a str, &'a [Value], &'a [i64], (i32, bool, bool));

/// Отчёт по папке, где сессия клиента 1 открыта в `opened` и стала другой в ответе на 35-й секунде: код и нарушение.
fn changed_session(
    dir: &Dir,
    name: &str,
    why: &str,
    opened: i64,
    history: &[Value],
    events: &[Value],
    cuts: &[i64],
) -> (i32, Value, String) {
    let faults: Vec<Value> = cuts.iter().map(|at| fault("reboot", *at)).collect();
    let mut summary: Value = serde_json::from_str(&load(&[(1, "plain", None)], 0)).unwrap();
    summary["clients"][0]["opened_us"] = json!(opened);
    summary["clients"][0]["changed"] = json!({"at_us": 35_000_100, "why": why});
    let files = machine(events, &faults, history, summary.to_string());
    let (code, written) = dir.report(&[dir.folder(name, &files)]);
    let (report, text) = written.unwrap();
    (code, report, text)
}

fn base_point(time: i64) -> Value {
    event("r1", time, "epoch", json!({"epoch": 7, "base": true}))
}

fn window_at_30(kind: &str, base_epoch: u64) -> Value {
    event("r1", 30_000_000, "window_opened", json!({"kind": kind, "base_epoch": base_epoch}))
}

fn assert_changed(found: (i32, Value, String), why: &str, expected: (i32, bool, bool), case: usize) {
    let ((code, report, text), (expected_code, in_window, unclear)) = (found, expected);
    assert_eq!(code, expected_code, "случай {case}: {text}");
    let violations = json!([{"folder": 1, "load": "redis", "kind": "Changed", "key": "client 1", "value": why,
        "acked": false, "lost": false, "in_window": in_window, "unclear": unclear}]);
    assert_eq!(report["violations"], violations, "случай {case}");
    // Это не потерянная запись: счёт потерь не растёт.
    assert_eq!((&report["losses"]["outside"], &report["losses"]["unclear"]), (&json!(0), &json!(0)), "случай {case}");
    let (out, ins) = if in_window { (0, 1) } else { (1, 0) };
    let line = format!("- Changed: outside windows, older than the base point, or unclear {out}, inside windows {ins}");
    assert!(text.contains(&line), "случай {case}: {text}");
}

/// Сессия, которая стала другой: оболочка отвечала в 10 с и в 25 с, перемена замечена в ответе на 35-й. Базовая точка
/// выпущена в 20 с, окно открыто в 30 с, отказ на 32-й.
#[test]
fn a_session_that_became_another_is_a_violation_outside_windows() {
    let dir = Dir::new("changed");
    let history = [
        write(1, "a", 9_900_000, 10_000_000),
        write(1, "b", 24_900_000, 25_000_000),
        write(1, "c", 29_000_000, 35_000_000),
    ];
    let generation = [base_point(20_000_000), window_at_30("GENERATION", 7)];
    let base_at_27 = [base_point(27_000_000), window_at_30("GENERATION", 7)];
    let full = [base_point(20_000_000), window_at_30("FULL", 0)];
    let outside = [base_point(20_000_000)];
    let closed = event("r1", 36_000_000, "window_closed", json!({"kind": "GENERATION", "base_epoch": 7}));
    let closed_at_36 = [base_point(20_000_000), window_at_30("GENERATION", 7), closed];
    let no_epoch_done = [window_at_30("GENERATION", 7)];
    let (cut, none): (&[i64], &[i64]) = (&[32_000_000], &[]);
    let cases: [Case; 9] = [
        ("uptime went back", &outside, cut, (1, false, false)),
        ("uptime went back", &generation, cut, (0, true, false)),
        ("uptime went back", &generation, none, (1, false, false)),
        // Прежний ответ старше базовой точки: откат к ней его uptime хранит.
        ("uptime went back", &base_at_27, cut, (1, false, false)),
        // Откат к базовой точке PID и boot_id не меняет.
        ("another PID", &generation, cut, (1, false, false)),
        ("another boot_id", &generation, cut, (1, false, false)),
        ("another PID", &full, cut, (0, true, false)),
        // Виновны только отказы между прежним ответом и этим: не в 15 с и не в 40 с.
        ("uptime went back", &closed_at_36, &[15_000_000, 32_000_000, 40_000_000], (0, true, false)),
        // Миг базовой точки неизвестен.
        ("uptime went back", &no_epoch_done, cut, (1, false, true)),
    ];
    for (i, (why, events, cuts, expected)) in cases.into_iter().enumerate() {
        let found = changed_session(&dir, &i.to_string(), why, 5_000_000, &history, events, cuts);
        assert_changed(found, why, expected, i);
    }
}

/// До первой операции прежний ответ — тот, что пришёл при открытии сессии.
#[test]
fn the_first_step_is_compared_with_the_answer_at_opening() {
    let dir = Dir::new("changed-first");
    // Последняя эпоха — событие во время нагрузки: по таким отчёт узнаёт машину.
    let later = event("r1", 34_000_000, "epoch", json!({"epoch": 8, "base": false}));
    let events = [base_point(20_000_000), window_at_30("GENERATION", 7), later];
    let cases = [
        // Причина, ответ при открытии, вызов первого шага; код, внутри окна.
        // Открыта после базовой точки, отказ до первого шага: откат законный.
        ("uptime went back", 25_000_000, 33_000_000, (0, true, false)),
        // Открыта до базовой точки, отказ во время первого шага: откат глубже неё.
        ("uptime went back", 15_000_000, 29_000_000, (1, false, false)),
        // Сессии начинают шагать, когда открыты все: первая операция бывает и позже базовой точки.
        ("another PID", 5_000_000, 25_000_000, (1, false, false)),
        // Открыта после базовой точки, но другой PID откат к ней не объясняет.
        ("another PID", 25_000_000, 33_000_000, (1, false, false)),
    ];
    for (i, (why, opened, call, expected)) in cases.into_iter().enumerate() {
        let history = [write(1, "a", call, 35_000_000)];
        let found = changed_session(&dir, &i.to_string(), why, opened, &history, &events, &[32_000_000]);
        assert_changed(found, why, expected, i);
    }
}

fn state(time: i64, to: &str) -> Value {
    event("r1", time, "state", json!({"from": "RESTORING", "to": to, "why": ""}))
}

fn full_opened(time: i64) -> Value {
    event("r1", time, "window_opened", json!({"kind": "FULL", "base_epoch": 0}))
}

/// Отказ в полном окне оставил серию без машины (SPEC §4.4): ключи потеряны в окне, соединения оборваны законно. То, что
/// случилось раньше в том же раунде, это не извиняет.
#[test]
fn a_machine_lost_in_a_full_window_is_counted_apart() {
    let dir = Dir::new("lost");
    let history = [
        write(1, "a", 1_000_000, 1_100_000),
        write(2, "b", 1_000_000, 1_100_000),
        write(3, "c", 1_000_000, 1_100_000),
        closed(2, 21_000_000),
        closed(1, 41_000_000),
    ];
    let events = [
        step(2, "VERDICT", 22_000_000),
        step(2, "PROMOTED", 24_000_000),
        full_opened(30_000_000),
        state(52_000_000, "FAILED"),
    ];
    // Третий отказ пришёл уже после FAILED: машину отнял не он.
    let faults = [fault("reboot", 20_000_000), fault("reboot", 40_000_000), fault("reboot", 60_000_000)];
    let clients = load(&[(1, "plain", None), (2, "plain", Some(21_000_000)), (3, "plain", None)], 2);
    let mut summary: Value = serde_json::from_str(&clients).unwrap();
    summary["clients"][0]["closed"] = json!({"at_us": 41_000_000, "why": "reset"});
    let files = machine(&events, &faults, &history, summary.to_string());
    let (code, written) = dir.report(&[dir.folder("1", &files)]);
    let (report, text) = written.unwrap();
    assert_eq!(code, 0, "{text}");
    let losses = &report["losses"];
    assert_eq!(
        (&report["lost_machines"], &losses["in_window"], &losses["unread"], &losses["outside"], &report["unfinished"]),
        (&json!(1), &json!(2), &json!(0), &json!(0), &json!(0))
    );
    let lost: Vec<&Value> = report["faults"].as_array().unwrap().iter().map(|f| &f["lost"]).collect();
    assert_eq!(lost, [false, true, false]);
    assert_eq!(
        report["connections"]["redis/plain"],
        json!({"total": 3, "judged": 3, "never_connected": 0, "lost": 1, "closed": {"reboot": 1}})
    );
    for line in [
        "- lost inside windows (separate, not in the sum): 2\n- machines lost to a fault in a full window (SPEC §4.4): 1\n",
        "| redis/plain | 3 | 0 | reboot: 1 | 1 |",
        "not in \"total\": reboot (folder 1, 40000000): machine lost in a full window",
    ] {
        assert!(text.contains(line), "нет «{line}» в\n{text}");
    }
}

/// Нагрузку, кончившуюся до потери, машина ещё застала: её непрочитанное потерей машины не объясняется.
#[test]
fn a_load_that_ended_before_the_loss_keeps_its_unread_keys() {
    let dir = Dir::new("lost-two-loads");
    let events = [full_opened(30_000_000), state(52_000_000, "FAILED")];
    let ended = [write(1, "a", 1_000_000, 1_100_000)];
    let mut files = machine(&events, &[fault("reboot", 40_000_000)], &ended, load_for(10.0, &[(1, "plain", None)], 3));
    files.push(("history-redis-2.jsonl", lines(&[write(1, "b", 35_000_000, 35_100_000)])));
    files.push(("load-redis-2.json", load(&[(1, "plain", None)], 1)));
    let (_, written) = dir.report(&[dir.folder("1", &files)]);
    let (report, text) = written.unwrap();
    let losses = &report["losses"];
    assert_eq!(
        (&report["lost_machines"], &losses["unread"], &losses["in_window"]),
        (&json!(1), &json!(3), &json!(1)),
        "{text}"
    );
}

/// Соединение, заставшее только отказ, отнявший машину, не свидетель того, что соединения переживают отказ.
#[test]
fn a_connection_that_met_only_the_loss_is_not_judged() {
    let dir = Dir::new("unjudged");
    let history = [write(1, "a", 35_000_000, 35_100_000)];
    let events = [full_opened(30_000_000), state(52_000_000, "FAILED")];
    let files = machine(&events, &[fault("reboot", 40_000_000)], &history, load(&[(1, "plain", None)], 1));
    let (_, written) = dir.report(&[dir.folder("1", &files)]);
    let (report, _) = written.unwrap();
    assert_eq!((&report["lost_machines"], &report["connections"]["redis/plain"]["judged"]), (&json!(1), &json!(0)));
}

/// Машину отнимает слово контроллера, а не часы: окно, открывшееся внутри интервала отказа или после него, и начатый,
/// но не дошедший до PROMOTED failover дела не меняют. Класс отказа по-прежнему по часам. Без FAILED потери нет.
#[test]
fn the_controller_decides_that_the_machine_is_lost() {
    let dir = Dir::new("edge");
    let failed = || state(52_000_000, "FAILED");
    let cut = json!({"kind": "reboot", "node": "worker1", "from_us": 40_000_000, "to_us": 41_000_000});
    let cases = [
        ("окно внутри отказа", vec![full_opened(40_500_000), failed()], 1, "unclear"),
        ("окно после отказа", vec![full_opened(42_000_000), failed()], 1, "outside"),
        ("failover начат", vec![full_opened(30_000_000), step(2, "VERDICT", 43_000_000), failed()], 1, "inside"),
        ("FAILED нет", vec![full_opened(40_500_000)], 0, "unclear"),
    ];
    for (i, (name, events, lost, class)) in cases.into_iter().enumerate() {
        let history = [write(1, "a", 35_000_000, 35_100_000)];
        let files = machine(&events, std::slice::from_ref(&cut), &history, load(&[(1, "plain", None)], 3));
        let (code, written) = dir.report(&[dir.folder(&i.to_string(), &files)]);
        let (report, text) = written.unwrap();
        assert_eq!(code, 0, "{name}: {text}");
        let (losses, fault) = (&report["losses"], &report["faults"][0]);
        assert_eq!(
            (&report["lost_machines"], &fault["lost"], &losses["in_window"], &losses["unread"]),
            (&json!(lost), &json!(lost == 1), &json!(3 * lost), &json!(3 - 3 * lost)),
            "{name}"
        );
        assert_eq!(fault["class"].as_str().map(str::to_lowercase).as_deref(), Some(class), "{name}");
    }
}

#[test]
fn a_failure_without_an_open_full_window_excuses_nothing() {
    let dir = Dir::new("not-lost");
    let failed = || state(42_000_000, "FAILED");
    let closed_window = event("r1", 41_000_000, "window_closed", json!({"kind": "FULL", "base_epoch": 0}));
    let cases = [
        ("FAILED вне окна", vec![failed()]),
        ("окно закрыто", vec![full_opened(30_000_000), closed_window, failed()]),
        (
            "окно поколения",
            vec![event("r1", 30_000_000, "window_opened", json!({"kind": "GENERATION", "base_epoch": 7})), failed()],
        ),
        ("FAILED не последнее", vec![full_opened(30_000_000), failed(), state(45_000_000, "PROTECTED")]),
        ("FAILED нет", vec![full_opened(30_000_000), state(42_000_000, "COMPACTING")]),
        ("пропуск журнала", vec![full_opened(30_000_000), event("r1", 35_000_000, "missed", json!({})), failed()]),
        ("новый запуск", vec![full_opened(30_000_000), event("r2", 42_000_000, "state", json!({"to": "FAILED"}))]),
        ("failover вернул машину", vec![full_opened(30_000_000), step(2, "PROMOTED", 41_000_000), failed()]),
    ];
    for (i, (name, events)) in cases.iter().enumerate() {
        let history = [write(1, "a", 1_000_000, 1_100_000), closed(1, 41_000_000)];
        let clients = load(&[(1, "plain", Some(41_000_000))], 2);
        let files = machine(events, &[fault("reboot", 40_000_000)], &history, clients);
        let (_, written) = dir.report(&[dir.folder(&i.to_string(), &files)]);
        let (report, _) = written.unwrap();
        let row = &report["connections"]["redis/plain"];
        assert_eq!(
            (&report["lost_machines"], &report["losses"]["unread"], &report["losses"]["in_window"]),
            (&json!(0), &json!(2), &json!(0)),
            "{name}"
        );
        assert_eq!(
            (&report["faults"][0]["lost"], &row["lost"], &row["closed"]["reboot"]),
            (&json!(false), &json!(0), &json!(1)),
            "{name}"
        );
    }
}

/// Отчёт по одной машине с нагрузками `(имя, история, сводка)`.
fn with_loads(name: &str, events: &[Value], faults: &[Value], loads: &[(&str, &[Value], String)]) -> (Value, String) {
    let dir = Dir::new(name);
    let mut files = machine(events, faults, &[], String::new());
    files.truncate(4);
    let folder = dir.folder("1", &files);
    for (load, history, summary) in loads {
        fs::write(folder.join(format!("history-{load}.jsonl")), lines(history)).unwrap();
        fs::write(folder.join(format!("load-{load}.json")), summary).unwrap();
    }
    dir.report(&[folder]).1.unwrap()
}

/// Неподключившийся клиент пишет `closed` раньше, чем начинаются `seconds`: конец жизни нагрузки от этого не уезжает.
#[test]
fn a_client_that_never_connected_does_not_shift_the_life_of_the_load() {
    // Подключения кончились в 11 с, нагрузка живёт 20 с; отказ на 30-й.
    let history = [closed(2, 1_000_000), write(1, "a", 11_000_000, 11_100_000), closed(1, 30_500_000)];
    let summary = load_for(20.0, &[(1, "plain", Some(30_500_000)), (2, "plain", Some(1_000_000))], 0);
    let events = [step(2, "VERDICT", 30_100_000)];
    let (report, text) = with_loads("late", &events, &[fault("reboot", 30_000_000)], &[("redis", &history, summary)]);
    assert_eq!(
        report["connections"]["redis/plain"],
        json!({"total": 1, "judged": 1, "never_connected": 1, "lost": 0, "closed": {"reboot": 1}}),
        "{text}"
    );
}

/// Его `closed` — не операция и для A-30: окно в 10 с из 20 с нагрузки — половина, а не треть из 30 с.
#[test]
fn a_client_that_never_connected_does_not_raise_the_protected_share() {
    let history = [closed(2, 1_000_000), write(1, "a", 11_000_000, 11_100_000), write(1, "b", 30_900_000, 31_000_000)];
    let summary = load_for(20.0, &[(1, "plain", None), (2, "plain", Some(1_000_000))], 0);
    let window = |time, what| event("r1", time, what, json!({"kind": "GENERATION", "base_epoch": 0}));
    let events = [window(15_000_000, "window_opened"), window(25_000_000, "window_closed")];
    let (report, text) = with_loads("share", &events, &[], &[("redis", &history, summary)]);
    let share = report["protected_share"].as_f64().unwrap();
    assert!((share - 0.5).abs() < 1e-3, "{share}\n{text}");
}

#[test]
fn a_load_that_began_during_a_failure_met_it() {
    let long = json!({"kind": "reboot", "node": "worker1", "from_us": 10_000_000, "to_us": 20_000_000});
    let history = [write(1, "a", 15_000_000, 15_100_000), closed(1, 16_000_000)];
    let summary = load(&[(1, "plain", Some(16_000_000))], 0);
    let events = [step(2, "VERDICT", 17_000_000)];
    let (report, text) = with_loads("inside", &events, &[long], &[("redis", &history, summary)]);
    assert_eq!(report["connections"]["redis/plain"]["closed"], json!({"reboot": 1}), "{text}");
}

/// A-25: соединение, порванное `vmm` раньше отказа критерия, до него не дожило.
#[test]
fn a_connection_cut_by_vmm_is_not_judged_by_a_later_failure() {
    let history = [
        write(1, "a", 1_000_000, 1_100_000),
        write(2, "b", 1_000_000, 1_100_000),
        closed(1, 10_500_000),
        write(2, "c", 30_000_000, 30_100_000),
    ];
    let summary = load(&[(1, "plain", Some(10_500_000)), (2, "plain", None)], 0);
    let events = [step(2, "VERDICT", 12_000_000)];
    let faults = [fault("vmm", 10_000_000), fault("reboot", 20_000_000)];
    let (report, text) = with_loads("vmm", &events, &faults, &[("redis", &history, summary)]);
    assert_eq!(
        report["connections"]["redis/plain"],
        json!({"total": 2, "judged": 1, "never_connected": 0, "lost": 0, "closed": {"vmm": 1}}),
        "{text}"
    );
}

#[test]
fn a_failure_no_load_met_says_there_was_no_load() {
    let history = [write(1, "a", 1_000_000, 1_100_000)];
    let summary = load_for(5.0, &[(1, "plain", None)], 0);
    // Эпоха во время нагрузки: по ней в журнале находится машина.
    let epoch = event("r1", 2_000_000, "epoch", json!({"base": false}));
    let events = [epoch, step(2, "VERDICT", 22_000_000), step(2, "PROMOTED", 24_000_000)];
    let (report, text) = with_loads("idle", &events, &[fault("reboot", 20_000_000)], &[("redis", &history, summary)]);
    assert_eq!(report["excluded"][0]["reason"], "no load running", "{text}");
}

/// Вид нагрузки — имя без номера; нечисловой хвост — часть имени.
#[test]
fn only_a_number_is_cut_from_the_name_of_a_load() {
    let history = [write(1, "a", 1_000_000, 1_100_000)];
    let summary = || load(&[(1, "plain", None)], 0);
    let loads = [
        ("redis-2", &history[..], summary()),
        ("redis-big", &history[..], summary()),
        ("redis-", &history[..], summary()),
    ];
    let (report, text) = with_loads("names", &[step(2, "VERDICT", 2_000_000)], &[], &loads);
    let kinds: Vec<&String> = report["connections"].as_object().unwrap().keys().collect();
    assert_eq!(kinds, ["redis-/plain", "redis-big/plain", "redis/plain"], "{text}");
}

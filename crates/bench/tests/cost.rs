//! `lazarus-bench soak` и `curve` на папках прогонов, написанных руками: каждое число известно заранее.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

const SECOND: i64 = 1_000_000;
const MIB: u64 = 1 << 20;

/// Часы контроллера впереди ровно на 5 с.
fn c(bench_s: i64) -> i64 {
    (bench_s + 5) * SECOND
}

fn lines(values: &[Value]) -> String {
    values.iter().map(|v| format!("{v}\n")).collect()
}

/// Выборка: секунда по часам bench, счётчик эпох, окна (штук и секунд), занято в пуле и отправлено, МиБ.
fn sample(at: i64, epochs: u64, windows: (u64, u64), used: u64, sent: u64, protected: bool) -> Value {
    let counters = json!({"epochs": epochs, "captures_refused": u64::from(at > 60), "points_failed": 2 * u64::from(at > 60),
        "failovers": 0, "windows": windows.0, "window_us": windows.1 * 1_000_000});
    let status = protected.then(|| json!({"run": "r1", "units": [{"counters": counters}]}));
    json!({"at_us": at * SECOND, "status": status, "pool_used": used * MIB, "pool_sent": sent * MIB})
}

/// Нагрузка идёт с 1-й по 121-ю секунду; выборки на 0-й и 130-й — вне её, и числа в них заведомо чужие.
fn samples(protected: bool) -> Vec<Value> {
    [
        (0, 0, (0, 0), 1, 0),
        (1, 5, (0, 0), 10, 10),
        (31, 6, (0, 0), 8, 40),
        (61, 7, (1, 12), 100, 70),
        (91, 7, (1, 12), 30, 100),
        (121, 8, (1, 12), 40, 130),
        (130, 99, (9, 99), 1, 999),
    ]
    .map(|(at, epochs, windows, used, sent)| sample(at, epochs, windows, used, sent, protected))
    .to_vec()
}

fn event(at: i64, what: &str, body: Value) -> Value {
    json!({"at": 1, "time_us": c(at), "run": "r1", "unit": "mch_a", what: body})
}

fn epoch(at: i64, ms: u32, chain: u32, base: bool) -> Value {
    let us = ms * 200; // пять равных этапов
    let body = json!({"epoch": at, "seal_us": us, "capture_us": us, "ready_us": us, "confirm_us": us,
        "release_us": us, "chain": chain, "base": base});
    event(at, "epoch", body)
}

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cost-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn put(&self, file: &str, text: &str) -> &Self {
        fs::write(self.0.join(file), text).unwrap();
        self
    }

    /// Папка прогона; `window` — под защитой с этим окном.
    fn run(&self, name: &str, window: Option<u64>) -> PathBuf {
        let folder = Self(self.0.join(name));
        fs::create_dir_all(&folder.0).unwrap();
        let protected = window.is_some();
        folder.meta(window, "cpu 4", "2026-12-28");
        let write = |key: &str, call: i64, ret: i64| {
            json!({"client": 1, "conn": 1, "op": "write", "value": key, "key": key, "call_us": call * SECOND,
                "return_us": ret * SECOND, "outcome": "ok"})
        };
        let load = json!({"clients": [{"client": 1, "group": "plain", "acked": 2, "closed": null, "longest_us": 1}],
            "acked": 2, "seconds": 120.0, "rps": 250.5, "p50_us": 1500, "p95_us": 2500, "p99_us": 9000,
            "capped_refused": null, "refused": {"count": 0, "first": null}, "unread": 0});
        folder
            .put("history-redis-1.jsonl", &lines(&[write("a", 1, 2), write("b", 120, 121)]))
            .put("load-redis-1.json", &load.to_string())
            .put("faults.jsonl", "")
            .put("samples.jsonl", &lines(&samples(protected)));
        if protected {
            let clock = json!({"sent_us": 100, "now_us": 5_000_100, "received_us": 100});
            let events = [
                epoch(10, 500, 1, true),
                epoch(20, 10, 2, false),
                epoch(30, 30, 3, false),
                event(40, "window_opened", json!({"kind": "GENERATION", "reason": "EPOCHS", "base_epoch": 0})),
                event(52, "window_closed", json!({"kind": "GENERATION", "base_epoch": 0})),
                epoch(70, 50, 41, false),
                epoch(125, 900, 99, false),
            ];
            folder
                .put("clock.jsonl", &lines(&[clock]))
                .put("events.jsonl", &lines(&events))
                .put("gaps.txt", "3.0\n9.5\n7.0\n100.0\n1.0\n");
        }
        folder.0.clone()
    }

    fn meta(&self, window: Option<u64>, hardware: &str, date: &str) {
        let meta = json!({"date": date, "commit": "abc", "virtax": "0.1.18", "hardware": [hardware], "dead_after_s": 5,
            "layout": "cluster", "protected": window.is_some(), "window_ms": window, "memory_mib": 512});
        self.put("meta.json", &meta.to_string());
    }
}

#[path = "common/english.rs"]
mod english;
use english::english;

/// Запуск: код, stderr и три файла результата.
struct Done {
    code: i32,
    errors: String,
    json: Value,
    md: String,
    svg: String,
}

fn bench(command: &str, folders: &[&PathBuf], out: &Dir) -> Done {
    let base = out.0.join("out");
    for kind in ["json", "md", "svg"] {
        let _ = fs::remove_file(base.with_extension(kind));
    }
    let mut run = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"));
    let done = run.arg(command).args(folders).arg("--out").arg(&base).output().unwrap();
    let read = |kind| fs::read_to_string(base.with_extension(kind)).unwrap_or_default();
    let svg = read("svg");
    if !svg.is_empty() {
        let parse = "import sys, xml.dom.minidom; xml.dom.minidom.parse(sys.argv[1])";
        let python = Command::new("python3").args(["-I", "-c", parse]).arg(base.with_extension("svg")).status();
        assert!(python.expect("тесту нужна программа python3").success(), "не XML:\n{svg}");
    }
    let code = done.status.code().unwrap();
    let errors = String::from_utf8(done.stderr).unwrap();
    english("stdout", &String::from_utf8_lossy(&done.stdout));
    english("stderr", &errors);
    for kind in ["json", "md", "svg"] {
        english(kind, &read(kind));
    }
    Done { code, errors, json: serde_json::from_str(&read("json")).unwrap_or_default(), md: read("md"), svg }
}

/// Надписи рисунка по порядку.
fn texts(svg: &str) -> Vec<&str> {
    svg.lines().filter(|l| l.starts_with("<text")).map(|l| l.split(['>', '<']).nth(2).unwrap()).collect()
}

#[test]
fn soak_takes_numbers_from_samples_inside_the_load() {
    let dir = Dir::new("soak");
    let folder = dir.run("run", Some(20));
    let done = bench("soak", &[&folder], &dir);
    assert_eq!(done.code, 0, "{}", done.errors);
    let j = &done.json;
    let got = ["seconds", "epochs", "captures_refused", "points_failed", "failovers", "chain_max", "protected_share"]
        .map(|key| j[key].clone());
    assert_eq!(Value::from(got.to_vec()), json!([120.0, 3, 1, 2, 0, 41, 0.9]));
    assert_eq!(j["windows"], json!({"count": 1, "us": 12_000_000}));
    // Первая четверть — выборки на 1-й и 31-й секунде, последняя — на 91-й и 121-й.
    assert_eq!(j["pool"], json!({"first": 8 * MIB, "last": 30 * MIB, "growth": 22 * MIB}));
    // Эпох три, значит остановки — три самые долгие: 7, 9,5 и 100 мс.
    assert_eq!(j["pauses_ms"], json!({"n": 3, "p50": 9.5, "p95": 100.0, "p99": 100.0, "max": 100.0}));
    assert_eq!(j["loads"], json!([{"name": "redis-1", "rps": 250.5, "p50_us": 1500, "p95_us": 2500, "p99_us": 9000}]));
    // Базовая точка и эпоха после нагрузки не считаются.
    let minutes =
        json!([{"minute": 0, "n": 2, "p50": 10.0, "p95": 30.0}, {"minute": 1, "n": 1, "p50": 50.0, "p95": 50.0}]);
    assert_eq!(j["epoch_ms"], minutes);
    assert_eq!((&j["violations"], &j["unread"], &j["notes"]), (&json!([]), &json!(0), &json!([])));
    for line in
        ["- protected share of time, %: 90.00", "- epochs: 3", "growth 22", "| redis-1 | 250 | 1.5 | 2.5 | 9.0 |"]
    {
        assert!(done.md.contains(line), "нет «{line}» в\n{}", done.md);
    }
    // Концы линий: 40 МиБ занятого и 50 мс эпохи; столбик окна — 12 с первой минуты.
    let drawn = texts(&done.svg);
    for label in ["0.0391", "50", "12", "minutes under load"] {
        assert!(drawn.contains(&label), "нет «{label}» среди {drawn:?}");
    }
}

/// `closed` неподключившегося клиента стоит раньше первой операции: выборка на 0-й секунде всё равно вне нагрузки.
#[test]
fn a_client_that_never_connected_does_not_widen_the_load() {
    let dir = Dir::new("never-connected");
    let folder = dir.run("run", Some(20));
    let history = folder.join("history-redis-1.jsonl");
    let closed = json!({"client": 2, "conn": 1, "op": "closed", "value": "reset", "key": "", "call_us": 0,
        "return_us": 0, "outcome": "ok"});
    fs::write(&history, lines(&[closed]) + &fs::read_to_string(&history).unwrap()).unwrap();
    let load = folder.join("load-redis-1.json");
    let mut summary: Value = serde_json::from_str(&fs::read_to_string(&load).unwrap()).unwrap();
    let gone = json!({"client": 2, "group": "plain", "acked": 0, "closed": {"at_us": 0, "why": "reset"},
        "longest_us": 0});
    summary["clients"].as_array_mut().unwrap().push(gone);
    fs::write(&load, summary.to_string()).unwrap();
    let done = bench("soak", &[&folder], &dir);
    assert_eq!(done.code, 0, "{}", done.errors);
    assert_eq!((&done.json["epochs"], &done.json["protected_share"]), (&json!(3), &json!(0.9)));
}

#[test]
fn curve_has_a_point_per_folder_and_the_bare_one_first() {
    let dir = Dir::new("curve");
    let (slow, bare, fast) = (dir.run("a", Some(100)), dir.run("b", None), dir.run("c", Some(20)));
    let done = bench("curve", &[&slow, &bare, &fast], &dir);
    assert_eq!(done.code, 0, "{}", done.errors);
    let point = |protected: bool, window: Value, epochs: u64, per_s: f64, epoch_mib: Value| {
        json!({"protected": protected, "window_ms": window, "memory_mib": 512, "seconds": 120.0, "rps": 250.5,
            "p50_us": 1500, "p99_us": 9000, "epochs": epochs, "epochs_per_s": per_s, "pool_mib_s": 1.0,
            "epoch_mib": epoch_mib})
    };
    let want = json!([
        point(false, Value::Null, 0, 0.0, Value::Null),
        point(true, json!(20), 3, 0.025, json!(40.0)),
        point(true, json!(100), 3, 0.025, json!(40.0)),
    ]);
    assert_eq!(done.json["points"], want);
    assert_eq!(done.json["header"]["protected"], json!(true));
    let row = "| 20 ms | 120 | 250 | 1.5 | 9.0 | 0.03 | 1.0 | 40.00 | 512 |";
    assert!(done.md.contains(row), "{}", done.md);
    let drawn = texts(&done.svg);
    // Столбики RPS, концы линий задержки, последние точки трафика: 1 МиБ/с и 512 × 0,025.
    for label in ["250", "1.5", "9", "1", "12.8", "no", "protection", "20 ms", "Sent to the pool, MiB/s (log scale)"] {
        assert!(drawn.contains(&label), "нет «{label}» среди {drawn:?}");
    }
    // Без защиты в третьем поле пусто: по две точки на ряд, а на задержке по три.
    assert_eq!(done.svg.matches("r=\"5\"").count(), 3 + 3 + 2 + 2);
}

#[test]
fn a_curve_point_without_a_number_has_no_label_and_breaks_the_line() {
    let dir = Dir::new("curve-gap");
    let folders = [dir.run("bare", None), dir.run("a", Some(20)), dir.run("b", Some(50)), dir.run("c", Some(100))];
    // У 20 мс нет задержки, у 100 мс — трафика: соединение с пулом сменилось.
    let load = folders[1].join("load-redis-1.json");
    let mut summary: Value = serde_json::from_str(&fs::read_to_string(&load).unwrap()).unwrap();
    (summary["p50_us"], summary["p99_us"]) = (Value::Null, Value::Null);
    fs::write(&load, summary.to_string()).unwrap();
    let mut replaced = samples(true);
    replaced[3]["pool_sent"] = json!(0);
    Dir(folders[3].clone()).put("samples.jsonl", &lines(&replaced));
    let done = bench("curve", &folders.each_ref(), &dir);
    assert_eq!(done.code, 0, "{}", done.errors);
    assert_eq!(done.json["points"][3]["pool_mib_s"], Value::Null);
    // Третье поле начинается с x = 690, столбец — 60: подпись «sent» — у 50 мс, «if all…» — у 100 мс.
    let label = |x: f64, text: &str| {
        done.svg.lines().any(|l| l.starts_with(&format!("<text x=\"{x:.1}\"")) && l.contains(&format!(">{text}<")))
    };
    assert!(label(690.0 + 60.0 * 2.5 + 9.0, "1") && label(690.0 + 60.0 * 3.5 + 9.0, "12.8"), "{}", done.svg);
    assert!(!label(690.0 + 60.0 * 3.5 + 9.0, "1"), "{}", done.svg);
    // Задержка: на 20 мс линия рвётся, по два отрезка на ряд; точек по три, у трафика — две и три.
    assert_eq!(done.svg.matches("<polyline").count(), 2 * 2);
    assert_eq!(done.svg.matches("r=\"5\"").count(), 3 + 3 + 2 + 3);
}

#[test]
fn folders_that_do_not_make_a_report_are_refused_with_a_reason() {
    let dir = Dir::new("refused");
    let (bare, guarded) = (dir.run("bare", None), dir.run("guarded", Some(20)));
    let refused = |command: &str, folders: &[&PathBuf], why: &str| {
        let done = bench(command, folders, &dir);
        assert_eq!(done.code, 2, "{why}: {}", done.errors);
        assert!(done.errors.contains(why), "нет «{why}» в {}", done.errors);
        assert!(done.md.is_empty() && done.svg.is_empty() && done.json.is_null(), "{why}: файлы записаны");
    };
    let other = dir.run("other", Some(50));
    Dir(other.clone()).meta(Some(50), "cpu 8", "2026-12-28");
    refused("curve", &[&bare, &other], "hardware differs");
    Dir(other.clone()).meta(Some(20), "cpu 4", "2026-12-29");
    refused("curve", &[&guarded, &other], "a second folder for the point \"20 ms\"");
    let mut restarted = samples(true);
    restarted[4]["status"]["run"] = json!("r2");
    Dir(guarded.clone()).put("samples.jsonl", &lines(&restarted));
    refused("soak", &[&guarded], "the controller run changed");
    refused("curve", &[&guarded], "the controller run changed");
    Dir(guarded.clone()).put("samples.jsonl", &lines(&samples(true)[..2]));
    refused("soak", &[&guarded], "fewer than two samples");
}

#[test]
fn missing_numbers_are_null_with_a_note() {
    let dir = Dir::new("missing");
    let folder = dir.run("run", Some(20));
    fs::remove_file(folder.join("gaps.txt")).unwrap();
    let done = bench("soak", &[&folder], &dir);
    assert_eq!((done.code, &done.json["pauses_ms"]), (0, &Value::Null), "{}", done.errors);
    assert_eq!(done.json["notes"], json!(["no gaps.txt: machine pauses are unknown"]));

    let mut unseen = samples(true);
    unseen.iter_mut().for_each(|s| s["pool_sent"] = Value::Null);
    let mut replaced = samples(true);
    replaced[3]["pool_sent"] = json!(0);
    for (rows, why) in [(unseen, "fewer than two samples with pool_sent"), (replaced, "pool_sent went down")] {
        Dir(folder.clone()).put("samples.jsonl", &lines(&rows));
        let done = bench("curve", &[&folder], &dir);
        let point = &done.json["points"][0];
        assert_eq!((done.code, &point["pool_mib_s"], &point["epoch_mib"]), (0, &Value::Null, &Value::Null), "{why}");
        assert!(done.json["notes"][0].as_str().unwrap().contains(why), "{}", done.json["notes"]);
        assert!(done.md.contains("| — | — | 512 |"), "{}", done.md);
    }
}

#[test]
fn a_minute_without_epochs_is_null_noted_and_breaks_the_line() {
    let dir = Dir::new("idle");
    let folder = dir.run("run", Some(20));
    let write = |key: &str, call: i64| {
        json!({"client": 1, "conn": 1, "op": "write", "value": key, "key": key, "call_us": call * SECOND,
            "return_us": (call + 1) * SECOND, "outcome": "ok"})
    };
    // Нагрузка 360 с — шесть минут; эпохи только в первой, второй, четвёртой и шестой.
    let events = [epoch(10, 10, 1, false), epoch(70, 20, 2, false), epoch(200, 30, 3, false), epoch(330, 40, 4, false)];
    Dir(folder.clone())
        .put("history-redis-1.jsonl", &lines(&[write("a", 1), write("b", 360)]))
        .put("events.jsonl", &lines(&events))
        .put("samples.jsonl", &lines(&samples(true)[..6]));
    let done = bench("soak", &[&folder], &dir);
    assert_eq!(done.code, 0, "{}", done.errors);
    let minute =
        |minute: u64, ms: Option<f64>| json!({"minute": minute, "n": u64::from(ms.is_some()), "p50": ms, "p95": ms});
    let ms = [Some(10.0), Some(20.0), None, Some(30.0), None, Some(40.0)];
    let want: Vec<Value> = (0..).zip(ms).map(|(m, ms)| minute(m, ms)).collect();
    assert_eq!(done.json["epoch_ms"], Value::from(want));
    assert_eq!(done.json["notes"], json!(["no epochs in 2 of 6 minutes under load"]));
    // Занятое в пуле — одна линия, время эпохи — три отрезка; точки: конец пула, одинокая минута и конец эпох.
    assert_eq!(done.svg.matches("<polyline").count(), 1 + 3);
    assert_eq!(done.svg.matches("r=\"5\"").count(), 3);

    // Без защиты эпох нет по построению: заметки о минутах нет, только про остановки.
    let bare = dir.run("bare", None);
    let done = bench("soak", &[&bare], &dir);
    assert_eq!(done.json["notes"], json!(["no gaps.txt: machine pauses are unknown"]), "{}", done.errors);
}

#[test]
fn soak_notes_that_there_are_fewer_pauses_than_epochs() {
    let dir = Dir::new("pauses");
    let folder = dir.run("run", Some(20));
    Dir(folder.clone()).put("gaps.txt", "3.0\n9.5\n");
    let done = bench("soak", &[&folder], &dir);
    assert_eq!(done.code, 0, "{}", done.errors);
    assert_eq!(done.json["pauses_ms"]["n"], json!(2));
    assert_eq!(done.json["notes"], json!(["gaps.txt: 2 pauses for 3 epochs"]));
}

#[test]
fn soak_returns_one_for_a_violation_outside_windows() {
    let dir = Dir::new("lost");
    let folder = dir.run("run", Some(20));
    let op = |op: &str, value: Value, at: i64| {
        json!({"client": 1, "conn": 1, "op": op, "value": value, "key": "a", "call_us": at * SECOND,
            "return_us": (at + 1) * SECOND, "outcome": "ok"})
    };
    // Запись подтверждена, а позже ключа нет; окно поколения давно закрыто.
    let history = [op("write", json!("v"), 70), op("read", Value::Null, 120), op("read", Value::Null, 1)];
    Dir(folder.clone()).put("history-redis-1.jsonl", &lines(&history));
    let done = bench("soak", &[&folder], &dir);
    assert_eq!(done.code, 1, "{}", done.errors);
    assert_eq!(done.json["violations"][0]["in_window"], json!(false));
    assert!(done.md.contains("- violations outside windows: 1"), "{}", done.md);
}

//! `lazarus-bench` против настоящего redis-server: чистый прогон, перезапуск без сохранения, оборванное соединение,
//! остановка по сигналу. Времена настоящие: ждём чужой процесс, фейковым часам тут нечего двигать.

mod common;

use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use common::{Bench, check, check_with, closed, free_port, red, signal, stopped_at_once, within};

use lazarus_bench::check::{Failures, Fault, Keeps, Offset, Window};
use lazarus_bench::history::{Op, Outcome, Record, parse};
use serde_json::{Value, json};
use socket2::{Domain, Socket, Type};

/// redis-server без записи на диск; убивается при выходе из теста.
struct Redis {
    child: Child,
    port: u16,
}

impl Redis {
    fn start(port: u16) -> Self {
        let child = Command::new("redis-server")
            .args(["--port", &port.to_string(), "--bind", "127.0.0.1", "--save", "", "--appendonly", "no"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("тесту нужна программа redis-server: {e}"));
        let mut redis = Self { child, port };
        within("redis-server слушает", || {
            assert!(redis.child.try_wait().unwrap().is_none(), "redis-server на порту {port} вышел сразу");
            TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
        redis
    }

    fn fresh() -> Self {
        Self::start(free_port())
    }

    fn cli(&self, args: &[&str]) -> String {
        let out = Command::new("redis-cli")
            .args(["-p", &self.port.to_string()])
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("тесту нужна программа redis-cli: {e}"));
        String::from_utf8(out.stdout).unwrap()
    }

    fn kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Redis {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn load(name: &str, redis: &Redis, flags: &[&str]) -> Bench {
    let to = format!("127.0.0.1:{}", redis.port);
    Bench::start(name, &["redis", "--to", &to], flags, &[])
}

#[test]
fn clean_run_is_green() {
    let redis = Redis::fresh();
    let flags = ["--seconds", "1", "--no-keepalive", "1", "--value-bytes", "20000", "--pause-ms", "1"];
    let (summary, history) = load("clean", &redis, &flags).summary();
    let groups: Vec<&str> =
        summary["clients"].as_array().unwrap().iter().map(|c| c["group"].as_str().unwrap()).collect();
    assert_eq!(groups, ["plain", "capped", "plain", "capped", "no-keepalive"]);
    assert_eq!((closed(&summary), &summary["unread"]), (0, &Value::from(0)), "{summary}");
    assert!(summary["capped_refused"].is_null(), "{summary}");
    assert!(summary["acked"].as_u64().unwrap() > 0, "{summary}");

    let records = parse(&std::fs::read_to_string(&history).unwrap()).unwrap();
    let acked = records.iter().filter(|r| matches!(r.op, Op::Write(_)) && r.outcome == Outcome::Ok).count();
    assert_eq!(summary["acked"].as_u64().unwrap(), acked as u64);
    // Чтения идут вперемешку с записями, а не только в итоговой сверке, и своих ключей, и чужих.
    for own in [true, false] {
        let mine = |r: &&Record| r.key.split(':').nth(1) == Some(r.client.to_string().as_str());
        let mut reads = records.iter().filter(|r| r.client <= 5 && matches!(r.op, Op::Read(_)));
        assert!(reads.any(|r| mine(&r) == own), "нет чтений, где свой ключ = {own}");
    }
    // Значение с набивкой до --value-bytes.
    assert_eq!(redis.cli(&["strlen", &records[0].key]).trim(), "20000");
    let measured = records.iter().filter(|r| r.client <= 5 && r.outcome == Outcome::Ok).count();
    let rps = summary["rps"].as_f64().unwrap() * summary["seconds"].as_f64().unwrap();
    assert_eq!(rps.round() as usize, measured);
    assert!(summary["p50_us"].as_i64() <= summary["p95_us"].as_i64());
    assert!(summary["p95_us"].as_i64() <= summary["p99_us"].as_i64());
    assert_eq!(summary["refused"], json!({"count": 0, "first": null}));
    let (out, report) = check(&history);
    assert!(out.status.success(), "{report}");
    assert_eq!(report["unverified"], 0);
}

#[test]
fn half_of_the_reads_are_of_the_latest_keys() {
    let redis = Redis::fresh();
    let (_, history) = load("recent", &redis, &["--seconds", "2", "--pause-ms", "1"]).summary();
    let records = parse(&std::fs::read_to_string(&history).unwrap()).unwrap();
    // Ключ — `b<начало>:<писатель>:<номер>`.
    let named = |r: &Record| -> (u32, usize) {
        let mut parts = r.key.split(':').skip(1);
        (parts.next().unwrap().parse().unwrap(), parts.next().unwrap().parse().unwrap())
    };
    let mut sent: [Vec<i64>; 4] = Default::default();
    for r in records.iter().filter(|r| matches!(r.op, Op::Write(_))) {
        sent[named(r).0 as usize - 1].push(r.call_us);
    }
    let (mut reads, mut latest, mut foreign, mut old) = (0, 0, 0, 0);
    for r in records.iter().filter(|r| r.client <= 4 && matches!(r.op, Op::Read(_))) {
        let (writer, number) = named(r);
        // Сколько ключей писателя послано после прочитанного, к мигу чтения.
        let behind = sent[writer as usize - 1].partition_point(|&at| at <= r.call_us).saturating_sub(number + 1);
        reads += 1;
        // Восемь последних и запас на ключи, посланные между выбором ключа и посылкой чтения.
        if behind < 10 {
            latest += 1;
            foreign += usize::from(writer != r.client);
        }
        old += usize::from(behind >= 30);
    }
    assert!(latest * 2 >= reads, "из последних {latest} из {reads}");
    assert!(foreign * 4 >= latest, "чужих {foreign} из {latest}");
    assert!(old * 10 >= reads, "давних {old} из {reads}");
    let (out, report) = check(&history);
    assert!(out.status.success(), "{report}");
}

#[test]
fn restart_without_save_under_load_loses_named_keys() {
    let mut redis = Redis::fresh();
    let bench = load("restart", &redis, &["--pause-ms", "1"]);
    within("нагрузка пошла", || bench.lines() > 200);
    redis.kill();
    let _again = Redis::start(redis.port);
    // Все соединения оборваны — команда кончает сама, без --seconds и сигнала.
    let (summary, history) = bench.summary();
    assert_eq!((closed(&summary), &summary["unread"]), (4, &Value::from(0)), "{summary}");

    let records = parse(&std::fs::read_to_string(&history).unwrap()).unwrap();
    assert_eq!(records.iter().filter(|r| matches!(r.op, Op::Closed(_))).count(), 4);
    let report = red(&history);
    let lost: Vec<&str> = report["violations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["lost"] == true)
        .map(|v| v["key"].as_str().unwrap())
        .collect();
    assert!(!lost.is_empty(), "{report}");
    for key in lost {
        assert!(records.iter().any(|r| r.key == key && r.op == Op::Write(key.into()) && r.outcome == Outcome::Ok));
    }
}

#[test]
fn one_dropped_connection_is_counted_and_the_rest_go_on() {
    let redis = Redis::fresh();
    // Без паузы: обрыв застаёт команду в пути.
    let bench = load("drop", &redis, &["--clients", "2"]);
    within("нагрузка пошла", || bench.lines() > 50);
    let list = redis.cli(&["client", "list"]);
    let id = list.lines().find(|l| l.contains("cmd=set") || l.contains("cmd=get")).unwrap();
    let id = id.split_whitespace().find_map(|f| f.strip_prefix("id=")).unwrap();
    assert_eq!(redis.cli(&["client", "kill", "id", id]).trim(), "1");
    let before = bench.lines();
    within("второй клиент работает", || bench.lines() > before + 100);
    // Переподключения нет: у Redis остались клиент нагрузки и сам redis-cli.
    assert_eq!(redis.cli(&["client", "list"]).lines().count(), 2);
    signal("-INT", bench.child.id());
    let (summary, history) = bench.summary();
    assert_eq!(closed(&summary), 1, "{summary}");
    let dropped = summary["clients"].as_array().unwrap().iter().find(|c| !c["closed"].is_null()).unwrap();
    let records = parse(&std::fs::read_to_string(&history).unwrap()).unwrap();
    let mut tail = records.iter().rev().filter(|r| dropped["client"] == r.client);
    // Последнее от него — обрыв, перед ним команда без ответа: не `fail` и ничего после.
    assert!(matches!(tail.next().unwrap().op, Op::Closed(_)));
    assert_eq!(tail.next().unwrap().outcome, Outcome::Unknown);
    assert!(check(&history).0.status.success());
}

#[test]
fn connections_dropped_during_a_pause_end_the_run() {
    let redis = Redis::fresh();
    let bench = load("pause", &redis, &["--clients", "2", "--pause-ms", "600000"]);
    within("оба клиента в паузе", || {
        redis.cli(&["info", "commandstats"]).contains("cmdstat_set:calls=2,") && bench.lines() >= 2
    });
    // Чтение после записи идёт без паузы: даём ему пройти, потом рвём оба соединения.
    sleep(Duration::from_millis(200));
    redis.cli(&["client", "kill", "type", "normal"]);
    let (summary, _) = bench.summary();
    assert_eq!(closed(&summary), 2, "{summary}");
}

#[test]
fn sigterm_does_not_wait_forever_for_a_silent_server() {
    let redis = Redis::fresh();
    let flags = ["--clients", "1", "--no-keepalive", "1", "--pause-ms", "1", "--verify-s", "1"];
    let bench = load("silent", &redis, &flags);
    within("нагрузка пошла", || bench.lines() > 50);
    signal("-STOP", redis.child.id());
    // Ждём, пока оба клиента не повиснут на ответе: клиент, застигнутый сигналом между командами, выходит сразу.
    within("история не растёт", || {
        let before = bench.lines();
        sleep(Duration::from_millis(100));
        bench.lines() == before
    });
    signal("-TERM", bench.child.id());
    let (summary, history) = bench.summary();
    // Ответа не дождались: соединение не оборвано, запись — unknown, ключи не прочитаны.
    assert_eq!(closed(&summary), 0, "{summary}");
    assert!(summary["unread"].as_u64().unwrap() > 0, "{summary}");
    assert!(summary["clients"][0]["longest_us"].as_i64().unwrap() >= 5_000_000, "{summary}");
    let records = parse(&std::fs::read_to_string(history).unwrap()).unwrap();
    assert!(records.iter().any(|r| r.outcome == Outcome::Unknown));
}

#[test]
fn server_errors_are_counted_and_named() {
    let redis = Redis::fresh();
    assert_eq!(redis.cli(&["config", "set", "maxmemory", "1"]).trim(), "OK");
    let (summary, history) = load("oom", &redis, &["--seconds", "1", "--pause-ms", "1"]).summary();
    assert_eq!((closed(&summary), &summary["acked"]), (0, &Value::from(0)), "{summary}");
    assert!(summary["refused"]["count"].as_u64().unwrap() > 0, "{summary}");
    assert!(summary["refused"]["first"].as_str().unwrap().starts_with("OOM"), "{summary}");
    let records = parse(&std::fs::read_to_string(history).unwrap()).unwrap();
    assert!(records.iter().any(|r| matches!(r.op, Op::Write(_)) && r.outcome == Outcome::Fail));
}

#[test]
fn check_reads_the_failures_file() {
    let file = |name: &str| Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    let (history, failures) = (file("lost.jsonl"), file("failures.json"));
    let record = |op, at| {
        let record = Record {
            client: 1,
            conn: 1,
            op,
            key: "k".into(),
            call_us: at,
            return_us: Some(at + 1),
            outcome: Outcome::Ok,
        };
        serde_json::to_string(&record).unwrap() + "\n"
    };
    std::fs::write(&history, record(Op::Write("v".into()), 10) + &record(Op::Read(None), 50)).unwrap();
    let written = Failures {
        faults: &[Fault { from_us: 20, to_us: 30 }],
        windows: &[Window { from_us: 1000, to_us: Some(2000), keeps: Keeps::Nothing }],
        // Окно по часам контроллера: без поправки отказ в него не попадает.
        offset: Offset { min_us: 990, max_us: 1010 },
    };
    std::fs::write(&failures, serde_json::to_vec(&written).unwrap()).unwrap();

    let (_, without) = check(&history);
    assert_eq!((&without["faults"], &without["violations"][0]["in_window"]), (&json!([]), &json!(false)));
    let (out, report) = check_with(&history, &["--failures", failures.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1), "{report}");
    assert_eq!((&report["faults"], &report["violations"][0]["in_window"]), (&json!(["Inside"]), &json!(true)));
}

#[test]
fn no_server_is_an_error() {
    let port = free_port();
    let history = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("none-{}.jsonl", std::process::id()));
    let out = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"))
        .args(["redis", "--to", &format!("127.0.0.1:{port}"), "--history"])
        .arg(history)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

#[test]
fn a_real_run_without_controller_gives_soak_and_curve() {
    let redis = Redis::fresh();
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cost-real-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let now = || std::time::UNIX_EPOCH.elapsed().unwrap().as_micros() as i64;
    let bench = load("cost-real", &redis, &["--seconds", "2", "--pause-ms", "2"]);
    // Две выборки под нагрузкой, как их снимает e2e/cost.sh без защиты.
    let samples: String = [100, 200]
        .map(|records| {
            within("нагрузка пишет", || bench.lines() > records);
            format!("{}\n", json!({"at_us": now(), "status": null, "pool_used": records, "pool_sent": records}))
        })
        .concat();
    let (summary, history) = bench.summary();
    let meta = json!({"date": "today", "commit": "abc", "virtax": "none", "hardware": ["dev"], "dead_after_s": 5,
        "layout": "local", "protected": false, "window_ms": null, "memory_mib": 512});
    std::fs::write(folder.join("meta.json"), meta.to_string()).unwrap();
    std::fs::write(folder.join("samples.jsonl"), samples).unwrap();
    std::fs::write(folder.join("faults.jsonl"), "").unwrap();
    std::fs::write(folder.join("load-redis-1.json"), summary.to_string()).unwrap();
    std::fs::copy(history, folder.join("history-redis-1.jsonl")).unwrap();

    for command in ["soak", "curve"] {
        let base = folder.join(command);
        let mut run = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"));
        assert!(run.arg(command).arg(&folder).arg("--out").arg(&base).status().unwrap().success(), "{command}");
        let read = |kind| std::fs::read_to_string(base.with_extension(kind)).unwrap();
        assert!(!read("md").is_empty() && read("svg").starts_with("<svg"), "{command}");
        let report: Value = serde_json::from_str(&read("json")).unwrap();
        let got = if command == "soak" { &report["loads"][0] } else { &report["points"][0] };
        for key in ["rps", "p50_us", "p99_us"] {
            assert_eq!(got[key], summary[key], "{command}: {key}");
        }
        let seconds = if command == "soak" { &report["seconds"] } else { &got["seconds"] };
        let gap = seconds.as_f64().unwrap() - summary["seconds"].as_f64().unwrap();
        assert!(gap.abs() < 0.5, "{command}: {seconds} и {}", summary["seconds"]);
        assert_eq!(report["violations"], json!([]));
    }
}

/// Очередь слушателя занята, и ядро молча теряет следующие SYN: `connect` висит, как к пропавшему узлу.
#[test]
fn a_signal_while_connecting_ends_the_run() {
    let full = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    full.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into()).unwrap();
    full.listen(0).unwrap();
    let to = full.local_addr().unwrap().as_socket().unwrap();
    let _queued = TcpStream::connect(to).unwrap();
    // Адрес сервера и состояние SYN_SENT в таблице ядра.
    let sent = format!("0100007F:{:04X} 02 ", to.port());
    for name in ["-TERM", "-INT"] {
        let bench = Bench::start(&format!("connecting{name}"), &["redis", "--to", &to.to_string()], &[], &[]);
        within("bench подключается", || std::fs::read_to_string("/proc/net/tcp").unwrap().contains(&sent));
        let (summary, history) = stopped_at_once(name, bench);
        assert_eq!((closed(&summary), summary["clients"].as_array().unwrap().len()), (0, 0), "{summary}");
        assert_eq!(std::fs::read_to_string(history).unwrap(), "");
    }
}

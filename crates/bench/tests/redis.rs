//! `lazarus-bench` против настоящего redis-server: чистый прогон, перезапуск без сохранения, оборванное соединение,
//! остановка по сигналу. Времена настоящие: ждём чужой процесс, фейковым часам тут нечего двигать.

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use lazarus_bench::history::{Op, Outcome, parse};
use serde_json::Value;

fn within(what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < end, "не дождались: {what}");
        sleep(Duration::from_millis(10));
    }
}

/// Слушателя уже нет, когда функция вернулась: порт свободен для redis-server.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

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

struct Bench {
    child: Child,
    history: PathBuf,
}

impl Bench {
    fn start(name: &str, redis: &Redis, flags: &[&str]) -> Self {
        let history = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&history);
        let child = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"))
            .args(["redis", "--to", &format!("127.0.0.1:{}", redis.port), "--history"])
            .arg(&history)
            .args(flags)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self { child, history }
    }

    fn lines(&self) -> usize {
        std::fs::read_to_string(&self.history).map_or(0, |h| h.lines().count())
    }

    fn summary(mut self) -> (Value, PathBuf) {
        within("lazarus-bench кончил", || self.child.try_wait().unwrap().is_some());
        let out = self.child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        (serde_json::from_slice(&out.stdout).unwrap(), self.history)
    }
}

fn check(history: &Path) -> (Output, Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_lazarus-bench")).arg("check").arg(history).output().unwrap();
    let report = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    (out, report)
}

fn closed(summary: &Value) -> usize {
    summary["clients"].as_array().unwrap().iter().filter(|c| !c["closed"].is_null()).count()
}

#[test]
fn clean_run_is_green() {
    let redis = Redis::fresh();
    let flags = ["--seconds", "1", "--no-keepalive", "1", "--value-bytes", "20000", "--pause-ms", "1"];
    let (summary, history) = Bench::start("clean", &redis, &flags).summary();
    let groups: Vec<&str> =
        summary["clients"].as_array().unwrap().iter().map(|c| c["group"].as_str().unwrap()).collect();
    assert_eq!(groups, ["plain", "capped", "plain", "capped", "no-keepalive"]);
    assert_eq!((closed(&summary), &summary["unread"]), (0, &Value::from(0)), "{summary}");
    assert!(summary["capped_refused"].is_null(), "{summary}");
    assert!(summary["acked"].as_u64().unwrap() > 0 && summary["p99_us"].as_i64() >= summary["p50_us"].as_i64());

    let records = parse(&std::fs::read_to_string(&history).unwrap()).unwrap();
    let acked = records.iter().filter(|r| matches!(r.op, Op::Write(_)) && r.outcome == Outcome::Ok).count();
    assert_eq!(summary["acked"].as_u64().unwrap(), acked as u64);
    // Чтения идут вперемешку с записями, а не только в итоговой сверке.
    assert!(records.iter().any(|r| r.client <= 5 && matches!(r.op, Op::Read(_))));
    let (out, report) = check(&history);
    assert!(out.status.success(), "{report}");
    assert_eq!(report["unverified"], 0);
}

#[test]
fn restart_without_save_under_load_loses_named_keys() {
    let mut redis = Redis::fresh();
    let bench = Bench::start("restart", &redis, &["--pause-ms", "1"]);
    within("нагрузка пошла", || bench.lines() > 200);
    redis.kill();
    let _again = Redis::start(redis.port);
    // Все соединения оборваны — команда кончает сама, без --seconds и сигнала.
    let (summary, history) = bench.summary();
    assert_eq!((closed(&summary), &summary["unread"]), (4, &Value::from(0)), "{summary}");

    let records = parse(&std::fs::read_to_string(&history).unwrap()).unwrap();
    assert_eq!(records.iter().filter(|r| matches!(r.op, Op::Closed(_))).count(), 4);
    let (out, report) = check(&history);
    assert_eq!(out.status.code(), Some(1), "{report}");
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
    let bench = Bench::start("drop", &redis, &["--clients", "2", "--pause-ms", "1"]);
    within("нагрузка пошла", || bench.lines() > 50);
    let list = redis.cli(&["client", "list"]);
    let id = list.lines().find(|l| l.contains("cmd=set") || l.contains("cmd=get")).unwrap();
    let id = id.split_whitespace().find_map(|f| f.strip_prefix("id=")).unwrap();
    assert_eq!(redis.cli(&["client", "kill", "id", id]).trim(), "1");
    let before = bench.lines();
    within("второй клиент работает", || bench.lines() > before + 100);
    // Переподключения нет: у Redis остались клиент нагрузки и сам redis-cli.
    assert_eq!(redis.cli(&["client", "list"]).lines().count(), 2);
    Command::new("kill").args(["-INT", &bench.child.id().to_string()]).status().unwrap();
    let (summary, history) = bench.summary();
    assert_eq!(closed(&summary), 1, "{summary}");
    assert!(check(&history).0.status.success());
}

#[test]
fn connections_dropped_during_a_pause_end_the_run() {
    let redis = Redis::fresh();
    let bench = Bench::start("pause", &redis, &["--clients", "2", "--pause-ms", "600000"]);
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
    let bench = Bench::start("silent", &redis, &flags);
    within("нагрузка пошла", || bench.lines() > 50);
    let signal = |name: &str, pid: u32| Command::new("kill").args([name, &pid.to_string()]).status().unwrap();
    signal("-STOP", redis.child.id());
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

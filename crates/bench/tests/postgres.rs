//! `lazarus-bench postgres` против настоящего PostgreSQL: чистый прогон, убитый сервер, откат к старому каталогу данных,
//! пропавшие таблицы, испорченная сумма, отказ сервера, замерший клиент, сброс соединения, пароль. Времена настоящие: ждём чужой процесс.

mod common;

use std::ffi::OsStr;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use common::{Bench, check, closed, free_port, red, signal, stopped_at_once, within};

use lazarus_bench::history::{Op, Outcome, Record, parse};
use serde_json::{Value, json};
use socket2::SockRef;

const PASSWORD: &str = "bench-only-s3cret";
const USER: &str = "bench";

/// Программы сервера лежат вне PATH (Debian); без них тест падает с причиной.
fn program(name: &str) -> PathBuf {
    let versions =
        std::fs::read_dir("/usr/lib/postgresql").into_iter().flatten().flatten().map(|v| v.path().join("bin"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    versions
        .chain(std::env::split_paths(&path))
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("тесту нужна программа {name} (PostgreSQL)"))
}

/// PostgreSQL не работает под root: тогда его программы идут от пользователя `postgres`.
fn as_server(name: &str) -> Command {
    // SAFETY: без аргументов и без ошибок.
    if unsafe { libc::geteuid() } != 0 {
        return Command::new(program(name));
    }
    let mut command = Command::new("setpriv");
    command.args(["--reuid=postgres", "--regid=postgres", "--clear-groups"]).arg(program(name));
    command
}

fn run(command: &mut Command) -> String {
    let out = command.output().unwrap_or_else(|e| panic!("{command:?}: {e}"));
    assert!(out.status.success(), "{command:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// Свой кластер в своей папке; сервер гасится, а папка убирается при выходе из теста.
struct Postgres {
    dir: PathBuf,
    port: u16,
    server: Child,
}

impl Postgres {
    fn fresh() -> Self {
        let port = free_port();
        let dir = std::env::temp_dir().join(format!("lazarus-bench-pg-{}-{port}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let pwfile = dir.join("pwfile");
        std::fs::write(&pwfile, PASSWORD).unwrap();
        // SAFETY: без аргументов и без ошибок.
        if unsafe { libc::geteuid() } == 0 {
            run(Command::new("chown").arg("-R").arg("postgres:postgres").arg(&dir));
        }
        run(as_server("initdb")
            .current_dir(&dir)
            .args(["-U", USER, "--auth-local=trust", "--auth-host=scram-sha-256", "--no-sync", "--pwfile"])
            .arg(&pwfile)
            .arg("-D")
            .arg(dir.join("data")));
        let server = Self::serve(&dir, "data", port);
        let postgres = Self { dir, port, server };
        postgres.ready();
        postgres
    }

    fn serve(dir: &Path, data: &str, port: u16) -> Child {
        as_server("postgres")
            .current_dir(dir)
            .arg("-D")
            .arg(dir.join(data))
            .arg("-k")
            .arg(dir)
            .args(["-p", &port.to_string(), "-c", "listen_addresses=127.0.0.1", "-c", "fsync=off"])
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn ready(&self) {
        within("postgres отвечает", || {
            Command::new(program("pg_isready"))
                .arg("-q")
                .arg("-h")
                .arg(&self.dir)
                .args(["-p", &self.port.to_string()])
                .status()
                .unwrap()
                .success()
        });
    }

    /// SQL мимо нагрузки, через unix-сокет.
    fn sql(&self, sql: &str) -> String {
        run(self.psql().args(["-c", sql])).trim().to_owned()
    }

    fn psql(&self) -> Command {
        let mut psql = Command::new(program("psql"));
        psql.arg("-h").arg(&self.dir).args(["-p", &self.port.to_string(), "-U", USER, "-d", "postgres", "-Atq"]);
        psql
    }

    /// Копия каталога данных работающего сервера в папку `old`.
    fn back_up(&self) {
        run(as_server("pg_basebackup")
            .current_dir(&self.dir)
            .args(["-c", "fast", "--no-sync", "-U", USER, "-p", &self.port.to_string(), "-h"])
            .arg(&self.dir)
            .arg("-D")
            .arg(self.dir.join("old")));
    }

    /// Убивает сервер и поднимает его на копии.
    fn roll_back(&mut self) {
        self.kill();
        self.server = Self::serve(&self.dir, "old", self.port);
    }

    fn kill(&mut self) {
        self.server.kill().unwrap();
        self.server.wait().unwrap();
    }
}

impl Drop for Postgres {
    fn drop(&mut self) {
        if self.server.try_wait().is_ok_and(|s| s.is_none()) {
            // Немедленная остановка: SIGKILL оставил бы процессы и разделяемую память.
            signal("-QUIT", self.server.id());
            let _ = self.server.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn load(name: &str, postgres: &Postgres, flags: &[&str]) -> Bench {
    load_at(name, postgres.port, flags)
}

fn load_at(name: &str, port: u16, flags: &[&str]) -> Bench {
    let to = format!("127.0.0.1:{port}");
    let args = ["postgres", "--to", &to, "--user", USER, "--database", "postgres"];
    Bench::start(name, &args, flags, &[("LAZARUS_PG_PASSWORD", PASSWORD)])
}

fn records(history: &Path) -> Vec<Record> {
    parse(&std::fs::read_to_string(history).unwrap()).unwrap()
}

fn kinds(report: &Value) -> Vec<&str> {
    report["violations"].as_array().unwrap().iter().map(|v| v["kind"].as_str().unwrap()).collect()
}

/// Сервер вернулся на копии: соединения нагрузки оборваны, сверка всё прочла и нашла нарушения.
fn after_roll_back(bench: Bench) -> (Value, Value) {
    let (summary, history) = bench.summary();
    assert_eq!((closed(&summary), &summary["unread"]), (4, &Value::from(0)), "{summary}");
    let report = red(&history);
    (summary, report)
}

fn lost(report: &Value) -> u64 {
    report["violations"].as_array().unwrap().iter().filter(|v| v["lost"] == true).count() as u64
}

#[test]
fn clean_run_is_green_and_keeps_the_password_to_itself() {
    let postgres = Postgres::fresh();
    let bench = load("pg-clean", &postgres, &["--seconds", "2", "--accounts", "10"]);
    within("нагрузка пошла", || bench.lines() > 20);
    let cmdline = std::fs::read_to_string(format!("/proc/{}/cmdline", bench.child.id())).unwrap();
    assert!(cmdline.contains("postgres") && !cmdline.contains(PASSWORD), "{cmdline}");
    let (summary, history) = bench.summary();
    let groups: Vec<&str> =
        summary["clients"].as_array().unwrap().iter().map(|c| c["group"].as_str().unwrap()).collect();
    assert_eq!(groups, ["plain", "capped", "plain", "capped"]);
    assert_eq!((closed(&summary), &summary["unread"]), (0, &Value::from(0)), "{summary}");
    assert_eq!(summary["refused"], json!({"count": 0, "first": null}));
    assert!(!summary.to_string().contains(PASSWORD));
    assert!(!std::fs::read_to_string(&history).unwrap().contains(PASSWORD));

    let records = records(&history);
    let appended = records.iter().filter(|r| matches!(r.op, Op::Append(_)) && r.outcome == Outcome::Ok).count();
    assert!(appended > 0);
    assert_eq!(summary["acked"].as_u64().unwrap(), appended as u64);
    assert_eq!(records.iter().filter(|r| r.op == Op::Fund(10_000)).count(), 1);
    // Сумму читают и клиенты по ходу, и читатель в конце; весь журнал — только он.
    assert!(records.iter().any(|r| r.client <= 4 && r.op == Op::Total(10_000)));
    assert!(records.iter().all(|r| !matches!(r.op, Op::List(_)) || r.client == 5));
    assert_eq!(postgres.sql("SELECT count(*) FROM bench_journal"), appended.to_string());
    // Деньги и правда переводились.
    assert_ne!(postgres.sql("SELECT count(*) FROM bench_accounts WHERE balance <> 1000"), "0");

    let (out, report) = check(&history);
    assert!(out.status.success(), "{report}");
    assert_eq!(report["unverified"], 0);
}

#[test]
fn killed_server_under_load_is_timed_drops_and_exit_zero() {
    let mut postgres = Postgres::fresh();
    let bench = load("pg-killed", &postgres, &["--verify-s", "1"]);
    within("нагрузка пошла", || bench.lines() > 50);
    postgres.kill();
    // `summary` проверяет код 0.
    let (summary, history) = bench.summary();
    assert_eq!((closed(&summary), &summary["unread"]), (4, &Value::from(2)), "{summary}");
    assert!(summary["clients"].as_array().unwrap().iter().all(|c| c["closed"]["at_us"].as_i64().unwrap() > 0));
    assert_eq!(records(&history).iter().filter(|r| matches!(r.op, Op::Closed(_))).count(), 4);
}

#[test]
fn server_back_on_an_old_data_directory_loses_named_transfers() {
    let mut postgres = Postgres::fresh();
    let bench = load("pg-rollback", &postgres, &["--pause-ms", "1"]);
    within("нагрузка пошла", || bench.lines() > 50);
    postgres.back_up();
    let copied = bench.lines();
    within("переводы после копии", || bench.lines() > copied + 100);
    postgres.roll_back();
    let (_, report) = after_roll_back(bench);
    assert!(lost(&report) > 0, "{report}");
    // Старый каталог сам по себе цел: пропали переводы, а не деньги.
    assert!(!kinds(&report).contains(&"SumMismatch"), "{report}");
}

#[test]
fn server_back_without_the_tables_loses_every_transfer() {
    let mut postgres = Postgres::fresh();
    postgres.back_up();
    let bench = load("pg-empty", &postgres, &["--pause-ms", "1"]);
    within("нагрузка пошла", || bench.lines() > 100);
    postgres.roll_back();
    let (summary, report) = after_roll_back(bench);
    assert_eq!(lost(&report), summary["acked"].as_u64().unwrap(), "{report}");
}

#[test]
fn a_frozen_client_leaves_no_transaction_open() {
    let postgres = Postgres::fresh();
    let bench = load("pg-frozen", &postgres, &[]);
    let count = |state: &str| {
        postgres.sql(&format!("SELECT count(*) FROM pg_stat_activity WHERE usename = 'bench' AND state {state}"))
    };
    for _ in 0..20 {
        let before = bench.lines();
        within("нагрузка идёт", || bench.lines() > before + 5);
        signal("-STOP", bench.child.id());
        // Сам psql тоже `active`.
        within("сервер доделал посланное", || {
            count("= 'active' AND pid <> pg_backend_pid()") == "0"
        });
        assert_eq!(count("LIKE 'idle in transaction%'"), "0");
        signal("-CONT", bench.child.id());
    }
}

/// Посредник между нагрузкой и сервером. Возвращает порт и обрыв: он сбрасывает соединения клиентов по RST.
fn proxy(to: u16) -> (u16, impl FnOnce()) {
    let port = free_port();
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    let pairs = Arc::new(Mutex::new(Vec::new()));
    let accepted = pairs.clone();
    thread::spawn(move || {
        for client in listener.incoming().map(Result::unwrap) {
            let server = TcpStream::connect(("127.0.0.1", to)).unwrap();
            for (from, into) in [(&client, &server), (&server, &client)] {
                let (mut from, mut into) = (from.try_clone().unwrap(), into.try_clone().unwrap());
                thread::spawn(move || std::io::copy(&mut from, &mut into));
            }
            accepted.lock().unwrap().push((client, server));
        }
    });
    let reset = move || {
        for (client, server) in pairs.lock().unwrap().drain(..) {
            // Нулевой linger: закрытие последнего дескриптора шлёт RST. Чтения посредника кончаются сами.
            SockRef::from(&client).set_linger(Some(Duration::ZERO)).unwrap();
            client.shutdown(Shutdown::Read).unwrap();
            let _ = server.shutdown(Shutdown::Both);
        }
    };
    (port, reset)
}

#[test]
fn a_drop_with_a_command_in_flight_names_the_socket_error() {
    let postgres = Postgres::fresh();
    let (port, reset) = proxy(postgres.port);
    let bench = load_at("pg-reset", port, &[]);
    within("нагрузка пошла", || bench.lines() > 20);
    // Переводы встают на блокировке счётчика, и команда заведомо в пути.
    let mut holder = postgres.psql();
    holder.args(["-c", "BEGIN; LOCK bench_counter; SELECT pg_sleep(60)"]).stderr(Stdio::null());
    let mut holder = holder.spawn().unwrap();
    within("все клиенты ждут ответа", || {
        postgres.sql("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'") == "4"
    });
    reset();
    let (summary, _) = bench.summary();
    postgres.sql("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE wait_event = 'PgSleep'");
    holder.wait().unwrap();
    for client in summary["clients"].as_array().unwrap() {
        assert!(client["closed"]["why"].as_str().unwrap().contains("os error"), "{summary}");
    }
}

/// Счета испорчены мимо нагрузки: клиенты идут дальше, а check называет сумму и только её.
fn spoiled(name: &str, sql: &str) {
    let postgres = Postgres::fresh();
    let bench = load(name, &postgres, &["--seconds", "2", "--pause-ms", "1"]);
    within("нагрузка пошла", || bench.lines() > 20);
    postgres.sql(sql);
    let (summary, history) = bench.summary();
    assert_eq!(closed(&summary), 0, "{summary}");
    let report = red(&history);
    assert!(kinds(&report).iter().all(|k| *k == "SumMismatch") && !kinds(&report).is_empty(), "{report}");
}

#[test]
fn spoiled_sum_is_a_sum_mismatch() {
    spoiled("pg-sum", "UPDATE bench_accounts SET balance = balance + 1 WHERE id = 1");
}

#[test]
fn emptied_accounts_are_a_sum_mismatch_not_a_drop() {
    spoiled("pg-no-accounts", "TRUNCATE bench_accounts");
}

#[test]
fn refusal_before_commit_is_a_fail_and_the_clients_go_on() {
    let postgres = Postgres::fresh();
    let bench = load("pg-refused", &postgres, &["--seconds", "2", "--pause-ms", "1"]);
    within("нагрузка пошла", || bench.lines() > 20);
    postgres.sql("ALTER TABLE bench_journal ADD CONSTRAINT closed CHECK (false) NOT VALID");
    let (summary, history) = bench.summary();
    assert_eq!(closed(&summary), 0, "{summary}");
    assert!(summary["refused"]["first"].as_str().unwrap().contains("closed"), "{summary}");
    let failed = records(&history).iter().filter(|r| r.outcome == Outcome::Fail).count();
    assert_eq!(summary["refused"]["count"].as_u64().unwrap(), failed as u64);
    assert!(failed > 4, "{summary}");
    // Отказанные переводы не оставили ни строки журнала, ни следа в сумме.
    let (out, report) = check(&history);
    assert!(out.status.success(), "{report}");
}

#[test]
fn connections_dropped_during_a_pause_end_the_run() {
    let postgres = Postgres::fresh();
    let bench = load("pg-pause", &postgres, &["--pause-ms", "600000"]);
    within("все клиенты в паузе", || bench.lines() >= 5);
    postgres.sql(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = 'bench' AND pid <> pg_backend_pid()",
    );
    let (summary, history) = bench.summary();
    assert_eq!((closed(&summary), &summary["unread"]), (4, &Value::from(0)), "{summary}");
    assert!(check(&history).0.status.success());
}

#[test]
fn wrong_or_missing_password_is_an_error_that_does_not_show_it() {
    let postgres = Postgres::fresh();
    let history = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("pg-password-{}.jsonl", std::process::id()));
    let wrong = "not-the-password-9f2";
    for password in [Some(wrong), None] {
        let mut bench = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"));
        bench.args(["postgres", "--to", &format!("127.0.0.1:{}", postgres.port), "--user", USER]);
        bench.args(["--database", "postgres", "--history"]).arg(&history).env_remove("LAZARUS_PG_PASSWORD");
        bench.envs(password.map(|p| ("LAZARUS_PG_PASSWORD", p)));
        let out = bench.output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let said = String::from_utf8(out.stderr).unwrap();
        let expected = if password.is_some() { "password authentication failed" } else { "LAZARUS_PG_PASSWORD" };
        assert!(said.contains(expected) && !said.contains(wrong), "{said}");
    }

    let mut bench = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"));
    bench.args(["postgres", "--to", &format!("127.0.0.1:{}", postgres.port), "--user", USER]);
    bench.args(["--database", "postgres", "--history"]).arg(&history);
    let out = bench.env("LAZARUS_PG_PASSWORD", OsStr::from_bytes(b"not-utf8-9f2\xff")).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("password authentication failed") && !said.contains("not-utf8-9f2"), "{said}");
}

/// Сервер принял соединение и молчит: таблицы так и не заведены, сверять нечего.
#[test]
fn a_signal_while_the_tables_are_being_made_ends_the_run() {
    for name in ["-TERM", "-INT"] {
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let bench = load_at(&format!("pg-opening{name}"), silent.local_addr().unwrap().port(), &[]);
        let _held = silent.accept().unwrap();
        let (summary, history) = stopped_at_once(name, bench);
        assert_eq!((&summary["clients"], &summary["unread"]), (&json!([]), &json!(2)), "{summary}");
        assert_eq!(summary["rps"], json!(0.0), "{summary}");
        assert!(records(&history).is_empty());
    }
}

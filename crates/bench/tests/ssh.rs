//! `lazarus-bench ssh` против настоящих sshd и vim: чистый прогон, убитый и замерший сервер, откат памяти. Времена
//! настоящие: ждём чужие процессы.

mod common;

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::{Bench, check, closed, english, free_port, red, signal, stopped_at_once, within};
use lazarus_bench::check::FailuresFile;
use lazarus_bench::history::{Op, Outcome, Record, parse};
use serde_json::Value;

/// Свой sshd на 127.0.0.1 с одним ключом; убивается вместе с сессиями при выходе из теста.
struct Sshd {
    child: Child,
    to: String,
    user: String,
    key: PathBuf,
    log: PathBuf,
}

fn keygen(file: &Path) {
    let done = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(file).status();
    assert!(done.unwrap_or_else(|e| panic!("тесту нужна программа ssh-keygen: {e}")).success());
}

/// `pid` и все его потомки.
fn family(pid: u32) -> Vec<u32> {
    let parent = |p: u32| {
        let stat = std::fs::read_to_string(format!("/proc/{p}/stat")).ok()?;
        stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse::<u32>().ok()
    };
    let all: Vec<(u32, u32)> = std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter_map(|p| Some((p, parent(p)?)))
        .collect();
    let mut family = vec![pid];
    let mut at = 0;
    while at < family.len() {
        let parent = family[at];
        family.extend(all.iter().filter(|(_, of)| *of == parent).map(|(p, _)| *p));
        at += 1;
    }
    family
}

impl Sshd {
    /// `force` — сценарий вместо каждой команды клиента: так тест подменяет то, что отвечает машина.
    fn start(name: &str, force: Option<&str>) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("sshd-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (host, key, port) = (dir.join("host"), dir.join("client"), free_port() + 1000);
        keygen(&host);
        keygen(&key);
        let vim = Command::new("vim").arg("--version").stdout(Stdio::null()).status();
        assert!(vim.unwrap_or_else(|e| panic!("тесту нужна программа vim: {e}")).success());
        let mut config = format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}.pub\nPidFile none\n\
             StrictModes no\nUsePAM no\nPasswordAuthentication no\nPermitRootLogin prohibit-password\n",
            host.display(),
            key.display()
        );
        if let Some(script) = force {
            std::fs::write(dir.join("force.sh"), script).unwrap();
            config += &format!("ForceCommand sh {}\n", dir.join("force.sh").display());
        }
        std::fs::write(dir.join("config"), config).unwrap();
        let user = Command::new("id").arg("-un").output().unwrap().stdout;
        let user = String::from_utf8(user).unwrap().trim().to_owned();
        if user == "root" {
            // Без него sshd под root не стартует, а служба, которая его создаёт, тут не запущена.
            std::fs::create_dir_all("/run/sshd").unwrap();
        }
        let log = dir.join("log");
        let child = Command::new("/usr/sbin/sshd")
            .args(["-D", "-e", "-f"])
            .arg(dir.join("config"))
            .stderr(Stdio::from(std::fs::File::create(&log).unwrap()))
            .spawn()
            .unwrap_or_else(|e| panic!("тесту нужна программа /usr/sbin/sshd: {e}"));
        let mut sshd = Self { child, to: format!("127.0.0.1:{port}"), user, key, log };
        within("sshd слушает", || {
            assert!(sshd.child.try_wait().unwrap().is_none(), "sshd вышел сразу, журнал в {}", dir.display());
            std::net::TcpStream::connect(&sshd.to).is_ok()
        });
        sshd
    }

    fn signal(&self, name: &str) {
        for pid in family(self.child.id()) {
            signal(name, pid);
        }
    }

    /// Сколько входов sshd принял с начала журнала.
    fn logins(&self) -> usize {
        std::fs::read_to_string(&self.log).unwrap().matches("Accepted publickey").count()
    }

    fn load(&self, name: &str, flags: &[&str]) -> Bench {
        let key = self.key.to_str().unwrap();
        Bench::start(name, &["ssh", "--to", &self.to, "--user", &self.user, "--key", key], flags, &[])
    }
}

impl Drop for Sshd {
    fn drop(&mut self) {
        self.signal("-KILL");
        let _ = self.child.wait();
    }
}

fn records(history: &Path) -> Vec<Record> {
    parse(&std::fs::read_to_string(history).unwrap()).unwrap()
}

/// Ждёт, пока в истории станет больше `history_lines` строк.
fn started(bench: &Bench, history_lines: usize) {
    within("нагрузка пошла", || bench.lines() > history_lines);
}

fn groups(summary: &Value) -> Vec<&str> {
    summary["clients"].as_array().unwrap().iter().map(|c| c["group"].as_str().unwrap()).collect()
}

#[test]
fn clean_run_is_green() {
    let sshd = Sshd::start("clean", None);
    // На перегруженной машине sshd изредка закрывает соединение до входа и сам об этом молчит (видели один раз на сотни
    // прогонов, причину не нашли). Это не дефект нагрузки: прогон повторяем, но только если sshd недосчитался входов.
    let mut again = 2;
    let (summary, history) = loop {
        let before = sshd.logins();
        let run = sshd.load("ssh-clean", &["--seconds", "3", "--pause-ms", "100"]).summary();
        if again == 0 || closed(&run.0) == 0 || sshd.logins() - before == 3 {
            break run;
        }
        again -= 1;
    };
    assert_eq!(groups(&summary), ["plain", "plain", "no-keepalive"]);
    assert_eq!((closed(&summary), &summary["unread"]), (0, &Value::from(0)), "{summary}");
    assert_eq!(summary["same"], true, "{summary}");
    assert!(summary["clients"].as_array().unwrap().iter().all(|c| c["changed"].is_null()), "{summary}");
    let mut records = records(&history);
    let words: Vec<&String> = records
        .iter()
        .filter_map(|r| match &r.op {
            Op::Append(word) if r.outcome == Outcome::Ok => Some(word),
            _ => None,
        })
        .collect();
    // Сколько слов vim успеет за три секунды, решает загрузка машины; два — уже проверка порядка и потери.
    assert!(words.len() > 1, "{summary}");
    let Some(Op::List(file)) = records.last().map(|r| &r.op) else {
        panic!("последним читается файл vim")
    };
    assert!(words.iter().all(|w| file.contains(w)), "{words:?} {file:?}");
    for client in [1, 3] {
        let writes = records.iter().filter(|r| r.client == client && matches!(r.op, Op::Write(_)));
        assert!(writes.filter(|r| r.outcome == Outcome::Ok).count() > 5, "{summary}");
    }
    let (out, report) = check(&history);
    assert!(out.status.success(), "{report}");
    // Сессию без keepalive конец прогона застаёт и посреди шага, последнего чтения тогда нет: обещаний ей не даём.
    records.retain(|r| r.client != 3);
    let promised = lazarus_bench::check::check(&records, FailuresFile::default().failures()).unwrap();
    assert_eq!(promised.unverified, 0, "{promised:?}");
}

#[test]
fn killed_server_closes_every_session_with_the_time() {
    let sshd = Sshd::start("killed", None);
    let bench = sshd.load("ssh-killed", &["--pause-ms", "100"]);
    started(&bench, 30);
    let killed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as i64;
    sshd.signal("-KILL");
    // Все сессии оборваны — команда кончает сама.
    let (summary, history) = bench.summary();
    // Оборванная сессия видна в `closed`, а не в `unread`.
    assert_eq!((closed(&summary), &summary["unread"]), (3, &Value::from(0)), "{summary}");
    for client in summary["clients"].as_array().unwrap() {
        let at = client["closed"]["at_us"].as_i64().unwrap();
        // Секунда — расхождение системных часов с монотонными.
        assert!((killed - 1_000_000..killed + 10_000_000).contains(&at), "{summary}");
        let why = client["closed"]["why"].as_str().unwrap();
        assert!(why.starts_with("ssh exited") && !why.contains("127.0.0.1"), "{why}");
    }
    assert_eq!(records(&history).iter().filter(|r| matches!(r.op, Op::Closed(_))).count(), 3);
    assert!(check(&history).0.status.success());
}

#[test]
fn server_frozen_for_fifteen_seconds_keeps_the_keepalive_sessions() {
    let sshd = Sshd::start("frozen", None);
    let bench = sshd.load("ssh-frozen", &["--pause-ms", "200"]);
    started(&bench, 20);
    let commands: Vec<String> = family(bench.child.id())
        .iter()
        .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/cmdline")).ok())
        .collect();
    let options = |name| {
        let mut values: Vec<&str> =
            commands.iter().filter_map(|c| c.split('\0').find(|a| a.starts_with(name))).collect();
        values.sort_unstable();
        values
    };
    let intervals = options("ServerAliveInterval=");
    assert_eq!(options("ConnectTimeout="), ["ConnectTimeout=60"; 3]);
    assert_eq!(intervals, ["ServerAliveInterval=0", "ServerAliveInterval=1", "ServerAliveInterval=1"]);
    sshd.signal("-STOP");
    sleep(Duration::from_secs(15));
    sshd.signal("-CONT");
    let before = bench.lines();
    within("сессии снова шагают", || bench.lines() > before + 20);
    signal("-INT", bench.child.id());
    let (summary, history) = bench.summary();
    let clients = summary["clients"].as_array().unwrap();
    for client in &clients[..2] {
        assert!(client["closed"].is_null(), "{summary}");
        assert!(client["longest_us"].as_i64().unwrap() >= 14_000_000, "{summary}");
    }
    assert_eq!(summary["same"], true, "{summary}");
    assert!(check(&history).0.status.success());
}

/// Оболочка на четвёртой команде забывает последнюю запись, из сохранённого файла vim пропадает строка.
const ROLLBACK: &str = r#"case $SSH_ORIGINAL_COMMAND in
"exec sh") n=0; while IFS= read -r line; do n=$((n+1)); [ $n = 4 ] && v=1; eval "$line"; done ;;
cat*) eval "$SSH_ORIGINAL_COMMAND" | sed 2d ;;
*) eval "$SSH_ORIGINAL_COMMAND" ;;
esac
"#;

#[test]
fn rolled_back_memory_of_a_live_session_is_found() {
    let sshd = Sshd::start("rollback", Some(ROLLBACK));
    let (summary, history) = sshd.load("ssh-rollback", &["--seconds", "2", "--pause-ms", "100"]).summary();
    assert_eq!(closed(&summary), 0, "{summary}");
    let report = red(&history);
    let violations = report["violations"].as_array().unwrap();
    for (key, value) in [(":1:v", "2"), (":2:vim", "w2."), (":3:v", "2")] {
        let found = |v: &Value| v["key"].as_str().unwrap().ends_with(key) && v["value"] == value;
        assert!(violations.iter().any(found), "{key}: {report}");
    }
}

/// Две нагрузки на замершем сервере получают SIGTERM: одну молчание застаёт в паузе (ждёт последний обмен), другую —
/// посреди шага (ждёт начатый).
fn stopped_while_frozen(sshd: &Sshd, name: &str, verify_s: &str) -> [Bench; 2] {
    let loads = ["600000", "100"].map(|pause| {
        let bench = sshd.load(&format!("{name}-{pause}"), &["--verify-s", verify_s, "--pause-ms", pause]);
        started(&bench, 4);
        bench
    });
    sshd.signal("-STOP");
    sleep(Duration::from_millis(500));
    for bench in &loads {
        signal("-TERM", bench.child.id());
    }
    loads
}

#[test]
fn a_silent_session_is_unread_and_not_closed() {
    let sshd = Sshd::start("silent", None);
    let loads = stopped_while_frozen(&sshd, "ssh-silent", "1");
    for bench in loads {
        let (summary, _) = bench.summary();
        // Оболочка и vim; сессии без keepalive ничего не обещали.
        assert_eq!((closed(&summary), &summary["unread"]), (0, &Value::from(2)), "{summary}");
    }
}

#[test]
fn a_session_that_answers_seven_seconds_after_the_stop_is_checked() {
    let sshd = Sshd::start("late", None);
    let loads = stopped_while_frozen(&sshd, "ssh-late", "30");
    sleep(Duration::from_secs(7));
    sshd.signal("-CONT");
    for bench in loads {
        let (summary, history) = bench.summary();
        assert_eq!((closed(&summary), &summary["unread"]), (0, &Value::from(0)), "{summary}");
        assert!(check(&history).0.status.success());
    }
}

/// Оболочка после второй команды не отвечает вовсе, `vim` цел.
const SHELL_GOES_SILENT: &str = r#"case $SSH_ORIGINAL_COMMAND in
"exec sh") n=0; while IFS= read -r line; do n=$((n+1)); [ $n -gt 2 ] || eval "$line"; done ;;
*) eval "$SSH_ORIGINAL_COMMAND" ;;
esac
"#;

#[test]
fn a_session_silent_for_good_is_given_verify_s_and_no_more() {
    let sshd = Sshd::start("mute", Some(SHELL_GOES_SILENT));
    let flags = ["--verify-s", "8", "--pause-ms", "100", "--no-keepalive", "0"];
    let bench = sshd.load("ssh-mute", &flags);
    // Два шага оболочки — четыре строки; дальше растут только дописывания vim.
    started(&bench, 10);
    let stopped = Instant::now();
    signal("-TERM", bench.child.id());
    let (summary, _) = bench.summary();
    let waited = stopped.elapsed();
    assert_eq!((closed(&summary), &summary["unread"]), (0, &Value::from(1)), "{summary}");
    // Сверху запас на выход процессов и чтение файла vim на занятой машине.
    assert!((Duration::from_secs(8)..Duration::from_secs(14)).contains(&waited), "{waited:?}");
}

/// Сохранённый файл vim прочитать нельзя.
const UNREADABLE: &str = r#"case $SSH_ORIGINAL_COMMAND in
cat*) rm -f "${SSH_ORIGINAL_COMMAND##* }"; exit 1 ;;
*) eval "$SSH_ORIGINAL_COMMAND" ;;
esac
"#;

#[test]
fn a_vim_file_nobody_could_read_is_unread() {
    let sshd = Sshd::start("unreadable", Some(UNREADABLE));
    let flags = ["--seconds", "1", "--verify-s", "1", "--pause-ms", "100"];
    let (summary, _) = sshd.load("ssh-unreadable", &flags).summary();
    assert_eq!((closed(&summary), &summary["unread"]), (0, &Value::from(1)), "{summary}");
}

/// Оболочка выходит на последнем чтении (вторая команда без записи), `vim` — с ошибкой после `:wq`: оба обрыва видны
/// только после конца прогона.
const DIES_AT_THE_END: &str = r#"case $SSH_ORIGINAL_COMMAND in
"exec sh") n=0; while IFS= read -r line; do
    case $line in 'o=$v; read'*) n=$((n+1)); [ $n = 2 ] && exit 3 ;; esac
    eval "$line"
  done ;;
*vim*) sh -c "$SSH_ORIGINAL_COMMAND"; rm -f "${SSH_ORIGINAL_COMMAND##* }"; exit 7 ;;
*) eval "$SSH_ORIGINAL_COMMAND" ;;
esac
"#;

#[test]
fn a_session_found_broken_after_the_stop_is_closed() {
    let sshd = Sshd::start("at-the-end", Some(DIES_AT_THE_END));
    let (summary, history) = sshd.load("ssh-at-the-end", &["--seconds", "1", "--pause-ms", "600000"]).summary();
    assert_eq!((closed(&summary), &summary["unread"]), (3, &Value::from(0)), "{summary}");
    for (client, status) in summary["clients"].as_array().unwrap().iter().zip([3, 7, 3]) {
        let why = client["closed"]["why"].as_str().unwrap();
        assert!(why.contains(&format!("exit status: {status}")), "{summary}");
    }
    assert_eq!(records(&history).iter().filter(|r| matches!(r.op, Op::Closed(_))).count(), 3);
}

/// Оболочка на команде, подходящей под `when`, отвечает не своим PID.
fn other_pid(when: &str) -> String {
    format!(
        r#"case $SSH_ORIGINAL_COMMAND in
"exec sh") n=0; while IFS= read -r line; do
    n=$((n+1))
    {when} && line=$(printf '%s' "$line" | sed 's/\$\$/1/')
    eval "$line"
  done ;;
*) eval "$SSH_ORIGINAL_COMMAND" ;;
esac
"#
    )
}

#[test]
fn another_shell_in_a_live_session_is_not_the_same() {
    // Обе оболочки, и только они: PID подменён в одном ответе, следующий — снова прежний, то есть тоже другой.
    let changed = |summary: &Value, history: &Path| {
        let records = records(history);
        for client in summary["clients"].as_array().unwrap() {
            if client["client"] == 2 {
                assert!(client["changed"].is_null() && client["opened_us"].is_null(), "{summary}");
                continue;
            }
            assert_eq!(client["changed"]["why"], "another PID", "{summary}");
            let at = client["changed"]["at_us"].as_i64().unwrap();
            let mine = records.iter().filter(|r| r.client == client["client"]);
            let times: Vec<i64> = mine.filter_map(|r| r.return_us).collect();
            assert!((times[0]..=times[times.len() - 1] + 1_000_000).contains(&at), "{summary}");
            // Ответ при открытии — раньше первой операции: сессии начинают шагать, когда открыты все.
            let first = records.iter().find(|r| r.client == client["client"]).unwrap().call_us;
            assert!(client["opened_us"].as_i64().is_some_and(|t| (0..=first).contains(&t)), "{summary}");
        }
    };
    // Четвёртая команда — посреди прогона.
    let midway = Sshd::start("other-pid", Some(&other_pid("[ $n = 4 ]")));
    let (summary, history) = midway.load("ssh-other-pid", &["--seconds", "2", "--pause-ms", "100"]).summary();
    assert_eq!((closed(&summary), &summary["same"]), (0, &Value::from(false)), "{summary}");
    changed(&summary, &history);
    // Первый ответ с чужим PID — на третьем шаге, а не позже, когда вернулся прежний.
    let third = records(&history).iter().filter(|r| r.client == 1).filter_map(|r| r.return_us).nth(5).unwrap();
    let at = summary["clients"][0]["changed"]["at_us"].as_i64().unwrap();
    assert!((third..third + 90_000).contains(&at), "{third} {summary}");
    // Вторая без записи — последнее чтение.
    let last = r#"case $line in 'o=$v; read'*) [ $n -gt 1 ] ;; *) false ;; esac"#;
    let at_the_end = Sshd::start("other-pid-last", Some(&other_pid(last)));
    let (summary, history) = at_the_end.load("ssh-other-pid-last", &["--seconds", "1", "--pause-ms", "100"]).summary();
    assert_eq!((closed(&summary), &summary["same"]), (0, &Value::from(false)), "{summary}");
    // Сессию без keepalive конец прогона может застать посреди шага, последнего чтения тогда нет.
    let mut promised = summary.clone();
    promised["clients"].as_array_mut().unwrap().truncate(2);
    changed(&promised, &history);
}

#[test]
fn vim_that_does_not_open_is_named_by_what_it_said() {
    let script = r#"case $SSH_ORIGINAL_COMMAND in
*vim*) echo 'sh: 1: exec: vim: not found'; exit 127 ;;
*) eval "$SSH_ORIGINAL_COMMAND" ;;
esac
"#;
    let sshd = Sshd::start("no-vim", Some(script));
    let (summary, _) = sshd.load("ssh-no-vim", &["--seconds", "1", "--pause-ms", "100"]).summary();
    assert_eq!(closed(&summary), 1, "{summary}");
    let why = summary["clients"][1]["closed"]["why"].as_str().unwrap();
    assert!(why.ends_with("on screen: sh: 1: exec: vim: not found"), "{why}");
}

#[test]
fn refused_key_is_an_error_without_addresses() {
    let sshd = Sshd::start("refused", None);
    let other = sshd.key.with_file_name("other");
    keygen(&other);
    let history = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ssh-refused-{}", std::process::id()));
    let out = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"))
        .args(["ssh", "--to", &sshd.to, "--user", &sshd.user, "--key"])
        .arg(other)
        .arg("--history")
        .arg(&history)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let said = String::from_utf8(out.stderr).unwrap() + &std::fs::read_to_string(history).unwrap();
    assert!(said.contains("Permission denied") && !said.contains("127.0.0.1"), "{said}");
    english("отказ в ключе", &said);
    assert!(!said.contains("on screen"), "экрана не было: {said}");
}

/// `lazarus-bench ssh` с толчком после секунды тишины: сводка, история и всё сказанное в stderr.
fn nudged(sshd: &Sshd, name: &str, flags: &[&str]) -> (Value, Vec<Record>, String) {
    let history = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}.jsonl", std::process::id()));
    let out = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"))
        .args(["ssh", "--to", &sshd.to, "--user", &sshd.user, "--nudge-s", "1", "--key"])
        .arg(&sshd.key)
        .arg("--history")
        .arg(&history)
        .args(flags)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    english("stdout", &String::from_utf8_lossy(&out.stdout));
    english("stderr", &String::from_utf8_lossy(&out.stderr));
    english("история", &std::fs::read_to_string(&history).unwrap());
    let summary = serde_json::from_slice(&out.stdout).unwrap();
    (summary, records(&history), String::from_utf8(out.stderr).unwrap())
}

/// Заглушка vim: молчит, пока не получит событие фокуса, — и при открытии, и после каждого принятого слова. На занятой
/// машине толчков успевает прийти несколько: лишние она пропускает, как и сам vim.
const SILENT_UNTIL_FOCUS: &str = r#"case $SSH_ORIGINAL_COMMAND in
*vim*) file=${SSH_ORIGINAL_COMMAND##* }; : >"$file"; stty raw -echo
  esc=$(printf '\033')
  focus() { [ "$(head -c 3)" = "$esc[I" ] || exit 9; }
  key() { while c=$(head -c 1); [ "$c" = "$esc" ] && [ "$(head -c 1)" = '[' ]; do head -c 1 >/dev/null; done; }
  focus; printf '~'; key; focus; printf INSERT
  word=
  while key; do
    case $c in
      .) echo "$word." >>"$file"; focus; printf %s "$word."; word= ;;
      "$(printf '\r')") ;;
      "$esc") head -c 3 >/dev/null; exit 0 ;;
      *) word=$word$c ;;
    esac
  done ;;
*) eval "$SSH_ORIGINAL_COMMAND" ;;
esac
"#;

/// Слова, записанные клиенту `vim`, все с ответом, и они же — весь прочитанный в конце файл.
fn assert_file_is_the_typed_words(summary: &Value, records: &[Record], said: &str) {
    assert_eq!((closed(summary), &summary["unread"]), (0, &Value::from(0)), "{summary} {said}");
    let mut words = Vec::new();
    for record in records {
        if let Op::Append(word) = &record.op {
            assert_eq!(record.outcome, Outcome::Ok, "{summary} {said}");
            words.push(word.clone());
        }
    }
    assert!(!words.is_empty(), "{summary} {said}");
    let Some(Op::List(file)) = records.last().map(|r| &r.op) else {
        panic!("последним читается файл vim: {summary} {said}")
    };
    assert_eq!(file, &words);
}

#[test]
fn a_vim_silent_until_a_focus_event_is_nudged_when_it_opens_and_on_a_step() {
    let sshd = Sshd::start("asleep", Some(SILENT_UNTIL_FOCUS));
    let (summary, records, said) = nudged(&sshd, "ssh-asleep", &["--seconds", "3", "--pause-ms", "100"]);
    assert_file_is_the_typed_words(&summary, &records, &said);
    assert!(said.contains("client 2: vim silent for 1 s, focus event sent"), "{said}");
}

/// Настоящий `vim`, занятый 2,5 с на каждом слове: толчки приходят ему посреди вставки.
const SLOW_VIM: &str = r#"case $SSH_ORIGINAL_COMMAND in
*vim*) rc=$(mktemp)
  echo 'autocmd InsertCharPre * if v:char == "." | sleep 2500m | endif' >"$rc"
  eval "$(printf %s "$SSH_ORIGINAL_COMMAND" | sed "s/exec vim/vim/") -S $rc"; code=$?; rm -f "$rc"; exit $code ;;
*) eval "$SSH_ORIGINAL_COMMAND" ;;
esac
"#;

#[test]
fn focus_events_leave_nothing_in_the_file_of_a_real_vim() {
    let sshd = Sshd::start("slow-vim", Some(SLOW_VIM));
    let (summary, records, said) = nudged(&sshd, "ssh-slow-vim", &["--seconds", "4", "--pause-ms", "100"]);
    assert_file_is_the_typed_words(&summary, &records, &said);
    assert!(said.matches("focus event sent").count() >= 2, "{said}");
}

/// `vim` выбрасывает всё, что набирают на третьей строке: третьего слова он не получил.
const VIM_LOSES_A_WORD: &str = r#"case $SSH_ORIGINAL_COMMAND in
*vim*) rc=$(mktemp)
  echo 'autocmd InsertCharPre * if line(".") == 3 | let v:char = "" | endif' >"$rc"
  eval "$(printf %s "$SSH_ORIGINAL_COMMAND" | sed "s/exec vim/vim/") -S $rc"; code=$?; rm -f "$rc"; exit $code ;;
*) eval "$SSH_ORIGINAL_COMMAND" ;;
esac
"#;

#[test]
fn a_word_vim_never_got_stays_unanswered_after_the_nudges() {
    let sshd = Sshd::start("lost-word", Some(VIM_LOSES_A_WORD));
    let flags = ["--seconds", "1", "--verify-s", "4", "--pause-ms", "100"];
    let (summary, records, said) = nudged(&sshd, "ssh-lost-word", &flags);
    assert_eq!((closed(&summary), &summary["unread"]), (0, &Value::from(1)), "{summary} {said}");
    let last = records.iter().rfind(|r| r.client == 2).unwrap();
    assert!(matches!(&last.op, Op::Append(w) if w == "w3.") && last.outcome == Outcome::Unknown, "{last:?}");
    assert!(said.matches("focus event sent").count() >= 3, "{said}");
}

#[test]
fn a_signal_while_a_session_opens_ends_the_run_and_its_ssh() {
    for name in ["-TERM", "-INT"] {
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = silent.local_addr().unwrap().to_string();
        let args = ["ssh", "--to", &to, "--user", "nobody", "--key", "/dev/null"];
        let bench = Bench::start(&format!("ssh-opening{name}"), &args, &[], &[]);
        let _held = silent.accept().unwrap();
        let children = family(bench.child.id()).split_off(1);
        assert_eq!(children.len(), 1, "открывается одна сессия");
        let (summary, history) = stopped_at_once(name, bench);
        assert_eq!((&summary["clients"], &summary["unread"]), (&Value::Array(vec![]), &Value::from(0)), "{summary}");
        assert!(records(&history).is_empty());
        // Убитый, но ещё не прибранный новым родителем процесс — тоже кончившийся.
        let running = |pid| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
            stat.is_ok_and(|s| !s.rsplit_once(')').unwrap().1.trim_start().starts_with('Z'))
        };
        within("ssh кончил", || !running(children[0]));
    }
}

/// Оболочка открылась, `vim` — нет: подключённые кончают как обычно, неоткрытых в сводке нет.
#[test]
fn a_signal_while_the_second_session_opens_keeps_the_first() {
    let sshd = Sshd::start(
        "half-open",
        Some("case $SSH_ORIGINAL_COMMAND in\n*vim*) sleep 600 ;;\n*) eval \"$SSH_ORIGINAL_COMMAND\" ;;\nesac\n"),
    );
    let bench = sshd.load("ssh-half-open", &[]);
    within("vim открывается", || {
        family(sshd.child.id())
            .iter()
            .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/cmdline")).ok())
            .any(|c| c.starts_with("sleep\x00600"))
    });
    let (summary, history) = stopped_at_once("-TERM", bench);
    assert_eq!(groups(&summary), ["plain"], "{summary}");
    assert_eq!((closed(&summary), &summary["unread"], &summary["same"]), (0, &Value::from(0), &Value::from(true)));
    assert!(check(&history).0.status.success());
}

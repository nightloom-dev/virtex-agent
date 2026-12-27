//! Общее для тестов против настоящих серверов: запуск `lazarus-bench`, ожидание чужого процесса, проверка истории.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::Value;

mod english;
pub use english::english;

/// Срок — чтобы тест не висел вечно; на занятой машине чужой процесс и полминуты бывает медленным.
pub fn within(what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < end, "не дождались: {what}");
        sleep(Duration::from_millis(10));
    }
}

/// Свой порт на каждый вызов, вне диапазона, из которого порты раздаёт ядро. Взять порт у ядра и закрыть слушателя мало:
/// процесс, который в этот миг порождает соседний тест, держит копию слушателя до exec, и порт ещё отвечает.
pub fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    u16::try_from(10_000 + std::process::id() * 16 % 20_000).unwrap() + NEXT.fetch_add(1, Ordering::Relaxed)
}

pub fn signal(name: &str, pid: u32) {
    Command::new("kill").args([name, &pid.to_string()]).status().unwrap();
}

/// `lazarus-bench`; убивается при выходе из теста: упавший тест не должен оставить его держать вывод.
pub struct Bench {
    pub child: Child,
    history: PathBuf,
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Bench {
    /// `load` — нагрузка и куда она ходит; `--history` добавляется здесь.
    pub fn start(name: &str, load: &[&str], flags: &[&str], env: &[(&str, &str)]) -> Self {
        let history = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&history);
        let child = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"))
            .args(load)
            .arg("--history")
            .arg(&history)
            .args(flags)
            .envs(env.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self { child, history }
    }

    pub fn lines(&self) -> usize {
        std::fs::read_to_string(&self.history).map_or(0, |h| h.lines().count())
    }

    pub fn summary(mut self) -> (Value, PathBuf) {
        within("lazarus-bench кончил", || self.child.try_wait().unwrap().is_some());
        let status = self.child.wait().unwrap();
        let mut stdout = Vec::new();
        self.child.stdout.take().unwrap().read_to_end(&mut stdout).unwrap();
        let mut said = String::new();
        self.child.stderr.take().unwrap().read_to_string(&mut said).unwrap();
        assert!(status.success(), "{status}: {said}");
        english("stderr", &said);
        english("stdout", &String::from_utf8_lossy(&stdout));
        english("история", &std::fs::read_to_string(&self.history).unwrap());
        (serde_json::from_slice(&stdout).unwrap(), self.history.clone())
    }
}

pub fn check(history: &Path) -> (Output, Value) {
    check_with(history, &[])
}

pub fn check_with(history: &Path, flags: &[&str]) -> (Output, Value) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"));
    let out = command.arg("check").arg(history).args(flags).output().unwrap();
    let report = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    english("stdout check", &String::from_utf8_lossy(&out.stdout));
    english("stderr check", &String::from_utf8_lossy(&out.stderr));
    (out, report)
}

/// Отчёт `check` по истории с нарушениями.
pub fn red(history: &Path) -> Value {
    let (out, report) = check(history);
    assert_eq!(out.status.code(), Some(1), "{report}");
    report
}

pub fn closed(summary: &Value) -> usize {
    summary["clients"].as_array().unwrap().iter().filter(|c| !c["closed"].is_null()).count()
}

/// Сигнал — и сводка с кодом 0 за секунды, а не за срок открытия.
pub fn stopped_at_once(signal_name: &str, bench: Bench) -> (Value, PathBuf) {
    let sent = Instant::now();
    signal(signal_name, bench.child.id());
    let done = bench.summary();
    assert!(sent.elapsed() < Duration::from_secs(5), "{:?}", sent.elapsed());
    done
}

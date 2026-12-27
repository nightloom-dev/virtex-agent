//! A-47 там, куда не доходят тесты нагрузок и отчётов: `--help` и отказы каждой команды.

use std::path::Path;
use std::process::Command;

#[path = "common/english.rs"]
mod english;
use english::english;

/// Запуск с отказом или справкой: код выхода, stdout и stderr по-английски.
fn run(args: &[&str], code: i32) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lazarus-bench"));
    let out = command.args(args).env_remove("LAZARUS_PG_PASSWORD").output().unwrap();
    let said = String::from_utf8(out.stdout).unwrap() + &String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(code), "{args:?}: {said}");
    english(&args.join(" "), &said);
    said
}

#[test]
fn help_of_every_command_is_english() {
    run(&["--help"], 0);
    run(&["help"], 0);
    for command in ["redis", "postgres", "ssh", "check", "report", "soak", "curve"] {
        run(&[command, "--help"], 0);
        run(&[command, "-h"], 0);
        // Без обязательных аргументов.
        run(&[command], 2);
    }
}

#[test]
fn refusals_of_every_command_are_english() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("english-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = |name: &str, text: &str| {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let (dir, none) = (dir.to_str().unwrap(), "/nonexistent/lazarus-bench");
    let history = file("history.jsonl", "");
    // Порт 1 никто не слушает.
    let to = "127.0.0.1:1";
    let said = |args: &[&str], why: &str| {
        let said = run(args, 2);
        assert!(said.contains(why), "нет «{why}» в {said}");
    };

    said(&["redis", "--to", to, "--history", &history], "could not connect");
    said(&["redis", "--to", to, "--history", none], "cannot create the history file");
    said(&["postgres", "--to", to, "--user", "u", "--database", "d", "--history", &history], "environment variable");
    said(&["ssh", "--to", "no-port", "--user", "u", "--key", none, "--history", &history], "expected HOST:PORT");

    said(&["check", none], "cannot read");
    said(&["check", &history, "--failures", &file("failures.json", "{}")], "failures file");
    let op = r#"{"client":1,"conn":1,"op":"write","value":"1","key":"k","call_us":2,"return_us":3,"outcome":"ok"}"#;
    let early = op.replace(r#""return_us":3"#, r#""return_us":1"#);
    let open = op.replace(r#""return_us":3"#, r#""return_us":null"#);
    let mixed = op.replace(r#""op":"write""#, r#""op":"append""#);
    let total = op.replace(r#""op":"write","value":"1""#, r#""op":"total","value":1"#);
    for (text, why) in [
        ("not json".to_owned(), "history: line 1"),
        (early, "response before the call"),
        (open, "without a response time"),
        (format!("{op}\n{op}"), "written twice"),
        (format!("{op}\n{mixed}"), "different kinds of operations"),
        (total, "initial value of the sum"),
    ] {
        said(&["check", &file("bad.jsonl", &text)], why);
    }

    for command in ["report", "soak", "curve"] {
        said(&[command, none, "--out", &history], "cannot read folder");
        said(&[command, dir, "--out", &history], "no file meta.json");
    }
}

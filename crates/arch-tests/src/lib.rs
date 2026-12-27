//! Архитектурные границы — check: test:crates/arch-tests/src/lib.rs в INVARIANTS.md.
//! Граф — прямые зависимости каждого крейта воркспейса из `cargo tree`, все таргеты; dev-зависимости — отдельным графом.
//! Модуль = крейт воркспейса, кроме `contracts` и `arch-tests`. Новое правило = ADR + строка в INVARIANTS.md.

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::process::Command;

    const CONTRACTS: &str = "contracts";
    const SELF: &str = "arch-tests";
    /// Подделка virtax: только в [dev-dependencies] этих модулей (ADR-0015).
    const FAKE: &str = "lazarus-fake-virtax";
    const FAKE_USERS: [&str; 2] = ["lazarus-ctrl", "lazarus-host"];
    /// Кто говорит с virtax и кто — с его Control API (ADR-0025).
    const VIRTAX_USERS: [&str; 3] = ["lazarus-ctrl", "lazarus-host", FAKE];
    const CONTROL_API: &str = "virtax-control-api";
    const CONTROL_API_USERS: [&str; 2] = ["lazarus-ctrl", FAKE];

    const BUILT: &str = "normal,build";
    const DEV: &str = "dev";

    type Graph = BTreeMap<String, BTreeSet<String>>;

    /// Крейт воркспейса -> его прямые зависимости этих видов.
    fn graph(edges: &str) -> Graph {
        // Путь — при запуске, а не env!: с общим target тест, собранный в другой копии репозитория, проверял бы её граф.
        let here = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR: запускать через cargo test");
        let manifest = format!("{here}/../../Cargo.toml");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .args(["tree", "--workspace", "--manifest-path", &manifest, "--depth", "1", "--prefix", "depth"])
            // Без него крейт, уже показанный как чья-то зависимость, идёт корнем без своих зависимостей.
            .arg("--no-dedupe")
            .args(["--edges", edges, "--target", "all", "--format", "{p}"])
            .output()
            .expect("cargo tree");
        assert!(out.status.success(), "cargo tree: {}", String::from_utf8_lossy(&out.stderr));
        let mut g = Graph::new();
        let mut root = String::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            // "0api v0.0.0 (/…/crates/api)" — корень, "1contracts v0.0.0 (…)" — прямая зависимость.
            let name = line.trim_start_matches(|c: char| c.is_ascii_digit());
            let name = name.split_whitespace().next().unwrap_or_default().to_string();
            match line.as_bytes().first() {
                Some(b'0') => {
                    g.entry(name.clone()).or_default();
                    root = name;
                }
                Some(b'1') => {
                    g.get_mut(&root).expect("зависимость до корня").insert(name);
                }
                _ => {}
            }
        }
        assert!(g.contains_key(CONTRACTS), "нет крейта {CONTRACTS} в воркспейсе: {g:?}");
        g
    }

    /// Рёбра «модуль -> модуль» в обход contracts, кроме разрешённых.
    fn module_edges(g: &Graph, allowed: impl Fn(&str, &str) -> bool) -> Vec<String> {
        g.iter()
            .filter(|(m, _)| *m != CONTRACTS && *m != SELF)
            .flat_map(|(m, deps)| deps.iter().map(move |d| (m, d)))
            .filter(|(m, d)| g.contains_key(*d) && *d != CONTRACTS && !allowed(m, d))
            .map(|(m, d)| format!("{m} -> {d}"))
            .collect()
    }

    fn fake_in_tests(module: &str, dep: &str) -> bool {
        dep == FAKE && FAKE_USERS.contains(&module)
    }

    #[test]
    fn modules_depend_on_each_other_only_via_contracts() {
        let bad = module_edges(&graph(BUILT), |_, _| false);
        assert!(bad.is_empty(), "модуль зависит от модуля в обход contracts: {bad:?}");
    }

    #[test]
    fn tests_of_modules_use_only_the_fake() {
        let bad = module_edges(&graph(DEV), fake_in_tests);
        assert!(bad.is_empty(), "dev-зависимость от чужого модуля, можно только ctrl и host от {FAKE}: {bad:?}");
    }

    /// Само правило: разрешено ровно два ребра, остальные видны.
    #[test]
    fn rule_sees_forbidden_edges() {
        let edge = |m: &str, d: &str| -> Graph {
            [
                (m.to_string(), BTreeSet::from([d.to_string(), CONTRACTS.to_string(), "tokio".to_string()])),
                (d.to_string(), BTreeSet::new()),
                (CONTRACTS.to_string(), BTreeSet::new()),
            ]
            .into()
        };
        for m in FAKE_USERS {
            assert!(module_edges(&edge(m, FAKE), fake_in_tests).is_empty());
            assert_eq!(module_edges(&edge(m, FAKE), |_, _| false), [format!("{m} -> {FAKE}")]);
        }
        for (m, d) in [("lazarus-cli", FAKE), ("lazarus-ctrl", "lazarus-host"), (FAKE, "lazarus-ctrl")] {
            assert_eq!(module_edges(&edge(m, d), fake_in_tests), [format!("{m} -> {d}")]);
        }
    }

    /// Рёбра к крейтам virtax от тех, кому они не положены.
    fn virtax_edges(g: &Graph) -> Vec<String> {
        let allowed = |m: &str, d: &str| match d == CONTROL_API {
            true => CONTROL_API_USERS.contains(&m),
            false => VIRTAX_USERS.contains(&m),
        };
        g.iter()
            .flat_map(|(m, deps)| deps.iter().map(move |d| (m, d)))
            .filter(|(m, d)| d.starts_with("virtax") && !allowed(m, d))
            .map(|(m, d)| format!("{m} -> {d}"))
            .collect()
    }

    #[test]
    fn only_ctrl_speaks_to_the_control_api() {
        for edges in [BUILT, DEV] {
            let bad = virtax_edges(&graph(edges));
            assert!(bad.is_empty(), "крейт virtax там, где с virtax не говорят: {bad:?}");
        }
        // Само правило, и то, что граф видит крейты virtax вообще.
        assert!(graph(BUILT)["lazarus-ctrl"].contains(CONTROL_API));
        let edge = |m: &str, d: &str| Graph::from([(m.to_string(), BTreeSet::from([d.to_string()]))]);
        assert!(virtax_edges(&edge("lazarus-host", "virtax")).is_empty());
        for (m, d) in [("lazarus-host", CONTROL_API), ("lazarus-cli", "virtax"), (CONTRACTS, "virtax-cluster-proto")] {
            assert_eq!(virtax_edges(&edge(m, d)), [format!("{m} -> {d}")]);
        }
    }

    /// Файлы под этими путями от корня репозитория: путь и текст без строк-комментариев. Чего нет — ошибка: ищем не там.
    fn sources(paths: &[&str]) -> Vec<(String, String)> {
        let here = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR: запускать через cargo test");
        let mut paths: Vec<PathBuf> = paths.iter().map(|path| format!("{here}/../../{path}").into()).collect();
        let mut files = Vec::new();
        while let Some(path) = paths.pop() {
            let name = path.display().to_string();
            if path.is_dir() {
                let entries = std::fs::read_dir(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
                paths.extend(entries.map(|entry| entry.expect("запись каталога").path()));
            } else {
                let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
                files.push((name, code(&String::from_utf8_lossy(&bytes))));
            }
        }
        files
    }

    fn code(text: &str) -> String {
        let comment = |l: &&str| l.trim_start().starts_with("//") || l.trim_start().starts_with('#');
        text.lines().filter(|l| !comment(l)).collect::<Vec<_>>().join("\n")
    }

    /// Что берут из крейта `virtax`: имена после `virtax::`, в том числе списком. Сам крейт под другим именем — «virtax».
    /// Слово вне `use` и `extern crate` — текст сообщения или комментарий, а не крейт.
    fn taken_from_virtax(code: &str) -> Vec<&str> {
        let part_of_name = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
        let mut taken = Vec::new();
        for (at, word) in code.match_indices("virtax") {
            let after = &code[at + word.len()..];
            // «virtax.cluster.…» — полное имя сообщения, а не крейт.
            if code[..at].ends_with(part_of_name) || after.starts_with(part_of_name) || after.starts_with('.') {
                continue;
            }
            let statement = code[..at].rsplit(';').next().unwrap_or_default();
            let import = statement.split_whitespace().any(|w| w == "use" || w == "extern");
            match after.strip_prefix("::") {
                None if import => taken.push(word),
                None => {}
                Some(list) if list.starts_with('{') => {
                    let list = list[1..].split_once('}').map_or(list, |(inside, _)| inside);
                    taken.extend(list.split(',').map(str::trim).filter(|name| !name.is_empty()));
                }
                Some(path) => taken.push(path.split(|c| !part_of_name(c)).next().unwrap_or_default()),
            }
        }
        taken
    }

    /// `virtax::Client` — это Control API, а с ним говорит только ctrl (ADR-0007): в host можно лишь ошибки.
    #[test]
    fn host_takes_only_errors_from_virtax() {
        let foreign = |code: &str| {
            let names = taken_from_virtax(code).into_iter().filter(|name| !["Error", "Missing"].contains(name));
            names.map(String::from).collect::<Vec<_>>()
        };
        for (file, code) in sources(&["crates/host/src"]) {
            assert_eq!(foreign(&code), [""; 0], "{file}: host берёт из virtax лишнее");
        }
        for text in [
            "use virtax::{Error, Missing};",
            "use virtax_cluster_proto::X;",
            "virtax::Error::from(e)",
            "use x::Y;\nfn f() {\n    warn(\"virtax не отвечает\"); // ждём virtax\n}",
        ] {
            assert_eq!(foreign(text), [""; 0], "{text}");
        }
        for (text, name) in [
            ("use virtax::Client;", "Client"),
            ("use virtax::{Api, Error};", "Api"),
            ("use virtax::{\n    Error,\n    Client,\n};", "Client"),
            ("let c = virtax::Client::new();", "Client"),
            ("use virtax::*;", ""),
            ("use virtax::{self as v};", "self as v"),
            ("use virtax as v;", "virtax"),
            ("use std::fmt;\nextern crate virtax;", "virtax"),
            ("fn f() {}\nuse {\n    virtax as v,\n};", "virtax"),
            ("use {std::{fmt, io}, virtax as v};", "virtax"),
        ] {
            assert_eq!(foreign(text), [name], "{text}");
        }
    }

    /// Вывод не пускают мимо очереди и не открывают после смерти агента (ADR-0004).
    #[test]
    fn output_never_bypasses_the_queue() {
        let open = |code: &str| {
            let words = |l: &&str| ["bypass", "fail_open"].iter().any(|word| l.to_lowercase().contains(word));
            code.lines().filter(words).map(String::from).collect::<Vec<_>>()
        };
        for (file, code) in sources(&["crates/guest", "deploy", "justfile"]) {
            assert_eq!(open(&code), [""; 0], "{file}: вывод идёт мимо очереди");
        }
        let rule = "iptables -A POSTROUTING -j NFQUEUE --queue-num 7 --queue-bypass";
        let text = format!("// {rule}\n  # {rule}\n  {rule}\nflags = NFQA_CFG_F_FAIL_OPEN;");
        assert_eq!(open(&code(&text)).len(), 2);
    }

    #[test]
    fn contracts_are_leaves() {
        for edges in [BUILT, DEV] {
            let g = graph(edges);
            let bad: Vec<&String> = g[CONTRACTS].iter().filter(|d| g.contains_key(*d)).collect();
            assert!(bad.is_empty(), "contracts зависит от крейтов воркспейса: {bad:?}");
        }
    }
}

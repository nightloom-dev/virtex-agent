//! Архитектурные границы — check: test:crates/arch-tests/src/lib.rs в INVARIANTS.md.
//! Граф — прямые зависимости каждого крейта воркспейса из `cargo tree`, все таргеты; dev-зависимости — отдельным графом.
//! Модуль = крейт воркспейса, кроме `contracts` и `arch-tests`. Новое правило = ADR + строка в INVARIANTS.md.

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::process::Command;

    const CONTRACTS: &str = "contracts";
    const SELF: &str = "arch-tests";
    /// Подделка virtax: только в [dev-dependencies] этих модулей (ADR-0015).
    const FAKE: &str = "lazarus-fake-virtax";
    const FAKE_USERS: [&str; 2] = ["lazarus-ctrl", "lazarus-host"];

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

    #[test]
    fn contracts_are_leaves() {
        for edges in [BUILT, DEV] {
            let g = graph(edges);
            let bad: Vec<&String> = g[CONTRACTS].iter().filter(|d| g.contains_key(*d)).collect();
            assert!(bad.is_empty(), "contracts зависит от крейтов воркспейса: {bad:?}");
        }
    }
}

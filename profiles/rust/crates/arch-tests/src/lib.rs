//! Архитектурные границы — check: test:crates/arch-tests/src/lib.rs в INVARIANTS.md.
//! Граф — прямые зависимости (normal, build, dev; все таргеты) каждого крейта воркспейса из `cargo tree`.
//! Модуль = крейт воркспейса, кроме `contracts` и `arch-tests`. Новое правило = ADR + строка в INVARIANTS.md.

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::process::Command;

    const CONTRACTS: &str = "contracts";
    const SELF: &str = "arch-tests";

    /// Крейт воркспейса -> его прямые зависимости.
    fn graph() -> BTreeMap<String, BTreeSet<String>> {
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .args(["tree", "--workspace", "--manifest-path", manifest, "--depth", "1", "--prefix", "depth"])
            .args(["--edges", "normal,build,dev", "--target", "all", "--format", "{p}"])
            .output()
            .expect("cargo tree");
        assert!(out.status.success(), "cargo tree: {}", String::from_utf8_lossy(&out.stderr));
        let mut g: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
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

    #[test]
    fn modules_depend_on_each_other_only_via_contracts() {
        let g = graph();
        let bad: Vec<String> = g
            .iter()
            .filter(|(m, _)| *m != CONTRACTS && *m != SELF)
            .flat_map(|(m, deps)| {
                deps.iter()
                    .filter(|d| g.contains_key(*d) && *d != CONTRACTS)
                    .map(move |d| format!("{m} -> {d}"))
            })
            .collect();
        assert!(bad.is_empty(), "модуль зависит от модуля в обход contracts: {bad:?}");
    }

    #[test]
    fn contracts_are_leaves() {
        let g = graph();
        let bad: Vec<&String> = g[CONTRACTS].iter().filter(|d| g.contains_key(*d)).collect();
        assert!(bad.is_empty(), "contracts зависит от крейтов воркспейса: {bad:?}");
    }
}

# ADR-0002: Базовый тулчейн профиля Rust

- Статус: accepted
- Дата: 2026-12-23
- Автор: шаблон Longhaul Solo (профиль rust)

## Контекст

`scripts/verify` — единственный гейт Done: билд, линт, тесты и архитектура должны проверяться
машиной одинаково у воркера, у ревьюера и перед посадкой.

## Решение

- Cargo workspace, `members = ["crates/*"]`, edition 2024, все крейты `publish = false`.
- `cargo build` — билд; `cargo clippy -- -D warnings` — линт; `cargo test` — unit/integration,
  `cargo test -- --list` даёт счётчик тестов для `verify:test-count`.
- Границы модулей — крейт `crates/arch-tests`: по `cargo tree` проверяет, что крейт модуля зависит от
  других крейтов воркспейса только через `crates/contracts`, а контракты — листья.
- `cargo-deny` (`deny.toml`) — источники, лицензии, yanked и `*` в версиях. Инструмент, не зависимость:
  ставится в Setup script облачного окружения, без него шаг «не прогнан».
- Внешних крейтов нет. Внутренние подключаются как `contracts.workspace = true` и в `deps.allow` не пишутся.
- До ревью, детерминированно: `cargo-machete` — неиспользуемые зависимости (мёртвый код внутри крейта
  ловит clippy), `jscpd` через `npx` (версия закреплена в verify.toml) — дубли в `crates/`, `gitleaks` —
  секреты в коммитах ветки. Как и `cargo-deny`, это инструменты: без них шаг «не прогнан». Дубли — красный только за клоны в строках, которые добавила ветка.
- Исключения: дубль — `// jscpd:ignore-start` … `// jscpd:ignore-end` с причиной; крейт для machete —
  `[package.metadata.cargo-machete] ignored`; секрет-ложняк — отпечаток в `.gitleaksignore` (у лида).

## Последствия

- Любой внешний крейт — новый ADR и строка в `deps.allow`.
- Структура кода: `crates/contracts/`, `crates/<модуль>/` (тесты в `src/` или `tests/`), `crates/arch-tests/`.
- Корневой `Cargo.toml`, контракты, арх-тесты, `deny.toml`, `clippy.toml` воркеру только на чтение.

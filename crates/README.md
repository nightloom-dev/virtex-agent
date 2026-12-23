# crates

Cargo workspace (`Cargo.toml` в корне, `members = ["crates/*"]`):

- `contracts/` — трейты и типы между модулями. Модули зависят друг от друга только через него.
- `arch-tests/` — арх-тест границ (`cargo tree`), воркерам только на чтение.
- `<модуль>/` — крейт модуля, пакет `lazarus-<модуль>`; бинарь CLI называется `lazarus`. Тесты — `#[cfg(test)]` в `src/` или
  `tests/*.rs`. Логика — в `src/lib.rs`, `src/main.rs` только собирает: иначе её не проверить из `tests/`.
- `fake/` — подделка virtax, пакет `lazarus-fake-virtax`; брать её можно только в `[dev-dependencies]` `ctrl` и `host` (ADR-0015).

Внешние крейты и их версии заданы в корневом `Cargo.toml` (правит лид, ADR-0012). Модуль пишет `tokio.workspace = true`, крейта
там нет — задача `decision`.

Число тестов не должно падать относительно main (`verify:test-count`).

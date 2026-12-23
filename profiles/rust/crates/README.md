# crates

Cargo workspace (`Cargo.toml` в корне, `members = ["crates/*"]`):

- `contracts/` — трейты и типы между модулями. Модули зависят друг от друга только через него.
- `arch-tests/` — арх-тест границ (`cargo tree`), воркерам только на чтение.
- `<модуль>/` — крейт модуля. `Cargo.toml`: `edition.workspace = true`, `publish.workspace = true`,
  `[dependencies] contracts.workspace = true`. Тесты — `#[cfg(test)]` в `src/` или `tests/*.rs`.

Число тестов не должно падать относительно main (`verify:test-count`).

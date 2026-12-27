# Инварианты

Правило без машинной проверки сюда не попадает. Формат строки:
`- **INV-N** <правило>. check: <проверка>`, где проверка —
`verify:<имя>` (встроена в scripts/verify), `depcruise:<правило>` (имя правила в .dependency-cruiser.cjs),
`test:<путь>` (файл арх-теста), `deny:<файл>` (cargo-deny). `verify` краснеет на правиле без проверки.

- **INV-1** Ветка воркера не меняет пути чужих модулей (MODULES). check: verify:modules
- **INV-2** Ветка воркера не меняет SPEC, ACCEPTANCE, verify, ADR, deps.allow, контракты, арх-тесты. check: verify:protected-paths
- **INV-3** Каждая зависимость в манифестах есть в deps.allow со ссылкой на существующий ADR. check: verify:deps-allowlist
- **INV-4** CLAUDE.md ≤150 строк, доки в лимитах символов `[limits]`. check: verify:size-limits
- **INV-5** Число тестов не падает относительно main. check: verify:test-count
- **INV-6** Крейт модуля зависит от другого модуля только через crates/contracts; исключение — dev-зависимость `ctrl` и `host` от `fake` (ADR-0015). check: test:crates/arch-tests/src/lib.rs
- **INV-7** Контракты не зависят от крейтов воркспейса. check: test:crates/arch-tests/src/lib.rs
- **INV-8** Внешние крейты — только из crates.io, с разрешённой лицензией, без yanked-версий и `*` в версиях. check: deny:deny.toml
- **INV-9** Крейты virtax — прямая зависимость только `ctrl`, `host` и `fake`, `virtax-control-api` — только `ctrl` и `fake`; исходники `host` (без тестов) берут из `virtax` только `Error` и `Missing` (ADR-0025). check: test:crates/arch-tests/src/lib.rs
- **INV-10** В `crates/guest`, `deploy` и `justfile` вне комментариев нет ни обхода очереди (`bypass`), ни `FAIL_OPEN` (ADR-0004, ADR-0025). check: test:crates/arch-tests/src/lib.rs

# Инварианты

Правило без машинной проверки сюда не попадает. Формат строки:
`- **INV-N** <правило>. check: <проверка>`, где проверка —
`verify:<имя>` (встроена в scripts/verify), `depcruise:<правило>` (имя правила в .dependency-cruiser.cjs),
`test:<путь>` (файл арх-теста), `deny:<файл>` (cargo-deny). `verify` краснеет на правиле без проверки.

- **INV-1** Ветка воркера не меняет пути чужих модулей (MODULES). check: verify:modules
- **INV-2** Ветка воркера не меняет SPEC, ACCEPTANCE, verify, ADR, deps.allow, контракты. check: verify:protected-paths
- **INV-3** Каждая зависимость в манифестах есть в deps.allow со ссылкой на существующий ADR. check: verify:deps-allowlist
- **INV-4** CLAUDE.md ≤150 строк, доки в лимитах символов `[limits]`. check: verify:size-limits
- **INV-5** Число тестов не падает относительно main. check: verify:test-count
- **INV-6** Модуль импортирует другой модуль только через src/contracts. check: depcruise:no-cross-module
- **INV-7** Контракты не зависят от модулей. check: depcruise:contracts-are-leaves
- **INV-8** Нет циклических зависимостей. check: depcruise:no-circular
- **INV-9** Прод-код не импортирует тесты. check: depcruise:no-test-imports-in-src

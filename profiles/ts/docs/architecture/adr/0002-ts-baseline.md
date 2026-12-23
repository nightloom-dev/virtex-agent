# ADR-0002: Базовый тулчейн профиля TS

- Статус: accepted
- Дата: {{DATE}}
- Автор: шаблон Longhaul Solo (профиль ts)

## Контекст

`scripts/verify` — единственный гейт Done: билд, линт, тесты, e2e и архитектура должны проверяться
машиной одинаково у воркера, у ревьюера и перед посадкой.

## Решение

- `typescript` (`tsc --noEmit`, strict) — билд; `eslint` + `@eslint/js` + `typescript-eslint` — линт.
- `dependency-cruiser` — границы модулей: `src/modules/<m>/` импортирует другие модули только через
  `src/contracts/`; без циклов; прод-код не импортирует тесты.
- `vitest` — unit/integration, `vitest list` даёт счётчик тестов для `verify:test-count`.
- `@playwright/test` — e2e по сценариям `ACCEPTANCE.md`, файлы `e2e/ac-<n>.spec.ts`.
- `@types/node` — типы рантайма.
- До ревью, детерминированно (каждый reject — ещё раунд воркер+ревьюер): `jscpd` — дубли в `src/`,
  `knip` — неиспользуемые файлы, экспорты и зависимости (`knip.json`: точки входа — `index.ts` модулей и
  контракты), `gitleaks` — секреты в коммитах ветки (Go-бинарник, не npm-пакет: ставит
  `scripts/setup`, без него шаг «не прогнан»). Красный — только за находки в строках, которые добавила ветка.
- Исключения: дубль — `/* jscpd:ignore-start */ … /* jscpd:ignore-end */` с причиной рядом; knip —
  `ignore`/`ignoreDependencies` в `knip.json`; секрет-ложняк — отпечаток в `.gitleaksignore`. Правка
  этих файлов — у лида, воркеру только чтение.

## Последствия

- Все перечисленные пакеты — в `deps.allow` со ссылкой на этот ADR; любая новая зависимость — новый ADR.
- Структура кода: `src/contracts/`, `src/modules/<модуль>/`, `tests/`, `e2e/`.

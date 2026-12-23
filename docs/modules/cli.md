# Модуль cli

- Пути: `crates/cli/`
- Контракты: `operator-ctrl-cli-bench.proto`
- Связанные ADR: ADR-0003, ADR-0007, ADR-0012, ADR-0014

## Назначение

Команда `lazarus` для оператора. В P1 — live-дашборд: воркеры, таймлайн эпох, глубина цепочки, `Lost Writes`, графики.

## Публичный API

- P0: `lazarus protect <машина> --standby <воркер>`, `lazarus status`, `lazarus events` (A-11).
- Контроллер — из окружения: `LAZARUS_CTRL`, `LAZARUS_TOKEN`, `LAZARUS_CA` (ADR-0014).
- Если останется время: `lazarus chaos kill-worker`, `lazarus bench` — обёртки над `just chaos` и `just bench`.
- P1: дашборд, терминальный или простой web.

## Зависит от

`contracts`; работающий `lazarus-ctrl`.

## Заметки для воркера

- В Control API не ходить: ключ есть только у контроллера.
- `status` должен годиться для видео вместо дашборда (A-28): одна таблица, обновляется на месте, видно состояние автомата,
  эпоху и открытое окно компактификации.
- Отказы — только по узлам из явного списка в конфиге.

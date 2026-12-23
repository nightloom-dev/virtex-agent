# Модуль fake

- Пути: `crates/fake/`
- Контракты: `guard-guest-host-ctrl.proto`, `virtax-init-guest.proto`
- Связанные ADR: ADR-0008, ADR-0012, ADR-0015

## Назначение

Подделка virtax 0.1.18 для проверок без стенда: Control API, сокет воркера `Hosted` и гость в памяти. Нужна, чтобы гонять
`ctrl` и `host` через настоящий SDK и ронять воркеры сколько угодно раз. Доказательством для README она не служит.

## Публичный API

Библиотека `lazarus_fake_virtax`:

- `Fake::start(ip)` — Control API на `ip:7400`, пока жива ручка; ключ принимается любой.
- `Fake::set_delays(Delays{taken, ready})` — от вызова `Capture` до снимка и от снимка до `Ready`; по умолчанию ноль.
- `NETWORK` — единственная сеть (`default`), `WORKERS` — `worker-1`, `worker-2`.

Бинарь `lazarus-fake-virtax` (вся система на одной машине для `e2e/sim.sh`) ещё не сделан.

## Что есть

Проверено только на подделке (`crates/fake/tests/api.rs`, настоящий SDK); на virtax не проверялось ничего.

- `Machine`: `Create` (образ или точка, `on`, адрес), `Get`, `List`, `Update`, `Stop`, `Remove`, `Capture`, `Egress`;
  `Inside/Services`.
- `Disk`: `FromImage`, `Create`, `Copy`, `Get`, `Ready`, `Remove`. `Point`: `Get`, `List`, `Ready`, `Update`, `Pin`, `Unpin`,
  `Remove`.
- `Cluster`: `Nodes`, `Leadership`, `Events` (`after`, `follow`, `machine`; номера с пропусками).
- Остальное отвечает `Unimplemented`. Пределы имён, меток и правил egress и диапазон адресов не проверяются.

## Зависит от

`virtax-control-api`, `virtax-cluster-proto`, `virtax-machine`; настоящий SDK `virtax` — в тестах.

## Заметки для воркера

- SDK ходит к голому адресу только на порт 7400: каждый сервер слушает свой адрес, тесты берут `127.15.0.x` по очереди
  (на `127.0.0.x:7400` машины разработки бывают чужие процессы).
- Без `Cluster/Leadership` SDK лидера не найдёт.
- Поведение и тексты отказов — по `docs/architecture/virtax-0.1.18.md` и официальной подделке из npm. Причина отказа доходит
  до SDK типизированной: проверяй вариант `virtax::Error`, а не строку.
- Время — только через `tokio::time`: тесты ставят часы на паузу.

## Догадки

Правила, которых нет в источниках. Закрывает живая проба `lazarus-rnz`.

- `Stop` проваливает любую ещё не готовую точку машины (по `virtax-0.1.18.md`, npm этого не делает); «записанная, но не
  готовая» точка не отличается от незаписанной.
- `Create` из неготовой точки — `NotReady`, даже с другим, готовым диском.
- `Stop` мгновенный; `force` и `grace` ничего не меняют. `Capture` остановленной машины — `WrongPhase`.
- Диск из образа и копия готовы сразу; команда образа — `/usr/bin/<имя образа>`.
- Диск, который держит точка, — `DiskHeld`; копия диска проваленной точки — `NeverReady`.
- `Events` без `follow` следит дальше; без `after` отдаёт только новые.
- Неизвестные `on` у `Create` и `Pin` и имя гостевого сервиса принимаются как есть.

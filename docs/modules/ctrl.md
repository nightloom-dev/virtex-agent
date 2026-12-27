# Модуль ctrl

- Пути: `crates/ctrl/`
- Контракты: `link-host-ctrl.proto`, `guard-guest-host-ctrl.proto`, `operator-ctrl-cli-bench.proto`
- Связанные ADR: ADR-0004, ADR-0005, ADR-0006, ADR-0007, ADR-0008, ADR-0012, ADR-0013, ADR-0014, ADR-0016,
  ADR-0017, ADR-0019, ADR-0021, ADR-0022, ADR-0023, ADR-0026
- Устройство — исполнитель, журнал, тревоги, кластер, failover, поток `Link`, догадки о virtax: `ctrl-inside.md`
- Рестарт контроллера и номера эпох: `ctrl-restart.md`
- Застрявшая машина (`running`, но не запущена): `ctrl-stuck.md`
- Чистая копия диска, плановый переезд на неё и `LAZARUS_RELOCATE_EPOCHS` (без неё выключено): `ctrl-relocate.md`

## Назначение

Контроллер на control-узле, автомат на каждую защищаемую машину.

## Публичный API

- Бинарь `lazarus-ctrl`: окружение — deploy.md, порт 7600, пинги HTTP/2 по 500 мс; SIGTERM машины не отпирает.
- Необязательные, целые мс (действующие — в журнале старта): `LAZARUS_WINDOW_MS`, окно коалесцинга, 1…1000, без неё
  20; `LAZARUS_MERGE_MS`, выдержка на слияние, 0…10000, без неё из `Settings`. Вне границ — отказ старта.
- На порту `Link` (для `lazarus-host`) и `Operator` (для `cli`, `bench`), у каждого свой токен (ADR-0014).
- Защиту кончают меткой `lazarus.protect=off` на машине, потом `stop` и `remove`; `Protect` такой — отказ (ADR-0021).
- `Protect` читает сеть каждой карты: адрес — первый, второй или последний в её `range` — отказ, такой failover не назовёт
  при `Create` (A-44). Защиту, унаследованную после рестарта, не перепроверяет.

### Автомат — `lazarus_ctrl::machine`

`Machine::handle(now, Event) -> Vec<Action>` — чистая. Исполнитель:

- шлёт `Tick`, когда наступил `deadline()` (первый сразу);
- на отказ или тайм-аут вызова отвечает `Failed(действие)`; отказ `Release` с `FAILED_PRECONDITION` — `ReleaseRefused`,
  после него автомат запечатывает следующую эпоху без `Dirty`;
- `run` из `SealAnswer` кладёт в `Sealed`; `Release` несёт его обратно агенту (ADR-0016);
- три пропущенных heartbeat — `HeartbeatLost`; возврат или ответ агента по запасному пути с тем же `boot_id` —
  `HeartbeatBack` (ADR-0013);
- `Capture` повторяет с теми же `term` и `epoch`, но сначала ищет точку с этими метками, кроме проваленных;
- `PointReady` и `PointFailed` шлёт по **каждой** точке с метками текущих `term` и `epoch`: автомат берёт первую
  готовую. Уже готовая — `PointReady` сразу после `Captured`.

Потеря машины (`dead`, остановка, другой `boot_id`, хост её не знает) без подтверждённой точки — `FAILED` с тревогой. С ней `term + 1`,
`Fence` → `Fenced` → `Restore` → `Restored{boot_id}` → базовая эпоха `E_last + 1`. Другой `boot_id` или `RestoredLost`
— снова `FENCING`. Прочее там не слушается, прошлое отсеивает `stale`. До новой базовой `E_last` прежняя.
Защиту прошлого запуска продолжают `Machine::inherit` и `fail_over` (`ctrl-restart.md`).

**Предел попыток** (ADR-0006, A-45) — `ctrl-restart.md`.

**Молчат `Door` или агент.** Числа — настройки `Settings`, догадки.

- `Door` молчит при живом потоке (ADR-0019): `PROTECTED`, ни эпохи, ни окна, и `door` = 2 с не было `Dirty` — `Status`.
  Есть незапечатанное — как при `Dirty`, и тревога «Door is silent»; снимает её настоящий `Dirty`.
- Запасной путь: три опроса `Status` подряд без ответа (`UNAVAILABLE`, `NOT_FOUND`, срок) — `HeartbeatLost`, то есть
  `SUSPECT`; первый ответ с тем же `boot_id` возвращает, и появившийся поток тоже. Отказ самого агента — ответ.
- Любые вызовы агента без ответа `agent_silent` = 10 с подряд — тревога «the agent has not answered for N s», первый ответ
  её снимает. Failover начинает только `NOT_FOUND` хоста (A-46, ADR-0022): зависание не отличить от перегрузки. Человек может поднять машину из
  последней точки сам: `vx machine stop --force` без метки `lazarus.protect=off` (A-41).

**Окна** (ADR-0005). После `Release` последней эпохи поколения: `Probe` (`Status` агенту, уже в открытом окне) →
`Probed` с тем же `boot_id` → `Compact` (все точки машины, кроме базовой и снятых позже) → выдержка `merge` → базовая
эпоха → старая базовая удаляется → `Release`. Без heartbeat шагов окна нет (A-22). Пока агент не ответил, целы все
точки. `E_last` отступает вместе с их удалением: в окне поколения — к базовой, в полном её больше нет.

- Открывают: `generation` = 40 эпох; простой `idle` = 2 с, когда в поколении не меньше `idle_from` = 20 эпох; слоёв
  `layers − 2`; точка не готова за `ready` = 10 с из-за слоёв (A-36), вторая такая подряд делает окно полным.
- Отказ в окне — failover из `E_last`; окно закрывается с `Restored`, сразу после `STEP_PROMOTED`. Точек уже нет —
  `FAILED` с тревогой, а окно закроет первая базовая точка следующей защиты: `Protect` начинает её под тем же id.
- Полное: `full_every` = 12-е, в простое с `full_idle` = 10-го, и когда над новой базовой не поместится поколение.
- Слои считает сам: +1 за подтверждённую точку, после слияния (от 8 слоёв) — базовая + 1; после failover — как у
  `E_last`, после рестарта контроллера — с нуля.
- `merge`, `idle`, `ready`, `full_idle` — догадки, `idle_from` — решение (поправка к ADR-0005).
- Точка не готова за `ready` — `Explain`: исполнитель читает машину и спрашивает агента. Другой `boot_id` — машина
  потеряна. `Machine.waiting` называет эту точку и предел слоёв — `Explained{layers: true}`, окно. Иначе точки целы:
  тревога, `PointFailed` «not ready in time» (раз на точку), и ту же точку ждут ещё `ready`.

## Зависит от

`contracts`, крейт `virtax`. Control API зовёт только этот модуль.

## Заметки для воркера

- `E_last` — последняя подтверждённая точка: готова, и `Status` вернул тот же `boot_id`, что `Seal`. Не удалять её, пока
  новая базовая не `Ready` (A-21). Прошлый `Pin` не закончен — новый пропустить (A-23).
- Резервный воркер может совпасть с текущим (один сервер): тогда защита только от смерти VMM.

## Метки

Состояние — в метках `Machine` и `Point` (A-20). Числа — десятичные.

| Где | Метка | Значение |
| --- | --- | --- |
| `Machine` | `lazarus.standby` | резервный воркер, с ответа агента |
| `Machine` | `lazarus.worker` | где машина работает: у остановленной virtax этого не говорит |
| `Machine` | `lazarus.boot_id` | загрузка, которую защищают: до первой точки сверить больше не с чем |
| `Machine` | `lazarus.failed` | `FAILED` без `E_last`: слова тревоги; снимает новый `Protect` |
| `Machine` | `lazarus.window`, `lazarus.window.epoch` | вид открытого окна и последняя запечатанная эпоха: от первого удаления точек до первого `Release` после него |
| `Machine` | `lazarus.protect` | `off`, ставит человек: защита окончена |
| `Machine` | `lazarus.term` | поколение; пишет новая защита: не меньше `StatusAnswer.term` агента |
| новая `Machine` | `lazarus.unit` | id защиты |
| `Point` | `lazarus.term`, `lazarus.epoch` | поколение контроллера и номер эпохи |
| `Point` | `lazarus.boot_id` | `boot_id` из `SealAnswer` этой эпохи |
| `Point` `E_last` | `lazarus.failover` | поколение решения о failover |
| она же | `lazarus.failover.{point,unit,to,standby,window}` | её id, id защиты, где поднимать, резервный, окно |
| она же | `lazarus.failover.port.<id порта>` | `карта:номер`, куда вёл порт |
| она же | `lazarus.failover.failed` | попытки вышли, `FAILED`: слова тревоги |
| она же | `lazarus.failover.protected` | `again`: после этого `FAILED` машину защитили заново |
| новая `Machine` | `lazarus.term`, `lazarus.e_last` | новое поколение и номер `E_last` |
| копия диска, новая `Machine` | `lazarus.point` | id точки: `lazarus.term` у разных защищаемых машин совпадает |
| копия диска | `lazarus.block` | номер блока в точке |
| `Machine`, `Disk`, `Network` стоянки | `lazarus` | `parking` |
| старая `Machine` без карт | `lazarus` | `detached` |

Метки `Capture` заменяют унаследованные, поэтому свои добавляются к меткам машины. Поднятая из точки машина
получает и `lazarus.epoch`, `lazarus.boot_id` этой точки. `standby`, `window*`, `failed`, `unit`, `protect` и `failover*` на точку и с точки на
машину не переходят. id в `lazarus.failover.point` выдаёт метки, скопированные virtax с другой точки.


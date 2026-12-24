# Модуль deploy

- Пути: `deploy/`, `justfile`
- Контракты: нет; подключение сервисов к кластеру — SPEC §3.7
- Связанные ADR: ADR-0003, ADR-0008, ADR-0009, ADR-0010

## Назначение

Всё, что превращает чистые серверы в работающий стенд: установка virtax, образы `lazarus-guest`, `lazarus-host` и
`lazarus-demo`, `cluster.toml`, Terraform, запуск demo, bench, chaos и экспериментов.

## Публичный API

- `just demo`, `just bench`, `just chaos` — точки входа из README.
- `deploy/run/exp-<n>.sh` — эксперименты Go/No-Go.
- `deploy/cluster.toml.example` (кластер), `deploy/cluster-single.toml.example` (один сервер) — шаблоны;
  `deploy/render.sh base|full` собирает из них `cluster.toml`, в git он не попадает.
- `just first-day`, `secrets`, `install`, `virtax-secrets`, `images`, `ctrl`, `check-deploy`; порядок — `deploy/README.md`.
- `deploy/run/lib.sh` — для скриптов прогонов: `need`, `ssh_node` (только узлы из списка), `cluster_version`,
  `result_start` (шапка и итог файла в `results/`), `result_cleanup` (уборка при выходе; свой `trap EXIT` не ставить).
  Папка прогона для `lazarus-bench report` (`docs/modules/bench.md`): `run_meta ПАПКА true|false` пишет `meta.json`,
  `clock_follow ФАЙЛ` до самой уборки дописывает `clock.jsonl`.

## Обвязка машины: `deploy/run/machine.sh`

Подключает `lib.sh`; ею пользуются эксперименты, demo и e2e. После `result_start` звать `machine_init`: она ставит
метку прогона `lazarus-run=…`, пишет её в файл результата и убирает всё своё при любом выходе (порты, машины, точки,
диски, сети; чужое не трогает), кроме `kill -9`: тогда своё ищут по метке. `vx` здесь — функция: при коде 7 (кластер
сейчас не отвечает) чтение и удаление повторяются, создание — нет; последняя ошибка — в файле `$VX_ERROR` и в строке
«итог» прерванного прогона.

| Функция | Что делает и печатает |
| --- | --- |
| `place` | воркер, на котором живут машины прогона |
| `pool_has ЭПОХ ВОРКЕР [СРОК_С]` | воркеру доступно не меньше ЭПОХ × 64 МиБ пула (A-37), иначе `die` с обоими числами; срок — на возврат места удалённых дисков |
| `worker_node ВОРКЕР` | узел из списка стенда для `ssh_node` |
| `net_create` | сеть; id |
| `disk_template` | диск из образа Redis (`LAZARUS_REDIS_IMAGE`), один на прогон; id |
| `redis_up ПАМЯТЬ СЕТЬ [ВОРКЕР] [IP]` | машина с Redis под записью в RAM; JSON `vx machine create` |
| `redis_from_point ТОЧКА [ВОРКЕР] [IP]` | машина из точки с копиями всех её дисков; JSON `vx machine create` |
| `guest МАШИНА КОМАНДА` | `sh -c` внутри; вывод команды. Не дольше `GUEST_LIMIT` (60 с): без срока `vx` ждёт пропавший воркер вечно |
| `capture МАШИНА СРОК_С` | не в `$(…)`: `CAPTURE_STATE` (`ready`, `refused`, `failed`, `not-ready`, `lost` — нет связи с кластером), `CAPTURE_ID`, `CALL_MS`, `READY_MS`, `CAPTURE_ERROR` |
| `capture_start МАШИНА`, `capture_wait ТОЧКА СРОК_С НАЧАЛО_МС` | то же по частям, для нескольких точек сразу |
| `point_drop ТОЧКА`, `machine_drop МАШИНА` | удалить точку; пометить `lazarus.protect=off` (ADR-0021), остановить и удалить машину |
| `labelled ВИД` | id объектов `port`, `machine`, `point`, `disk`, `network` с меткой прогона |
| `port_open МАШИНА ПОРТ` | публичный порт из диапазона `ports` на `eth0`; JSON `vx port allocate`. Пускает только `LAZARUS_CLIENTS` (`адрес/32`), по умолчанию — адрес, с которого `control` видит эту машину |

Отказы (`fault_reboot`, `fault_cut`, `fault_vmm`, `fault_host`, `fault_pool`, `node_back`) и `vmm_at` —
`deploy/run/faults.sh`, описаны в `deploy/run/README.md`. Роняют только воркеры из `LAZARUS_FAULT_NODES` (ADR-0007).

## Эксперимент 1: `deploy/run/exp-1.sh`

План — переменные `EXP1_*` в начале скрипта. На каждый объём памяти — машина для цепочки, нескольких Capture сразу и
`Pin`, потом по машине на каждую выдержку из `EXP1_MERGE_WAIT`; «да» по памяти — если прошла хоть одна. Машина и её диск
убираются сразу, поэтому пулу хватает места на одну: 601 эпоха, около 38 ГиБ сверх запаса.

- «Нет» — только отказ Capture, а по памяти — на каждой выдержке. Не тот план, доля меньше 90 % или пропала связь с
  кластером — «не доказано», и причина названа.
- Доля защищённого времени — оценка снизу: эпоха длится период из плана или готовность точки по событиям кластера, что
  дольше, а окно — по часам оператора, вместе с дорогой до кластера.
- Длину паузы virtax не пишет, её меряет сама машина (`gaps.pl`). В сводке столько самых долгих остановок, сколько было
  снимков, а рядом — сколько остановок всего: если куда больше, машине не хватало процессора и паузы завышены.

`deploy/test-exp-1.sh` гоняет скрипт с подставными `vx`, `ssh` и часами.

## Что deploy отдаёт другим модулям (выбор модуля, не контракт)

- `lazarus-host`: `config` = `{ctrl: "https://адрес:7600", ca: "<PEM>"}`, токен — переменная `LAZARUS_TOKEN`.
  Имя в сертификате — `lazarus-ctrl`.
- `lazarus-ctrl` (окружение юнита): `VIRTAX_API`, `VIRTAX_API_KEY`, `LAZARUS_TLS_CERT`, `LAZARUS_TLS_KEY` (файлы PEM),
  `LAZARUS_HOST_TOKEN`, `LAZARUS_OPERATOR_TOKEN` (значения). Аргументов нет. `VIRTAX_API` — это `LAZARUS_CONTROL_AT`.
- `LAZARUS_WORKER_ADDRS` (там же): таблица адресов воркеров `имя=адрес,имя=адрес` для сверки потока хоста (ADR-0013).
  На одном сервере — `worker-0=<LAZARUS_CONTROL_AT>`; пусто — контроллер берёт `at` из `Cluster/Nodes`.

## Зависит от

Внешний стенд. Адреса и ключи — из окружения.

## Заметки для воркера

- `just check-deploy` в `scripts/verify` не входит: запускать после правок `deploy/` и `justfile`, это минуты две-три.
- Догадка, на virtax не проверено: на одном сервере API и контроллер доступны с узла по `LAZARUS_CONTROL_AT`, а
  host-сервис приходит с этого же адреса.
- Догадки `faults-node.sh`, на virtax не проверено: соединение воркера с пулом видно в `ss` его собственной сети и идёт
  через хуки `input` и `output`; `lazarus-host` виден на узле процессом с этим именем (`pgrep -x`).
- Требования к серверу — `sources/HACKATHON.md` §7.
- К установке на один сервер второй воркер не добавить: это две разные установки.
- У ingress кластера нужен `edge` (интерфейс с публичным адресом), хотя в документации он необязателен: в эмуляции без
  него порт выделяется, а соединения не проходят.
- На воркерах GCP нужен `rp_filter = 2` (SPEC §5).
- `virtax-install up` с новыми сервисами перезапускает control-узлы и освобождает воркеры: раскатывать до демо.
- `dead_after = 12` — старт, наименьшее значение ищет эксперимент 2.
- Адреса, имена и логины узлов из файла результата вычищаются при выходе: из окружения, из `ssh -G` (и промежуточные,
  если они в `ProxyJump`), из `uname -n` узлов. Имён из `ProxyCommand` и чужих серверов скрипт не знает.

## Образы сервисов

- `just images` (`deploy/images/build.sh`) — `lazarus-guest` (агент, `iptables`, `ip6tables`) и `lazarus-host`, оба
  `FROM scratch`, бинарники в корне. Имена с тегом — `LAZARUS_GUEST_IMAGE`, `LAZARUS_HOST_IMAGE`; тег — не `latest`:
  под старым тегом воркер новый образ не берёт. iptables-legacy (GPL-2.0) собирается из исходников с закреплённой
  суммой; текст лицензии и адрес исходников лежат в образе агента, в `licenses/`.
- `just check-images` — iptables из образа агента ставит и удаляет правило NFQUEUE в сетевом namespace (*на ядре
  Linux*); без IPv6 в ядре `ip6tables` не проверяется, и скрипт это говорит.
- `lazarus-demo` (`deploy/images/demo/`, `LAZARUS_DEMO_IMAGE`) — защищаемая машина: Redis без записи на диск (6379, без
  пароля), Postgres с PGDATA в `/run` (5432, пользователь `postgres`), sshd только по ключу (22), vim. Окружение:
  `LAZARUS_DEMO_PASSWORD`, `LAZARUS_SSH_KEY`. `just check-images` проверяет его в docker, до и после перезапуска.
- `just publish` — `docker push` всех трёх образов; сборка сама ничего не отправляет.
- На стенде эти образы не запускались. `lazarus-demo` один раз запущен *в эмуляции*, машина с 1 ГиБ: команда образа и
  переменные окружения машины доходят до `start.sh`, места в tmpfs `/run` базе хватает.

# Модуль deploy

- Пути: `deploy/`, `justfile`
- Контракты: нет; подключение сервисов к кластеру — SPEC §3.7
- Связанные ADR: ADR-0003, ADR-0008, ADR-0009, ADR-0010, ADR-0024

## Назначение

Всё, что превращает чистые серверы в работающий стенд: установка virtax, образы `lazarus-guest`, `lazarus-host` и
`lazarus-demo`, `cluster.toml`, Terraform, запуск demo, bench, chaos и экспериментов.

## Публичный API

- `just demo`, `just bench`, `just chaos` — точки входа из README.
- `just bench` — `deploy/run/bench.sh`: серия отказов и контроль без Lazarus; порядок — `deploy/run/README.md`.
- `just demo`, `just chaos` — `deploy/run/{demo,chaos}.sh`: показ, в `results/` не пишет; прошли в эмуляции, на
  железе не запускались (`deploy/README.md`).
- `deploy/run/exp-<n>.sh` — эксперименты Go/No-Go.
- `just install` без `--dry-run` после `up` ставит на control-узел `lazarus-raft-watch` (`deploy/raft-watch.sh`):
  соединения к 7402, где 20 с нет ответа на посылку, закрываются; 7403 не трогает. Права — только `CAP_NET_ADMIN`.
- В кластерной расстановке он же ставит на каждый воркер `lazarus-layers` (`deploy/layers.sh`, ADR-0024): после
  нечистой остановки локальные копии слоёв откладываются в `layers.unclean` раньше старта `virtax-storage` и читаются из
  пула. Чужие машины теряют не отправленное в пул — до 2 ГиБ на диск. Остановка или `restart` службы останавливает и
  `virtax-storage`.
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

Функции `machine.sh`, `agent.sh` (машина с агентом), `faults.sh` (отказы узла, сервиса, пула и машины; роняют только
воркеры из `LAZARUS_FAULT_NODES`, ADR-0007) описаны в `deploy/run/README.md`.

## Эксперименты: `deploy/run/exp-<n>.sh`

План каждого — переменные `EXP<n>_*` в начале скрипта; что меряет, когда «да», «нет» и «не доказано» —
`deploy/run/README.md`. Контроллера в них нет: эпохи и шаги ADR-0017 ведёт сам скрипт. Второму, четвёртому и пятому нужны
`LAZARUS_FAULT_NODES` с воркером машины; guest-сервис `lazarus-guest` — всем, кроме первого. Тесты —
`deploy/test-exp-<n>.sh`, с подставными `vx` и `ssh`.

## Что deploy отдаёт другим модулям (выбор модуля, не контракт)

- `lazarus-host`: `config` = `{ctrl: "https://адрес:7600", ca: "<сертификат без строк BEGIN и END>"}` (с целым PEM
  virtax-install откажет в следующем `up`), токен — переменная `LAZARUS_TOKEN`. Имя в сертификате — `lazarus-ctrl`.
- `lazarus-ctrl` (окружение юнита): `VIRTAX_API`, `VIRTAX_API_KEY`, `LAZARUS_TLS_CERT`, `LAZARUS_TLS_KEY` (файлы PEM),
  `LAZARUS_HOST_TOKEN`, `LAZARUS_OPERATOR_TOKEN` (значения). Аргументов нет. `VIRTAX_API` — это `LAZARUS_CONTROL_AT`.
- По желанию (там же, из `.env`): `LAZARUS_WINDOW_MS` — окно коалесцинга, `LAZARUS_MERGE_MS` — выдержка на слияние,
  `LAZARUS_RELOCATE_EPOCHS` — плановый переезд (ADR-0023). Не заданы — строк нет; значения разбирает контроллер.
- `LAZARUS_WORKER_ADDRS` (там же): таблица адресов воркеров `имя=адрес,имя=адрес` для сверки потока хоста (ADR-0013).
  На одном сервере — `worker-0=<LAZARUS_CONTROL_AT>`; пусто — контроллер берёт `at` из `Cluster/Nodes`.

## Зависит от

Внешний стенд. Адреса и ключи — из окружения.

## Заметки для воркера

- `just check-deploy` в `scripts/verify` не входит: запускать после правок `deploy/` и `justfile`, это около пяти минут.
- *В эмуляции*: на одном сервере API и контроллер доступны с узла по `LAZARUS_CONTROL_AT`, и host-сервис приходит с этого
  же адреса; соединение воркера с пулом видно в `ss` его собственной сети и идёт через хуки `input` и `output`;
  `lazarus-host` виден на узле процессом с этим именем (`pgrep -x`).
- Требования к серверу — `sources/HACKATHON.md` §7.
- К установке на один сервер второй воркер не добавить: это две разные установки.
- У ingress кластера нужен `edge` (интерфейс с публичным адресом), хотя в документации он необязателен: в эмуляции без
  него порт выделяется, а соединения не проходят.
- На воркерах GCP нужен `rp_filter = 2` (SPEC §5).
- `virtax-install up` с новыми сервисами перезапускает control-узлы и освобождает воркеры: раскатывать до демо.
- `dead_after = 12` — старт, наименьшее значение ищет эксперимент 2.
- Адреса, имена и логины узлов из файла результата вычищаются при выходе: из окружения, из `ssh -G` (и промежуточные,
  если они в `ProxyJump`), из `uname -n` узлов, и логин оператора. Имена узлов из шаблона (`ctl-0`, `ingress-0`,
  `worker-0`…`worker-2`) остаются. Имён из `ProxyCommand` и чужих серверов скрипт не знает.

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
- На железе эти образы не запускались; *в эмуляции* работают все три. У `lazarus-demo` с 1 ГиБ памяти базе хватает места в
  tmpfs `/run`.

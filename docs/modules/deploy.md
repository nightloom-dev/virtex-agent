# Модуль deploy

- Пути: `deploy/`, `justfile`
- Контракты: нет; подключение сервисов к кластеру — SPEC §3.7
- Связанные ADR: ADR-0003, ADR-0008, ADR-0009, ADR-0010

## Назначение

Всё, что превращает чистые серверы в работающий стенд: установка virtax, образы `lazarus-guest` и `lazarus-host`,
`cluster.toml`, Terraform, запуск demo, bench, chaos и экспериментов.

## Публичный API

- `just demo`, `just bench`, `just chaos` — точки входа из README.
- `deploy/run/exp-<n>.sh` — эксперименты Go/No-Go.
- `deploy/cluster.toml.example` (кластер), `deploy/cluster-single.toml.example` (один сервер) — шаблоны;
  `deploy/render.sh base|full` собирает из них `cluster.toml`, в git он не попадает.
- `just first-day`, `secrets`, `install`, `virtax-secrets`, `images`, `ctrl`, `check-deploy`; порядок — `deploy/README.md`.
- `deploy/run/lib.sh` — для скриптов прогонов: `need`, `ssh_node` (только узлы из списка), `cluster_version`,
  `result_start` (шапка и итог файла в `results/`), `result_cleanup` (уборка при выходе; свой `trap EXIT` не ставить).

## Обвязка машины: `deploy/run/machine.sh`

Подключает `lib.sh`; ею пользуются эксперименты, demo и e2e. После `result_start` звать `machine_init`: она ставит
метку прогона `lazarus-run=…` и уборку при любом выходе (порты, машины, точки, диски, сети; чужое не трогает).
Уровень: проверено только на подделке (`deploy/test-exp-1.sh`, подставные `vx` и `ssh`).

| Функция | Что делает и печатает |
| --- | --- |
| `pool_has ЭПОХ` | свободно в пуле не меньше ЭПОХ × 64 МиБ (A-37), иначе `die` с обоими числами |
| `worker_node ВОРКЕР` | узел из списка стенда для `ssh_node` |
| `net_create` | сеть; id |
| `disk_template` | диск из образа Redis (`LAZARUS_REDIS_IMAGE`), один на прогон; id |
| `redis_up ПАМЯТЬ СЕТЬ [ВОРКЕР] [IP]` | машина с Redis под записью в RAM; JSON `vx machine create`. Паузы гостя >30 мс (нс) — список `lazarus:gaps` |
| `redis_from_point ТОЧКА [ВОРКЕР] [IP]` | машина из точки с копиями всех её дисков; JSON `vx machine create` |
| `guest МАШИНА КОМАНДА` | `sh -c` внутри; вывод команды |
| `capture МАШИНА СРОК_С` | не в `$(…)`: `CAPTURE_STATE` (`ready`, `refused`, `failed`, `not-ready`), `CAPTURE_ID`, `CALL_MS`, `READY_MS`, `CAPTURE_ERROR` |
| `capture_start МАШИНА`, `capture_wait ТОЧКА СРОК_С НАЧАЛО_МС` | то же по частям, для нескольких точек сразу |
| `point_drop ТОЧКА`, `machine_drop МАШИНА` | удалить точку; пометить `lazarus.protect=off` (ADR-0021), остановить и удалить машину |
| `labelled ВИД` | id объектов `port`, `machine`, `point`, `disk`, `network` с меткой прогона |
| `port_open МАШИНА ПОРТ` | публичный порт из диапазона `ports` на `eth0`; JSON `vx port allocate` |

## Эксперимент 1: `deploy/run/exp-1.sh`

План задан переменными `EXP1_*` в начале скрипта; с отклонением от плана (поколений меньше 15, эпох не 40, полная реже
каждого 12-го, эпоха длиннее 250 мс) вывод только «нет». Поколения идут по разу на каждой выдержке из `EXP1_MERGE_WAIT`
(«1 0.5 0.25 0»): «да» по памяти — если прошла хоть одна. До серии `pool_has` требует место на все её эпохи (с планом по
умолчанию около 155 ГиБ); на маленьком пуле список выдержек сокращают. Не проверено на virtax, догадки: ход часов гостя в
паузе; в списках дисков, сетей и портов один массив объектов с `id`; поле `pinned` — из крейта, ответом не снято.
`deploy/test-exp-1.sh` (из `just check-deploy`, несколько минут) гоняет скрипт с подставными часами.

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

- `just check-deploy` в `scripts/verify` не входит: запускать после правок `deploy/` и `justfile`.
- Догадки, на virtax не проверено: первая строка `/var/lib/virtax/installed-server-version-control` — номер релиза
  (так её читает скрипт самого установщика); на одном сервере API и контроллер доступны с узла по
  `LAZARUS_CONTROL_AT`, а host-сервис приходит с этого же адреса.
- Требования к серверу — `sources/HACKATHON.md` §7: ядро 6.17+, systemd, `/dev/kvm`, `sudo` без пароля.
- К установке на один сервер второй воркер не добавить: это две разные установки.
- У ingress кластера нужен `edge` (интерфейс с публичным адресом): в документации он необязателен, а без него порт
  выделяется, но соединения не проходят. Видно в эмуляции на трёх узлах с настоящим virtax 0.1.18.
- На воркерах GCP нужен `rp_filter = 2` (SPEC §5).
- `virtax-install up` с новыми сервисами перезапускает control-узлы и освобождает воркеры: раскатывать до демо.
- `dead_after = 12` — старт, наименьшее значение ищет эксперимент 2.
- Воркер роняем через `echo b > /proc/sysrq-trigger`. `echo c` не использовать: сервер зависнет до ручного сброса.
- chaos бьёт только по узлам из явного списка (ADR-0007).
- Ошибка в скрипте должна останавливать прогон, а не давать пустой файл результата.
- Адреса, имена и логины узлов из файла результата вычищаются при выходе: из окружения, из `ssh -G` (и промежуточные,
  если они в `ProxyJump`), из `uname -n` узлов. Имён из `ProxyCommand` и чужих серверов скрипт не знает.

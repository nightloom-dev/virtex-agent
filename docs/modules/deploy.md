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

## Образы сервисов

- `just images` (`deploy/images/build.sh`) — `lazarus-guest` (агент, `iptables`, `ip6tables`) и `lazarus-host`, оба
  `FROM scratch`, бинарники в корне. Имена с тегом — `LAZARUS_GUEST_IMAGE`, `LAZARUS_HOST_IMAGE`; тег — не `latest`:
  под старым тегом воркер новый образ не берёт. iptables-legacy собирается из исходников с закреплённой суммой.
- `just check-images` — iptables из образа агента ставит и удаляет правило NFQUEUE в сетевом namespace (*на ядре
  Linux*); без IPv6 в ядре `ip6tables` не проверяется, и скрипт это говорит.
- `lazarus-demo` (`deploy/images/demo/`, `LAZARUS_DEMO_IMAGE`) — защищаемая машина: Redis без записи на диск (6379, без
  пароля), Postgres с PGDATA в `/run` (5432, пользователь `postgres`), sshd только по ключу (22), vim. Окружение:
  `LAZARUS_DEMO_PASSWORD`, `LAZARUS_SSH_KEY`. `just check-images` проверяет его в docker, до и после перезапуска.
- `just publish` — `docker push` всех трёх образов; сборка сама ничего не отправляет.
- На virtax эти образы не запускались. Догадки: команда образа и переменные окружения машины доходят до `start.sh`,
  а в tmpfs `/run` хватает места под базу.

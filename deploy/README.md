# Стенд

Значения — в `.env` по образцу `.env.example`. Уровень проверки: по этим шагам кластер из трёх узлов поставлен в эмуляции
(уровни — `docs/state/MILESTONES.md`), на серверах — ни разу, вариант с одним сервером — только `--dry-run`. Без стенда
шаблоны и скрипты проверяет `just check-deploy`.

## Первый день

1. Только cluster: control и ingress стоят на одном сервере, но ingress нужен свой адрес (`LAZARUS_INGRESS_AT`).
   На этом сервере: `sudo ip addr add <адрес>/32 dev <интерфейс>`; после перезагрузки адрес пропадёт, если не
   записать его в настройку сети. Воркеры должны до него доходить (на GCP это alias IP range, см.
   docs.virtax.dev, setup/install/google-cloud).
   `LAZARUS_INGRESS_IF` — интерфейс, на котором стоит `LAZARUS_PUBLIC_ADDRESS`: без него публичные порты выделяются, но
   не отвечают.
2. `just first-day` — узлы: ssh, `sudo` без пароля, systemd; на воркерах ядро 6.17+, `/dev/kvm` и списки пакетов
   apt. На воркерах GCP ещё выставить `net.ipv4.conf.all.rp_filter = 2`.
3. `just secrets`.
4. `just install base --dry-run`, затем `just install base`. Ключи кластера появятся в `.virtax-state/`: сохранить,
   без них повторный `up` невозможен. Ключ API из `.virtax-state/api-key` и адрес — в `.env`.
   Каждый `just install` без `--dry-run` после `up` ставит на control-узел службу `lazarus-raft-watch`
   (`deploy/raft-watch.sh`): раз в 2 с она закрывает соединения Raft к порту 7402, молчащие 20 с, — иначе вернувшийся
   после потери питания воркер бывает `alive`, но машин не запускает. Что закрыто и что не закрылось — в
   `journalctl -u lazarus-raft-watch`.
5. `vx cluster version --json` — `build` равен `b987270b0e13a273`, `differing` пуст (так отвечает 0.1.18). Прогоны
   сверяют это и номер релиза на control-узле сами.
6. Образы: `just images`, `just check-images`, затем `just publish` (нужен `docker login`; тег в `LAZARUS_*_IMAGE` —
   коммит). Машине из `LAZARUS_DEMO_IMAGE` нужны переменные окружения `LAZARUS_DEMO_PASSWORD` (пароль postgres) и
   `LAZARUS_SSH_KEY` (открытый ключ, вход `root`). Redis в ней без пароля. Когда образы в реестре: `just virtax-secrets`,
   `just ctrl`, `just install full`. Последнее перезапускает control-узлы и освобождает воркеры: делать не во время демо,
   на одном сервере сначала остановить машины.

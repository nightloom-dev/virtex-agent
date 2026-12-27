# Стенд

Значения — в `.env` по образцу `.env.example`. Уровень проверки: по этим шагам в эмуляции (уровни —
`docs/state/MILESTONES.md`) поставлены и кластер из трёх узлов, и один сервер; на серверах — ни разу. Без стенда шаблоны
и скрипты проверяет `just check-deploy`.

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
   (`deploy/raft-watch.sh`): раз в 2 с она закрывает соединения Raft к порту 7402, где 20 с нет ответа на последнюю
   посылку, — иначе вернувшийся после потери питания воркер бывает `alive`, но машин не запускает. Что закрыто и что не
   закрылось — в `journalctl -u lazarus-raft-watch`.
   Только cluster: на каждый воркер ставится служба `lazarus-layers` (`deploy/layers.sh`, ADR-0024). virtax пишет
   локальные копии слоёв без `fsync`, и после потери питания они бывают с дырами. Служба стартует раньше
   `virtax-storage`: не было чистой остановки — откладывает `/var/lib/virtax/storage/layers` в `layers.unclean`
   (прежний отложенный удаляет), и слои читаются из пула; не отработала — `virtax-storage` на воркере не стартует.
   Чужие машины платят записью, не отправленной в пул к отказу: до 2 ГиБ на диск. Отложенное занимает место до
   следующего раза. Что случилось — в `journalctl -u lazarus-layers`. Не перезапускать и не останавливать службу:
   вместе с ней остановится `virtax-storage`. На одном сервере не ставится: там с воркером теряет питание и пул.
5. `vx cluster version --json` — `build` равен `b987270b0e13a273`, `differing` пуст (так отвечает 0.1.18). Прогоны
   сверяют это и номер релиза на control-узле сами.
6. Образы: `just images`, `just check-images`, затем `just publish` (нужен `docker login`; тег в `LAZARUS_*_IMAGE` —
   коммит). Машине из `LAZARUS_DEMO_IMAGE` нужны переменные окружения `LAZARUS_DEMO_PASSWORD` (пароль postgres) и
   `LAZARUS_SSH_KEY` (открытый ключ, вход `root`). Redis в ней без пароля. Когда образы в реестре: `just virtax-secrets`,
   `just ctrl`, `just install full`. Последнее перезапускает control-узлы и освобождает воркеры: делать не во время демо,
   на одном сервере сначала остановить машины.

## Тревога «the old machine is still in the cluster»

Воркер потерял питание посреди снимка и вернулся раньше `dead_after`: слой диска старой машины не дошёл до пула, и virtax
её не отпускает (ADR-0022). Новая машина уже работает, старая ей не мешает: карт у неё нет. Перезагрузка воркера не
поможет: копию слоя отложила `lazarus-layers`. Воркер и слой (`lyr_…`) назовёт `vx`:

```bash
vx machine get МАШИНА --json | jq -r '.on, .waiting'
```

На этом воркере вернуть слой на место:

```bash
sudo cp -a /var/lib/virtax/storage/layers.unclean/СЛОЙ /var/lib/virtax/storage/layers/
```

```bash
sudo systemctl restart virtax-storage virtax-worker
```

Старую машину контроллер удалит сам. Остальные машины воркера работают дальше, их диски на время перезапуска встают (так в
документации virtax). Делать до следующей потери питания: она удаляет отложенное. Проверено *в эмуляции*, один раз.

## Показ: `just demo` и `just chaos`

Нужны кластер, `just ctrl`, `just install full`, образ `LAZARUS_DEMO_IMAGE`, `LAZARUS_FAULT_NODES="worker1 worker2"` и
сборка `cargo build --release` (`lazarus`, `lazarus-bench`). Текст на экране — по-английски.

- `just demo [--cut] [--wait] [--unprotected] [--fill МИБ] [--keep]` — своя машина, отказ её воркера и итог «было →
  стало». Открытое окно показ перед отказом пережидает: точек в нём нет. Код 1 — потеряна подтверждённая запись,
  оборвано соединение или клиент молчит; с `--unprotected` потери не ошибка. Файла в `results/` нет: это показ, а не
  измерение, и цифры с экрана в README не идут. Журнал прогона — в `.lazarus-state/demo/`. С `--keep` ключ ssh остаётся
  там же, команды уборки печатаются.
- `just chaos reboot|cut|vmm [МАШИНА] [--keep-ssh]` — один отказ под уже защищённой машиной. `--keep-ssh` (только `cut`,
  только для показа) оставляет узлу ssh и ARP и печатает команду `tail -f` журнала `lazarus-host`.

На железе не запускалось. *В эмуляции* 26 декабря прошли показ с защитой и без неё, показ с `--fill 200` и подряд все три
отказа `just chaos` под одной машиной; тесты — на подделке (`deploy/test_demo.py`).

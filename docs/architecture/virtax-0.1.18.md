# virtax 0.1.18: что прочитано и проверено

Справка для кода и скриптов вместо памяти. Источники: крейты `virtax*` 0.1.18 (в `~/.cargo/registry/src/*/virtax*-0.1.18`),
пакет `virtax@0.1.18` из npm (там же официальная подделка на TypeScript, `src/testing/control.ts`), документация
docs.virtax.dev, файлы релиза 0.1.18. Пометки: без пометки — прочитано; **[узел]** — проверено на настоящем
`virtax-control` 0.1.18, запущенном без воркеров на машине разработки; **[эмуляция]** — на настоящем virtax 0.1.18 целиком
(control, worker, storage, гостевое ядро), но в виртуалках QEMU без KVM: сначала один узел с пулом в файле, потом кластер
из трёх — control с ingress и пулом NVMe/TCP и два воркера. Поведение там настоящее, а **времена и скорости
недействительны**, поэтому их здесь нет. На железе с KVM не проверено ничего. Чего здесь нет — догадка. Дословные ответы
`vx` из эмуляции — `deploy/run/testdata/vx/`.

## SDK

- `Client::connect(&Api, ApiKey)`; `Client::from_env()` читает `VIRTAX_API` и `VIRTAX_API_KEY`. Адрес или имя без схемы —
  gRPC без TLS на порт **7400, и только на него**; `https://…` — TLS на 443. Другого порта у голого адреса нет: подделка
  слушает `127.0.0.x:7400`.
- Клиент сам идёт за лидером: держит поток `Cluster/Leadership`, оттуда берёт адрес лидера (`Control{name, at}`). Подделке
  нужен этот вызов. Соединение 5 с, с лидером 1 с, паузы между попытками 250 мс … 30 с.
- Ключ — `authorization: Bearer …` в метаданных каждого вызова.
- `machines()`: `get(id)`, `list().on(worker).phase(..)`, `create_oci(boot, Size)`,
  `create_from_point(point, boot_disk)`; у обоих построителей `.name .label .tag .block(Block::new(name, disk))
  .net(Net::new(name, network).address(ip).egress(Egress::Nothing)) .on(worker) .wait()`.
- `machine(id)`: `get()`, `update()` (метки заменяются **целиком**), `stop().force()` / `.grace(d)`,
  `remove()` → `Removed{removed, disks, left}` (диски остаются, если не попросить `.disks(RemoveDisks::All)`),
  `capture()` (`.name .label`, ждать — `.wait()`), `egress(net, Egress)`, `call(service, method, bytes)` — это
  `Inside/Call`, `add_service(UsesService::new(name).config(json))`, `watch()`, `until(phase)`.
- `points().list().of(machine)`; `point(id)`: `get()`, `ready()`, `update()`, `pin().on(worker)`, `unpin()`, `remove()`.
- `disk(id)`: `get()`, `copy().wait()`, `ready()`, `remove()`. `port(id)`: `get()`, `point(Some(Target::new(machine, net,
  port)))`; `ports().list().machine(id)`. `nodes()`, `node(name)`, `network(id)`.
- **Событий в SDK нет.** `Cluster/Events` — через фичу `tool`: `client.services().cluster.clone().events(..)`, сырые типы
  `virtax_control_api::cluster`. Проверено против сервера из серверных трейтов.
- Ошибка — `virtax::Error`: `Invalid`, `Missing`, `Conflict`, `Exhausted`, `Forbidden`, `Unavailable`, `Transport`; внутри
  — варианты с полями. Нам важны: `Missing::{NoSuchMachine, NoSuchPoint, NoSuchDisk}`, `Conflict::{WrongPhase, AddressTaken,
  DiskInUse, DiskHeld, DiskNotLetGo, NotReady, PointFailed}`, `Unavailable::{NoLeader, OutcomeUnknown}`.
  `OutcomeUnknown` — вызов мог исполниться: сначала прочитать, потом повторять.
- Место: `client.pool()` → `Pool{volumes[]: size, used, handed; запас}`, `client.totals()`.
- Типы proto и серверные трейты — `virtax-control-api` (модули `cluster`, `machine`, `point`, `disk`, `port`, `network`,
  `range`, `inside`, …). Трейты с заглушками: реализуются только нужные вызовы, прочие отвечают `Unimplemented`, SDK
  показывает это как «the API does not do this yet». Потоки возвращаются как `tonic::codegen::BoxStream<T>`.

## Машины и точки

- Фазы: `Stopped`, `Running`, `Paused`, `Hibernated`. У машины есть `phase` (что есть) и `wanted` (чего хотят), `on` —
  воркер, `waiting` — почему ещё не так, `from` — точка, с которой она стартует.
- `Capture` отвечает **до** готовности: точка в состоянии `Keeping`, потом `Ready` или `Failed{why}`. Снимок делает воркер;
  если сразу не вышло, пробует ещё. Готова — значит, память и диски в пуле.
- Точка проваливается, если до готовности её машина остановилась, уснула, удалена или её воркер ушёл.
- `Remove` работающей или приостановленной машины — `Conflict::WrongPhase`: сначала `Stop{force}`.
- Новая машина из точки: тип и размер — от точки; загрузочный диск — **копия** диска точки (или тот самый диск, если в него
  больше не писали); каждый блок точки надо дать по имени. Метки и сервисы переходят от точки. Адрес новый, если не задан:
  `Net::address` и `on` есть в `Create`. Копия диска неготовой точки отклоняется.
- Внутри машины из точки новые имя хоста и generation id, ядро подмешивает случайность и переводит часы. `boot_id` ядра при
  этом не меняется — это память ядра. **[эмуляция]** Подтверждено, но с условием: ядро создаёт `boot_id` при первом чтении.
  Если до снимка его никто не читал, у старой и новой машины он разный.
- Адрес, занятый другой сетевой картой в кластере, — `Conflict::AddressTaken`, «another net in the cluster has the address».
- Воркер умер: его машины остаются за ним, фаза — последняя известная. Вернулся — машина с живым процессом продолжает, без
  процесса стартует заново со своих дисков с тем же id и адресом.
- **[эмуляция]** `Stop{force}` машины на мёртвом воркере отвечает сразу, фаза остаётся `running`, а `Remove` после него
  проходит сразу. На живом воркере так нельзя: `WrongPhase`, пока машина не остановлена. У остановленной машины `on` пуст.
- Ограничения: имя 128 символов, меток 64 (ключ 63, значение 255), тегов 64. Слоёв памяти не больше 64 на область, слияние
  начинается с `longest` (по умолчанию 8).
- **[эмуляция]** `Create` из точки называет каждый диск и каждую сетевую карту точки, карту тоже: иначе `conflict`, «the
  devices do not line up with the point the machine is to start from». Тот же IP после `Stop` и `Remove` старой машины
  принимается сразу.
- **[узел]** Создание машины проверяется по порядку: есть ли сервис в конфигурации, есть ли что запускать, готов ли диск
  («it is still being made», `conflict`). Без воркера диски готовыми не становятся.

## Слои: что показала эмуляция

- **64-й слой не отклоняется.** `Capture` отвечает как обычно, но точка навсегда остаётся неготовой и не проваливается:
  воркер пробует раз в 5 с и пишет в журнал «its memory on this worker has 64 layers, as many as a region may have, and
  cannot be frozen once more». Снаружи это видно только по сроку. Удалить старые точки, оставив последнюю готовую, не
  помогает.
- **Полная компактификация работает:** удалили все точки — слои слились, следующий `Capture` дошёл до готовности.
- **Поколения с базовой точкой работают:** 5 поколений по 12 эпох, 66 снимков подряд без остановки. Внутри поколения слияний
  нет, в каждом окне после удаления точек слои уходят. Окно было с паузой перед новым снимком. Не проверено: снимок сразу
  после удаления, 40 эпох в поколении, рост базовой точки за 12 поколений.
- **Цепочка диска не укорачивается никогда.** Каждый `Capture` добавляет слой каждому диску машины, даже если на диск не
  записано ни байта (корень смонтирован «только чтение», счётчики записи стоят). Каждый такой слой держит в пуле не меньше
  одного сегмента, **64 МиБ**, и после удаления точек остаётся. Место возвращается только вместе с диском. ТЗ (§2, §4.4)
  считало, что пустой слой ничего не стоит.
  Расчёт: 4 эпохи в секунду — 256 МиБ пула в секунду, около 15 ГиБ в минуту на один диск. Копия диска цепочку наследует,
  поэтому failover её не сбрасывает. Исключить диск из снимка нельзя: в `Capture` есть только имя, метки и теги.
- **Запас пула:** 5%, но не меньше 64 ГиБ и не больше половины пула. Свободного осталось столько — запись на уже созданные
  диски ждёт, машины зависают при загрузке. Смотреть: `vx cluster pool --json`; слои диска —
  `virtax-control layers <диск>` на control-узле.

## Удержание вывода через точку: что показала эмуляция

Проба, а не наш агент: скрипт с `NFQUEUE` на netlink, правило `iptables-legacy`, Redis, клиент на соседней машине. Один
воркер, поэтому это ещё не эксперименты 2 и 3.

- Ответ клиенту стоял в очереди в момент `Capture`. Старую машину остановили и удалили, новую подняли из точки с тем же IP.
- В новой машине тот же процесс, тот же сокет netlink, те же пакеты в очереди с теми же номерами.
- Пока verdict не дан, клиент не получил ничего. После verdict он получил ответ **в том же TCP-соединении** и работал
  дальше. Данные Redis на месте.

## Failover и возврат воркера: что показала эмуляция

Кластер из трёх узлов, тот же пробный скрипт вместо нашего агента, клиент снаружи через публичный порт. Экспериментов 2 и 5
это не закрывает: нет ни KVM, ни времён.

- **Путь A работает.** Воркер потерял питание, пока ответ клиенту стоял в очереди. После `dead` машину подняли из точки на
  втором воркере с тем же IP: `boot_id` прежний, пакеты в очереди на месте. До выпуска клиент не получил ничего, потом —
  удержанный ответ в том же соединении.
- **Новый воркер не выпускает пакеты соединения, пока клиент сам по нему что-нибудь не пришлёт** (`egress = none`).
  Выпущенное раньше пропадает, дальше ждут таймеры TCP (ADR-0018).
- **Отрезанный воркер** (выключили только сеть) вернулся и сам завершил машину, удалённую без него: VMM закончился, tap
  убран. Её пакетов на ingress после возврата не было. Воркер после потери питания тоже забыл удалённую машину.
- События по порядку: `NodeHealth dead` → `Changed` машины → `MachineRemoved` и `Changed` порта (один `at`) → `DiskCreated` →
  `MachineCreated` → `MachinePhase running` → `Changed` порта.

## События и узлы

- `Cluster/Events{after, follow, machine, node}` — поток `Event{at, time, what}`; `at` растёт, но идёт с пропусками.
  `after = 0` отдаёт историю сначала. **[узел]** У нескольких событий может быть один `at` **[эмуляция]**: снимок — это
  `DiskCreated` и `PointCaptured`, удаление точки — `DiskRemoved` и `PointRemoved`. Продолжать с `after = at` можно, только
  когда разобраны все события с этим `at`.
- `PointCaptured` значит «принято», а не «снято»: в ответе `Capture` точка ещё не готова.
- `what`: `MachineCreated/Removed{machine}`, `MachinePhase{machine, from, to}`, `MachineMoved`, `MachineCalledOff`,
  `DiskCreated/Ready/Removed`, `PointCaptured{point, of}`, `PointReady{point, of}`, `PointFailed{point, of, why}`,
  `PointRemoved`, `NetworkCreated/Removed`, `NodeJoined/Left`, `NodeMembership`, `NodeHealth{node, to}` (`ALIVE = 0`,
  `DEAD = 1`), `NodePlacement`, `LeaderElected`, `Changed`.
- Воркер `dead`, когда молчит `dead_after` секунд (`[cluster]`, по умолчанию 30).
- `Cluster/Nodes` → `controls`, `members` (`Worker` или `Ingress`), `leader`. У воркера `name`, `at`, `membership`, `placement`,
  `health`, память.
- **[узел]** Список узлов с одним control-узлом: `members` пуст, у узла `applies {from: 5, to: 9}`.

## Где смотреть пакеты машины

**[эмуляция]** На воркере машины её исходящий пакет виден в `tcpdump -i any` как `In` на её tap `virtax-x…` (MTU 1450, GSO)
и ещё раз как `In` на `virtax-net0`. Считать надо только строки с tap. Между узлами трафик идёт в Geneve, UDP 6082, через
`virtax-net-tun`. Таблица nft `virtax-net` только маскирует выход наружу.

## Порты и диски

- Публичный порт: `Allocate{range, protocol, address?, port?, to?, from?}` → `PublicPort{id, address, port, to}`,
  `Port/Point{port, to}` меняет цель. Диапазоны — `[[cluster.ranges]]`. **[узел]** порт выдаётся и без цели, и без
  ingress-узла.
- Порт следует за парой «машина и сетевая карта», а не за IP: после failover его надо перевести на новую машину.
  Документация предупреждает, что смена цели рвёт открытые соединения. **[эмуляция]** Если у новой машины те же IP и порт,
  соединение живёт.
- **[эмуляция]** `Remove` машины обнуляет цель её портов в том же событии. **Порт без цели отвечает `RST`**, хотя по
  документации отбрасывает пакеты: программа ingress такой пакет не берёт, и отвечает ядро узла, на интерфейсе которого
  стоит публичный адрес. Порт на остановленную машину молчит, даже если она в другой сети и ни разу не запускалась
  (ADR-0017). Ingress узнаёт о смене цели чуть позже ответа API.
- **[эмуляция]** Без `edge = ["<интерфейс>"]` у `[[ingress]]` порты выделяются, но на соединение отвечает отказ.
  Документация называет ключ необязательным; на одном сервере установщик ставит его сам.
- `Disk/Copy` мгновенный. **[эмуляция]** Копия готового диска готова уже в ответе, события `DiskReady` о ней нет — только
  `DiskCreated`. Пустой диск и диск из образа сначала не готовы; у диска из образа до готовности размер 0 и нет `says`,
  потом 10 ГиБ. Диск, который держит точка, не удалить: `DiskHeld`. Диск машины — `DiskInUse`.
- `Pin{point, on[]}` тянет точку на воркер заранее; нет места — `NoRoomToPin`.

## Host-сервис

- Запуск: программа и её аргументы, потом `--listen=<at>` (только адрес, **без порта**), `--config=<файл JSON>`,
  `--worker=<сокет>`. В окружении — `PATH` и `variables`; секрет — `{ store = "sto_…", name = "…" }`.
- Работает от пользователя `virtax-<имя>`, из `/var/lib/virtax/services/host/<имя>/files`; вывод — в `…/log`. Упал —
  перезапуск через 1 с, потом реже, до 30 с. Переживает рестарт `virtax-worker`. Файлы образа — обычные файлы хоста: нужен
  статический бинарь.
- На сокете `virtax.cluster.Hosted`: `WhoIs{address}` → `Placed` (машина этого воркера; чужой адрес — ошибка «no machine on
  this worker has this address») и `Call` — поток `HostedCallRequest`: первым `start{machine, service, method}`, потом
  `chunk{bytes}`; ответ — поток `HostedChunk{bytes}`. `method` — полный путь, `/lazarus.v1.Guard/Seal`.
- Пакеты машины приходят с её собственным адресом. Правила egress доступ к host-сервису не закрывают. Имени своего воркера
  сервис не узнаёт ниоткуда.

## Guest-сервис

- Файлы образа — в `/virtax/services/<имя>/`, программа стартует оттуда; последний аргумент — путь сокета
  `/run/virtax/services/<имя>.sock`. Из окружения только `PATH`. Корень остаётся корнем приложения: программам нельзя
  рассчитывать на свои библиотеки, поэтому всё статическое, а соседние файлы ищем рядом со своим бинарём.
- Агент обязан отвечать на `virtax.init.Guest` на том же сокете: `Configure{config, machine, why}` (`why`: 0 — старт, 1 —
  сменился конфиг) и `Hook{moment}`: `BEFORE_CAPTURE = 0`, `AFTER_START_FROM_POINT = 1`, `AFTER_WAKE = 2`. В Rust-крейтах этих proto
  нет, взяты из npm-пакета (Apache-2.0).
- На хук даётся 5 с, на все вместе 10 с; не ответил — точка и старт идут дальше.
- Упал — init запускает снова через 1 с, потом реже, до 30 с. Сервис, добавленный работающей машине, стартует в ней за
  секунды. Машина из точки получает те же сервисы и конфиг. `efi`-машинам сервисы не даются.

## Гостевое ядро

- 6.18.66, конфигурация опубликована в релизе (`virtax-guest-linux-source.tar`, `guest/linux/configs/6.18.66/x86-64.config`).
- **Включено:** `NETFILTER_NETLINK_QUEUE`, `NETFILTER_XT_TARGET_NFQUEUE`, `IP_NF_IPTABLES_LEGACY`, `IP_NF_MANGLE`,
  `IP6_NF_MANGLE`, `NF_TABLES`, `NFT_COMPAT`, совпадения `conntrack`, `owner`, `multiport`, `comment`. **Выключено:** `NFT_QUEUE`.
- Вывод: нужен статический `iptables` варианта **legacy** и таблица `mangle`. `nft … queue` ядро не примет. Что очередь
  переживает `Point`, из конфигурации не следует: это эксперимент 3.

## cluster.toml

```toml
[cluster]
dead_after = 12
[[cluster.host_services]]
name = "lazarus-host"
at = "10.64.255.201"
image = "…"
command = ["/lazarus-host"]
config = { ctrl = "…:7600" }
variables = { LAZARUS_TOKEN = { store = "sto_…", name = "lazarus-host" } }
[[cluster.guest_services]]
name = "lazarus-guest"
image = "…"
command = ["/lazarus-guest"]
hooks = ["after-start-from-point", "after-wake"]
```

- `virtax-install up <файл> --dry-run` проверяет файл целиком и не ходит ни на один сервер: им проверяем шаблон без стенда.
  Он всё же создаёт секреты в `.virtax-state/`.
- Смена сервисов при `up` перезапускает control-узлы и по очереди освобождает воркеры. На одном сервере освобождать некуда:
  машины надо остановить.
- Пул-файл — только для кластера с одним воркером. Для двух нужны NVMe over TCP или бакет.

## vx

- `vx machine create DISK --name N --net eth0=NET[:IP] --service S --config 'S=JSON' --on W --wait --json -- cmd`; из точки —
  `--point PNT`. `vx machine capture M --json`, `vx point wait|get|remove|pin`, `vx disk copy|from-image|wait`,
  `vx machine stop M --force`, `vx machine remove M`, `vx machine services M S… --config 'S=JSON'` (весь список заново),
  `vx port allocate RANGE tcp --to M:eth0:PORT`, `vx port route PRT --to M:eth0:PORT` (в API это `Port/Point`).
- `vx machine call M SERVICE /pkg.Service/Method`: байты запроса в stdin, ответа — в stdout.
- `vx cluster events [--after N] [--node N] [--machine M] --json` — по строке JSON на событие, без `--after` — с этого момента.
  `vx node list --json` → `controls`, `members[]` с `health`.
- `--json` отказа — в **stderr**: `{"failure": "conflict", "reason": "…"}`. Коды выхода **[узел]**: 0 — успех, 2 — `invalid`,
  3 — `missing`, 4 — `conflict`. `… wait` пишет ход ожидания в stderr и при успехе.
- **[эмуляция]** `vx disk create 1GiB --name X`; `vx disk from-image <образ> --credentials <rgc_…>`, доступ к реестру —
  `vx registry-credential create <хост> --username U --password-stdin`; `vx machine create … --command <слово>`;
  `vx machine wait M stopped`; `vx port release PRT` (`port remove` нет), `vx port route PRT` без `--to` снимает цель.
  `vx machine remove` отвечает `{"disks": [удалённые], "left": [оставшиеся], "removed": id}`.

## Локальный узел управления

`virtax-control` из релиза 0.1.18 запускается на обычной машине без KVM и воркеров: хватает `control.toml` с `[common]`
(`kek`, `node_key`, `controls`) и `[own]` (`name`, `at`, `listen`, `keep`). На нём сверяются вызовы, которым не нужен воркер:
узлы, сети, порты, события, доступ, отказы. Лицензия ядра virtax — PolyForm Noncommercial: в репозиторий бинарники не кладём.

## Чего не знаем

- Как снаружи увидеть, что слияние закончилось: сейчас — только по тому, что следующая точка стала готовой.
- Сколько длится пауза `Capture`: поля в API нет, меряем снаружи.
- Видно ли в событиях, что VMM упал и машина стартовала заново: у события есть только фазы.
- Сколько длится каждый шаг failover и сколько ingress не знает о новой цели порта.
- Сколько проходит между готовностью точки и событием `PointReady`.

# Модуль fake: что есть

С virtax 0.1.18 сверены только вызовы, которым не нужен воркер (`tests/control.rs`, на `virtax-control`, 26 декабря);
остальное проверено только тестами модуля.

- `Machine`: `Create` (образ или точка, `on`, адрес, сеть), `Get`, `List`, `Update`, `Stop`, `Remove`, `Capture`, `Egress`,
  `Unplug` (только сетевые карты); `Inside/Services`, `Inside/Call`.
- Гость — только `lazarus-guest`: сервис в списке работающей машины; init зовёт `Configure`, после старта из точки —
  `Hook{AFTER_START_FROM_POINT}`. Без сокета это гость в памяти с правилами `Guard` из `guard-guest-host-ctrl.proto`;
  `boot_id` живёт с памятью машины, `run` — с агентом. Память снимается через `taken` после `Capture`; у настоящего агента не
  снимается. `Door.Dirty` и хука `BEFORE_CAPTURE` нет.
- Отказ `WrongPhase` машине между фазами несёт `toward`. Замороженный диск точки — без имени, меток и тегов.
- `reboot_guest` теряет все неготовые точки, и уже снятые (после `taken`, и после `outlive_machine`), — догадка: в
  эмуляции видели только отказ VMM встать на паузу, то есть точку ещё не снятую.
- Застрявшая (`strand`): `running` с `waiting`, событий нет; вызов в неё — `NoSuchCaller`, `WhoIs` её называет; точки не
  готовятся; `Stop` меняет только `wanted`: `Remove` пройдёт лишь на мёртвом воркере.
- Сеть с `range`: без адреса — наименьший свободный с первого, кончились — `NoAddressFree`; адрес вне `range`,
  первый, второй и последний не назвать (`NotOfTheNetwork`).
- `Disk`: `FromImage`, `Create`, `Copy`, `Get`, `List`, `Ready`, `Remove`. `Point`: `Get`, `List`, `Ready`, `Update`, `Pin`, `Unpin`,
  `Remove`. Копия диска, с которым работает машина, добавляет ему слой (эмуляция, 25 декабря); копия закрытого — нет.
  `Port`: `Allocate`, `Get`, `List`, `Update`, `Point`. `Network`: `Create`, `Get`, `List`, `Remove`.
- `Cluster`: `Nodes` (с `health`), `Leadership`, `Pool`, `Events` (`after`, `follow`, `machine`, `node`; номера с
  пропусками, у событий одного коммита номер общий: продолжать с `after` можно только после всех).
- Отказы, события, порты и слои — по увиденному на virtax 0.1.18 в эмуляции (`virtax-0.1.18.md`,
  `deploy/run/testdata/vx/`), но не все: часть отказов взята из SDK и подделки из npm и на virtax не видана.
- Прочее — `Unimplemented`. Пределы имён, меток и правил egress и сам `range` сети не проверяются.

Ещё из источников: `NoSuchCaller` — `hosted.proto`; у вызова гостя неработающей машины `WrongPhase`, у `efi`-машины
`NoInit` — из SDK (`machines.rs`, `exec` и `call`).

## Сверка с настоящим узлом управления

`cargo test -p lazarus-fake-virtax --test control`: сети, порты, диски, метки, события и отказы. На подделке — всегда,
против записи `tests/control.txt`. С `LAZARUS_TEST_VIRTAX` (адрес) и `LAZARUS_TEST_VIRTAX_KEY` тот же сценарий идёт и на
этом узле и сравнивается построчно; без них тест зелёный и пишет в stderr, что сверки не было. Узел нужен свежий, с
диапазоном портов `public` = `203.0.113.1/32`. Расхождение — ошибка подделки.

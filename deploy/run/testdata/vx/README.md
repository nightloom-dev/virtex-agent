# Ответы настоящего vx 0.1.18

Записаны в эмулированном кластере (QEMU без KVM) 23–24 декабря, чтобы подставной `vx` в тестах скриптов отвечал как
настоящий. `<имя>.out` — stdout, `<имя>.err` — stderr; файла нет — вывода не было. Правлено только две вещи: адреса узлов
заменены на блок для документации, из окружения образа оставлен `PATH`. Времена событий ничего не значат.

| Имя | Код | Команда | Что в нём |
| --- | --- | --- | --- |
| `cluster-pool` | 0 | `vx cluster pool --json` | запас и место, отданное воркерам, в байтах |
| `cluster-version` | 0 | `vx cluster version --json` | все узлы одной сборки |
| `disk-copy` | 0 | `vx disk copy dsk_166e1fc09cdb203d4c42 --name lab-t2 --json` | готова сразу |
| `disk-copy-not-ready` | 4 | `vx disk copy dsk_c415552365d9b0cf591d --name lab-y --json` | отказ: диск ещё создаётся |
| `disk-create` | 0 | `vx disk create 1GiB --name lab-x --json` | пустой диск, ещё не готов |
| `disk-from-image` | 0 | `vx disk from-image registry.example/lab:2 --name lab-img --credentials rgc_816102cb6278825de079 --json` | ещё не готов, размер 0 |
| `disk-get-missing` | 3 | `vx disk get dsk_00000000000000000000 --json` | отказ: диска нет |
| `disk-remove` | 0 | `vx disk remove dsk_c415552365d9b0cf591d --json` |  |
| `disk-wait` | 0 | `vx disk wait dsk_d5f77b985941abf177e2 --json` | диск из образа |
| `disk-wait-empty` | 0 | `vx disk wait dsk_c415552365d9b0cf591d --json` | он же, готов |
| `machine-capture` | 0 | `vx machine capture mch_d3330b59bee9a8d00cdd --name lab-t1 --label lazarus=exp --json` | точка ещё не готова |
| `machine-create` | 0 | `vx machine create dsk_749d753326874d26b061 --name lab-m --cpus 1 --memory 256M --net eth0=net_929ebb80f664859d1990:10.140.0.50 --egress eth0=none --on worker-1 --command /main.sh --json` | `wanted` — `running`, фаза ещё `stopped` |
| `machine-create-from-point` | 0 | `vx machine create dsk_3d19a8df1b646a5ff2bf --point pnt_90008b96a8a72e57a34b --name lab-m --net eth0=net_929ebb80f664859d1990:10.140.0.50 --egress eth0=none --on worker-0 --json` | на другом воркере, прежний IP |
| `machine-get-missing` | 3 | `vx machine get mch_d3330b59bee9a8d00cdd --json` | отказ: машины нет |
| `machine-get-running` | 0 | `vx machine get mch_d3330b59bee9a8d00cdd --json` |  |
| `machine-get-stopping` | 0 | `vx machine get mch_d3330b59bee9a8d00cdd --json` | после `stop --force`, фаза ещё `running` |
| `machine-list` | 0 | `vx machine list --json` | работающие и остановленные |
| `machine-remove` | 0 | `vx machine remove mch_d3330b59bee9a8d00cdd --json` | диск остался: `left` |
| `machine-remove-running` | 4 | `vx machine remove mch_d3330b59bee9a8d00cdd --json` | отказ: фаза `running` |
| `machine-stop` | 0 | `vx machine stop mch_d3330b59bee9a8d00cdd --force --json` | только `wanted`, фазы нет |
| `machine-wait-stopped` | 0 | `vx machine wait mch_d3330b59bee9a8d00cdd stopped --json` | поля `on` нет |
| `network-create` | 0 | `vx network create --name lab --range 10.140.0.0/24 --json` |  |
| `node-list-cluster` | 0 | `vx node list --json` | control, ingress и два воркера |
| `node-list-dead` | 0 | `vx node list --json` | один воркер `dead` |
| `node-list-single` | 0 | `vx node list --json` | один сервер: control и один воркер |
| `point-list` | 0 | `vx point list --json` |  |
| `point-pin` | 0 | `vx point pin pnt_c783fb0190a95811fca7 --on worker-2 --json` | `pinned`: ещё едет; потом `on` — `["worker-2"]`, а `waiting` нет |
| `point-remove` | 0 | `vx point remove pnt_1ad306f9754b8906186d --json` |  |
| `point-wait` | 0 | `vx point wait pnt_1ad306f9754b8906186d --json` | готовая точка |
| `port-allocate` | 0 | `vx port allocate ports tcp --name lab-t --to mch_d3330b59bee9a8d00cdd:eth0:6379 --json` | сразу с целью |
| `port-get-no-target` | 0 | `vx port get prt_f9f2f6dfccdff71be789 --json` | цели нет: поля `to` нет |
| `port-release` | 0 | `vx port release prt_f9f2f6dfccdff71be789 --json` |  |
| `port-route` | 0 | `vx port route prt_bb6339621126b4097064 --to mch_d3330b59bee9a8d00cdd:eth0:6379 --json` | новая цель |
| `events-failover` | — | `vx cluster events --after 139 --json` | снимок, смерть воркера и подъём на другом: по строке JSON на событие |
| `worker-taps` | — | `journalctl -u virtax-worker -o cat \| grep "the tap carries its net"` | не `vx`: сетевые карты двух машин в журнале воркера, цветные |
| `vmm-captures` | — | `grep -h "state is taken" /run/virtax/vmm/*.log` | не `vx`: пять снимков одной машины в журнале VMM, цветные, как в файле |
| `worker-merge` | — | `journalctl -u virtax-worker -o cat` | не `vx`: слияние слоёв памяти, 25 декабря; дословно, кроме id |
| `worker-freeze` | — | — | **не записана, а составлена**: известно лишь, что снимок виден там же строками `order=Freeze`; где в них id диска — догадка |
| `guest-gaps` | — | `cat /tmp/gaps` в машине | не `vx`: десять строк подряд от `gaps.pl 20`, пока шли `Capture`; короткие — очередь к процессору |

# Сдача на virtax Holiday Hackathon

Форму отправляет человек: https://virtax.dev/hackathon/submit/. Сдавать можно повторно, засчитывается последняя версия.
План — 1 января; 2 января до 22:59 UTC — только исправления.

## Описание для формы

До 3000 символов, проверка — команда ниже. Устройство сверено с `docs/architecture/`; изменилось оно — меняется и текст.
Вместо `[…]` — числа из `results/` (ADR-0009: нет файла — нет числа), откуда какое — в таблице. Чего не успели, то
вычёркиваем, а не обещаем.

<!-- description:start -->
Lazarus keeps an unmodified virtax machine alive when the worker under it dies. Redis with persistence off, Postgres on tmpfs and an open SSH session with vim continue on another worker with the same memory, the same processes and the same TCP connections.

On its own, virtax takes the machines of a dead worker down until the worker comes back, and their memory is gone. Lazarus adds Remus-style fault tolerance from the outside, through the public API. virtax itself is not patched.

How it works. A guest service holds every outgoing packet in NFQUEUE. A controller seals the current epoch, calls Machine/Capture and waits until the point is ready. Only then does it release that epoch's packets, so a client never sees a reply whose state could still be lost. When the cluster declares the worker dead, the controller points the public ports at a stopped spare machine, removes the old machine, copies its disks from the last confirmed point, starts a new machine from that point with the same address on another worker, moves the ports to it and lets it speak. The guest kernel still has the TCP state, so connections carry on.

What it uses under the hood: points and captures, disk copies, public ports, machine addresses and labels, cluster events, a host service (WhoIs and Hosted.Call) and a guest service with hooks. The controller has no database: after a restart it reads its state back from labels.

The hard parts:
- Epoch boundaries. A capture goes ahead even when a hook does not answer, so epochs are sealed with an explicit call, and an agent that restarted holds everything until the controller has checked it.
- Split brain. A partitioned worker keeps running the old machine, but nothing leaves it: output needs a release from the controller, and the old machine never gets another one.
- Ports. A public port with no machine behind it answers with a reset, which kills the connections we want to save. A port that points at a stopped machine is silent, and clients simply retry.
- The 64-layer limit. A live point keeps its memory layers from being merged, so long runs need short compaction windows. We measure them and report them.

Results on [hardware]: [N] worker failures under load, [0] acknowledged writes lost outside compaction windows, [N] lost inside them, [N] machines lost in a full compaction, [N of N] TCP connections with keepalive survived. Recovery p50 [X] s, p95 [X] s with dead_after = [X] s. Time under protection, under load: [X]%. Added latency per reply: p50 [X] ms, p99 [X] ms.

Limits: oci machines only; a failure inside a compaction window loses the writes of the current generation, and inside a full compaction (one window in twelve, and often the first after a failover) the machine itself; outbound connections opened by the machine do not survive; one controller and one ingress node.

Everything was built during the hackathon. The repository has the setup, the verifier and the raw results.
<!-- description:end -->

```bash
sed -n '/^<!-- description:start/,/^<!-- description:end/p' docs/state/SUBMISSION.md | sed '1d;$d' | wc -m
```

| Место в тексте | Откуда |
| --- | --- |
| hardware | `hardware` в шапке отчёта того же прогона |
| worker failures, writes lost, machines lost, connections, recovery, `dead_after` | отчёт серии `just bench` (AC-7, 8, 10): `faults`, `losses.outside` и `losses.in_window`, `lost_machines` (A-48), `connections`, `rto`. Потери вне окон — вместе с невыясненными, как считает сам отчёт |
| time under protection | soak (AC-13); в отчёте серии — `protected_share` |
| added latency | кривая (AC-14): разница с прогоном без защиты при рабочем окне коалесцинга |

## Чек-лист

Заранее, это может только человек:

- [ ] Регистрация: https://virtax.dev/hackathon/#register — имя, email и GitHub каждого, контактное лицо и его страна
- [ ] Каждый участник — в `#virtax-hackathon` в Discord boxd; звезда `boxd-sh/virtax`
- [ ] Спросить в Discord: разрешён ли AI при разработке; можно ли выплатить приз в страну контактного лица
- [ ] Лицензия репозитория выбрана (предлагаем Apache-2.0); под кем публиковать образы в `ghcr.io`

Перед отправкой:

- [ ] README: таблица результатов заполнена из `results/`, железо названо, статус «work in progress» снят
- [ ] Посторонний прошёл по README и `just demo` до failover (AC-16)
- [ ] Ключей, адресов серверов и `.virtax-state/` нет ни в файлах, ни в истории (AC-17):
  `gitleaks git --log-opts=--all .`
- [ ] Видео не длиннее 3:00, ссылка открывается в приватном окне без входа, каждое число в нём — из `results/` (AC-18)
- [ ] В описании не осталось `[…]`, в нём не больше 3000 символов

В форме: название команды (до 60 символов) и email — как при регистрации, адрес репозитория, ссылка на видео, описание;
ссылка на демо не обязательна.

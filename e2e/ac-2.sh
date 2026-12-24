#!/usr/bin/env bash
# AC-2: агент упал или очередь переполнилась — наружу ничего лишнего, соединения клиентов живут дальше.
# shellcheck source=e2e/lib.sh
. "$(dirname "$0")/lib.sh"
: "${AC2_SOCKETS:=350}" # по 200 пакетов: больше ~220 однобайтовых датаграмм один сокет в очереди не держит

# Адрес — из той же сети, но ничей: пакеты уходят в очередь и дальше воркера не нужны. nice — чтобы поток не отнимал
# процессор у init: на медленной машине virtax иначе теряет с ней связь.
flood() {
    guest "$MACHINE" "nice -n 19 bash -c 'for i in \$(seq $AC2_SOCKETS); do
dd if=/dev/zero bs=1 count=200 2>/dev/null >/dev/udp/${ADDRESS%.*}.250/9; done'"
}

e2e_start ac-2
need_tcpdump "$(worker_node "$PLACE")"
machine_up
wire_start
protect
load_start redis --to "$TARGET" --clients 4
epoch_reach 5
lazarus status --json >"$RUN/before.json"

# Контроллер на паузе: застань смерть агента Release на середине, пакеты уже ушли бы, а EpochDone о них не было бы.
ctrl_pause
sleep "$E2E_SETTLE_S"
agent_kill "$MACHINE" || die "агент не убит: $(<"$VX_ERROR")"
gone=$(ctrl_clock)
ctrl_resume
within "$E2E_WAIT_S" "агент снова отвечает" guard "$MACHINE" Status
back=$(ctrl_clock)
more_epochs 5

ctrl_pause
flood
ctrl_resume
within "$E2E_WAIT_S" "переполнение в Status" unit_is '.counters.packets_dropped > 0'
more_epochs 3
load_stop
quiet
wire_stop
journal
same=()
if load_whole; then same=(--same-connection); fi
verdict ac2 "$RUN"/{events.jsonl,packets,tcpdump.log,before.json,status.json} \
    --ahead "$AHEAD" --gone "$gone,$back" "${same[@]}"

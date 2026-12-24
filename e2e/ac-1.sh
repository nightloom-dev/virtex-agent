#!/usr/bin/env bash
# AC-1: ответ клиенту уходит только после PointReady его эпохи; пока выводу неоткуда взяться, снимков нет.
# shellcheck source=e2e/lib.sh
. "$(dirname "$0")/lib.sh"
: "${AC1_EPOCHS:=60}" # в ACCEPTANCE — не меньше 40 подряд
: "${AC1_IDLE_S:=60}"

e2e_start ac-1
need_tcpdump "$(worker_node "$PLACE")"
machine_up
wire_start
protect
load_start redis --to "$TARGET" --clients 4
epoch_reach "$AC1_EPOCHS"
load_stop
quiet
from=$(ctrl_now)
sleep "$AC1_IDLE_S"
to=$(ctrl_now)
# Журнал обязан продолжиться после простоя: иначе «снимков не было» ничего не значит.
load_start redis --to "$TARGET" --clients 4
more_epochs 3
load_stop
quiet
wire_stop
journal
verdict ac1 "$RUN"/{events.jsonl,packets,tcpdump.log} --ahead "$AHEAD" --idle "$from,$to"

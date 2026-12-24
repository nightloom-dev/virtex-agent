#!/usr/bin/env bash
# AC-5: работа дольше предела в 64 слоя — не меньше 15 поколений подряд, среди них полная компактификация.
# shellcheck source=e2e/lib.sh
. "$(dirname "$0")/lib.sh"
: "${AC5_WINDOWS:=16}"
: "${AC5_LIMIT_S:=3600}"

e2e_start ac-5
pool_has $((AC5_WINDOWS * 40)) "$PLACE"
machine_up
protect
load_start redis --to "$TARGET" --clients 8 --value-bytes 1024
loaded_until "$AC5_LIMIT_S" "$AC5_WINDOWS поколений" ".counters.windows >= $AC5_WINDOWS and .window == null"
load_stop
journal
verdict ac5 "$RUN"/{events.jsonl,status.json}

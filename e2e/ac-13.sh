#!/usr/bin/env bash
# AC-13: час непрерывной нагрузки под защитой — ни одного отказа Capture, под гарантией не меньше 90 % времени.
# Включён плановый переезд (ADR-0023) — он обязан случиться и вернуть место в пуле.
: "${AGENT_MEMORY:=1G}" # рядом с Redis в машине Postgres и sshd
# shellcheck source=e2e/cost.sh
. "$(dirname "$0")/cost.sh"
: "${AC13_MINUTES:=60}"
: "${AC13_GAP_MS:=1}" # короче трёх таких шагов остановка машины не видна

e2e_start ac-13
moving=$(relocate_epochs)
demo_up # переезжает только машина, которая не пишет на диск: образ Redis с агентом пишет при каждом запуске, demo — нет
cost_start true
gaps_start "$MACHINE" "$AC13_GAP_MS"
protect
# Каждая запись — новый ключ, и за час все они должны поместиться в память машины: значения короткие, запись с паузой.
cost_load $((AC13_MINUTES * 60)) --clients 8 --value-bytes 64 --pause-ms 20
guest "$(unit .machine)" 'cat /tmp/gaps' >"$RUN/gaps.txt" || rm "$RUN/gaps.txt"
cost_report soak "$RUN"
judge_report AC-13 "${RESULT%.md}.json" --minutes "$AC13_MINUTES" \
    --relocate "$moving" --events "$RUN/events.jsonl" --unit "$MACHINE"

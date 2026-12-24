#!/usr/bin/env bash
# AC-6: машина умерла, а воркер жив — контроллер заменил её машиной из последней готовой точки, подтверждённое цело.
# Соединения при этом могут порваться, поэтому на каждый отказ — своя нагрузка.
# shellcheck source=e2e/lib.sh
. "$(dirname "$0")/lib.sh"
# shellcheck source=deploy/run/faults.sh
. "$ROOT/deploy/run/faults.sh"

# Перезагрузка быстрее dead_after: кластер считает воркер живым и сам запускает машину с диска, с новым boot_id.
# shellcheck disable=SC2317 # её зовёт failover
reboot_fast() { fault_reboot "$1" | jq -c '.kind = "reboot-fast"'; }
# health_follow ВОРКЕР — в $RUN/health раз в секунду: живым ли его считает кластер. Кончает вместе со скриптом.
health_follow() {
    while kill -0 $$ 2>/dev/null; do
        vx node list --json 2>/dev/null | jq -r --arg name "$1" '.members[] | select(.name == $name) | .health' || true
        sleep 1
    done >"$RUN/health" &
    HEALTH=$!
}

e2e_start ac-6
run_meta "$RUN" true
machine_up
protect
clock_follow "$RUN/clock.jsonl"
load_start redis --to "$TARGET" --clients 4
failover fault_vmm "$(unit .machine)"
load_stop
count=1
if [[ $LAZARUS_LAYOUT == cluster ]]; then
    load_start redis --to "$TARGET" --clients 4
    worker=$(unit .worker)
    health_follow "$worker"
    failover reboot_fast "$(worker_node "$worker")"
    kill "$HEALTH"
    [[ -s $RUN/health ]] || die "неизвестно, счёл ли кластер воркер мёртвым"
    ! grep -qx dead "$RUN/health" || die "воркер перезагружался дольше dead_after: увеличь его на время прогона"
    node_back "$(worker_node "$worker")" "$E2E_WAIT_S"
    load_stop
    count=2
fi
identity
journal
code=0
verdict chain "$RUN/events.jsonl" --count "$count" --same "$RUN/machine.jsonl" || code=1
losses || code=1
exit "$code"

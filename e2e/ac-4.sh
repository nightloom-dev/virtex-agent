#!/usr/bin/env bash
# AC-4: пять отказов воркера подряд, ни одного действия человека — та же машина на другом воркере, подтверждённое цело.
: "${AGENT_MEMORY:=1G}" # рядом с Redis в машине Postgres и sshd
# shellcheck source=e2e/lib.sh
. "$(dirname "$0")/lib.sh"
# shellcheck source=deploy/run/faults.sh
. "$ROOT/deploy/run/faults.sh"
: "${AC4_FAILURES:=5}"

e2e_start ac-4
[[ $LAZARUS_LAYOUT == cluster ]] || die "нужен кластер: на одном сервере машину поднимать негде"
run_meta "$RUN" true
demo_up
protect
clock_follow "$RUN/clock.jsonl"
load_start redis --to "$TARGET" --clients 4 --pause-ms 250
load_start ssh --to "$SHELL_AT" --user root --key "$KEY"
for ((n = 1; n <= AC4_FAILURES; n++)); do
    node=$(worker_node "$(unit .worker)")
    failover fault_reboot "$node"
    node_back "$node" "$E2E_WAIT_S" # станет резервным: его и ждёт следующий failover
done
load_alive
identity
load_stop
journal
code=0
verdict chain "$RUN/events.jsonl" --count "$AC4_FAILURES" --same "$RUN/machine.jsonl" --moved || code=1
losses || code=1
exit "$code"

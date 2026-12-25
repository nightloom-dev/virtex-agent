#!/usr/bin/env bash
# AC-11: остальные строки матрицы отказов, SPEC §4.6. host — упал lazarus-host; pool — пул закрыт на обоих воркерах;
# standby — умер резервный воркер; ctrl — lazarus-ctrl упал посреди failover. Без аргумента — все по очереди, у каждой
# своя машина и свой файл результата.
# shellcheck disable=SC2317 # функции отсюда зовут по имени
if (($# == 0)); then
    code=0
    for row in host pool standby ctrl; do "$0" "$row" || code=1; done
    exit "$code"
fi
# shellcheck source=e2e/lib.sh
. "$(dirname "$0")/lib.sh"
# shellcheck source=deploy/run/faults.sh
. "$ROOT/deploy/run/faults.sh"
: "${AC11_SHUT_S:=20}" # пул закрыт меньше, чем терпят клиенты (ADR-0018)
: "${AC11_CUT_S:=120}" # с запасом дольше dead_after

judge() { verdict "$@" || code=1; }
# Строки, где защита не прерывается, обещают и целые соединения.
calm() {
    load_stop
    load_whole || { printf 'НАРУШЕНИЕ: оборвались соединения клиентов\n' | tee -a "$RESULT" && code=1; }
}

row_host() {
    fault_host "$NODE" >>"$RUN/faults.jsonl"
    more_epochs 5
    within "$E2E_WAIT_S" "lazarus-host на $NODE снова на связи" host_linked
    calm
    journal
    judge stay "$RUN/events.jsonl"
}

host_linked() {
    lazarus status --json "$MACHINE" |
        jq -e '.units[0] as $u | any(.workers[]; .name == $u.worker and .linked)' >/dev/null
}

row_pool() {
    local before after
    before=$(ctrl_clock)
    fault_pool "$AC11_SHUT_S" >>"$RUN/faults.jsonl"
    after=$(ctrl_clock)
    sleep "$AC11_SHUT_S"
    more_epochs 5
    calm
    quiet
    wire_stop
    journal
    judge pool "$RUN"/{events.jsonl,packets,tcpdump.log} --ahead "$AHEAD" \
        --shut "$after,$((before + AC11_SHUT_S * 1000000))"
}

row_standby() {
    local node
    node=$(worker_node "$(unit .standby)")
    fault_cut "$node" "$AC11_CUT_S" >>"$RUN/faults.jsonl"
    within "$AC11_CUT_S" "тревога о резервном воркере" unit_is '.alarm != ""'
    printf 'тревога: %s\n' "$(unit .alarm)" >>"$RESULT"
    more_epochs 5
    ! unit_is '.alarm == ""' || die "тревога снята, а эпохи без резервного воркера не проверены: увеличь AC11_CUT_S"
    node_back "$node" "$E2E_WAIT_S"
    within "$E2E_WAIT_S" "тревога снята: $node вернулся" unit_is '.alarm == ""'
    calm
    journal
    judge stay "$RUN/events.jsonl"
}

# Журнал первого запуска умрёт вместе с ним — пишем его по ходу. По нему же видно середину failover.
row_ctrl() {
    lazarus events --follow >"$RUN/first.jsonl" &
    FOLLOW=$!
    failover reboot_and_crash "$NODE"
    node_back "$NODE" "$E2E_WAIT_S"
    identity
    load_stop
    journal
    cat "$RUN/first.jsonl" "$RUN/events.jsonl" >"$RUN/both.jsonl"
    mv "$RUN/both.jsonl" "$RUN/events.jsonl"
    judge chain "$RUN/events.jsonl" --count 1 --runs 2 --midway --same "$RUN/machine.jsonl" --moved
}
reboot_and_crash() {
    local left=$((E2E_WAIT_S * 10))
    fault_reboot "$1"
    until jq -e 'select(.failover.step == "VERDICT")' "$RUN/first.jsonl" >/dev/null 2>&1; do
        ((left-- > 0)) || die "не дождались: контроллер счёл воркер мёртвым"
        sleep 0.1 # весь failover — секунды
    done
    ssh_node control 'sudo -n systemctl kill --signal=KILL lazarus-ctrl' # поднимет его systemd
}

[[ $1 =~ ^(host|pool|standby|ctrl)$ ]] || die "строки '$1' нет: host, pool, standby или ctrl"
e2e_start "ac-11-$1"
[[ $LAZARUS_LAYOUT == cluster ]] || die "нужен кластер: отказы резервного воркера и общего пула"
[[ $1 != pool ]] || need_tcpdump "$(worker_node "$PLACE")"
run_meta "$RUN" true
machine_up
[[ $1 != pool ]] || wire_start
protect
clock_follow "$RUN/clock.jsonl"
load_start redis --to "$TARGET" --clients 4
within "$E2E_WAIT_S" "защита и живой резервный воркер" standby_ready
more_epochs 5
code=0
"row_$1"
losses || code=1
exit "$code"

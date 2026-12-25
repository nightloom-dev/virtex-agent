#!/usr/bin/env bash
# AC-9: воркер с машиной отрезан от сети дольше, чем длится failover, и вернулся в неё. Старая машина не отдала наружу
# ни пакета, клиентов обслуживает новая, вернувшийся воркер старую завершил.
# shellcheck disable=SC2317 # функции отсюда зовут по имени
# shellcheck source=e2e/lib.sh
. "$(dirname "$0")/lib.sh"
# shellcheck source=deploy/run/faults.sh
. "$ROOT/deploy/run/faults.sh"
: "${AC9_CUT_S:=120}" # с запасом дольше dead_after и failover: раньше срока сеть узлу не вернуть

# cut_off УЗЕЛ — отрезать. AWAY — когда узла точно нет: он уже замолчал, а его таймер, заведённый позже первой отметки,
# ещё не сработал.
cut_off() {
    local before
    before=$(ctrl_clock)
    fault_cut "$1" "$AC9_CUT_S"
    AWAY=$(ctrl_clock),$((before + AC9_CUT_S * 1000000))
}
old_gone() { [[ $(vmm_at "$NODE" "$MACHINE") == - ]]; }

e2e_start ac-9
[[ $LAZARUS_LAYOUT == cluster ]] || die "нужен кластер: на одном сервере воркер от control не отрезать"
need_tcpdump control
run_meta "$RUN" true
machine_up
[[ $(vmm_at "$NODE" "$MACHINE") =~ ^[0-9]+$ ]] || die "$NODE: процесса машины не видно, его конец не узнать"
ingress_start "$NODE"
protect
clock_follow "$RUN/clock.jsonl"
load_start redis --to "$TARGET" --clients 4
failover cut_off "$NODE"
node_back "$NODE" "$E2E_WAIT_S"
within "$E2E_WAIT_S" "$NODE завершил старую машину" old_gone
more_epochs 5
load_alive
identity
load_stop
wire_stop
journal
code=0
verdict chain "$RUN/events.jsonl" --count 1 --same "$RUN/machine.jsonl" --moved || code=1
verdict ac9 "$RUN"/{events.jsonl,packets,tcpdump.log} --machine "$ADDRESS" --away "$AWAY" || code=1
losses || code=1
exit "$code"

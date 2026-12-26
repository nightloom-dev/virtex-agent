#!/usr/bin/env bash
# just demo [--cut] [--wait] [--unprotected] [--fill МИБ] [--keep] — failover одной командой (AC-16, SPEC §8). Это показ, а
# не измерение: в results/ ничего не пишет, журнал прогона — в .lazarus-state/demo/. Всё на экране — по-английски (A-47).
# shellcheck disable=SC2317 # функции отсюда зовут по имени
: "${AGENT_MEMORY:=1G}" # рядом с Redis в машине Postgres и sshd
# shellcheck source=deploy/run/unit.sh
. "$(dirname "$0")/unit.sh"
: "${DEMO_RUN_S:=5}"   # столько нагрузка работает на глазах до отказа
: "${DEMO_SPARE:=640}" # эпох по 64 МиБ должно быть свободно в пуле (A-37), как у bench
REDIS_CLIENTS=4    # номера 1…4 в истории; за ними — читатель итоговой сверки, он не клиент
DIE_PREFIX=error
exec 3>&1              # экран: stdout некоторых шагов уходит в файлы

KIND=reboot WAIT='' PROTECT=1 FILL=0 KEEP='' DONE='' WATCH=''
while (($#)); do
    case $1 in
        --cut) KIND='cut' ;;
        --wait) WAIT=1 ;;
        --unprotected) PROTECT='' ;;
        --keep) KEEP=1 ;;
        --fill)
            [[ ${2:-} =~ ^[1-9][0-9]*$ ]] || die "usage: --fill MIB, got '${2:-}'"
            FILL=$2
            shift
            ;;
        *) die "usage: just demo [--cut] [--wait] [--unprotected] [--fill MIB] [--keep], got '$1'" ;;
    esac
    shift
done
# Вдвое против данных и ещё место Postgres, sshd и нагрузке.
((FILL * 2 + 512 <= 1024)) || AGENT_MEMORY=$((FILL * 2 + 512))M

tell() { printf '%s\n' "$*" >&3; }

# --- живая строка -----------------------------------------------------------------------------------------------------

# screen — где машина сейчас и сколько прошло от отказа. В терминале строка перерисовывается, иначе — по строке на смену.
SHOWN=''
shopt -s extglob # для +([0-9]) ниже
screen() {
    local now since='-' down
    if [[ -n $PROTECT ]]; then
        now=$(unit '"phase \(.state)  epoch \(.epoch)  worker \(.worker)"' 2>/dev/null) || now='phase ?'
    else
        now="phase UNPROTECTED  worker $ON ($(health_sample "$ON"))"
    fi
    if [[ -s $RUN/faults.jsonl ]]; then
        down=$(jq -s '.[-1].to_us - 500000' "$RUN/faults.jsonl")
        since=$(seconds $(($(now_us) - down)))
    fi
    if [[ -t 3 ]]; then
        printf '\r\033[K%s  since failure: %s' "$now" "$since" >&3
    elif [[ ${now/ epoch +([0-9])/} != "$SHOWN" ]]; then
        tell "$now  since failure: $since"
    fi
    SHOWN=${now/ epoch +([0-9])/}
}
seconds() { awk -v us="$1" 'BEGIN { printf "%.1f s", us / 1e6 }'; }
watch_start() {
    (
        trap - ERR
        while kill -0 $$ 2>/dev/null; do
            screen || true
            read -rt 0.5 <> <(:) || true # пауза по настоящим часам
        done
    ) &
    WATCH=$!
}
watch_stop() {
    [[ -n $WATCH ]] || return 0
    { kill "$WATCH" && wait "$WATCH"; } 2>/dev/null || true
    WATCH=''
}

# first_answer — мкс от отказа до первого подтверждённого ответа клиенту Redis после него; нет такого — код 1.
first_answer() {
    local down
    down=$(jq -s '.[-1].to_us' "$RUN/faults.jsonl")
    awk -v after="$down" -v clients="$REDIS_CLIENTS" '
        !/"op":"closed"/ && match($0, /"client":[0-9]+/) && substr($0, RSTART + 9, RLENGTH - 9) + 0 <= clients &&
            match($0, /"return_us":[0-9]+,"outcome":"ok"/) {
            t = substr($0, RSTART + 12) + 0
            if (t > after && (!first || t < first)) first = t
        }
        END { if (!first) exit 1; printf "%.0f\n", first - after + 500000 }' "$RUN"/history-redis-*.jsonl
}

# answered — ответ уже был, или ждать его не от кого: закрылись все соединения Redis.
answered() { first_answer >/dev/null || ! kill -0 "$REDIS_LOAD" 2>/dev/null; }
tell_answer() {
    local us
    if us=$(first_answer); then
        tell "First answer to a client: $(seconds "$us") after the failure."
    else
        tell "No client got an answer after the failure: clients do not reconnect."
    fi
}

# strike — несколько секунд работы на глазах и отказ; stdout — строка faults.jsonl. Зовётся, когда всё готово к отказу.
strike() {
    tell "Load is running: $REDIS_CLIENTS Redis clients and an SSH session with vim. Killing the worker in $DEMO_RUN_S s."
    sleep "$DEMO_RUN_S"
    if [[ -n $WAIT ]]; then
        tell "Press Enter to kill $NODE."
        read -r || die "--wait: no Enter on stdin"
    fi
    # Окно могло открыться, пока шла подготовка. Это показ: в сериях отказов (failover в unit.sh) окна не обходим.
    if [[ -n $PROTECT ]] && unit_is '.window != null'; then
        tell "A compaction window is open: a failure now could lose the memory. Waiting for it to close."
        within "$E2E_WAIT_S" "the end of the compaction window" standby_ready
    fi
    if [[ $KIND == cut ]]; then tell "Cutting $NODE off the network now."; else tell "Rebooting $NODE now."; fi
    watch_start
    if [[ $KIND == cut ]]; then fault_cut "$NODE" "$CUT_S"; else fault_reboot "$NODE"; fi
}

# --- итог -------------------------------------------------------------------------------------------------------------

# compare — «было → стало» из первой и последней строки identity.
compare() {
    jq -rs '[.[0], .[-1]] as [$a, $b] |
        (["", "before", "after"], ["worker", $a.worker, $b.worker], ["address", $a.address, $b.address],
        ["boot_id", $a.boot_id, $b.boot_id], ["Redis PID", $a.pid, $b.pid], ["uptime, s", $a.uptime, $b.uptime]) |
        @tsv' "$RUN/machine.jsonl" | awk -F '\t' '{ printf "%-12s %-38s %s\n", $1, $2, $3 }' >&3
}
# verdict — что пропало, по отчёту lazarus-bench. Код 1 — потеряна запись, оборвано соединение или клиент молчит.
verdict() {
    local rc=0
    lazarus-bench report "$RUN" --out "$RUN/report" || rc=$?
    ((rc < 2)) || die "lazarus-bench report failed with code $rc"
    jq -r --argjson acked "$(jq -s 'map(.acked // 0) | add' "$RUN"/load-*.json)" '
        .losses as $l | [.connections[]] as $c |
        ([$c[].total] | add // 0) as $total |
        ([$c[] | (.closed // {} | add // 0) + (.lost // 0)] | add // 0) as $broken |
        "Acknowledged writes: \($acked), lost: \($l.outside + $l.in_window)" +
            " (\($l.in_window) of them inside compaction windows), not read back: \($l.unread)",
        "Live connections: \($total - $broken) of \($total) survived, \($broken) broken, " +
            "\([$c[].never_connected] | add // 0) never connected, " +
            "\([.unanswered // {} | .[] | .[]] | add // 0) silent after the failover",
        ([.violations // [] | .[] | select(.in_window | not) | .kind] | unique |
            if length > 0 then "Violations seen by the verifier: \(join(", "))" else empty end)' "$RUN/report.json" >&3
    ((rc == 0)) && jq -e '.losses.outside + .losses.in_window + .losses.unread +
        ([.connections[] | (.closed // {} | add // 0) + (.lost // 0) + .never_connected] | add // 0) +
        ([.unanswered // {} | .[] | .[]] | add // 0) == 0' "$RUN/report.json" >/dev/null
}

# current — id машины сейчас: failover заводит новую.
current() { if [[ -n $PROTECT ]]; then unit .machine; else echo "$MACHINE"; fi; }

# keep — машина остаётся: ключ переживает рабочую папку прогона, уборка машин отменяется.
keep() {
    local now kind
    now=$(current)
    cp "$KEY" "$SECRETS/demo/key-${RUN_LABEL#*=}"
    machine_cleanup() { rm -rf "$OWNED"; }
    tell ""
    tell "Kept the machine $now. SSH key: $SECRETS/demo/key-${RUN_LABEL#*=}"
    tell "To unprotect and remove it (after a failover its id is new):"
    tell "  m=\$(vx machine list --label $RUN_LABEL --json | jq -r '.machines[0].id')"
    tell "  vx machine update \$m --label lazarus.protect=off && vx machine stop \$m --force &&"
    tell "      vx machine wait \$m stopped && vx machine remove \$m"
    tell "Then what it used (vx port release ID; vx point|disk|network remove ID):"
    for kind in port point disk network; do tell "  vx $kind list --label $RUN_LABEL"; done
}

demo_cleanup() {
    watch_stop
    unit_cleanup # до печати: экран мог уже закрыться (| head), и она не должна оставить нагрузки жить
    trap '' PIPE
    [[ -n $DONE ]] || tell "The demo did not finish, cleaning up. Log: $RESULT" || true
}

# --- прогон -----------------------------------------------------------------------------------------------------------

result_cleanup demo_cleanup # раньше уборки узлов и машин из faults.sh и machine.sh
# shellcheck source=deploy/run/faults.sh
. "$ROOT/deploy/run/faults.sh"
need LAZARUS_PUBLIC_ADDRESS LAZARUS_DEMO_IMAGE
need_cmd lazarus-bench jq ssh-keygen openssl pkill
[[ $LAZARUS_LAYOUT == cluster ]] || die "the demo needs a cluster: on a single server there is no other worker"
list=$(workers)
for node in $list; do fault_allowed "$node"; done
if [[ -n $PROTECT ]]; then
    need LAZARUS_CTRL LAZARUS_TOKEN
    need_cmd lazarus
    lazarus status --json >/dev/null || die "the controller does not answer: just ctrl"
    FAILED_NEXT="Run 'just demo' again: it starts a new machine and protects it."
fi

result_start demo "$SECRETS/demo"
machine_init
PLACE=$(place)
NODE=$(worker_node "$PLACE")
ON=$PLACE
pool_has "$DEMO_SPARE" "$PLACE"
RUN=$SECRETS/runs/${RUN_LABEL#*=}
mkdir -p "$RUN"
run_meta "$RUN" "$([[ -n $PROTECT ]] && echo true || echo false)"
CUT_S=0
[[ $KIND != cut ]] || CUT_S=$(($(dead_after) + 60))

[[ -n $PROTECT ]] || AGENT_SERVICE=()
tell "Starting a machine with Redis (no persistence), Postgres, sshd and vim on $PLACE..."
demo_up
if ((FILL)); then
    tell "Putting $FILL MiB into Redis..."
    fill_redis "$FILL"
fi
if [[ -n $PROTECT ]]; then
    tell "Protecting $MACHINE..."
    protect
    clock_follow "$RUN/clock.jsonl"
else
    tell "No protection this time: $MACHINE is a plain virtax machine."
    for at in "$TARGET" "$SHELL_AT"; do
        within "$E2E_WAIT_S" "the machine port to answer from outside" answers "$at"
    done
fi
tell "Open vim next to this window:"
tell "  ssh -t -i $KEY -p ${SHELL_AT##*:} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null\
 -o ServerAliveInterval=1 -o ServerAliveCountMax=120 root@${SHELL_AT%:*} vim /root/demo.txt"

# Без защиты нагрузка ждёт с обратным чтением, пока машина не вернётся.
verify=()
[[ -n $PROTECT ]] || verify=(--verify-s $((CUT_S + E2E_WAIT_S)))
load_start redis --to "$TARGET" --clients "$REDIS_CLIENTS" --pause-ms 100 "${verify[@]}"
REDIS_LOAD=$!
load_start ssh --to "$SHELL_AT" --user root --key "$KEY" --no-keepalive 0 "${verify[@]}"

if [[ -n $PROTECT ]]; then
    failover strike
    watch_stop
    screen
    [[ ! -t 3 ]] || tell ""
    try_for "$E2E_WAIT_S" answered || true # не дождались — это скажет итог
    tell_answer
    sleep "$DEMO_RUN_S"
    more_epochs 2
    identity
else
    loads_written
    within "$E2E_WAIT_S" "an answer from the machine" identity "$MACHINE"
    strike >>"$RUN/faults.jsonl"
    tell ""
    tell "Waiting for $NODE and the machine to come back..."
    node_back "$NODE" $((CUT_S + E2E_WAIT_S)) >/dev/null
    within "$E2E_WAIT_S" "sshd in the machine" listens 22
    watch_stop
    identity "$MACHINE"
    tell_answer
fi
load_stop
if [[ -n $PROTECT ]]; then
    journal
    # Отчёту нужна одна машина, а под защитой могут быть и другие.
    jq -c --arg unit "$(unit .unit)" 'select(.unit == $unit or .unit == "")' "$RUN/events.jsonl" >"$OWNED/events"
    cp "$OWNED/events" "$RUN/events.jsonl"
fi

tell ""
compare
if ((FILL)); then
    keys=$(guest "$(current)" "redis-cli --scan --pattern 'fill:*' | wc -l")
    tell "Data put into Redis before the failure: $FILL MiB, still there: $((keys / 16)) MiB"
fi
code=0
verdict || code=1
if [[ -z $PROTECT ]]; then
    tell "This is what an unprotected machine loses."
    code=0
elif ((code)); then
    tell "DEMO FAILED: something was lost."
else
    tell "The machine survived the death of its worker: nothing lost, no connection broken."
fi
[[ -z $KEEP ]] || keep
DONE=1
tell ""
tell "Cleaning up (waits for $NODE to come back). Log: $RESULT"
exit "$code"

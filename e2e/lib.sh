# shellcheck shell=bash
# Общее для e2e/ac-*.sh: машина с Redis и агентом, её пакеты на воркере, нагрузка, журнал контроллера, вердикт.
# Машины, метка прогона и уборка — deploy/run/machine.sh, файл результата — deploy/run/lib.sh. Порядок — e2e/README.md.
# shellcheck source=deploy/run/machine.sh
. "$(dirname "${BASH_SOURCE[0]}")/../deploy/run/machine.sh"
PATH=$PATH:$ROOT/target/release # lazarus и lazarus-bench: cargo build --release
DOOR=${LAZARUS_DOOR:-10.64.255.201} # адрес lazarus-host из cluster.toml
: "${E2E_MEMORY:=512M}"
: "${E2E_CPUS:=1}"
: "${E2E_WAIT_S:=300}"  # срок любого ожидания
: "${E2E_QUIET_S:=5}"   # столько без новых эпох — машина замолчала
: "${E2E_SETTLE_S:=2}"  # столько даём уже начатому Release, прежде чем трогать агента
CLOCK_PORT=7699

# e2e_start ИМЯ — проверки, файл результата, папка сырых файлов $RUN (в git не попадает).
e2e_start() {
    need LAZARUS_CTRL LAZARUS_TOKEN LAZARUS_PUBLIC_ADDRESS
    need_cmd lazarus lazarus-bench python3 jq
    lazarus status --json >/dev/null || die "контроллер не отвечает: just ctrl"
    result_start "$1"
    result_cleanup e2e_cleanup # раньше уборки машин
    machine_init
    PLACE=$(place)
    RUN=$SECRETS/runs/${RUN_LABEL#*=}
    mkdir -p "$RUN"
    printf 'сырые файлы: .lazarus-state/runs/%s\n\n' "${RUN##*/}" >>"$RESULT"
}

# machine_up — Redis без записи на диск под агентом. Задаёт MACHINE, NODE (узел ssh её воркера), ADDRESS, TARGET (куда
# подключаться клиенту: на GCP публичный адрес снаружи другой, это LAZARUS_PUBLIC_AT).
machine_up() {
    local net template disk out port
    net=$(net_create)
    template=$(disk_template)
    disk=$(disk_copy "$template")
    out=$(make machine create "$disk" --name lazarus-e2e --on "$PLACE" --cpus "$E2E_CPUS" --memory "$E2E_MEMORY" \
        --net "eth0=$net" --egress eth0=none \
        --service lazarus-guest --config "lazarus-guest={\"door\":\"$DOOR:7601\"}" \
        --command redis-server --wait "${MADE[@]}" -- --save '' --appendonly no --protected-mode no)
    MACHINE=$(jq -er .id <<<"$out")
    ADDRESS=$(jq -er '.shape.devices[] | select(.kind == "net") | .address' <<<"$out")
    NODE=$(worker_node "$PLACE")
    machine_log
    port=$(port_open "$MACHINE" 6379 | jq -er .port)
    TARGET=${LAZARUS_PUBLIC_AT:-$LAZARUS_PUBLIC_ADDRESS}:$port
    within "$E2E_WAIT_S" "Redis в машине" redis_answers
    kill -0 "$LOGS" 2>/dev/null || machine_log # сразу после старта init мог ещё не отвечать
}
# Журнал машины — в сырые файлы: остановленная его уже не отдаст.
machine_log() {
    (exec vx machine logs "$MACHINE" --follow) >>"$RUN/machine.log" 2>&1 &
    LOGS=$!
}
redis_answers() { [[ $(guest "$MACHINE" 'redis-cli ping' 2>/dev/null) == PONG* ]]; }

# within СРОК_С ЧЕГО_ЖДЁМ КОМАНДА… — раз в секунду, пока команда не удастся.
within() {
    local end=$((SECONDS + $1)) what=$2
    shift 2
    until "$@"; do
        ((SECONDS < end)) || die "не дождались: $what"
        sleep 1
    done
}

# --- контроллер -------------------------------------------------------------------------------------------------------

# protect — второй воркер резервным; на одном сервере он же: тогда защита только от смерти VMM.
protect() {
    local node list standby=worker-0
    list=$(workers)
    for node in $list; do [[ $node == "$NODE" ]] || standby=${node/worker/worker-}; done
    lazarus protect "$MACHINE" --standby "$standby" --json >/dev/null
}

# unit ВЫРАЖЕНИЕ_JQ — из состояния защищённой машины.
unit() { lazarus status --json "$MACHINE" | jq -er ".units[0] | $1"; }
unit_is() { [[ $(unit "$1" 2>/dev/null) == true ]]; }
ctrl_now() { lazarus status --json | jq -er .now_us; }
# Те же часы, когда контроллер стоит на паузе и сам не ответит.
ctrl_clock() { ssh_node control 'date +%s%6N'; }

# loaded_until СРОК_С ЧЕГО_ЖДЁМ ВЫРАЖЕНИЕ_JQ. Оборвались все соединения — нагрузка кончает сама, ждать больше нечего:
# идём дальше сразу, прогон покраснеет в вердикте. Не подключилась или упала — провал сразу.
loaded_until() { within "$1" "$2" unit_or_no_load "$3"; }
unit_or_no_load() { unit_is "$1" || { ! kill -0 "$LOAD" 2>/dev/null && load_wait; }; }
epoch_reach() { loaded_until "$E2E_WAIT_S" "эпоха $1" ".epoch >= $1"; }
more_epochs() { epoch_reach $(($(unit .epoch) + $1)); }

# quiet — соединений нет, всё удержанное выпущено: эпохи не прибавляются E2E_QUIET_S секунд.
quiet() {
    local was now still=0 end=$((SECONDS + E2E_WAIT_S))
    was=$(unit .epoch)
    while ((still < E2E_QUIET_S)); do
        ((SECONDS < end)) || die "машина не замолчала, эпоха $was"
        sleep 1
        now=$(unit .epoch)
        if [[ $now == "$was" ]]; then still=$((still + 1)); else still=0 was=$now; fi
    done
}

# Контроллер на паузе и снова в работе; прерванный прогон снимет паузу при уборке.
ctrl_pause() { PAUSED=1 && ssh_node control 'sudo -n systemctl kill --signal=STOP lazarus-ctrl'; }
ctrl_resume() { ssh_node control 'sudo -n systemctl kill --signal=CONT lazarus-ctrl' && PAUSED=''; }

# --- нагрузка ---------------------------------------------------------------------------------------------------------

# load_start ФЛАГИ… — живые соединения с Redis, без переподключений; закрылись все — команда кончает сама.
# Останавливает load_stop, итог — $RUN/load.json. Отказы Redis (кончилась память) — провал: такая нагрузка не нагрузка.
load_start() {
    LOADS=$((${LOADS:-0} + 1))
    lazarus-bench redis --to "$TARGET" --history "$RUN/history-$LOADS.jsonl" "$@" >"$RUN/load.json" 2>"$RUN/load.err" &
    LOAD=$!
}
load_wait() { wait "$LOAD" || die "нагрузка: $(<"$RUN/load.err"). Публичный порт пускает только LAZARUS_CLIENTS"; }
load_stop() {
    local refused
    kill -TERM "$LOAD" 2>/dev/null || true
    load_wait
    LOAD=''
    refused=$(jq -r '.refused | select(.count != 0) | "\(.count), первый — \(.first)"' "$RUN/load.json")
    [[ -z $refused ]] || die "Redis отклонил команды нагрузки: $refused"
}
# Ни одно соединение не оборвалось.
load_whole() { jq -e '(.clients | length) > 0 and all(.clients[]; .closed == null)' "$RUN/load.json" >/dev/null; }

# --- пакеты на воркере ------------------------------------------------------------------------------------------------

# wire_start — tcpdump на воркере машины, до protect и до клиентов. Вывод идёт через ssh, а не в файл узла: под AppArmor
# tcpdump пишет не везде. AHEAD — на сколько мкс часы воркера впереди часов контроллера.
wire_start() {
    local filter flags='--immediate-mode -s 128 -B 32768 -n -tt -i any' # без -s 128 теряет пакеты сам tcpdump
    ssh_node "$NODE" 'command -v tcpdump >/dev/null' || die "$NODE: нет tcpdump"
    filter=$(python3 "$ROOT/e2e/verdict.py" filter "$ADDRESS" "$DOOR")
    clock_ahead
    WIRE=/tmp/${RUN_LABEL#*=}.pid
    ssh_node "$NODE" "sudo -n sh -c 'echo \$\$ >$WIRE; exec tcpdump $flags \"$filter\"'" \
        >"$RUN/packets" 2>"$RUN/tcpdump.log" &
    WIRE_SSH=$!
    within "$E2E_WAIT_S" "tcpdump на $NODE" grep -q 'listening on' "$RUN/tcpdump.log"
    sleep 1
    wire_signal USR1 # промежуточный итог отделяет пакеты, посчитанные до установки фильтра
}
wire_signal() { ssh_node "$NODE" "sudo -n kill -$1 \$(cat $WIRE)"; }
wire_stop() {
    wire_signal INT
    wait "$WIRE_SSH" || die "tcpdump: $(<"$RUN/tcpdump.log")"
    ssh_node "$NODE" "sudo -n rm -f $WIRE"
    WIRE=''
}

clock_ahead() {
    local at
    AHEAD=0
    [[ $NODE != control ]] || return 0
    at=LAZARUS_${NODE^^}_AT
    need "$at"
    ssh_node "$NODE" "timeout 60 python3 - serve $CLOCK_PORT" <"$ROOT/e2e/clock.py" >/dev/null 2>&1 &
    # shellcheck disable=SC2034 # читают ac-*.sh
    AHEAD=$(ssh_node control "python3 - ask ${!at} $CLOCK_PORT" <"$ROOT/e2e/clock.py") || die "часы $NODE не измерены"
}

# --- вывод ------------------------------------------------------------------------------------------------------------

# journal — журнал контроллера и состояние в $RUN; звать, когда всё подтверждено.
journal() {
    lazarus events >"$RUN/events.jsonl"
    lazarus status --json >"$RUN/status.json"
}

# verdict СЦЕНАРИЙ АРГУМЕНТЫ… — числа и нарушения в файл результата и на экран; код выхода — от вердикта.
verdict() {
    local out code=0
    out=$(python3 "$ROOT/e2e/verdict.py" "$@" --unit "$MACHINE") || code=$?
    printf '%s\n' "$out" | tee -a "$RESULT"
    return "$code"
}

e2e_cleanup() {
    [[ -z ${PAUSED:-} ]] || ctrl_resume
    [[ -z ${LOAD:-} ]] || kill "$LOAD" 2>/dev/null || true
    [[ -z ${LOGS:-} ]] || kill "$LOGS" 2>/dev/null || true
    [[ -z ${WIRE:-} ]] || ssh_node "$NODE" "sudo -n sh -c 'kill -INT \$(cat $WIRE); rm -f $WIRE'" || true
}

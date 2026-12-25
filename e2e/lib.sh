# shellcheck shell=bash
# shellcheck disable=SC2034 # TARGET, SHELL_AT, KEY, AHEAD читают ac-*.sh
# Общее для e2e/ac-*.sh: машина с Redis и агентом, её пакеты на воркере, нагрузка, отказы, журнал контроллера, вердикт.
# Машина с агентом — deploy/run/agent.sh, метка прогона и уборка — machine.sh, файл результата — lib.sh там же. Порядок —
# e2e/README.md.
: "${AGENT_MEMORY:=512M}"
# shellcheck source=deploy/run/agent.sh
. "$(dirname "${BASH_SOURCE[0]}")/../deploy/run/agent.sh"
PATH=$PATH:$ROOT/target/release # lazarus и lazarus-bench: cargo build --release
: "${E2E_WAIT_S:=300}"  # срок любого ожидания
: "${E2E_QUIET_S:=5}"   # столько без новых эпох — машина замолчала
: "${E2E_SETTLE_S:=2}"  # столько даём уже начатому Release, прежде чем трогать агента
CLOCK_PORT=7699
declare -A LOAD=() # живые нагрузки: pid → имя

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

# machine_up [ФЛАГИ vx machine create…] — машина с агентом в своей сети (agent_create). Задаёт MACHINE, ADDRESS, NODE
# (узел ssh её воркера) и TARGET (куда подключаться клиенту Redis).
machine_up() {
    local net
    net=$(net_create)
    agent_create "$net" "$PLACE" "$@"
    NODE=$(worker_node "$PLACE")
    machine_log
    TARGET=$(public 6379)
    within "$E2E_WAIT_S" "Redis в машине" redis_answers
    kill -0 "$LOGS" 2>/dev/null || machine_log # сразу после старта init мог ещё не отвечать
}
# demo_up — то же из образа lazarus-demo: рядом с Redis там Postgres и sshd. SHELL_AT — куда подключаться ssh, KEY — ключ
# root.
demo_up() {
    need LAZARUS_DEMO_IMAGE
    need_cmd ssh-keygen openssl
    KEY=$OWNED/key # исчезнет вместе с рабочей папкой прогона
    ssh-keygen -q -t ed25519 -N '' -C lazarus -f "$KEY"
    REDIS_IMAGE=$LAZARUS_DEMO_IMAGE
    machine_up --env "LAZARUS_SSH_KEY=$(<"$KEY.pub")" --env "LAZARUS_DEMO_PASSWORD=$(openssl rand -hex 16)"
    within "$E2E_WAIT_S" "sshd в машине" listens 22 # образ поднимает его последним, когда Postgres уже отвечает
    SHELL_AT=$(public 22)
}
# listens ПОРТ — порт внутри машины уже слушают. Снаружи до protect не проверить: ответы держит агент.
listens() {
    [[ $(guest "$MACHINE" 'cat /proc/net/tcp /proc/net/tcp6' 2>/dev/null) =~ $(printf ':%04X [0-9A-F]+:0000 0A' "$1") ]]
}
# public ПОРТ — открыть порт машины; печатает, куда подключаться: на GCP публичный адрес снаружи другой.
public() {
    local port
    port=$(port_open "$MACHINE" "$1" | jq -er .port)
    echo "${LAZARUS_PUBLIC_AT:-$LAZARUS_PUBLIC_ADDRESS}:$port"
}
# Журнал машины — в сырые файлы: остановленная его уже не отдаст.
machine_log() {
    (exec vx machine logs "$MACHINE" --follow) >>"$RUN/machine.log" 2>&1 &
    LOGS=$!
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
unit_or_no_load() {
    local pid
    ! unit_is "$1" || return 0
    for pid in "${!LOAD[@]}"; do
        kill -0 "$pid" 2>/dev/null || { load_wait "$pid" && return 0; }
    done
    return 1
}
epoch_reach() { loaded_until "$E2E_WAIT_S" "эпоха $1" ".epoch >= $1"; }
# Ещё столько подтверждённых. Не по номеру: пока окно открыто, контроллер показывает базовую эпоху, в полном — ноль.
more_epochs() { loaded_until "$E2E_WAIT_S" "ещё эпох: $1" ".counters.epochs >= $(($(unit .counters.epochs) + $1))"; }

# quiet — соединений нет, всё удержанное выпущено: эпохи не прибавляются E2E_QUIET_S секунд.
quiet() {
    local was now still=0 left=$E2E_WAIT_S
    was=$(unit .epoch)
    while ((still < E2E_QUIET_S)); do
        ((left-- > 0)) || die "машина не замолчала, эпоха $was"
        sleep 1
        now=$(unit .epoch)
        if [[ $now == "$was" ]]; then still=$((still + 1)); else still=0 was=$now; fi
    done
}

# Контроллер на паузе и снова в работе; прерванный прогон снимет паузу при уборке.
ctrl_pause() { PAUSED=1 && ssh_node control 'sudo -n systemctl kill --signal=STOP lazarus-ctrl'; }
ctrl_resume() { ssh_node control 'sudo -n systemctl kill --signal=CONT lazarus-ctrl' && PAUSED=''; }

# --- нагрузка ---------------------------------------------------------------------------------------------------------

# load_start redis|ssh ФЛАГИ… — живые соединения, без переподключений; закрылись все — команда кончает сама. Можно
# несколько сразу. История и сводка — $RUN/history-<вид>-<номер>.jsonl и load-….json: так их ищет lazarus-bench report.
load_start() {
    local name
    LOADS=$((${LOADS:-0} + 1)) name=$1-$LOADS
    lazarus-bench "$1" --history "$RUN/history-$name.jsonl" "${@:2}" \
        >"$RUN/load-$name.json" 2>"$RUN/load-$name.err" &
    LOAD[$!]=$name
}
load_wait() {
    local name=${LOAD[$1]}
    wait "$1" || die "нагрузка $name: $(<"$RUN/load-$name.err"). Публичный порт пускает только LAZARUS_CLIENTS"
}
# load_stop — остановить все. Отказы Redis (кончилась память) — провал: такая нагрузка не нагрузка.
load_stop() {
    local pid refused
    kill -TERM "${!LOAD[@]}" 2>/dev/null || true
    for pid in "${!LOAD[@]}"; do
        load_wait "$pid"
        refused=$(jq -r '.refused | select((.count // 0) != 0) | "\(.count), первый — \(.first)"' \
            "$RUN/load-${LOAD[$pid]}.json")
        [[ -z $refused ]] || die "Redis отклонил команды нагрузки: $refused"
        unset "LOAD[$pid]"
    done
}
# load_alive — у каждой нагрузки цело хоть одно соединение.
load_alive() {
    local pid
    for pid in "${!LOAD[@]}"; do
        kill -0 "$pid" 2>/dev/null || die "нагрузка ${LOAD[$pid]} кончилась раньше времени: закрылись все её соединения"
    done
}
# load_whole — за весь прогон не оборвалось ни одно.
load_whole() {
    jq -es 'all(.[]; (.clients | length) > 0 and all(.clients[]; .closed == null))' "$RUN"/load-*.json >/dev/null
}

# --- отказы -----------------------------------------------------------------------------------------------------------

# failover ОТКАЗ… — устроить отказ (функция из deploy/run/faults.sh) и дождаться, пока контроллер сам вернёт машину под
# защиту с новым term. Кем она была до отказа — identity; после последнего её, как и load_alive, зовёт сценарий.
failover() {
    local term
    within "$E2E_WAIT_S" "защита и живой резервный воркер" standby_ready
    pool_has 100 "$(unit .standby)" # без места новая машина висела бы молча
    within "$E2E_WAIT_S" "ответ машины" identity
    more_epochs 2 # последняя точка — новее строки identity: иначе uptime законно отступил бы
    load_alive # без нагрузки отказ ничего не покажет
    term=$(unit .term)
    "$@" >>"$RUN/faults.jsonl"
    within "$E2E_WAIT_S" "снова под защитой, term больше $term" unit_is ".state == \"PROTECTED\" and .term > $term"
}
# Вернувшийся воркер годится, когда его видит virtax (alive) и к контроллеру подключился его lazarus-host (linked).
standby_ready() {
    lazarus status --json "$MACHINE" | jq -e '.units[0] as $u |
        $u.state == "PROTECTED" and any(.workers[]; .name == $u.standby and .alive and .linked)' >/dev/null
}
# identity — кто сейчас под защитой, строкой в $RUN/machine.jsonl. Загрузка, процесс Redis и uptime — изнутри: их отказ
# менять не должен. exec идёт мимо сети машины, эпох от него не прибавляется.
identity() {
    local at inside
    at=$(unit .machine) || return
    # shellcheck disable=SC2016 # подставляет оболочка машины
    inside=$(guest "$at" 'p=$(pidof redis-server) && read -r up rest </proc/uptime &&
read -r boot </proc/sys/kernel/random/boot_id && echo "$boot $up $p $(cut -d" " -f22 /proc/$p/stat)"') || return
    vx machine get "$at" --json | jq -ce --arg inside "$inside" '
        ($inside | split(" ")) as [$boot, $up, $pid, $started] |
        {machine: .id, worker: .on, address: first(.shape.devices[] | select(.kind == "net") | .address),
        boot_id: $boot, uptime: ($up | tonumber), pid: $pid, started: $started}' >>"$RUN/machine.jsonl"
}

# --- пакеты на воркере ------------------------------------------------------------------------------------------------

# need_tcpdump УЗЕЛ — звать до machine_up: иначе прогон сорвётся, когда машина уже заведена.
need_tcpdump() { ssh_node "$1" 'command -v tcpdump >/dev/null' || die "$1: нет tcpdump"; }

# wire_start — tcpdump на воркере машины, до protect и до клиентов. AHEAD — на сколько мкс часы воркера впереди часов
# контроллера.
wire_start() {
    clock_ahead
    sniff "$NODE" "$(python3 "$ROOT/e2e/verdict.py" filter "$ADDRESS" "$DOOR")"
}
# ingress_start УЗЕЛ — tcpdump на control (ingress там же): всё, что приходит туннелем virtax с этого воркера. Часы —
# те же, что у контроллера.
ingress_start() {
    local at=LAZARUS_${1^^}_AT
    need "$at"
    # Чья машина, видно только внутри туннеля: печатаем и сами байты, а берём больше — впереди чужие заголовки.
    sniff control "$(python3 "$ROOT/e2e/verdict.py" tunnel "${!at}")" -x -s 256
}
# sniff УЗЕЛ ФИЛЬТР [ФЛАГИ…] — $RUN/packets до wire_stop. Вывод идёт через ssh, а не в файл узла: под AppArmor tcpdump
# пишет не везде.
sniff() {
    local flags="--immediate-mode -s 128 -B 32768 -n -tt ${*:3} -i any" # без -s 128 теряет пакеты сам tcpdump
    WIRE=/tmp/${RUN_LABEL#*=}.pid WIRE_NODE=$1
    ssh_node "$1" "sudo -n sh -c 'echo \$\$ >$WIRE; exec tcpdump $flags \"$2\"'" \
        >"$RUN/packets" 2>"$RUN/tcpdump.log" &
    WIRE_SSH=$!
    within "$E2E_WAIT_S" "tcpdump на $1" grep -q 'listening on' "$RUN/tcpdump.log"
    sleep 1
    wire_signal USR1 # промежуточный итог отделяет пакеты, посчитанные до установки фильтра
}
wire_signal() { ssh_node "$WIRE_NODE" "sudo -n kill -$1 \$(cat $WIRE)"; }
wire_stop() {
    wire_signal INT
    wait "$WIRE_SSH" || die "tcpdump: $(<"$RUN/tcpdump.log")"
    ssh_node "$WIRE_NODE" "sudo -n rm -f $WIRE"
    WIRE=''
}

clock_ahead() {
    local at
    AHEAD=0
    [[ $NODE != control ]] || return 0
    at=LAZARUS_${NODE^^}_AT
    need "$at"
    ssh_node "$NODE" "timeout 60 python3 - serve $CLOCK_PORT" <"$ROOT/e2e/clock.py" >/dev/null 2>&1 &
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

# losses — отчёт lazarus-bench по папке прогона; код выхода 1 — вне окон есть потери.
losses() {
    local code=0
    lazarus-bench report "$RUN" --out "$RUN/report" || code=$?
    [[ ! -s $RUN/report.md ]] || cat "$RUN/report.md" >>"$RESULT"
    return "$code"
}

# judge_report AC-<n> ОТЧЁТ [АРГУМЕНТЫ series.py…] — вердикт по отчёту lazarus-bench на экран и в .md рядом с ним; код — от
# вердикта.
judge_report() {
    local what=$1 report=$2 out code=0
    [[ -n $report ]] || die "в results/ нет отчёта серии: сначала just bench"
    out=$(python3 "$ROOT/e2e/series.py" "$what" "$report" "${@:3}") || code=$?
    printf '\n## %s\n\n%s\n' "$what" "${out//$'\n'/$'\n\n'}" | tee -a "${report%.json}.md"
    return "$code"
}

# series_last — отчёт последней серии `just bench`, пусто — её ещё не было. Имена в results/ начинаются со времени;
# контрольный прогон лежит рядом: …-bench-control.json.
series_last() {
    local all=("$ROOT"/results/*-bench.json)
    [[ ! -e ${all[-1]} ]] || echo "${all[-1]}"
}

e2e_cleanup() {
    [[ -z ${PAUSED:-} ]] || ctrl_resume
    # Прогон прерван: без журнала не понять, на чём.
    [[ -z ${RUN:-} || -s $RUN/events.jsonl ]] || journal || true
    ((${#LOAD[@]} == 0)) || kill "${!LOAD[@]}" 2>/dev/null || true
    [[ -z ${LOGS:-} ]] || kill "$LOGS" 2>/dev/null || true
    [[ -z ${FOLLOW:-} ]] || kill "$FOLLOW" 2>/dev/null || true
    [[ -z ${WIRE:-} ]] || ssh_node "$WIRE_NODE" "sudo -n sh -c 'kill -INT \$(cat $WIRE); rm -f $WIRE'" || true
}

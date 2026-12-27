# shellcheck shell=bash
# shellcheck disable=SC2034 # TARGET, SHELL_AT, KEY читают те, кто подключает
# Всё, что ведёт защищённую машину, — для e2e/ и deploy/run/{bench,demo,chaos}.sh: машина из образа и открытые порты, protect,
# состояние и ожидания, нагрузки, отказ с возвращением под защиту, журнал. Машина с агентом — agent.sh, метка прогона и
# уборка — machine.sh, файл результата — lib.sh. Нужны lazarus и lazarus-bench, файлы прогона кладёт в папку $RUN.
# shellcheck source=deploy/run/agent.sh
. "$(dirname "${BASH_SOURCE[0]}")/agent.sh"
PATH=$PATH:$ROOT/target/release # lazarus и lazarus-bench: cargo build --release
: "${E2E_WAIT_S:=300}" # срок любого ожидания
: "${E2E_QUIET_S:=5}"  # столько без новых эпох — машина замолчала
declare -A LOAD=()     # живые нагрузки: pid → имя
FULL_LOSS_COUNTS=''    # задаёт bench.sh: машина, потерянная отказом в полном окне, — не провал (SPEC §4.4)
LOST=''                # failover: машина потеряна именно так
FAILED_NEXT=''         # задают demo и chaos: что делать человеку после FAILED, и тогда называем ещё и полное окно

# machine_up [ФЛАГИ vx machine create…] — машина с агентом в своей сети (agent_create). Задаёт MACHINE, ADDRESS, NODE
# (узел ssh её воркера) и TARGET (куда подключаться клиенту Redis).
machine_up() {
    local net
    net=$(net_create)
    agent_create "$net" "$PLACE" "$@"
    NODE=$(worker_node "$PLACE")
    machine_log
    TARGET=$(public 6379)
    within "$E2E_WAIT_S" "Redis in the machine" redis_answers
    kill -0 "$LOGS" 2>/dev/null || machine_log # сразу после старта init мог ещё не отвечать
}
# demo_up — то же из образа lazarus-demo: рядом с Redis там Postgres и sshd. SHELL_AT — куда подключаться ssh, KEY — ключ
# root.
demo_up() {
    need LAZARUS_DEMO_IMAGE
    need_cmd ssh-keygen openssl
    KEY=$OWNED/key # исчезнет вместе с рабочей папкой прогона; один на все машины прогона
    [[ -e $KEY ]] || ssh-keygen -q -t ed25519 -N '' -C lazarus -f "$KEY"
    export LAZARUS_PG_PASSWORD # его берёт lazarus-bench postgres
    LAZARUS_PG_PASSWORD=$(openssl rand -hex 16)
    REDIS_IMAGE=$LAZARUS_DEMO_IMAGE
    machine_up --env "LAZARUS_SSH_KEY=$(<"$KEY.pub")" --env "LAZARUS_DEMO_PASSWORD=$LAZARUS_PG_PASSWORD"
    within "$E2E_WAIT_S" "sshd in the machine" listens 22 # образ поднимает его последним, когда Postgres уже отвечает
    SHELL_AT=$(public 22)
}
# listens ПОРТ — порт внутри машины уже слушают. Снаружи до protect не проверить: ответы держит агент.
listens() {
    [[ $(guest "$MACHINE" 'cat /proc/net/tcp /proc/net/tcp6' 2>/dev/null) =~ $(printf ':%04X [0-9A-F]+:0000 0A' "$1") ]]
}
# public ПОРТ — открыть порт машины; печатает, куда подключаться: на GCP публичный адрес снаружи другой. id порта и порт
# машины — строкой в $RUN/ports: по ним порт переводят на другую машину.
public() {
    local out port
    out=$(port_open "$MACHINE" "$1")
    port=$(jq -er .port <<<"$out")
    echo "$(jq -er .id <<<"$out") $1" >>"$RUN/ports"
    echo "${LAZARUS_PUBLIC_AT:-$LAZARUS_PUBLIC_ADDRESS}:$port"
}
# Свежему порту ingress первое время отвечает RST, а Postgres пробует подключиться один раз (agent.sh, client).
# shellcheck disable=SC2016 # $0 и $1 подставляет вложенная оболочка
answers() { timeout 5 bash -c ': <>"/dev/tcp/$0/$1"' "${1%:*}" "${1##*:}" 2>/dev/null; }
# fill_redis МИБ — положить в Redis машины столько данных: значения, занимающие по 64 КиБ, порциями по 64 МиБ.
fill_redis() {
    local from to last=$(($1 * 16))
    for ((from = 1; from <= last; from += 1024)); do
        to=$((from + 1023 < last ? from + 1023 : last))
        [[ $(guest "$MACHINE" "redis-cli eval \"local v = string.rep('x', 65500) for i = $from, $to do \
redis.call('set', 'fill:' .. i, v) end return 1\" 0") == 1 ]] || die "Redis did not take the --fill data"
    done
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

# loaded_until СРОК_С ЧЕГО_ЖДЁМ ВЫРАЖЕНИЕ_JQ. Оборвались все соединения — нагрузка кончает сама, ждать больше нечего:
# идём дальше сразу, прогон покраснеет в вердикте. Не подключилась или упала — провал сразу.
loaded_until() { within "$1" "$2" unit_or_no_load "$3"; }
unit_or_no_load() {
    local pid
    not_failed
    ! unit_is "$1" || return 0
    for pid in "${!LOAD[@]}"; do
        kill -0 "$pid" 2>/dev/null || { load_wait "$pid" && return 0; }
    done
    return 1
}
epoch_reach() { loaded_until "$E2E_WAIT_S" "epoch $1" ".epoch >= $1"; }
# Ещё столько подтверждённых. Не по номеру: пока окно открыто, контроллер показывает базовую эпоху, в полном — ноль.
more_epochs() { loaded_until "$E2E_WAIT_S" "$1 more epochs" ".counters.epochs >= $(($(unit .counters.epochs) + $1))"; }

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

# --- нагрузка ---------------------------------------------------------------------------------------------------------

# load_start redis|pg|ssh ФЛАГИ… — живые соединения, без переподключений; закрылись все — команда кончает сама. Можно
# несколько сразу. История и сводка — $RUN/history-<вид>-<номер>.jsonl и load-….json: так их ищет lazarus-bench report.
# Записи нагрузка читает обратно, как только кончила, а машины тогда может ещё не быть: ждёт она её столько же, сколько мы.
load_start() {
    local name
    local -a verify=(--verify-s "$E2E_WAIT_S")
    [[ " $* " != *" --verify-s "* ]] || verify=()
    LOADS=$((${LOADS:-0} + 1)) name=$1-$LOADS
    lazarus-bench "${1/#pg/postgres}" --history "$RUN/history-$name.jsonl" "${@:2}" "${verify[@]}" \
        >"$RUN/load-$name.json" 2>"$RUN/load-$name.err" &
    LOAD[$!]=$name
}
load_wait() {
    local name=${LOAD[$1]}
    wait "$1" || die "load $name: $(<"$RUN/load-$name.err"). The public port lets in LAZARUS_CLIENTS only"
}
# load_end PID — дождаться нагрузки и разобрать её конец. Отказы Redis (кончилась память) — провал: такая нагрузка не
# нагрузка.
load_end() {
    local refused
    load_wait "$1"
    refused=$(jq -r '.refused | select((.count // 0) != 0) | "\(.count), first: \(.first)"' \
        "$RUN/load-${LOAD[$1]}.json") || die "load ${LOAD[$1]}: its summary cannot be parsed"
    [[ -z $refused ]] || die "Redis refused commands of the load: $refused"
    unset "LOAD[$1]"
}
# loads_reap — разобрать те, что уже кончили. Звать, пока ждём чего-то долго: pid кончившей достанется другой команде, и
# bash забудет её код.
loads_reap() {
    local pid
    for pid in "${!LOAD[@]}"; do
        kill -0 "$pid" 2>/dev/null || load_end "$pid"
    done
}
# reaping КОМАНДА… — то же перед каждой пробой долгого ожидания.
reaping() { loads_reap; "$@"; }
# load_stop — остановить все.
load_stop() {
    local pid
    kill -TERM "${!LOAD[@]}" 2>/dev/null || true
    for pid in "${!LOAD[@]}"; do load_end "$pid"; done
}
# load_alive — у каждой нагрузки цело хоть одно соединение. Зовут и из фоновой оболочки: wait там не её детей не ждёт.
load_alive() {
    local pid why
    for pid in "${!LOAD[@]}"; do
        kill -0 "$pid" 2>/dev/null && continue
        why=$(<"$RUN/load-${LOAD[$pid]}.err")
        die "load ${LOAD[$pid]} ended too early: ${why:-all its connections closed}"
    done
}
# loads_written — у каждой нагрузки есть подтверждённая запись: та, что ещё подключается, отказа не застанет. Нагрузок
# нет — ждать нечего.
loads_written() {
    local pid
    for pid in "${!LOAD[@]}"; do
        within "$E2E_WAIT_S" "the first write of load ${LOAD[$pid]}" load_wrote "$pid"
    done
}
# Нагрузка умерла, не записав ничего, — провал сразу, её словами: писать уже некому.
load_wrote() {
    local alive=1
    kill -0 "$1" 2>/dev/null || alive=''
    grep -qsE '"op":"(write|append)".*"outcome":"ok"' "$RUN/history-${LOAD[$1]}.jsonl" && return
    [[ -z $alive ]] || return
    load_wait "$1"
    die "load ${LOAD[$1]} ended before its first write"
}
# load_whole — за весь прогон не оборвалось ни одно.
load_whole() {
    jq -es 'all(.[]; (.clients | length) > 0 and all(.clients[]; .closed == null))' "$RUN"/load-*.json >/dev/null
}

# --- отказы -----------------------------------------------------------------------------------------------------------

# failover ОТКАЗ… — устроить отказ (функция из deploy/run/faults.sh) и дождаться, пока контроллер сам вернёт машину под
# защиту с новым term. Кем она была до отказа — identity; после последнего её, как и load_alive, зовёт сценарий.
# FAILED кончает любое из ожиданий сразу, с текстом тревоги. С FULL_LOSS_COUNTS отказ, после которого она FAILED в
# полном окне, — не провал: ставит LOST.
failover() {
    local term
    within "$E2E_WAIT_S" "protection and a live standby worker" standby_ready
    pool_has 100 "$(unit .standby)" # без места новая машина висела бы молча
    within "$E2E_WAIT_S" "an answer from the machine" identity
    more_epochs 2 # последняя точка — новее строки identity: иначе uptime законно отступил бы
    load_alive # без нагрузки отказ ничего не покажет
    loads_written
    term=$(unit .term)
    "$@" >>"$RUN/faults.jsonl"
    within "$E2E_WAIT_S" "protection with a term above $term" \
        unit_is ".state == \"FAILED\" or (.state == \"PROTECTED\" and .term > $term)"
    if [[ -n $FULL_LOSS_COUNTS ]] && unit_is '.state == "FAILED" and .window.kind == "FULL"'; then
        LOST=1
    else
        not_failed
    fi
}
# not_failed — из FAILED машина сама не выйдет: ждать дальше нечего.
not_failed() {
    ! unit_is '.state == "FAILED"' || {
        [[ -n $FAILED_NEXT ]] || die "protection FAILED: $(unit .alarm)"
        local what='protection FAILED'
        ! unit_is '.window.kind == "FULL"' || what='the machine was lost in a full compaction window'
        printf '%s: %s\n%s\n' "$what" "$(unit .alarm)" "$FAILED_NEXT" >&2
        exit 1
    }
}
# Вернувшийся воркер годится, когда его видит virtax (alive) и к контроллеру подключился его lazarus-host (linked).
standby_ready() {
    not_failed
    lazarus status --json "$MACHINE" | jq -e '.units[0] as $u |
        $u.state == "PROTECTED" and any(.workers[]; .name == $u.standby and .alive and .linked)' >/dev/null
}
# identity [МАШИНА] — кто сейчас под защитой (или эта машина), строкой в $RUN/machine.jsonl. Загрузка, процесс Redis и uptime — изнутри: их отказ
# менять не должен. exec идёт мимо сети машины, эпох от него не прибавляется.
# shellcheck disable=SC2120 # МАШИНУ называет только demo без защиты
identity() {
    local at=${1:-} inside
    [[ -n $at ]] || at=$(unit .machine) || return
    # shellcheck disable=SC2016 # подставляет оболочка машины
    inside=$(guest "$at" 'p=$(pidof redis-server) && read -r up rest </proc/uptime &&
read -r boot </proc/sys/kernel/random/boot_id && echo "$boot $up $p $(cut -d" " -f22 /proc/$p/stat)"') || return
    vx machine get "$at" --json | jq -ce --arg inside "$inside" '
        ($inside | split(" ")) as [$boot, $up, $pid, $started] |
        {machine: .id, worker: .on, address: first(.shape.devices[] | select(.kind == "net") | .address),
        boot_id: $boot, uptime: ($up | tonumber), pid: $pid, started: $started}' >>"$RUN/machine.jsonl"
}

# --- журнал -----------------------------------------------------------------------------------------------------------

# journal — журнал контроллера и состояние в $RUN; звать, когда всё подтверждено.
journal() {
    lazarus events >"$RUN/events.jsonl"
    lazarus status --json >"$RUN/status.json"
}

# --- возвращение узла -------------------------------------------------------------------------------------------------

# health_sample ВОРКЕР — живым ли его сейчас считает кластер; не ответил — пусто.
health_sample() {
    vx node list --json 2>/dev/null | jq -r --arg name "$1" '.members[] | select(.name == $name) | .health' || true
}
# health_follow ВОРКЕР — то же в $RUN/health раз в секунду, до kill "$HEALTH". Кончает и вместе со скриптом.
health_follow() {
    : >"$RUN/health"
    while kill -0 $$ 2>/dev/null; do
        health_sample "$1"
        sleep 1
    done >>"$RUN/health" &
    HEALTH=$!
}

# --- уборка -----------------------------------------------------------------------------------------------------------

# load_kill — оборвать все нагрузки без сверки.
load_kill() {
    local pid
    # SIGKILL: по SIGTERM нагрузка ещё долго сверялась бы с машиной, которой уже нет.
    # Сначала дети: ssh этой нагрузки без неё остался бы жить.
    for pid in "${!LOAD[@]}"; do
        pkill -KILL -P "$pid" || true
        { kill -KILL "$pid" && wait "$pid"; } 2>/dev/null || true
        unset "LOAD[$pid]"
    done
}

# unit_cleanup — журнал прерванного прогона, нагрузки и чтение журнала машины.
unit_cleanup() {
    load_kill
    # Прогон прерван: без журнала не понять, на чём.
    [[ -z ${RUN:-} || -s $RUN/events.jsonl ]] || journal || true
    [[ -z ${LOGS:-} ]] || kill "$LOGS" 2>/dev/null || true
}

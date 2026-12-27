# shellcheck shell=bash
# shellcheck disable=SC2034  # CAPTURE_*, CALL_MS, READY_MS читают те, кто подключает
# Общая обвязка машин стенда для экспериментов, demo и e2e. Подключает lib.sh; функции — в deploy/run/README.md.
# Всё созданное помечено меткой прогона и убирается при любом выходе, чужое не трогается.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
REDIS_IMAGE=${LAZARUS_REDIS_IMAGE:-docker.io/library/redis:7.4}

# machine_init — после result_start: от него зависит уборка.
machine_init() {
    need VIRTAX_API VIRTAX_API_KEY
    need_cmd vx jq timeout
    OWNED=$(mktemp -d) # рабочая папка прогона: диск-шаблон и последняя ошибка vx
    VX_ERROR=$OWNED/err
    RUN_LABEL=lazarus-run=$(date -u +%Y%m%d%H%M%S)-$$
    MADE=(--label "$RUN_LABEL" --json)
    printf 'Run label: %s\n\n' "$RUN_LABEL" >>"$RESULT" # после kill -9 уборки нет, и своё ищут по ней
    result_cleanup machine_cleanup
}

now_ms() { date +%s%3N; }

# Код 7 у vx — «кластер сейчас не может ответить»: нет связи, выбирают лидера. На тысячах вызовов это случится, поэтому
# чтение и удаление повторяем: «нет такого» при повторном удалении значит, что прошло первое. Создание не повторяем:
# ответ мог потеряться, и второй вызов сделал бы второй объект. Текст последней ошибки остаётся в $VX_ERROR.
vx() {
    local try rc
    [[ -n $VX_ERROR ]] || { command vx "$@"; return; } # до machine_init
    for try in 1 2 3 4 5; do
        rc=0
        command vx "$@" 2>"$VX_ERROR" || rc=$?
        cat "$VX_ERROR" >&2
        case ${2:-} in
            get | list | pool | version | update | stop | route) ;;
            remove | release) ((rc != 3 || try == 1)) || return 0 ;;
            *) return "$rc" ;;
        esac
        ((rc == 7 && try < 5)) || return "$rc"
        sleep 2
    done
}

# vx_wait СРОК_С СЛОВА… — «vx … wait» со сроком; ошибка — в $VX_ERROR. Код 124 — срок вышел. Связь пропала: machine wait
# выходит с кодом 7, и мы зовём его снова; point wait и disk wait обычно не выходят, а ждут её до срока. Но имя API не
# нашлось в DNS — выходят с кодом 7 сразу и они.
vx_wait() {
    local limit=$1 rc end=$((SECONDS + $1))
    shift
    while :; do
        rc=0
        timeout --foreground "$limit" vx "$@" --json >/dev/null 2>"$VX_ERROR" || rc=$?
        ((rc == 7 && SECONDS < end)) || return "$rc"
        sleep 1
    done
}

# make КОМАНДА… — vx, создающий объект; печатает ответ и падает, если в нём нет id.
make() {
    local out
    out=$(vx "$@")
    jq -e .id <<<"$out" >/dev/null
    printf '%s\n' "$out"
}

# worker_node ИМЯ_ВОРКЕРА — узел из списка стенда (для ssh_node), на котором он работает.
worker_node() {
    if [[ $LAZARUS_LAYOUT == single ]]; then echo control; else echo "${1/-/}"; fi
}

# place — на каком воркере живут машины прогона: в кластере на первом, на одном сервере он единственный.
place() {
    if [[ $LAZARUS_LAYOUT == single ]]; then echo worker-0; else echo worker-1; fi
}

# other_worker ВОРКЕР — первый из остальных воркеров кластера; пусто — он один.
other_worker() {
    vx node list --json | jq -r --arg on "$1" '[.members[] | select(.kind == "worker" and .name != $on)][0].name // ""'
}

# try_for СРОК_С КОМАНДА… — раз в секунду, пока команда не удастся; within называет ожидание и без него дальше не идёт.
# Срок — число попыток: время подставного стенда идёт от sleep. По часам — только предел, если медлит сама команда.
try_for() {
    local left=$1 end=$((SECONDS + 2 * $1 + 30))
    shift
    until "$@"; do
        ((left-- > 0 && SECONDS < end)) || return
        sleep 1
    done
}
within() { try_for "$1" "${@:3}" || die "timed out waiting for: $2"; }

# pool_has ЭПОХ ВОРКЕР [СРОК_С] — воркеру в пуле доступно не меньше ЭПОХ × 64 МиБ (машина с одним диском, A-37), иначе
# die с обоими числами. handed — выданное воркерам впрок, а не занятое: этому доступны остаток своего и ещё никому не
# выданное, минус reserve. Место удалённого диска возвращается через секунды: на это срок.
pool_has() {
    local free want=$(($1 * 64)) end=$(($(now_ms) + ${3:-0} * 1000))
    while :; do
        free=$(vx cluster pool --json | jq -er --arg on "$2" '.reserve as $r | [.volumes[] | .size - .handed +
            ([.by[] | select(.node == $on) | .handed - .used] | add // 0)] | [(add - $r) / 1048576 | floor, 0] | max')
        ((free < want)) || return 0
        (($(now_ms) < end)) || die "the pool has $free MiB free for $2, but $1 epochs need $want MiB"
        sleep 2
    done
}

net_create() { make network create --name lazarus "${MADE[@]}" | jq -r .id; }

# Диск из образа Redis, один на прогон; машины берут его копии.
disk_template() {
    local id
    if [[ ! -s $OWNED/template ]]; then
        id=$(make disk from-image "$REDIS_IMAGE" "${MADE[@]}" | jq -r .id)
        vx_wait 600 disk wait "$id" || die "the disk from $REDIS_IMAGE is not ready after 600 s: $(<"$VX_ERROR")"
        echo "$id" >"$OWNED/template"
    fi
    cat "$OWNED/template"
}

disk_copy() {
    local id
    id=$(make disk copy "$1" "${MADE[@]}" | jq -r .id)
    vx_wait 600 disk wait "$id" || die "the copy of disk $1 is not ready after 600 s: $(<"$VX_ERROR")"
    echo "$id"
}

mib() {
    case $1 in
        *G) echo $((${1%G} * 1024)) ;;
        *M) echo "${1%M}" ;;
        *) die "memory size must be like 256M or 1G, not '$1'" ;;
    esac
}

# redis_up ПАМЯТЬ СЕТЬ [ВОРКЕР] [IP] — машина с Redis без записи на диск под непрерывной записью в RAM; печатает ответ
# vx machine create. Пустой ВОРКЕР выбирает кластер.
redis_up() {
    local memory=$1 net=$2 on=${3:-} ip=${4:-} half template disk script
    half=$(($(mib "$memory") / 2))
    template=$(disk_template)
    disk=$(disk_copy "$template")
    script="redis-server --save '' --appendonly no --protected-mode no --daemonize yes \
--maxmemory ${half}mb --maxmemory-policy allkeys-lru
until redis-cli ping >/dev/null 2>&1; do sleep 0.1; done
exec redis-benchmark -q -t set -r $((half * 128)) -d 4096 -n 2000000000 -c 4 >/dev/null"
    make machine create "$disk" --name lazarus-redis --cpus 1 --memory "$memory" \
        --net "eth0=$net${ip:+:$ip}" ${on:+--on "$on"} --command sh --wait "${MADE[@]}" -- -c "$script"
}

# point_copy ТОЧКА [IP] — копии всех дисков точки и флаги машины из неё: BOOT_DISK и FROM_ARGS, с копией каждого диска и
# каждой картой точки. Звать не в $(…).
point_copy() {
    local shape name disk net address ip=${2:-}
    BOOT_DISK='' FROM_ARGS=()
    shape=$(vx point get "$1" --json)
    while read -r name disk; do
        disk=$(disk_copy "$disk" </dev/null)
        if [[ $name == boot ]]; then BOOT_DISK=$disk; else FROM_ARGS+=(--block "$name=$disk"); fi
    done < <(jq -r '.disks[] | "\(.name) \(.disk)"' <<<"$shape") # диски самой точки, не машины
    while read -r name net address; do
        FROM_ARGS+=(--net "$name=$net:${ip:-$address}")
    done < <(jq -r '.shape.devices[] | select(.kind == "net") | "\(.name) \(.network) \(.address)"' <<<"$shape")
    [[ -n $BOOT_DISK ]] || die "у точки $1 нет диска boot"
}

# redis_from_point ТОЧКА [ВОРКЕР] [IP] [ФЛАГИ vx machine create…] — машина из точки; печатает ответ vx machine create.
redis_from_point() {
    local point=$1 on=${2:-}
    point_copy "$point" "${3:-}"
    make machine create "$BOOT_DISK" --point "$point" --name lazarus-redis "${FROM_ARGS[@]}" ${on:+--on "$on"} --wait \
        "${MADE[@]}" "${@:4}"
}

# guest МАШИНА КОМАНДА — sh -c внутри машины, не дольше GUEST_LIMIT секунд: пропал воркер — vx ждёт ответа без конца
# (видели в эмуляции).
: "${GUEST_LIMIT:=60}"
guest() {
    local rc end=$((SECONDS + 30))
    while :; do
        rc=0
        timeout --foreground "$GUEST_LIMIT" vx machine exec "$1" --no-terminal -- sh -c "$2" 2>"$VX_ERROR" || rc=$?
        # Машина на паузе своего снимка: virtax отказал сразу, команда не начиналась (увидено в эмуляции) — повторить можно.
        ((rc != 0 && SECONDS < end)) || break
        grep -q 'phase: paused' "$VX_ERROR" || break
        sleep 0.2
    done
    ((rc != 124)) || echo "the machine did not answer in $GUEST_LIMIT s" >"$VX_ERROR"
    cat "$VX_ERROR" >&2
    return "$rc"
}

# gaps_start МАШИНА ШАГ_МС — сторож пауз (gaps.pl) в машине: остановки — в её /tmp/gaps. Идёт впереди всех процессов
# машины: иначе за паузу сошла бы очередь к процессору.
gaps_start() {
    guest "$1" "chrt -f 1 true 2>/dev/null && first='chrt -f 1'
nohup \$first perl -e '$(<"$ROOT/deploy/run/gaps.pl")' $2 >/tmp/gaps 2>&1 &"
}

# capture МАШИНА СРОК_С — снимок и ожидание готовности. Звать не в $(…). Итог — в CAPTURE_STATE: ready, refused (vx не
# принял), failed, not-ready (срок вышел, и virtax называет причиной слои этой точки: так выглядит 64-й слой), lost (отказ
# не доказан: нет связи с кластером или причины нет). Ещё CAPTURE_ID, CALL_MS, READY_MS, CAPTURE_ERROR.
capture() {
    local start
    start=$(now_ms)
    capture_start "$1"
    [[ -z $CAPTURE_ID ]] || capture_wait "$CAPTURE_ID" "$2" "$start"
}

# capture_start МАШИНА — только заказать точку: CAPTURE_STATE pending, refused или lost. Лишняя точка держала бы слои и
# портила опыт, поэтому после потерянного ответа (код 7) сперва ищем её по метке попытки, а потом заказываем снова.
capture_start() {
    local start out rc try mark
    start=$(now_ms)
    CAPTURE_ID='' CAPTURE_ERROR='' READY_MS=- CAPTURE_STATE=pending
    mark=lazarus-try=$start-$RANDOM
    for try in 1 2 3; do
        rc=0
        out=$(vx machine capture "$1" --label "$mark" "${MADE[@]}" 2>/dev/null) || rc=$?
        CAPTURE_ERROR=$(<"$VX_ERROR")
        if ((rc == 7)); then
            sleep 2
            out=$(vx point list --label "$mark" --json | jq '.points[0] // empty')
        fi
        [[ $rc == 7 && -z $out && $try != 3 ]] || break
    done
    if [[ -n $out ]]; then
        CAPTURE_ID=$(jq -er .id <<<"$out") CAPTURE_ERROR=''
    elif ((rc == 7)); then
        CAPTURE_STATE=lost CAPTURE_ERROR="нет связи с кластером, $CAPTURE_ERROR"
    else
        CAPTURE_STATE=refused
    fi
    CALL_MS=$(($(now_ms) - start))
}

# capture_wait ТОЧКА СРОК_С НАЧАЛО_МС
capture_wait() {
    local rc=0
    CAPTURE_ERROR='' READY_MS=- # от прошлой точки
    vx_wait "$2" point wait "$1" || rc=$?
    case $rc in
        0) CAPTURE_STATE=ready READY_MS=$(($(now_ms) - $3)) ;;
        7) CAPTURE_STATE=lost CAPTURE_ERROR="нет связи с кластером, $(<"$VX_ERROR")" ;;
        124) capture_late "$1" "$2" ;;
        *) CAPTURE_STATE=failed CAPTURE_ERROR=$(<"$VX_ERROR") ;;
    esac
}

# capture_late ТОЧКА СРОК_С — срок вышел. Отказ — только если точка не готова и virtax сам называет причиной её слои:
# почему, он пишет лишь в waiting машины. Пропадала ли связь, тогда неважно.
capture_late() {
    local point why cut=''
    CAPTURE_STATE=lost
    ! grep -q 'Waiting for the API' "$VX_ERROR" || cut="связь пропадала, пока ждали готовности"
    if ! point=$(timeout --foreground "$2" vx point get "$1" --json 2>"$VX_ERROR"); then
        CAPTURE_ERROR="за $2 с ответа о точке нет"
        [[ ! -s $VX_ERROR ]] || CAPTURE_ERROR+=": $(<"$VX_ERROR")"
    elif jq -e .ready <<<"$point" >/dev/null; then
        CAPTURE_ERROR="точка готова, но за $2 с ответ об этом не дошёл"
    elif ! why=$(vx machine get "$(jq -r .of <<<"$point")" --json | jq -r '.waiting // empty'); then
        CAPTURE_ERROR="не готова за $2 с, а причину не узнать: $(<"$VX_ERROR")"
    elif [[ $why == *"$1"*layers* ]]; then
        CAPTURE_STATE=not-ready CAPTURE_ERROR="не готова за $2 с: $why"
    else
        CAPTURE_ERROR=${cut:-"не готова за $2 с, а слоёв этой точки причиной virtax не назвал"}${why:+; waiting: $why}
    fi
}

point_drop() { vx point remove "$1" --json >/dev/null; }

# port_open МАШИНА ПОРТ — публичный порт из диапазона ports на eth0; печатает ответ vx. Пускает только наших клиентов:
# Redis в машине без пароля, и чужой FLUSHALL посреди прогона выглядел бы как потеря записей.
port_open() {
    local from
    from=$(clients_from)
    make port allocate ports tcp --name lazarus --to "$1:eth0:$2" --from "$from" "${MADE[@]}"
}

# clients_from — откуда приходят клиенты: LAZARUS_CLIENTS или адрес, с которого control видит эту машину.
clients_from() {
    local from=${LAZARUS_CLIENTS:-}
    [[ -n $from ]] || from=$(ssh_node control "echo \"\${SSH_CONNECTION%% *}\"")/32
    [[ $from =~ ^([0-9]+\.){3}[0-9]+/[0-9]+$ ]] || die "cannot tell where clients come from: set LAZARUS_CLIENTS=address/32"
    echo "$from"
}

# Часы control: по ним идёт и tcpdump на ingress.
ctrl_clock() { ssh_node control 'date +%s%6N'; }

# --- пакеты на узле ---------------------------------------------------------------------------------------------------

# need_tcpdump УЗЕЛ — звать до того, как заведена машина: иначе прогон сорвётся, когда она уже есть.
need_tcpdump() { ssh_node "$1" 'command -v tcpdump >/dev/null' || die "$1: нет tcpdump"; }

# ingress_start УЗЕЛ — tcpdump на control (ingress там же): всё, что приходит туннелем virtax с этого воркера. Часы —
# те же, что у контроллера.
ingress_start() {
    local at=LAZARUS_${1^^}_AT
    need "$at"
    # Чья машина, видно только внутри туннеля: печатаем и сами байты, а берём больше — впереди чужие заголовки.
    sniff control "$(python3 "$ROOT/deploy/run/tunnel.py" filter "${!at}")" -x -s 256
}
# sniff УЗЕЛ ФИЛЬТР [ФЛАГИ…] — $RUN/packets до wire_stop. Вывод идёт через ssh, а не в файл узла: под AppArmor tcpdump
# пишет не везде.
sniff() {
    local flags="--immediate-mode -s 128 -B 32768 -n -tt ${*:3} -i any" # без -s 128 теряет пакеты сам tcpdump
    WIRE=/tmp/${RUN_LABEL#*=}.pid WIRE_NODE=$1
    ssh_node "$1" "sudo -n sh -c 'echo \$\$ >$WIRE; exec tcpdump $flags \"$2\"'" \
        >"$RUN/packets" 2>"$RUN/tcpdump.log" &
    WIRE_SSH=$!
    within "${E2E_WAIT_S:-300}" "tcpdump на $1" grep -q 'listening on' "$RUN/tcpdump.log"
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
# wire_abort — уборке прерванного прогона: остановить запись, если она идёт.
wire_abort() {
    [[ -z ${WIRE:-} ]] || ssh_node "$WIRE_NODE" "sudo -n sh -c 'kill -INT \$(cat $WIRE); rm -f $WIRE'" || true
    WIRE=''
}

# Метка lazarus.protect=off говорит контроллеру, что остановка нарочная (ADR-0021). --label заменяет все метки сразу,
# поэтому метка прогона названа рядом.
machine_drop() {
    vx machine update "$1" --label "$RUN_LABEL" --label lazarus.protect=off --json >/dev/null &&
        vx machine stop "$1" --force --json >/dev/null &&
        vx_wait 120 machine wait "$1" stopped &&
        vx machine remove "$1" --json >/dev/null
}

# labelled ВИД — id объектов этого вида с меткой прогона. В ответе списка его массив единственный (0.1.18): machines,
# points, disks, networks, ports.
labelled() {
    local out
    out=$(vx "$1" list --label "$RUN_LABEL" --json) &&
        jq -r '[.[] | arrays] | if length == 1 then .[0][].id else error("expected exactly one list in the reply") end' <<<"$out"
}

# Всё своё ищем по метке: ответ на создание мог не дойти, а failover — завести новую машину и диски. Поэтому кругами,
# пока что-то находится. Не удалилось или уже пропало — не ошибка круга: решает то, что осталось в списках, — в LEFT.
machine_sweep() {
    local round kind id ids
    for ((round = 1; round <= 6; round++)); do
        LEFT=''
        for kind in port machine point disk network; do
            ids=$(labelled "$kind") || { LEFT+=" $kind: could not be listed;"; continue; }
            for id in $ids; do
                LEFT+=" $id"
                ((round < 6)) || continue # последний круг только проверяет
                case $kind in
                    port) vx port release "$id" --json >/dev/null || true ;;
                    machine) machine_drop "$id" || true ;;
                    *) vx "$kind" remove "$id" --json >/dev/null || true ;;
                esac
            done
        done
        [[ -n $LEFT ]] || break
        ((round == 6)) || sleep 2
    done
    rm -f "$OWNED/template" # диска-шаблона больше нет: следующая машина того же прогона заведёт новый
}

machine_cleanup() {
    machine_sweep
    rm -rf "$OWNED"
    [[ -z $LEFT ]] || die "not everything was removed, run label $RUN_LABEL; left:$LEFT"
    echo "removed everything labelled $RUN_LABEL"
}

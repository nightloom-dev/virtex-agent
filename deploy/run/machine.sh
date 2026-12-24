# shellcheck shell=bash
# shellcheck disable=SC2034  # CAPTURE_*, CALL_MS, READY_MS читают те, кто подключает
# Общая обвязка машин стенда для экспериментов, demo и e2e. Подключает lib.sh; функции — в docs/modules/deploy.md.
# Всё созданное помечено меткой прогона и убирается при любом выходе, чужое не трогается.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
REDIS_IMAGE=${LAZARUS_REDIS_IMAGE:-docker.io/library/redis:7.4}

# machine_init — после result_start: от него зависит уборка.
machine_init() {
    need VIRTAX_API VIRTAX_API_KEY
    need_cmd vx jq timeout
    OWNED=$(mktemp -d) # рабочая папка прогона: диск-шаблон и последняя ошибка vx
    RUN_LABEL=lazarus-run=$(date -u +%Y%m%d%H%M%S)-$$
    MADE=(--label "$RUN_LABEL" --json)
    result_cleanup machine_cleanup
}

now_ms() { date +%s%3N; }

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

# pool_has ЭПОХ — в пуле свободно не меньше ЭПОХ × 64 МиБ (машина с одним диском, A-37), иначе die с обоими числами.
# handed — выданное воркеру впрок, а не занятое: ему доступны остаток выданного и ещё не выданное, минус reserve.
# Воркер машины заранее неизвестен, поэтому берётся наименьшее по воркерам.
pool_has() {
    local free want=$(($1 * 64))
    free=$(vx cluster pool --json | jq -er '.reserve as $r | [.volumes[] | (.size - .handed) as $rest |
        [.by[] | .handed - .used + $rest] | min // $rest] | add - $r | . / 1048576 | floor')
    ((free >= want)) || die "в пуле свободно $free МиБ, а на $1 эпох нужно $want МиБ"
}

net_create() { make network create --name lazarus "${MADE[@]}" | jq -r .id; }

# Диск из образа Redis, один на прогон; машины берут его копии.
disk_template() {
    local id
    if [[ ! -s $OWNED/template ]]; then
        id=$(make disk from-image "$REDIS_IMAGE" "${MADE[@]}" | jq -r .id)
        timeout --foreground 600 vx disk wait "$id" --json >/dev/null || die "диск из $REDIS_IMAGE не готов за 600 с"
        echo "$id" >"$OWNED/template"
    fi
    cat "$OWNED/template"
}

disk_copy() {
    local id
    id=$(make disk copy "$1" "${MADE[@]}" | jq -r .id)
    timeout --foreground 600 vx disk wait "$id" --json >/dev/null || die "копия диска $1 не готова за 600 с"
    echo "$id"
}

mib() {
    case $1 in
        *G) echo $((${1%G} * 1024)) ;;
        *M) echo "${1%M}" ;;
        *) die "размер памяти: 256M или 1G, а не '$1'" ;;
    esac
}

# redis_up ПАМЯТЬ СЕТЬ [ВОРКЕР] [IP] — машина с Redis без записи на диск под непрерывной записью в RAM; печатает ответ
# vx machine create. Пустой ВОРКЕР выбирает кластер. Список пауз дольше 30 мс (нс) гость копит в ключе lazarus:gaps.
redis_up() {
    local memory=$1 net=$2 on=${3:-} ip=${4:-} half template disk script
    half=$(($(mib "$memory") / 2))
    template=$(disk_template)
    disk=$(disk_copy "$template")
    script="redis-server --save '' --appendonly no --protected-mode no --daemonize yes \
--maxmemory ${half}mb --maxmemory-policy allkeys-lru
until redis-cli ping >/dev/null 2>&1; do sleep 0.1; done
(p=\$(date +%s%N); while sleep 0.01; do n=\$(date +%s%N); g=\$((n - p)); p=\$n
[ \$g -le 30000000 ] || redis-cli rpush lazarus:gaps \$g >/dev/null; done) &
exec redis-benchmark -q -t set -r $((half * 128)) -d 4096 -n 2000000000 -c 4 >/dev/null"
    make machine create "$disk" --name lazarus-redis --cpus 1 --memory "$memory" \
        --net "eth0=$net${ip:+:$ip}" ${on:+--on "$on"} --command sh --wait "${MADE[@]}" -- -c "$script"
}

# redis_from_point ТОЧКА [ВОРКЕР] [IP] — машина из точки: называет копию каждого диска и каждую карту точки.
redis_from_point() {
    local point=$1 on=${2:-} ip=${3:-} shape name disk net address boot=''
    local -a args=()
    shape=$(vx point get "$point" --json)
    while read -r name disk; do
        disk=$(disk_copy "$disk" </dev/null)
        if [[ $name == boot ]]; then boot=$disk; else args+=(--block "$name=$disk"); fi
    done < <(jq -r '.disks[] | "\(.name) \(.disk)"' <<<"$shape") # диски самой точки, не машины
    while read -r name net address; do
        args+=(--net "$name=$net:${ip:-$address}")
    done < <(jq -r '.shape.devices[] | select(.kind == "net") | "\(.name) \(.network) \(.address)"' <<<"$shape")
    [[ -n $boot ]] || die "у точки $point нет диска boot"
    make machine create "$boot" --point "$point" --name lazarus-redis "${args[@]}" ${on:+--on "$on"} --wait "${MADE[@]}"
}

# guest МАШИНА КОМАНДА — sh -c внутри машины.
guest() { vx machine exec "$1" --no-terminal -- sh -c "$2"; }

# capture МАШИНА СРОК_С — снимок и ожидание готовности. Звать не в $(…). Итог — в CAPTURE_STATE: ready, refused (vx не
# принял), failed, not-ready (срок вышел: так выглядит 64-й слой). Ещё CAPTURE_ID, CALL_MS, READY_MS, CAPTURE_ERROR.
capture() {
    local start
    start=$(now_ms)
    capture_start "$1"
    [[ $CAPTURE_STATE == refused ]] || capture_wait "$CAPTURE_ID" "$2" "$start"
}

# capture_start МАШИНА — только заказать точку: CAPTURE_STATE pending или refused.
capture_start() {
    local start out
    start=$(now_ms)
    CAPTURE_ID='' CAPTURE_ERROR='' READY_MS=- CAPTURE_STATE=pending
    if out=$(vx machine capture "$1" "${MADE[@]}" 2>"$OWNED/err"); then
        CAPTURE_ID=$(jq -er .id <<<"$out")
    else
        CAPTURE_STATE=refused CAPTURE_ERROR=$(<"$OWNED/err")
    fi
    CALL_MS=$(($(now_ms) - start))
}

# capture_wait ТОЧКА СРОК_С НАЧАЛО_МС
capture_wait() {
    local rc=0
    timeout --foreground "$2" vx point wait "$1" --json >/dev/null 2>"$OWNED/err" || rc=$?
    case $rc in
        0) CAPTURE_STATE=ready READY_MS=$(($(now_ms) - $3)) ;;
        124) CAPTURE_STATE=not-ready CAPTURE_ERROR="не готова за $2 с" ;;
        *) CAPTURE_STATE=failed CAPTURE_ERROR=$(<"$OWNED/err") ;;
    esac
}

point_drop() { vx point remove "$1" --json >/dev/null; }

# port_open МАШИНА ПОРТ — публичный порт из диапазона ports на eth0; печатает ответ vx.
port_open() { make port allocate ports tcp --name lazarus --to "$1:eth0:$2" "${MADE[@]}"; }

# Метка lazarus.protect=off говорит контроллеру, что остановка нарочная (ADR-0021). --label заменяет все метки сразу,
# поэтому метка прогона названа рядом.
machine_drop() {
    vx machine update "$1" --label "$RUN_LABEL" --label lazarus.protect=off --json >/dev/null &&
        vx machine stop "$1" --force --json >/dev/null &&
        timeout --foreground 120 vx machine wait "$1" stopped --json >/dev/null &&
        vx machine remove "$1" --json >/dev/null
}

# labelled ВИД — id объектов этого вида с меткой прогона. В ответе списка берётся его единственный массив: ключи списков
# дисков, сетей и портов не сняты.
labelled() {
    local out
    out=$(vx "$1" list --label "$RUN_LABEL" --json) &&
        jq -r '[.[] | arrays] | if length == 1 then .[0][].id else error("в ответе не один список") end' <<<"$out"
}

# Всё своё ищем по метке: ответ на создание мог не дойти, а failover — завести новую машину и диски. Поэтому кругами,
# пока что-то находится. Не удалилось или уже пропало — не ошибка круга: решает то, что осталось в списках.
machine_cleanup() {
    local round kind id ids left
    for ((round = 1; round <= 6; round++)); do
        left=''
        for kind in port machine point disk network; do
            ids=$(labelled "$kind") || { left+=" $kind: список не получен;"; continue; }
            for id in $ids; do
                left+=" $id"
                ((round < 6)) || continue # последний круг только проверяет
                case $kind in
                    port) vx port release "$id" --json >/dev/null || true ;;
                    machine) machine_drop "$id" || true ;;
                    *) vx "$kind" remove "$id" --json >/dev/null || true ;;
                esac
            done
        done
        [[ -n $left ]] || break
        ((round == 6)) || sleep 2
    done
    rm -rf "$OWNED"
    [[ -z $left ]] || die "не всё убрано, метка прогона $RUN_LABEL; осталось:$left"
    echo "убрано всё с меткой $RUN_LABEL"
}

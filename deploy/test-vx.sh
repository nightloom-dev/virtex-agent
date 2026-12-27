#!/usr/bin/env bash
# Подставной vx: STUB — папка состояния, STUB_DATA — записанные ответы настоящего, STUB_… — что ломается (test-stand.sh).
# shellcheck disable=SC2153
set -eu
data=$STUB_DATA what="$1 $2"
on='' labels=()
args=("$@")
for ((i = 0; i < ${#args[@]}; i++)); do
    case ${args[i]} in
        --on) on=${args[i + 1]} ;;
        --label) labels+=("${args[i + 1]}") ;;
    esac
done
tick() { echo $(($(cat "$STUB/clock") + $1)) >"$STUB/clock"; }
count() { local n=$(($(cat "$STUB/n-$1" 2>/dev/null || echo 0) + 1)); echo $n >"$STUB/n-$1"; echo $n; }
# first ЗНАЧЕНИЕ ИМЯ — эта команда названа в переменной, и такой ещё не было.
first() { [[ $1 == "$what" && ! -e $STUB/did-$2 ]] && touch "$STUB/did-$2"; }
refuse() { echo "error: $2" >&2; exit "$1"; }
listed() { [[ " $1 " == *" $2 "* ]]; } # НОМЕРА НОМЕР
is() { grep -qxF "$2" "$STUB/$1" 2>/dev/null; } # ЧТО ТОЧКА
live() { find "$STUB/live" -name "$1_*" -printf '%f\n'; }
# new ВИД ФАЙЛ — ответ из файла с новым id; объект считается живым, метки — внутри его файла.
new() {
    local id
    id=$1_$(count id)
    printf '%s\n' "${labels[@]}" >"$STUB/live/$id"
    [[ $1 != mch ]] || echo "$id ${args[2]}" >>"$STUB/disk-of"
    jq --arg id "$id" --arg on "${on:-worker-1}" '.id = $id | if .on then .on = $on else . end' "$data/$2.out"
}
# event ЧТО ТОЧКА МС — событие о точке: строка настоящего кластера, id и время свои. Сразу в файл, куда пишет vx cluster
# events, иначе скрипт спросил бы раньше, чем оно дошло.
event() {
    jq -c --arg what "$1" --arg point "$2" --argjson ms "$3" 'select(.what == $what) | .point = $point |
        .time = ($ms / 1000 | todateiso8601[:-1]) + "." + ($ms % 1000 + 1000 | tostring[1:]) + "Z"' \
        "$data/events-failover.out" >>"$(<"$STUB/events-to")"
}
# worker_line МС ФАЙЛ ЗАМЕНЫ — строка журнала воркера из testdata; время в ней — часы воркера в этот миг.
worker_line() {
    local at
    at=$(jq -rn --argjson ms $(($1 + ${STUB_SKEW:-0} * 1000)) '($ms / 1000 | floor | todateiso8601[:-1]) + "." +
        (($ms % 1000 + 1000) % 1000 + 1000 | tostring[1:]) + "000Z"')
    echo "$1 $(sed "s/^[^ ]*/$at/; $3" "$data/$2.out")" >>"$STUB/worker-log"
}
# merge — в окне (воркера спросили, который час, а снимка ещё не было) удаление точки кончается слиянием: через
# STUB_MERGE мс, none — никогда; STUB_MERGE_GROW — на столько мс позже за каждый уже сделанный снимок. STUB_NEIGHBOUR — на том же воркере чужая машина слила слои и сняла диск раньше нашей.
merge() {
    local now machine
    [[ -e $STUB/window ]] || return 0
    now=$(<"$STUB/clock") machine=$(basename "$(live mch | head -n 1)")
    if [[ -n ${STUB_NEIGHBOUR:-} ]]; then
        worker_line "$now" worker-merge 's/layers=13/layers=63/'
        worker_line "$now" worker-freeze ''
    fi
    [[ ${STUB_MERGE:-100} == none ]] || worker_line $((now + ${STUB_MERGE:-100} + $(cat "$STUB/n-capture") * ${STUB_MERGE_GROW:-0})) worker-merge \
        "s/mch_f493ae81f9409079c214/$machine/g"
}
# list ВИД КЛЮЧ — в ответе только живые объекты этого вида с названными метками.
list() {
    local id label ids=()
    for id in $(live "$1"); do
        for label in "${labels[@]}"; do grep -qxF -- "$label" "$STUB/live/$id" || continue 2; done
        ids+=("$id")
    done
    jq -n --arg key "$2" '{($key): [$ARGS.positional[] | {id: .}]}' --args "${ids[@]}"
}
gone() {
    [[ $1 != "${STUB_KEEP:-none}"_* ]] || return 0
    rm "$STUB/live/$1" 2>/dev/null || refuse 3 "no such object"
}
answer() {
    case $what in
        "cluster version") cat "$data/cluster-version.out" ;;
        "cluster pool")
            # STUB_RETURN_LAG — столько вопросов после удаления диска место ещё занято.
            lag=$(cat "$STUB/lag" 2>/dev/null || echo 0)
            ((lag == 0)) || { echo $((lag - 1)) >"$STUB/lag"; STUB_POOL=0; }
            jq --argjson size "${STUB_POOL:-343597383680}" --argjson reserve "${STUB_RESERVE:-68719476736}" \
                --argjson by "${STUB_BY:-null}" --argjson points "$(held)" '.volumes[0].size = $size |
                .reserve = $reserve | .volumes[0].used = $points * 67108864 |
                if $by then .volumes[0].by = $by else . end' "$data/cluster-pool.out" ;;
        "cluster events")
            readlink "/proc/$$/fd/1" >"$STUB/events-to"
            cat "$data/events-failover.out"
            echo $$ >"$STUB/events-pid"
            exec /bin/sleep 600 ;;
        "node list") cat "$data/node-list-${STUB_NODES:-cluster}.out" ;;
        "network create") new net network-create ;;
        "network remove") [[ -z $(live mch) ]] || refuse 4 "a machine is on it"; gone "$3" ;;
        "disk from-image") new dsk disk-from-image ;;
        "disk copy") new dsk disk-copy ;;
        "disk create") new dsk disk-create ;;
        "disk wait") cat "$data/disk-wait.out" ;;
        "disk remove")
            for id in $(live mch); do ! grep -qx "$id $3" "$STUB/disk-of" || refuse 4 "a machine has it"; done
            echo "${STUB_RETURN_LAG:-0}" >"$STUB/lag"
            gone "$3" ;;
        "disk list") list dsk disks ;;
        "network list") list net networks ;;
        "port list") list prt ports ;;
        "machine create")
            [[ -z ${STUB_DIE:-} ]] || { cat "$data/disk-copy-not-ready.err" >&2; exit 4; }
            # диск в ответе — тот, что назвали.
            new mch machine-create | jq --arg disk "$3" '(.shape.devices[] | select(.name == "boot")).disk = $disk' ;;
        "machine get") # у неготовой точки причина только здесь, текст — из docs/architecture/virtax-0.1.18.md
            [[ -e $STUB/live/$3 ]] || refuse 3 "no such machine"
            late=$(grep -xF -f <(live pnt) "$STUB/stuck" 2>/dev/null) || true
            [[ -z ${STUB_BLIND:-} || -z $late ]] || refuse 4 "$STUB_BLIND"
            jq --arg late "${late##*$'\n'}" --arg why "$STUB_WHY" --arg other "${STUB_WAITING:-}" 'if $late == "" then .
                elif $other != "" then .waiting = $other elif $why == "" then . else
                .waiting = "its capture as point \($late) \($why)" end' "$data/machine-get-running.out" ;;
        "machine update") printf '%s\n' "${labels[@]}" >"$STUB/live/$3" ;; # --label заменяет все метки сразу
        "machine stop") # настоящий vx остановит и так, но защищённую машину контроллер счёл бы погибшей (ADR-0021)
            grep -qxF lazarus.protect=off "$STUB/live/$3" || refuse 2 "остановка без метки lazarus.protect=off"
            cat "$data/machine-stop.out" ;;
        "machine wait")
            ! first "${STUB_STUBBORN:-}" stubborn || refuse 1 "it still runs"
            cat "$data/machine-wait-stopped.out" ;;
        "machine remove") gone "$3" ;;
        "machine list") list mch machines ;;
        "machine capture")
            n=$(count capture)
            listed "${STUB_REFUSE_AT:-}" "$n" && refuse 4 $'the machine cannot do this in the phase it is in\n  phase: stopped'
            listed "${STUB_LOST_AT:-}" "$n" && refuse 7 "no control node is leading right now"
            [[ -n ${STUB_NO_FREEZE:-} ]] ||
                worker_line "$(<"$STUB/clock")" worker-freeze "s/dsk_166e1fc09cdb203d4c42/$(sed -n "s/^$3 //p" \
                    "$STUB/disk-of")/"
            rm -f "$STUB/window"
            tick $((${STUB_ORDER:-0} + n * ${STUB_GROW:-0})) # STUB_GROW — на столько мс дороже каждый следующий снимок
            out=$(new pnt machine-capture)
            id=$(jq -r .id <<<"$out")
            echo "$id $3" >>"$STUB/point-of"
            # Точка не готова; готова, а связи нет: молчит всё, пропадала на время ожидания, не дошёл только ответ; имя API
            # не нашлось (gone); точка не готова, а point get отказывает (denied).
            for kind in stuck silent cut missed gone denied; do
                at=STUB_${kind^^}_AT
                ! listed "${!at:-}" "$n" || echo "$id" >>"$STUB/$kind"
            done
            # STUB_READY — за сколько мс точки готовы по событиям кластера: «на чётных снимках, на нечётных».
            if [[ -n ${STUB_READY:-} ]]; then
                read -ra ready <<<"$STUB_READY"
                event point-captured "$id" "$(<"$STUB/clock")"
                echo $(($(<"$STUB/clock") + ready[n % 2])) >"$STUB/ready-$id"
            fi
            echo "$out" ;;
        "machine exec")
            case ${*: -1} in
                *'redis-cli info stats') echo "total_commands_processed:$(($(count info) * 1000))" ;;
                *"sort "*) [[ -z ${STUB_MUTE:-} ]] || exec /bin/sleep 20 ;;& # воркер пропал: vx молчит
                *nohup*) [[ -z ${STUB_PAUSED:-} ]] ||
                    refuse 125 $'the machine cannot do this in the phase it is in\n  phase: paused' ;;&
                *) sh -c "${args[-1]//\/tmp\/gaps/$STUB/gaps}" ;; # выполняется как есть, только файл свой
            esac ;;
        "point wait") # без связи настоящий vx не выходит: пишет об этом раз в 10 с или просто молчит
            ! is cut "$3" || echo "│ Waiting for the API…" >&2
            ! is gone "$3" || refuse 7 "failed to lookup the API name"
            ! { is stuck "$3" || is silent "$3" || is cut "$3" || is missed "$3" || is denied "$3"; } || exec /bin/sleep 20
            [[ -z ${STUB_READY:-} ]] || event point-ready "$3" "$(<"$STUB/ready-$3")"
            tick $((${STUB_WAIT:-200} + $(cat "$STUB/n-capture") * ${STUB_GROW:-0}))
            cat "$data/point-wait.out" ;;
        "point get")
            ! is silent "$3" || exec /bin/sleep 20
            ! is denied "$3" || refuse 4 "point get is broken here"
            if is stuck "$3" || is cut "$3"; then
                jq --arg of "$(sed -n "s/^$3 //p" "$STUB/point-of")" '.ready = false | .of = $of' "$data/point-pin.out"
                return
            fi
            pinned=. # на чужом воркере точка вся с третьего вопроса
            [[ $(count point-get) -lt 3 || -n ${STUB_PIN_NEVER:-} ]] ||
                pinned='.pinned |= (.on = ["worker-0"] | del(.waiting))'
            jq "$pinned" "$data/point-pin.out" ;;
        "point remove")
            echo "$(<"$STUB/clock")" >>"$STUB/journal" # когда удалена: held
            merge
            tick 100
            [[ $(count point-remove) != "${STUB_BREAK_AT:-}" ]] || refuse 4 "broken here"
            gone "$3" ;;
        "point list")
            # Failover во время уборки: машина со своим диском появляется, когда список машин уже прочитан.
            if [[ -n ${STUB_LATE:-} && -e $STUB/cleanup && ! -e $STUB/late ]]; then
                touch "$STUB/late"
                args[2]=$(new dsk disk-copy | jq -r .id)
                new mch machine-create >/dev/null
            fi
            list pnt points ;;
        "point pin")
            [[ -z ${STUB_PIN_FAIL:-} ]] || refuse 5 "a worker's own disk has no room to keep all of it"
            cat "$data/point-pin.out" ;;
        "port allocate") new prt port-allocate ;;
        "port route") cat "$data/port-route.out" ;;
        "port release") gone "$3" ;;
        *) refuse 2 "заглушка не знает: $*" ;;
    esac
}
echo "$*" >>"$STUB/log"
[[ $what != "port list" ]] || touch "$STUB/cleanup" # порты спрашивает только уборка, и первыми
! first "${STUB_BUSY:-}" busy || refuse 7 "no control node is leading right now"
[[ $what != "machine capture" ]] || live pnt | wc -l >>"$STUB/points-before"
if first "${STUB_LOST:-}" lost; then answer "$@" >/dev/null; refuse 7 "the connection was lost"; fi
# Ctrl-C или другой сигнал, пока vx отвечает на создание: объект уже есть, ответ не дошёл.
if first "${STUB_INT:-}" int; then answer "$@" >/dev/null; kill -"${STUB_SIGNAL:-INT}" 0; fi
answer "$@"

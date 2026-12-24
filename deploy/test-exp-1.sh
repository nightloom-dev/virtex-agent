#!/usr/bin/env bash
# Прогон deploy/run/exp-1.sh и machine.sh с подставными vx и ssh — это не virtax. Ответы vx и строки журналов воркера —
# из testdata/vx (дословные), меняются только id. Часы подставные: date и sleep из папки заглушек, поэтому доля защиты
# известна заранее.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"
need_cmd jq git timeout

copy=$(mktemp -d)
trap 'rm -rf "$copy"' EXIT
cp -r "$ROOT/deploy" "$copy/"
mkdir "$copy/stub" "$copy/state"
printf '/stub/\n/state/\n' >"$copy/.gitignore"
git -C "$copy" init -q
git -C "$copy" add .gitignore deploy
git -C "$copy" -c user.name=t -c user.email=t@example.com commit -q -m t

cat >"$copy/stub/date" <<'STUB_DATE'
#!/bin/sh
[ "$*" = +%s%3N ] && exec cat "$STUB/clock"
exec /bin/date "$@"
STUB_DATE
cat >"$copy/stub/sleep" <<'STUB_SLEEP'
#!/bin/sh
awk -v s="$1" -v t="$(cat "$STUB/clock")" 'BEGIN { printf "%.0f\n", t + s * 1000 }' >"$STUB/clock"
STUB_SLEEP
# Сторож пауз в заглушке не работает, а отдаёт вывод настоящего; что запускали — в файле. Сам он не кончается, поэтому
# ждёт следующего вызова vx; не дождался — тот, кто его запустил, стоит и ждёт его.
cat >"$copy/stub/nohup" <<'STUB_NOHUP'
#!/bin/sh
printf '%s\n' "$@" >"$STUB/nohup"
cat "$STUB_DATA/guest-gaps.out"
calls=$(wc -l <"$STUB/log")
for _ in $(seq 100); do
    [ "$(wc -l <"$STUB/log")" = "$calls" ] || exit 0
    /bin/sleep 0.1
done
echo "держит вызов" >>"$STUB/nohup"
STUB_NOHUP
printf '#!/bin/sh\n' >"$copy/stub/chrt"
# Сколько точек занимают место: живые и те, что удалили не раньше STUB_DRAIN мс назад — virtax отдаёт его не сразу.
cat >"$copy/stub/held" <<'STUB_HELD'
#!/bin/sh
{
    find "$STUB/live" -name 'pnt_*'
    awk -v now="$(cat "$STUB/clock")" -v drain="${STUB_DRAIN:-0}" '$1 + drain > now' "$STUB/journal"
} | wc -l
STUB_HELD
cat >"$copy/stub/ssh" <<'STUB_SSH'
#!/bin/sh
[ "$1" != -G ] || exit 0
for last; do :; done
case $last in
    *'uname -n'*) echo stand-node ;;
    *installed-server-version-control*) echo 0.1.18 ;;
    *'echo "ядро'*) echo "ядро 6.17.0" ;;
    *SSH_CONNECTION*) echo "${STUB_FROM-198.51.100.7}" ;;
    # Шапка — строка из программы virtax-control, строки слоёв ненастоящие: скрипт их только считает. Два слоя своих и
    # по одному от точки.
    *'virtax-control '*) printf 'LAYER\tIS\tWHOLE\tSEGMENTS\nодин\nдва\n' && seq "$(held)" ;;
    *'date +%s'*) # часы воркера уходят от остальных на STUB_SKEW секунд, а дорога туда и обратно стоит 30 мс
        [ -z "${STUB_NO_DATE:-}" ] || { echo "Connection timed out" >&2; exit 255; }
        now=$(cat "$STUB/clock")
        awk -v now="$now" -v skew="${STUB_SKEW:-0}" 'BEGIN { printf "%.3f\n", now / 1000 + skew }'
        echo $((now + 30)) >"$STUB/clock" ;;
    *journalctl* | */run/virtax/vmm/*)
        [ -z "${STUB_NO_JOURNAL:-}" ] || { echo "sudo: a password is required" >&2; exit 1; }
        case $last in
            *'state is taken'*) # снимки чужой машины в сводку попасть не должны; STUB_MUTE — журнал без снимков
                machine=$(basename "$(ls -d "$STUB"/live/mch_*)")
                mkdir -p "$STUB/vmm"
                if [ -n "${STUB_MUTE:-}" ]; then : ; else cat "$STUB_DATA/vmm-captures.out"; fi >"$STUB/vmm/1.log"
                sed "s/mch_f493ae81f9409079c214/$machine/" "$STUB/vmm/1.log" >"$STUB/vmm/2.log"
                sh -c "$(printf '%s' "$last" | sed "s#^sudo -n ##; s#/run/virtax/vmm/#$STUB/vmm/#")" ;;
            *) awk -v since="${last##*--since @}" -v skew="${STUB_SKEW:-0}" \
                '$1 / 1000 + skew >= since { print $2 }' "$STUB/journal" ;;
        esac ;;
esac
STUB_SSH
cat >"$copy/stub/vx" <<'STUB_VX'
#!/usr/bin/env bash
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
            jq --arg late "${late##*$'\n'}" --arg why "$STUB_WHY" 'if $late == "" or $why == "" then . else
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
            tick "${STUB_ORDER:-0}"
            out=$(new pnt machine-capture)
            id=$(jq -r .id <<<"$out")
            # Точка не готова; готова, а связи нет: молчит всё, пропадала на время ожидания, не дошёл только ответ.
            for kind in stuck silent cut missed; do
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
            ! { is stuck "$3" || is silent "$3" || is cut "$3" || is missed "$3"; } || exec /bin/sleep 20
            [[ -z ${STUB_READY:-} ]] || event point-ready "$3" "$(<"$STUB/ready-$3")"
            tick "${STUB_WAIT:-200}"
            cat "$data/point-wait.out" ;;
        "point get")
            ! is silent "$3" || exec /bin/sleep 20
            if is stuck "$3" || is cut "$3"; then
                jq --arg of "$(live mch)" '.ready = false | .of = $of' "$data/point-pin.out"
                return
            fi
            pinned=. # на чужом воркере точка вся с третьего вопроса
            [[ $(count point-get) -lt 3 || -n ${STUB_PIN_NEVER:-} ]] ||
                pinned='.pinned |= (.on = ["worker-0"] | del(.waiting))'
            jq "$pinned" "$data/point-pin.out" ;;
        "point remove")
            echo "$(<"$STUB/clock") Forget([Memory(…)])" >>"$STUB/journal"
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
STUB_VX
chmod +x "$copy/stub/"*

# run СКРИПТ [ПЕРЕМЕННЫЕ…] — чистое окружение и пустой стенд; отчёт в $report, код в $code. Следить за событиями после
# прогона некому.
run() {
    local script=$1
    shift
    rm -rf "$copy/results" "$copy/state"
    mkdir -p "$copy/state/live" "$copy/state/tmp"
    echo 1000000 >"$copy/state/clock"
    : >"$copy/state/journal"
    code=0
    # Своя группа процессов: заглушка изображает Ctrl-C сигналом всей группе.
    setsid -w env --default-signal=INT -i PATH="$copy/stub:$PATH" HOME="$copy" STUB="$copy/state" \
        TMPDIR="$copy/state/tmp" STUB_DATA="$copy/deploy/run/testdata/vx" VIRTAX_API=https://stand.invalid VIRTAX_API_KEY=x \
        LAZARUS_LAYOUT=cluster LAZARUS_CONTROL_SSH=u@c LAZARUS_WORKER1_SSH=u@w1 \
        LAZARUS_WORKER2_SSH=u@w2 STUB_WHY="$why" "$@" bash "$copy/$script" >"$copy/state/out" 2>&1 || code=$?
    report=$(cat "$copy"/results/*.md 2>/dev/null || true)
    if [[ -e $copy/state/events-pid ]] && kill -0 "$(<"$copy/state/events-pid")" 2>/dev/null; then
        die "vx cluster events пережил прогон"
    fi
}
# Почему точка не готова — слова virtax; late N — что говорит скрипт об N-й неготовой точке прогона.
why="has not gone through yet, and is tried again: its memory on this worker has 64 layers, as many as a region may \
have, and cannot be frozen once more"
late() { echo "не готова за 1 с: its capture as point $(sed -n "$1p" "$copy/state/stuck") $why"; }
fail() { die "$* (код $code): $report $(<"$copy/state/out")"; }
has() { [[ $report == *"$1"* ]] || fail "в файле результата нет '$1'"; }
all_removed() {
    local left
    left=$(ls "$copy/state/live")
    [[ -z $left ]] || fail "не убрано: $left"
}

small=(EXP1_MEMORY=256M EXP1_CHAIN_LIMIT=8 EXP1_GENERATIONS=2 EXP1_EPOCHS=3 EXP1_FULL_EVERY=2 EXP1_OBSERVE=2
    EXP1_CONCURRENT=2 EXP1_MERGE_WAIT=1)

# Известные данные. Точка готова 200 мс, удаление 100 мс, выдержка 1 с, эпоха по плану 250 мс. Окно с базовой: 100 +
# 1000 + 200 = 1300, полное: 200 + 1000 + 200 = 1400. Эпох вне окон 4, это 1000 мс из 3700: защищено 27,0 %. Место
# удалённого диска и удалённых точек возвращается в пул не сразу. Часы воркера спешат на час: строки его журнала всё
# равно считаны верно.
run deploy/run/exp-1.sh "${small[@]}" STUB_RETURN_LAG=3 STUB_DRAIN=1000 STUB_SKEW=3600
((code == 0)) || fail "подставной прогон не прошёл"
has "Отказа нет: 8 снимков"
has "| 1 | с-базовой | 100 | 1000 | 200 | 1300 | 1 |"
has "| 2 | полная | 200 | 1000 | 200 | 1400 | 2 |"
has "Под защитой 1000 мс (4 эпох), в окнах 2700 мс. **Доля защищённого времени: не меньше 27.0%**"
has "полных компактификаций: 1."
has "| 8 | 0 | 200 | ready | 536870912 | 68719476736 | 10 |"
# Точки удалены за 800 мс: сперва их место и слои ещё держатся, через две секунды — уже нет.
has "| 0 | 536870912 | 68719476736 | 10 | 692076544 | 40960 | 1624862720 | 67377299456 | running | - |"
has "| 2 | 0 | 68719476736 | 2 | 692076544 | 40960 | 1624862720 | 67377299456 | running | - |"
has "Следующий Capture: ready, до готовности 200 мс."
has "| 1 | pending 0 мс | ready | 200 |"
has "| 2 | pending 0 мс | ready | 400 |"
# Отказа не было, поэтому это не «нет», как бы мала ни вышла доля.
has "- 256M, выдержка 1 с: не доказано — параметры не по плану: EXP1_GENERATIONS EXP1_EPOCHS EXP1_FULL_EVERY; доля не \
меньше 27.0%, а нужно 90%"
has "- 256M: не доказано"
has "**Закреплено на worker-0 за 2000 мс**"
# Сводка: снимок в событиях один, поэтому из остановок машины взята одна, самая долгая. В журнале VMM снимков этой машины
# пять, и столько же чужих.
has "| пауза: машина стояла; всего остановок от 3 мс — 10 | 1 | 1535.7 | 1535.7 | 1535.7 |"
has "| из неё VMM снимал состояние | 5 | 17.8 | 25.6 | 25.6 |"
has "| от снимка до готовности: события кластера | 1 | 9277.2 | 9277.2 | 9277.2 |"
# Сторож дошёл до машины целым и впереди всех процессов.
[[ $(<"$copy/state/nohup") == "chrt"$'\n'"-f"$'\n'"1"$'\n'"perl"$'\n'"-e"$'\n'"$(<"$copy/deploy/run/gaps.pl")"$'\n'"1" ]] ||
    fail "сторож пауз запущен не так: $(<"$copy/state/nohup")"
has "итог: успех"
has "убрано всё с меткой"
[[ $report != *прерван* ]] || fail "законченный прогон назван прерванным"
all_removed
# Сколько точек было перед каждым снимком: цепочка, следующий после удаления, два сразу, Pin, а на второй машине база,
# эпохи и окна. Перед каждым опытом точек нет, а в окне остаётся одна базовая или ни одной.
points_before() {
    local before
    before=$(paste -sd' ' "$copy/state/points-before")
    [[ $before == "0 1 2 3 4 5 6 7 0 0 1 0 0 1 2 1 1 2 0" ]] || fail "живых точек перед снимками: $before"
}
points_before
# В журнале воркера после удаления точек цепочки — все восемь Forget: режем его по часам воркера, а не по своим.
forgotten() {
    has "Журнал воркера после удаления:"$'\n```\n'"$(printf 'Forget([Memory(…)])\n%.0s' {1..8})"$'\n```'
}
forgotten
# Диск машины убирается сразу после серии, а не в конце прогона.
calls=$(<"$copy/state/log")
[[ $calls == *"machine remove mch_"*"disk remove dsk_"*"machine create dsk_"*"machine remove mch_"*"network list"* ]] ||
    fail "машины серий убраны не так: $calls"

# Точка готова дольше плана: по событиям кластера 100 мс на чётных снимках и 400 на нечётных, а машина оператора видит
# 500, и ещё 40 идёт сам заказ. Эпохи — снимки 14, 15, 17 и 18, это 250 + 400 + 400 + 250 = 1300 мс; окна 1640 и 1740.
# Часы воркера отстают.
run deploy/run/exp-1.sh "${small[@]}" "STUB_READY=100 400" STUB_ORDER=40 STUB_WAIT=500 STUB_SKEW=-3600
((code == 0)) || fail "прогон с медленными точками не прошёл"
has "Под защитой 1300 мс (4 эпох), в окнах 3380 мс. **Доля защищённого времени: не меньше 27.7%**"
has "| 1 | с-базовой | 100 | 1000 | 540 | 1640 | 1 |"
has "| 2 | полная | 200 | 1000 | 540 | 1740 | 2 |"
# Два заказа сразу: первый начат в 0, второй в 40, а ждут их по очереди, с 80-й миллисекунды.
has "| 1 | pending 40 мс | ready | 580 |"
has "| 2 | pending 40 мс | ready | 1040 |"
forgotten
all_removed

# Незакрытое окно входит в долю. Отказ внутри окна: 9 снимков цепочки, 2 разом, Pin, база, 2 эпохи — окно 16-е.
# До него 500 мс эпох, окно 100 + 1000 + срок 1 с (по подставным часам 0) = 1100 мс из 1600. Второй объём памяти идёт
# своим чередом, и у него не готова уже первая базовая точка, 29-я. Второй из двух снимков сразу отклонён.
run deploy/run/exp-1.sh "${small[@]}" "EXP1_MEMORY=256M 1G" "STUB_STUCK_AT=16 29" STUB_REFUSE_AT=11 EXP1_READY_TIMEOUT=1
((code == 0)) || fail "отказ внутри окна прервал прогон"
has "| 1 | pending 0 мс | ready | 200 |"
has "| 2 | refused 0 мс: error: the machine cannot do this in the phase it is in   phase: stopped | - | - |"
has "**Отказ**: поколение 1, ВНУТРИ окна (с-базовой)"
has "| 1 | с-базовой | 100 | 1000 | не закрылось | 1100 | - |"
has "в окнах 1100 мс. **Доля защищённого времени: не меньше 31.2%**"
has "- 256M, выдержка 1 с: нет — поколение 1, ВНУТРИ окна (с-базовой): $(late 1); параметры не по плану: \
EXP1_GENERATIONS EXP1_EPOCHS EXP1_FULL_EVERY; полной компактификации не было; доля не меньше 31.2%, а нужно 90%"
has "- 256M: нет"
has "- 1G, выдержка 1 с: нет — первая базовая точка: $(late 2)"
has "- 1G: нет"
all_removed

# Связь пропала — это не отказ Capture, и «нет» по нему не бывает: ни в цепочке (снимок 5, три попытки), ни в окне
# (15-й), ни пока ждём первую базовую точку. На второй выдержке кластер молчит до конца (18-я), на третьей связь к концу
# срока вернулась (19-я), на четвёртой точка готова, а ответ об этом потерян (20-я).
run deploy/run/exp-1.sh "${small[@]}" "EXP1_MERGE_WAIT=1 0 2 3" "STUB_LOST_AT=5 6 7 15 16 17" STUB_SILENT_AT=18 \
    STUB_CUT_AT=19 STUB_MISSED_AT=20 EXP1_READY_TIMEOUT=1
((code == 0)) || fail "обрыв связи прервал прогон"
lost="error: no control node is leading right now"
has "Серия оборвана на 5-м Capture, и это не отказ: нет связи с кластером, $lost"
has "- 256M, выдержка 1 с: не доказано — нет связи с кластером: поколение 1, ВНУТРИ окна (с-базовой): $lost; параметры"
base="не доказано — нет связи с кластером: первая базовая точка:"
has "- 256M, выдержка 0 с: $base за 1 с ответа о точке нет; параметры"
has "- 256M, выдержка 2 с: $base связь пропадала, пока ждали готовности; параметры"
has "- 256M, выдержка 3 с: $base точка готова, но за 1 с ответ об этом не дошёл; параметры"
has "- 256M: не доказано"
[[ $report != *"**Отказ"* ]] || fail "обрыв связи назван отказом"
all_removed

# «Да» возможно и при готовности 200 мс — выдержка подбирается. Весь план — это 2400 эпох и минуты, поэтому здесь копия
# скрипта с планом в 2 поколения по 15 эпох: 28 эпох по 250 мс — это 7000 мс. Окна: 2700 мс с выдержкой в секунду и
# 700 мс с нулевой. Отказ Pin — результат, а не конец прогона.
sed -e 's/EXP1_GENERATIONS >= 15/EXP1_GENERATIONS >= 2/' -e 's/EXP1_EPOCHS == 40/EXP1_EPOCHS == 15/' \
    -e 's/EXP1_FULL_EVERY == 12/EXP1_FULL_EVERY == 2/' "$copy/deploy/run/exp-1.sh" >"$copy/deploy/run/exp-1-small.sh"
plan=(EXP1_MEMORY=256M EXP1_CHAIN_LIMIT=1 EXP1_CONCURRENT=1 EXP1_OBSERVE=0 EXP1_GENERATIONS=2 EXP1_EPOCHS=15
    EXP1_FULL_EVERY=2 "EXP1_MERGE_WAIT=1 0")
run deploy/run/exp-1-small.sh "${plan[@]}" STUB_PIN_FAIL=1
((code == 0)) || fail "отказ Pin прервал прогон"
has "**Отказ Pin** за 0 мс: error: a worker's own disk has no room to keep all of it"
has "- 256M, выдержка 1 с: не доказано — доля не меньше 72.1%, а нужно 90%"
has "- 256M, выдержка 0 с: да — 2 поколений без отказа, доля не меньше 90.9%"
has "- 256M: да (выдержки, с: 0)"
all_removed
# Отказ посреди поколения — так выглядит предел слоёв, если слияния нет. «Да» первого объёма памяти второму не достаётся:
# на нём 4 снимка до поколений и 31 в них, 40-й — база второго, 45-й — его шестая эпоха.
run deploy/run/exp-1-small.sh "${plan[@]}" "EXP1_MEMORY=256M 1G" EXP1_MERGE_WAIT=0 STUB_STUCK_AT=45 EXP1_READY_TIMEOUT=1
has "- 256M: да (выдержки, с: 0)"
has "**Отказ**: поколение 1, эпоха 6, вне окна: $(late 1)"
has "- 1G, выдержка 0 с: нет — поколение 1, эпоха 6, вне окна: $(late 1); "
has "- 1G: нет"
all_removed
# Редкие эпохи, поколение длиннее 40 и одни полные компактификации «да» не дают: названы среди отличий от плана.
run deploy/run/exp-1.sh "${small[@]}" EXP1_EPOCH_MS=2000 EXP1_EPOCHS=41 EXP1_FULL_EVERY=1 EXP1_PIN_TIMEOUT=2 \
    STUB_PIN_NEVER=1
has "выдержка 1 с: не доказано — параметры не по плану: EXP1_GENERATIONS EXP1_EPOCHS EXP1_FULL_EVERY EXP1_EPOCH_MS"
has "**Не закончено за 2 с**, waiting: worker-2 is fetching it"
all_removed

# Обрыв на второй выдержке: первая уже посчитана, и её вывод, закрытое окно второй и причина остаются в файле. Удалений
# точек до второй выдержки 34: 4 в опытах до поколений и 30 на первой; ещё 15 уходит на первое поколение.
run deploy/run/exp-1-small.sh "${plan[@]}" STUB_BREAK_AT=60
((code == 4)) || fail "обрыв не заметен"
has "## Вывод: 15 поколений с полной компактификацией без отказа и доля защищённого времени ≥ 90% (прогон прерван"
has "- 256M, выдержка 1 с: не доказано — доля не меньше 72.1%, а нужно 90%"
has "| 1 | с-базовой | 100 | 0 | 200 | 300 | 1 |"
has "итог: ПРОВАЛ, код 4 — exp-1-small.sh:"
has " error: broken here"
all_removed

# Связь моргнула (код 7): удаление повторяется, лишних точек от потерянного ответа на Capture нет.
for lost in STUB_LOST STUB_BUSY; do
    for command in "point remove" "machine capture"; do
        run deploy/run/exp-1.sh "${small[@]}" "$lost=$command"
        ((code == 0)) || fail "$lost на '$command' прервал прогон"
        has "Отказа нет: 8 снимков"
        has "**Доля защищённого времени: не меньше 27.0%**"
        all_removed
        points_before
    done
done

# Пятая точка подряд не становится готовой: файл называет номер, а прогон идёт дальше. Не готовы и следующая после
# удаления, и первая из двух разом, и окно первой выдержки, 12-е; вторая выдержка обошлась без отказа, поэтому по памяти
# ещё не «нет». Один сервер: второго воркера нет. Журнал не читается: это не «слияний нет».
run deploy/run/exp-1.sh "${small[@]}" "EXP1_MERGE_WAIT=1 0" "STUB_STUCK_AT=5 6 7 12" EXP1_READY_TIMEOUT=1 \
    LAZARUS_LAYOUT=single STUB_NODES=single STUB_NO_JOURNAL=1
((code == 0)) || fail "отказ на 5-м прервал прогон"
has "**Отказ на 5-м Capture** (not-ready): $(late 1)"
has "| 4 | 0 | 200 | ready |"
has "| 5 | 0 | - | not-ready |"
[[ $report != *"| 6 | 0 | 200 |"* ]] || fail "серия не остановилась на отказе"
has "Следующий Capture: not-ready, до готовности - мс. $(late 2)"
has "| 1 | pending 0 мс | not-ready: $(late 3) | 0 |"
has "| 2 | pending 0 мс | ready | 200 |"
has "Не измерено: нужен второй воркер."
has "- 256M, выдержка 1 с: нет — поколение 1, ВНУТРИ окна"
has "- 256M, выдержка 0 с: не доказано — "
has "- 256M: не доказано"
has "| 2 | полная | 200 | 0 | 200 | 400 | ? |"
told=$(grep -c "Журнал воркера не читается: sudo: a password is required" <<<"$report")
((told == 1)) || fail "о журнале сказано раз: $told"
has "Журнал VMM не читается: sudo: a password is required"
all_removed

# Мало места в пуле: до машины дело не доходит, названы оба числа.
run deploy/run/exp-1.sh "${small[@]}" STUB_POOL=68719476736
((code != 0)) || fail "прогон без места в пуле прошёл"
has "ошибка: в пуле свободно 0 МиБ для worker-1, а на 12 эпох нужно 768 МиБ"
has "итог: ПРОВАЛ"
[[ $(<"$copy/state/log") != *"machine create"* ]] || fail "машина создана без места в пуле"
all_removed
# Выданное чужому воркеру — не наше место, выданное своему и не занятое — наше. Пул 64,5 ГиБ без запаса, выдано 64.
# Первой серии хватило бы 384 МиБ, но самой длинной нужен 31 снимок: отказ сразу, а не через час.
pool=(STUB_POOL=69256347648 STUB_RESERVE=0)
run deploy/run/exp-1.sh "${small[@]}" EXP1_CHAIN_LIMIT=2 EXP1_GENERATIONS=10 "${pool[@]}" \
    'STUB_BY=[{"node":"worker-2","handed":68719476736,"used":0}]'
has "ошибка: в пуле свободно 512 МиБ для worker-1, а на 31 эпох нужно 1984 МиБ"
[[ $(<"$copy/state/log") != *"machine create"* ]] || fail "нехватка места найдена не сразу"
# Выдержек нет, только цепочка: отказов не было, и по памяти это не «нет».
run deploy/run/exp-1.sh "${small[@]}" "${pool[@]}" 'STUB_BY=[{"node":"worker-1","handed":68719476736,"used":0}]' \
    "EXP1_MERGE_WAIT= "
((code == 0)) || fail "место, выданное впрок, не сочтено свободным"
has "- 256M: не доказано"
all_removed

# Сломанный vx: провал с причиной, а не пустой успех, и созданное до него убрано.
run deploy/run/exp-1.sh "${small[@]}" STUB_DIE=1
((code != 0)) || fail "прогон без машины прошёл"
has "итог: ПРОВАЛ, код 4 — exp-1.sh:"
has '"reason":"it is still being made"'
all_removed

# Ctrl-C, пока vx отвечает на создание: id не получен, объект находится по метке.
for stop in "network create" "disk from-image" "disk copy"; do
    run deploy/run/exp-1.sh "${small[@]}" "STUB_INT=$stop"
    ((code == 130)) || fail "Ctrl-C на '$stop'"
    has "убрано всё с меткой"
    all_removed
done

# После kill -9 уборки нет: метка прогона уже в файле, и созданное находится по ней.
run deploy/run/exp-1.sh "${small[@]}" "STUB_INT=network create" STUB_SIGNAL=KILL 2>/dev/null
((code == 137)) || fail "kill -9"
label=$(sed -n 's/^Метка прогона: //p' <<<"$report")
grep -qxF -- "${label:-нет метки}" "$copy"/state/live/net_* || fail "после kill -9 своё не найти"

# Машина перестала отвечать к сводке: вместо паузы причина, а прогон идёт дальше. Воркер не сказал, который у него час:
# слияния не посчитаны, а не «их ноль».
run deploy/run/exp-1.sh "${small[@]}" STUB_MUTE=1 GUEST_LIMIT=1 STUB_NO_DATE=1
((code == 0)) || fail "молчащая машина прервала прогон"
has "| 1 | с-базовой | 100 | 1000 | 200 | 1300 | ? |"
has "Журнал воркера не читается: Connection timed out"
has "Паузы машина не отдала: машина не ответила за 1 с"
has "| пауза: машина стояла; всего остановок от 3 мс — ? | 0 | ? | ? | ? |"
has "| из неё VMM снимал состояние | 0 | ? | ? | ? |"
[[ $report != *"Журнал VMM не читается"* ]] || fail "журнал без снимков назван нечитаемым"
all_removed

# Отказ vx из нескольких строк — в итоге весь.
run deploy/run/exp-1.sh "${small[@]}" STUB_PAUSED=1
((code == 125)) || fail "отказ vx потерян"
has "error: the machine cannot do this in the phase it is in phase: paused"
all_removed

# Настоящий сторож: процесс, остановленный на 0,2 с, видит остановку не короче, а о коротких, до трёх шагов, молчит.
/usr/bin/env perl -e "$(<"$copy/deploy/run/gaps.pl")" 1 >"$copy/state/gaps" &
watch=$!
/bin/sleep 0.3 && kill -STOP $watch && /bin/sleep 0.2 && kill -CONT $watch && /bin/sleep 0.2
kill $watch
awk '$1 >= 199 { seen = 1 } $1 < 3 { short = 1 } END { exit !seen || short }' "$copy/state/gaps" ||
    die "сторож пауз видел не то: $(<"$copy/state/gaps")"

# Обвязка, которой exp-1 не пользуется: адрес, публичный порт, машина из точки на другом воркере, уборка живой машины.
cat >"$copy/deploy/run/probe.sh" <<'PROBE'
# shellcheck shell=bash
. "$(dirname "$0")/machine.sh"
result_start probe
machine_init
net=$(net_create)
machine=$(redis_up 256M "$net" worker-1 10.140.0.50 | jq -r .id)
port_open "$machine" 6379 >/dev/null
capture "$machine" 5
redis_from_point "$CAPTURE_ID" worker-2 10.140.0.60 >/dev/null
PROBE
run deploy/run/probe.sh
((code == 0)) || fail "probe не прошёл"
all_removed
calls=$(<"$copy/state/log")
for want in "--net eth0=net_1:10.140.0.50" "--on worker-2" "--point pnt_" "--from 198.51.100.7/32" \
    "--net eth0=net_32081c4f81abfedd11ef:10.140.0.60" "disk copy dsk_2b739d8d81a88042ce66" "--to mch_"; do
    [[ $calls == *"$want"* ]] || fail "probe: не было '$want': $calls"
done
# Уборка кругами. Машина, поднятая во время уборки, уходит следующим кругом вместе с диском; машина, которая не
# остановилась с первого раза, не теряется; неудаляемое — это не «убрано».
run deploy/run/probe.sh STUB_LATE=1
((code == 0)) || fail "поздняя машина"
[[ -e $copy/state/late ]] || fail "поздняя машина не появилась"
all_removed
run deploy/run/probe.sh "STUB_STUBBORN=machine wait"
((code == 0)) || fail "машина остановилась не сразу"
all_removed
run deploy/run/probe.sh STUB_KEEP=net
((code != 0)) || fail "неубранная сеть не заметна"
has "не всё убрано"
[[ $report != *"убрано всё с меткой"* ]] || fail "сказано «убрано», а сеть осталась"
# Порт открыт только нашим клиентам: адрес — свой или от control; непонятный адрес порта не открывает.
run deploy/run/probe.sh LAZARUS_CLIENTS=203.0.113.0/24
[[ $(<"$copy/state/log") == *"--from 203.0.113.0/24"* ]] || fail "LAZARUS_CLIENTS не учтён"
for from in "" fd00::7; do
    run deploy/run/probe.sh "STUB_FROM=$from"
    ((code != 0)) || fail "порт открыт для '$from'"
    has "ошибка: не понять, откуда клиенты"
    [[ $(<"$copy/state/log") != *"port allocate"* ]] || fail "порт открыт для '$from'"
    all_removed
done
echo "exp-1: прогон с подставным vx прошёл"

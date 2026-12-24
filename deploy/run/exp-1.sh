#!/usr/bin/env bash
# Эксперимент 1 (SPEC §6, §4.4, ADR-0005): предел слоёв памяти и компактификация. Результат — results/<время>-exp-1.md.
# Отказ Capture — это результат, а не ошибка скрипта. Что в нём догадка о virtax, сказано в самом файле.
# shellcheck source=deploy/run/machine.sh
. "$(dirname "$0")/machine.sh"

# План; любое отличие попадает в файл, и вывод «да» с меньшими числами невозможен.
: "${EXP1_MEMORY:=256M 1G}"     # A-29
: "${EXP1_CHAIN_LIMIT:=80}"     # снимков подряд без удаления
: "${EXP1_GENERATIONS:=15}"
: "${EXP1_EPOCHS:=40}"          # эпох в поколении вместе с базовой
: "${EXP1_FULL_EVERY:=12}"
: "${EXP1_EPOCH_MS:=250}"       # период эпох в поколениях
: "${EXP1_MERGE_WAIT:=1}"       # с от удаления точек до новой базовой: конец слияния снаружи не виден
: "${EXP1_READY_TIMEOUT:=60}"   # с ожидания готовности: на 64-м слое точка не готова никогда
: "${EXP1_CONCURRENT:=4}"
: "${EXP1_OBSERVE:=30}"         # с наблюдения за кластером после удаления всех точек и за Pin
# Где virtax-install кладёт конфиг control — догадка.
: "${EXP1_LAYERS_CMD:=sudo -n virtax-control --config /etc/virtax/control.toml layers}"

say() { printf '%s\n' "$*" >>"$RESULT"; }
row() {
    local cell line='|'
    for cell; do line+=" $cell |"; done
    say "$line"
}
head_row() { say ""; row "$@"; row "${@//*/---}"; }
block() { say '```'; say "$1"; say '```'; }

worker_node() {
    if [[ $LAZARUS_LAYOUT == single ]]; then echo control; else echo "${1/-/}"; fi
}

# Занято в пуле и число слоёв диска: USED, HANDED, LAYERS.
snap() {
    local out
    USED='?' HANDED='?' LAYERS='?'
    if out=$(vx cluster pool --json); then
        read -r USED HANDED < <(jq -r '"\([.volumes[].used] | add) \([.volumes[].handed] | add)"' <<<"$out")
    fi
    # Вывод layers — таблица с шапкой LAYER (строки из бинарника, на живом узле не видели).
    if out=$(ssh_node control "$EXP1_LAYERS_CMD $DISK" 2>&1); then
        LAYERS=$(awk '/^LAYER[[:space:]]/ { t = 1; n = 0; next } /^$|^DISK/ { if (t) done = 1; t = 0 } t { n++ }
            END { print (t || done) ? n : "?" }' <<<"$out")
    elif [[ -z $LAYERS_ERROR ]]; then
        LAYERS_ERROR=$out
        say "Слои диска не читаются: $out"
    fi
}

# Самая длинная пауза гостя с прошлого чтения, мс.
pause_ms() {
    local out
    out=$(guest "$MACHINE" 'redis-cli lpop lazarus:gaps 100000') || { echo '?'; return; }
    awk '/^[0-9]+$/ && $1 > m { m = $1 } END { if (m) printf "%d\n", m / 1000000; else print "<30" }' <<<"$out"
}

# Строка таблицы снимков с замерами. Их время — в MEASURE_MS: в долю защиты оно не входит.
measure() {
    local start pause
    start=$(now_ms)
    pause=$(pause_ms)
    snap
    row "$@" "$CALL_MS" "$READY_MS" "$CAPTURE_STATE" "$pause" "$USED" "$HANDED" "$LAYERS"
    MEASURE_MS=$((MEASURE_MS + $(now_ms) - start))
}
CAPTURE_COLUMNS=("вызов, мс" "до готовности, мс" итог "пауза, мс" "пул used" "пул handed" "слоёв диска")

worker_journal() { # С_СЕКУНДЫ
    ssh_node "$(worker_node "$ON")" "sudo -n journalctl -u virtax-worker -o cat --since @$1" |
        grep -iE 'layer|forget|merg' | tail -n 40 || true
}

drop_points() {
    local id
    for id in "$@"; do point_drop "$id"; done
}

load_count() {
    guest "$MACHINE" 'redis-cli info stats' | tr -d '\r' | sed -n 's/^total_commands_processed://p'
}

# Без идущей записи опыт ничего не значит.
wait_load() {
    local first now deadline=$(($(now_ms) + 120000))
    first=$(load_count || true)
    while :; do
        sleep 1
        now=$(load_count || true)
        if [[ -n $first && -n $now ]] && ((now > first + 100)); then return; fi
        [[ -n $first ]] || first=$now
        (($(now_ms) < deadline)) || die "в машине нет записи в Redis: команд было '$first', стало '$now'"
    done
}

# Всё, что меняется снаружи после удаления всех точек.
observe() {
    local start t
    local -a node machine
    head_row "с от удаления" "пул used" "пул handed" "слоёв диска" memoryInUse diskCached diskUsed poolFree фаза waiting
    start=$(now_ms)
    while :; do
        t=$((($(now_ms) - start) / 1000))
        snap
        mapfile -t node < <(vx node list --json | jq -r --arg on "$ON" \
            '.members[] | select(.name == $on) | .memoryInUse, .diskCached, .diskUsed, .poolFree')
        mapfile -t machine < <(vx machine get "$MACHINE" --json | jq -r '.phase, (.waiting // "-" | tostring)')
        row "$t" "$USED" "$HANDED" "$LAYERS" "${node[@]}" "${machine[@]}"
        ((t < EXP1_OBSERVE)) || break
        sleep 2
    done
}

chain() {
    local n since start
    local -a points=()
    say ""
    say "### Capture подряд без удаления точек"
    head_row № "${CAPTURE_COLUMNS[@]}"
    since=$(date +%s)
    for ((n = 1; n <= EXP1_CHAIN_LIMIT; n++)); do
        capture "$MACHINE" "$EXP1_READY_TIMEOUT"
        [[ -z $CAPTURE_ID ]] || points+=("$CAPTURE_ID")
        measure "$n"
        [[ $CAPTURE_STATE == ready ]] || break
    done
    say ""
    if ((n > EXP1_CHAIN_LIMIT)); then
        say "Отказа нет: $EXP1_CHAIN_LIMIT снимков подряд готовы."
    else
        say "**Отказ на $n-м Capture** ($CAPTURE_STATE): $CAPTURE_ERROR"
        [[ -z $CAPTURE_ID ]] || block "$(vx point get "$CAPTURE_ID" --json)"
    fi
    say "Журнал воркера за серию (слои):"
    block "$(worker_journal "$since")"

    say ""
    say "### После удаления всех точек"
    since=$(date +%s)
    drop_points "${points[@]}"
    observe
    say ""
    capture "$MACHINE" "$EXP1_READY_TIMEOUT"
    say "Следующий Capture: $CAPTURE_STATE, до готовности $READY_MS мс. $CAPTURE_ERROR"
    say "Журнал воркера после удаления:"
    block "$(worker_journal "$since")"
    [[ -z $CAPTURE_ID ]] || point_drop "$CAPTURE_ID"
    sleep "$EXP1_MERGE_WAIT"
}

concurrent() {
    local i start
    local -a ids=() starts=() calls=()
    say ""
    say "### $EXP1_CONCURRENT незавершённых Capture сразу"
    for ((i = 0; i < EXP1_CONCURRENT; i++)); do
        starts+=("$(now_ms)")
        capture_start "$MACHINE"
        ids+=("$CAPTURE_ID")
        calls+=("$CAPTURE_STATE $CALL_MS мс $CAPTURE_ERROR")
    done
    head_row № "заказ" "итог" "от заказа до конца ожидания, мс"
    for ((i = 0; i < EXP1_CONCURRENT; i++)); do
        if [[ -z ${ids[i]} ]]; then
            row $((i + 1)) "${calls[i]}" - -
            continue
        fi
        capture_wait "${ids[i]}" "$EXP1_READY_TIMEOUT" "${starts[i]}"
        # Ждём по очереди: у поздних это время «не больше».
        row $((i + 1)) "${calls[i]}" "$CAPTURE_STATE $CAPTURE_ERROR" $(($(now_ms) - starts[i]))
    done
    for i in "${ids[@]}"; do [[ -z $i ]] || point_drop "$i"; done
    sleep "$EXP1_MERGE_WAIT"
}

# Поколения по ADR-0005. Окно — от удаления точек до готовности новой базовой (A-30).
generations() {
    local g e base old kind start window_start since full=0 done_gens=0 failure='' windows='' total
    local -a points
    LAST_BASE=''
    say ""
    say "### Поколения: $EXP1_GENERATIONS по $EXP1_EPOCHS эпох, полная компактификация каждое $EXP1_FULL_EVERY-е"
    head_row поколение эпоха "${CAPTURE_COLUMNS[@]}"
    MEASURE_MS=0
    capture "$MACHINE" "$EXP1_READY_TIMEOUT"
    base=$CAPTURE_ID
    measure 0 база
    if [[ $CAPTURE_STATE != ready ]]; then
        say "**Нет первой базовой точки**: $CAPTURE_ERROR"
        VERDICT+=("- $MEMORY: нет — первая базовая точка не готова")
        return
    fi
    MEASURE_MS=0
    start=$(now_ms)
    for ((g = 1; g <= EXP1_GENERATIONS; g++)); do
        points=()
        for ((e = 2; e <= EXP1_EPOCHS; e++)); do
            capture "$MACHINE" "$EXP1_READY_TIMEOUT"
            measure "$g" "$e"
            [[ $CAPTURE_STATE == ready ]] || { failure="поколение $g, эпоха $e, вне окна: $CAPTURE_ERROR"; break 2; }
            points+=("$CAPTURE_ID")
            ((READY_MS >= EXP1_EPOCH_MS)) || sleep "$(awk -v ms=$((EXP1_EPOCH_MS - READY_MS)) 'BEGIN { print ms / 1000 }')"
        done
        kind=с-базовой old=$base
        ((g % EXP1_FULL_EVERY)) || kind=полная
        since=$(date +%s)
        window_start=$(now_ms)
        drop_points "${points[@]}"
        [[ $kind != полная ]] || point_drop "$base"
        sleep "$EXP1_MERGE_WAIT"
        capture "$MACHINE" "$EXP1_READY_TIMEOUT"
        total=$(($(now_ms) - window_start))
        base=$CAPTURE_ID
        measure "$g" "окно, $kind"
        [[ $CAPTURE_STATE == ready ]] || { failure="поколение $g, ВНУТРИ окна ($kind): $CAPTURE_ERROR"; break; }
        windows+="$g $kind $total $(worker_journal "$since" | grep -c Forget || true)"$'\n'
        if [[ $kind == полная ]]; then full=$((full + 1)); else point_drop "$old"; fi
        done_gens=$g
    done
    total=$(($(now_ms) - start - MEASURE_MS))

    head_row поколение окно "длина, мс" "строк Forget в журнале"
    awk 'NF { print "| " $1 " | " $2 " | " $3 " | " $4 " |" }' <<<"$windows" >>"$RESULT"
    say ""
    [[ -z $failure ]] || say "**Отказ**: $failure"
    say "Поколений завершено: $done_gens из $EXP1_GENERATIONS, полных компактификаций: $full."
    local sum share
    sum=$(awk '{ s += $3 } END { print s + 0 }' <<<"$windows")
    share=$(awk -v w="$sum" -v t="$total" 'BEGIN { if (t > 0) printf "%.1f", 100 * (1 - w / t); else print 0 }')
    say "Время под нагрузкой без замеров: $total мс, окна: $sum мс. **Доля защищённого времени: $share%** (A-30)."

    local -a why=()
    [[ -z $failure ]] || why+=("$failure")
    ((EXP1_GENERATIONS >= 15 && EXP1_EPOCHS >= 40 && EXP1_FULL_EVERY <= 12)) || why+=("параметры меньше плана")
    ((full > 0)) || why+=("полной компактификации не было")
    awk -v s="$share" 'BEGIN { exit !(s >= 90) }' || why+=("доля $share% меньше 90%")
    if ((${#why[@]} == 0)); then
        VERDICT+=("- $MEMORY: да — $done_gens поколений без отказа, доля $share%")
    else
        local reasons
        reasons=$(printf '%s; ' "${why[@]}")
        VERDICT+=("- $MEMORY: нет — ${reasons%; }")
    fi
    [[ -n $failure ]] || LAST_BASE=$base
}

pin() {
    local other out start t cached last='' changed=0
    say ""
    say "### Pin базовой точки (A-23)"
    other=$(vx node list --json | jq -r --arg on "$ON" '[.members[] | select(.kind == "worker" and .name != $on)][0].name // ""')
    if [[ -z $other || -z $LAST_BASE ]]; then
        say "Не измерено: нужен второй воркер и базовая точка после поколений."
        return
    fi
    start=$(now_ms)
    out=$(vx point pin "$LAST_BASE" --on "$other" --json)
    say "Ответ vx point pin за $(($(now_ms) - start)) мс:"
    block "$out"
    head_row "с от Pin" "diskCached на $other"
    while :; do
        t=$((($(now_ms) - start) / 1000))
        cached=$(vx node list --json | jq -r --arg on "$other" '.members[] | select(.name == $on) | .diskCached')
        row "$t" "$cached"
        [[ $cached == "$last" ]] || changed=$t last=$cached
        ((t < EXP1_OBSERVE)) || break
        sleep 1
    done
    say ""
    say "diskCached последний раз менялся на $changed-й секунде (что это конец закрепления — догадка)."
}

# Фоновый процесс не слышит Ctrl-C: снимаем сами, и только свой.
events_stop() { [[ -z $EVENTS_PID ]] || kill "$EVENTS_PID" 2>/dev/null || true; }

series() {
    local machine start
    MEMORY=$1
    say ""
    say "## Память $MEMORY"
    start=$(now_ms)
    machine=$(redis_up "$MEMORY" "$NET" "$PLACE")
    MACHINE=$(jq -r .id <<<"$machine")
    DISK=$(jq -r '.shape.devices[] | select(.name == "boot") | .disk' <<<"$machine")
    ON=$(jq -r .on <<<"$machine")
    vx cluster events --after 0 --machine "$MACHINE" --json >"$OWNED/events" &
    EVENTS_PID=$!
    wait_load
    say "Машина $MACHINE на $ON, диск $DISK; от создания диска до идущей записи $(($(now_ms) - start)) мс."
    chain
    concurrent
    generations
    pin
    say ""
    say "Нагрузка в конце: всего команд Redis $(load_count || echo '?')."
    events_stop
    wait "$EVENTS_PID" 2>/dev/null || true
    EVENTS_PID=''
    say "События кластера о машине:"
    block "$(<"$OWNED/events")"
    machine_drop "$MACHINE"
}

need_cmd awk
# shellcheck disable=SC2153
for memory in $EXP1_MEMORY; do mib "$memory" >/dev/null; done
PLACE=''
[[ ${LAZARUS_LAYOUT:-} != cluster ]] || PLACE=worker-1
result_start exp-1
machine_init
LAYERS_ERROR='' VERDICT=() MEASURE_MS=0 LAST_BASE='' EVENTS_PID=''
result_cleanup events_stop
say "Параметры: память $EXP1_MEMORY; подряд $EXP1_CHAIN_LIMIT; поколений $EXP1_GENERATIONS по $EXP1_EPOCHS, полная каждое \
$EXP1_FULL_EVERY-е; период эпохи $EXP1_EPOCH_MS мс; ожидание слияния $EXP1_MERGE_WAIT с; срок готовности \
$EXP1_READY_TIMEOUT с; образ $REDIS_IMAGE."
say "Как мерили: «до готовности» — от вызова Capture до конца vx point wait с машины оператора; «пауза» — самый большой \
разрыв тиканья внутри гостя дольше 30 мс (что гостевые часы идут во время паузы — догадка); пул — байты из vx cluster pool."
NET=$(net_create)
for memory in $EXP1_MEMORY; do series "$memory"; done
say ""
say "## Вывод: 15 поколений с полной компактификацией без отказа и доля защищённого времени ≥ 90%"
for line in "${VERDICT[@]}"; do say "$line"; done
echo "результат: $RESULT"

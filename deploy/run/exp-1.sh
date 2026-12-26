#!/usr/bin/env bash
# Эксперимент 1 (SPEC §6, §4.4, ADR-0005): предел слоёв памяти и компактификация. Результат — results/<время>-exp-1.md.
# Отказ Capture или Pin — это результат, а не ошибка скрипта. Что в нём догадка о virtax, сказано в самом файле.
# shellcheck source=deploy/run/machine.sh
. "$(dirname "$0")/machine.sh"
export LC_ALL=C # дробные числа у awk и sort — с точкой при любом языке системы

# План; отличие от него попадает в файл, и вывод «да» тогда невозможен.
: "${EXP1_MEMORY:=256M 1G}"     # A-29
: "${EXP1_CHAIN_LIMIT:=80}"     # снимков подряд без удаления
: "${EXP1_GENERATIONS:=15}"
: "${EXP1_EPOCHS:=40}"          # эпох в поколении вместе с базовой
: "${EXP1_FULL_EVERY:=12}"
: "${EXP1_EPOCH_MS:=250}"       # период эпох в поколениях
: "${EXP1_MERGE_WAIT:=2 1 0.5 0.25 0}" # выдержки в окне, с; каждой — своя машина. Хватило ли, видно по журналу воркера
: "${EXP1_READY_TIMEOUT:=60}"   # с ожидания готовности: на 64-м слое точка не готова никогда
: "${EXP1_CONCURRENT:=4}"
: "${EXP1_OBSERVE:=30}"         # с наблюдения за кластером после удаления всех точек
: "${EXP1_SETTLE:=5}"           # с на слияние между опытами на одной машине, после удаления всех точек
: "${EXP1_PIN_TIMEOUT:=300}"    # с ожидания закрепления
: "${EXP1_WATCH_MS:=1}"         # как часто машина смотрит на часы, чтобы увидеть паузу; без KVM — 20, иначе захлебнётся
: "${EXP1_LAYERS_CMD:=sudo -n virtax-control --config /etc/virtax/control.toml layers}"

# Занято в пуле и число слоёв диска: USED, HANDED, LAYERS.
snap() {
    local out
    USED='?' HANDED='?' LAYERS='?'
    if out=$(vx cluster pool --json); then
        read -r USED HANDED < <(jq -r '"\([.volumes[].used] | add) \([.volumes[].handed] | add)"' <<<"$out")
    fi
    # Вывод layers — таблица DISK / OPEN / HELD, затем раздел с шапкой LAYER (видели в эмуляции).
    if out=$(ssh_node control "$EXP1_LAYERS_CMD $DISK" 2>&1); then
        LAYERS=$(awk '/^LAYER[[:space:]]/ { t = 1; n = 0; next } /^$|^DISK/ { if (t) done = 1; t = 0 } t { n++ }
            END { print (t || done) ? n : "?" }' <<<"$out")
    elif [[ -z $LAYERS_ERROR ]]; then
        LAYERS_ERROR=$out
        say "Слои диска не читаются: $out"
    fi
}

# Строка таблицы снимков. Пул и слои — это вызов vx и ssh, поэтому measure зовём не на каждой эпохе.
CAPTURE_COLUMNS=("вызов, мс" "до готовности, мс" итог "пул used" "пул handed" "слоёв диска")
note() { row "$@" "$CALL_MS" "$READY_MS" "$CAPTURE_STATE" "$USED" "$HANDED" "$LAYERS"; }
measure() { snap; note "$@"; }

on_worker() { ssh_node "$(worker_node "$ON")" "$1" 2>"$OWNED/ssh-err"; } # воркер машины; ошибка — в файле
plain() { sed 's/\x1b\[[0-9;]*m//g'; }                                    # строки журналов virtax цветные

# worker_now — часы воркера: журнал режем по ним, а не по своим. Не ответил — пусто, и журнала за это время нет.
worker_now() { on_worker 'date +%s.%N' || true; }

# worker_journal С_МОМЕНТА — строки о слоях и снимках из журнала воркера в JOURNAL. Не прочитался — там «?», а причина в файле.
worker_journal() {
    local out
    JOURNAL='?'
    if [[ -n $1 ]] && out=$(on_worker "sudo -n journalctl -u virtax-worker -o cat --since @$1"); then
        JOURNAL=$(plain <<<"$out" | grep -iE 'layer|forget|merg|segment|order=Freeze' || true)
    elif [[ -z $JOURNAL_ERROR ]]; then
        JOURNAL_ERROR="Журнал воркера не читается: $(<"$OWNED/ssh-err")"
        say "$JOURNAL_ERROR"
    fi
}

# Время из строк virtax и событий кластера — в мс.
JQ_MS='def ms: capture("^(?<s>[^.Z]+)(?<f>[.][0-9]+)?Z$") |
    ((.s + "Z" | fromdateiso8601) + ("0" + (.f // "") | tonumber)) * 1000;'

# merge_of_window С_МОМЕНТА — слияния слоёв этой машины в JOURNAL: MERGED — сколько слоёв слито, MERGE_CELL — через
# сколько мс по часам воркера первое. Обе строки — virtax 0.1.18, снимок диска — order=Freeze { volume: VolumeName("dsk_…").
# Строки о снимке не нашлось — так и пишем, а не «раньше снимка».
merge_of_window() {
    local first last frozen late
    MERGED='?' MERGE_CELL='?'
    [[ $JOURNAL != '?' ]] || return 0
    read -r MERGED first last < <(awk -v id="id=$MACHINE " '
        index($0, "memory are merged into one") && index($0, id) && match($0, /layers=[0-9]+/) {
            sum += substr($0, RSTART + 7, RLENGTH - 7); if (first == "") first = $1; last = $1 }
        END { print sum + 0, first, last }' <<<"$JOURNAL")
    MERGE_READ=$((MERGE_READ + 1))
    MERGE_CELL=-
    [[ -n $first ]] || return 0
    frozen=$(awk -v disk="$DISK([^[:alnum:]_]|$)" '/order=Freeze/ && $0 ~ disk { print $1; exit }' <<<"$JOURNAL")
    read -r MERGE_CELL late < <(jq -rn --arg since "$1" --arg first "$first" --arg last "$last" --arg frozen "$frozen" \
        "$JQ_MS"' "\(($first | ms) - ($since | tonumber) * 1000 | round) \(
            if $frozen == "" then "?" else ($last | ms) > ($frozen | ms) end)"')
    MERGE_TIMES+=("$MERGE_CELL")
    case $late in
        true) MERGE_CELL+=", после снимка" ;;
        false) MERGE_EARLY=$((MERGE_EARLY + 1)) ;;
        *) MERGE_CELL+=", снимка не видно" ;;
    esac
}

# Строка сводки по числам на входе, по одному в строке.
stats_row() {
    local n mid p99 max
    read -r n mid p99 max < <(sort -n | awk '{ v[NR] = $1 } END { if (!NR) { print 0, "?", "?", "?"; exit }
        print NR, v[int((NR + 1) / 2)], v[int((99 * NR + 99) / 100)], v[NR] }')
    row "$1" "$n" "$mid" "$p99" "$max"
}

# ready_by_events — «точка мс» от снимка до готовности по событиям кластера: в них нет дороги до машины оператора.
ready_by_events() {
    jq -Rrn "$JQ_MS"'
        reduce (inputs | fromjson? | select(.what == "point-captured" or .what == "point-ready")) as $e
            ({}; .[$e.point][$e.what] = $e.time) |
        to_entries[] | select(.value | length == 2) |
        "\(.key) \(((.value["point-ready"] | ms) - (.value["point-captured"] | ms)) * 10 | round / 10)"' "$OWNED/events"
}

# epochs_ms ТОЧКА… — сколько длились эпохи с этими точками: каждая не короче плана и не короче готовности своей точки.
epochs_ms() {
    ready_by_events | awk -v plan="$EXP1_EPOCH_MS" -v points="$*" '{ ready[$1] = $2 } END {
        n = split(points, point, " ")
        for (i = 1; i <= n; i++) sum += ready[point[i]] + 0 > plan + 0 ? ready[point[i]] : plan
        printf "%d\n", sum }'
}

# Сводка по всем снимкам машины. Длину паузы virtax 0.1.18 не пишет, но её видит сама машина (gaps.pl): берём столько
# самых долгих остановок, сколько было снимков. Остановок куда больше — машина ждала и процессора, паузы завышены. В
# журнале VMM — сколько из паузы он снимал состояние.
summary() {
    local gaps logs count total
    say ""
    say "### Снимки этой машины"
    count=$(jq -Rn '[inputs | fromjson? | select(.what == "point-captured")] | length' "$OWNED/events")
    gaps=$(guest "$MACHINE" "wc -l </tmp/gaps; sort -rn /tmp/gaps | head -n $count") ||
        say "Паузы машина не отдала: $(<"$VX_ERROR")"
    total=${gaps%%$'\n'*}
    logs=$(on_worker "sudo -n sh -c 'grep -h \"state is taken\" /run/virtax/vmm/*.log || test \$? = 1'") ||
        say "Журнал VMM не читается: $(<"$OWNED/ssh-err")"
    head_row мс снимков медиана p99 "самое долгое"
    awk 'NR > 1' <<<"$gaps" | stats_row "пауза: машина стояла; всего остановок от $((3 * EXP1_WATCH_MS)) мс — ${total:-?}"
    plain <<<"$logs" | awk -v machine="machine=$MACHINE" 'index($0, machine) && match($0, /total_us=[0-9]+/) {
        printf "%.1f\n", substr($0, RSTART + 9, RLENGTH - 9) / 1000 }' | stats_row "из неё VMM снимал состояние"
    ready_by_events | cut -d' ' -f2 | stats_row "от снимка до готовности: события кластера"
    say ""
    say "События кластера о машине:"
    block "$(jq -Rr 'fromjson? | .what' "$OWNED/events" | sort | uniq -c)"
}

# Сторож пауз идёт впереди всех процессов машины: иначе за паузу сошла бы очередь к процессору.
gaps_start() {
    guest "$MACHINE" "chrt -f 1 true 2>/dev/null && first='chrt -f 1'
nohup \$first perl -e '$(<"$ROOT/deploy/run/gaps.pl")' $EXP1_WATCH_MS >/tmp/gaps 2>&1 &"
}

drop_points() {
    local id
    for id in "$@"; do point_drop "$id"; done
}

# Все точки прогона, в том числе не дождавшиеся готовности.
drop_all() {
    local ids
    ids=$(labelled point)
    # shellcheck disable=SC2086
    drop_points $ids
}
settle() { drop_all; sleep "$EXP1_SETTLE"; }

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
    local n since
    local -a points=()
    say ""
    say "### Capture подряд без удаления точек"
    head_row № "${CAPTURE_COLUMNS[@]}"
    since=$(worker_now)
    for ((n = 1; n <= EXP1_CHAIN_LIMIT; n++)); do
        capture "$MACHINE" "$EXP1_READY_TIMEOUT"
        [[ -z $CAPTURE_ID ]] || points+=("$CAPTURE_ID")
        measure "$n"
        [[ $CAPTURE_STATE == ready ]] || break
    done
    say ""
    if ((n > EXP1_CHAIN_LIMIT)); then
        say "Отказа нет: $EXP1_CHAIN_LIMIT снимков подряд готовы."
    elif [[ $CAPTURE_STATE == lost ]]; then
        say "Серия оборвана на $n-м Capture, и это не отказ: $CAPTURE_ERROR"
    else
        say "**Отказ на $n-м Capture** ($CAPTURE_STATE): $CAPTURE_ERROR"
        [[ -z $CAPTURE_ID ]] || block "$(vx point get "$CAPTURE_ID" --json)"
    fi
    worker_journal "$since"
    say "Журнал воркера за серию (слои):"
    block "$(tail -n 40 <<<"$JOURNAL")"

    say ""
    say "### После удаления всех точек"
    since=$(worker_now)
    drop_points "${points[@]}"
    observe
    say ""
    capture "$MACHINE" "$EXP1_READY_TIMEOUT"
    say "Следующий Capture: $CAPTURE_STATE, до готовности $READY_MS мс. $CAPTURE_ERROR"
    worker_journal "$since"
    say "Журнал воркера после удаления:"
    block "$(tail -n 40 <<<"$JOURNAL")"
    settle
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
        calls+=("$CAPTURE_STATE $CALL_MS мс${CAPTURE_ERROR:+: $CAPTURE_ERROR}")
    done
    head_row № "заказ" "итог" "от заказа до конца ожидания, мс"
    for ((i = 0; i < EXP1_CONCURRENT; i++)); do
        if [[ -z ${ids[i]} ]]; then
            row $((i + 1)) "${calls[i]}" - -
            continue
        fi
        capture_wait "${ids[i]}" "$EXP1_READY_TIMEOUT" "${starts[i]}"
        # Ждём по очереди: у поздних это время «не больше».
        row $((i + 1)) "${calls[i]}" "$CAPTURE_STATE${CAPTURE_ERROR:+: $CAPTURE_ERROR}" $(($(now_ms) - starts[i]))
    done
    settle
}

# Pin точки на чужом воркере (A-23), до поколений: он держит и слои диска, а их к концу поколений сотни.
pin() {
    local other out start t state on=''
    say ""
    say "### Pin точки (A-23)"
    other=$(other_worker "$ON")
    [[ -n $other ]] || { say "Не измерено: нужен второй воркер."; return; }
    capture "$MACHINE" "$EXP1_READY_TIMEOUT"
    [[ $CAPTURE_STATE == ready ]] || { say "Не измерено: Capture кончился как $CAPTURE_STATE. $CAPTURE_ERROR"; settle; return; }
    snap
    say "Слоёв у диска $LAYERS, в пуле занято $USED."
    start=$(now_ms)
    if ! out=$(vx point pin "$CAPTURE_ID" --on "$other" --json); then
        say "**Отказ Pin** за $(($(now_ms) - start)) мс: $(<"$VX_ERROR")"
        settle
        return
    fi
    say "Ответ vx point pin за $(($(now_ms) - start)) мс:"
    block "$out"
    # pinned.on — воркеры, у которых точка уже вся на своём диске.
    while :; do
        state=$(vx point get "$CAPTURE_ID" --json)
        t=$(($(now_ms) - start))
        on=$(jq -r --arg on "$other" 'any(.pinned.on[]?; . == $on)' <<<"$state")
        [[ $on != true ]] || break
        ((t < EXP1_PIN_TIMEOUT * 1000)) || break
        sleep 1
    done
    if [[ $on == true ]]; then
        say "**Закреплено на $other за $t мс**."
    else
        say "**Не закончено за $EXP1_PIN_TIMEOUT с**, waiting: $(jq -r '.pinned.waiting // "-"' <<<"$state")"
    fi
    say "pinned: $(jq -c '.pinned // "-"' <<<"$state")"
    settle
}

# Поколения по ADR-0005 с выдержкой WAIT в окне. Как в продукте (SPEC §3.2), прошлая небазовая точка удаляется сразу,
# как готова следующая, и в окне остаётся одна. Окно — от её удаления до готовности новой базовой (A-30).
generations() {
    local wait=$1 g e base prev old kind window_start removed_ms slept_ms epoch_start spent since total permille share
    local full=0 done_gens=0 failure='' lost='' sum=0
    local -a epochs=() # точки эпох вне окон
    WINDOW_WAIT=$wait MERGE_READ=0 MERGE_EARLY=0 MERGE_TIMES=()
    FIRST_CALLS=() FIRST_READY=() LAST_CALLS=() LAST_READY=() LAST_GENERATION=1
    say ""
    say "### Поколения: $EXP1_GENERATIONS по $EXP1_EPOCHS эпох, полная компактификация каждое $EXP1_FULL_EVERY-е, \
выдержка $wait с"
    head_row поколение эпоха "${CAPTURE_COLUMNS[@]}"
    capture "$MACHINE" "$EXP1_READY_TIMEOUT"
    base=$CAPTURE_ID
    measure 0 база
    [[ $CAPTURE_STATE == ready ]] || failure="первая базовая точка: $CAPTURE_ERROR"
    for ((g = 1; g <= EXP1_GENERATIONS && !${#failure}; g++)); do
        prev=''
        for ((e = 2; e <= EXP1_EPOCHS; e++)); do
            epoch_start=$(now_ms)
            capture "$MACHINE" "$EXP1_READY_TIMEOUT"
            if [[ $CAPTURE_STATE != ready ]]; then
                measure "$g" "$e"
                failure="поколение $g, эпоха $e, вне окна: $CAPTURE_ERROR"
                break 2
            fi
            [[ -z $prev ]] || point_drop "$prev"
            prev=$CAPTURE_ID
            epochs+=("$CAPTURE_ID")
            epoch_cost "$g"
            spent=$(($(now_ms) - epoch_start))
            ((spent >= EXP1_EPOCH_MS)) || sleep "$(awk -v ms=$((EXP1_EPOCH_MS - spent)) 'BEGIN { print ms / 1000 }')"
            if ((e % 10)); then USED=- HANDED=- LAYERS=- && note "$g" "$e"; else measure "$g" "$e"; fi
        done
        kind=с-базовой old=$base
        ((g % EXP1_FULL_EVERY)) || kind=полная
        since=$(worker_now) # до начала окна: дорога по ssh в него не входит
        window_start=$(now_ms)
        [[ -z $prev ]] || point_drop "$prev"
        [[ $kind != полная ]] || point_drop "$base"
        removed_ms=$(($(now_ms) - window_start))
        sleep "$wait"
        slept_ms=$(($(now_ms) - window_start - removed_ms))
        capture "$MACHINE" "$EXP1_READY_TIMEOUT"
        total=$(($(now_ms) - window_start))
        sum=$((sum + total))
        base=$CAPTURE_ID
        measure "$g" "окно, $kind"
        worker_journal "$since"
        merge_of_window "$since"
        if [[ $CAPTURE_STATE != ready ]]; then
            WINDOWS+=("| $g | $kind | $removed_ms | $slept_ms | не закрылось | $total | $MERGED | $MERGE_CELL |")
            failure="поколение $g, ВНУТРИ окна ($kind): $CAPTURE_ERROR"
            break
        fi
        WINDOWS+=("| $g | $kind | $removed_ms | $slept_ms | $READY_MS | $total | $MERGED | $MERGE_CELL |")
        if [[ $kind == полная ]]; then full=$((full + 1)); else point_drop "$old"; fi
        done_gens=$g
    done

    windows_table
    disk_cost
    say ""
    [[ $CAPTURE_STATE != lost ]] || lost='Не доказано'
    [[ -z $failure ]] || say "**${lost:-Отказ}**: $failure"
    say "Поколений завершено: $done_gens из $EXP1_GENERATIONS, полных компактификаций: $full."
    # Эпохи считаем не по своим часам: с далёкой машины vx медленнее, и долгие эпохи завысили бы долю.
    total=$(($(epochs_ms "${epochs[@]}") + sum))
    permille=$((total ? 1000 * (total - sum) / total : 0)) # обрезаем, а не округляем: 89,96 — это не 90,0
    share=$((permille / 10)).$((permille % 10))
    say "Под защитой $((total - sum)) мс (${#epochs[@]} эпох), в окнах $sum мс. \
**Доля защищённого времени: не меньше $share%** (A-30)."

    # Доля — оценка снизу, а с другими параметрами опыт другой: «нет» по ним развернуло бы проект (SPEC §6) зря.
    local -a why=()
    local off=''
    ((EXP1_GENERATIONS >= 15)) || off+=' EXP1_GENERATIONS'
    ((EXP1_EPOCHS == 40)) || off+=' EXP1_EPOCHS' # ADR-0005: не больше 40, а с меньшими опыт слабее
    ((EXP1_FULL_EVERY == 12)) || off+=' EXP1_FULL_EVERY' # чаще — и окон с базовой не остаётся, реже — длиннее цепочка
    ((EXP1_EPOCH_MS <= 250)) || off+=' EXP1_EPOCH_MS'
    [[ -z $off ]] || why+=("параметры не по плану:$off")
    ((full > 0)) || why+=("полной компактификации не было")
    ((permille >= 900)) || why+=("доля не меньше $share%, а нужно 90%")
    local reasons=''
    ((${#why[@]} == 0)) || reasons=$(printf '; %s' "${why[@]}")
    if [[ -n $lost ]]; then
        VERDICT+=("- $MEMORY, выдержка $wait с: не доказано — $failure$reasons")
    elif [[ -n $failure ]]; then
        VERDICT+=("- $MEMORY, выдержка $wait с: нет — $failure$reasons") FAILED+=("$wait")
    elif [[ -n $reasons ]]; then
        VERDICT+=("- $MEMORY, выдержка $wait с: не доказано — ${reasons#; }")
    else
        VERDICT+=("- $MEMORY, выдержка $wait с: да — $done_gens поколений без отказа, доля не меньше $share%")
        PASSED+=("$wait")
    fi
}

windows_table() {
    ((${#WINDOWS[@]})) || return 0
    head_row поколение окно "удаление, мс" "выдержка, мс" "готовность, мс" "всего, мс" "слито слоёв" "слияние, мс"
    printf '%s\n' "${WINDOWS[@]}" >>"$RESULT"
    merge_line
    WINDOWS=()
}

merge_line() {
    local times seen="не видно" unread=$((${#WINDOWS[@]} - MERGE_READ))
    say ""
    if ((!MERGE_READ)); then
        say "Выдержка $WINDOW_WAIT с: о слиянии ничего не известно — журнал воркера не прочитан."
        return
    fi
    if ((${#MERGE_TIMES[@]})); then
        times=$(printf '%s\n' "${MERGE_TIMES[@]}" | sort -n)
        seen="через ${times%%$'\n'*}…${times##*$'\n'} мс"
    fi
    ((!unread)) || unread="; журнал не прочитан ещё в $unread"
    say "Выдержка $WINDOW_WAIT с: слияние $seen, раньше снимка в $MERGE_EARLY окнах из $MERGE_READ${unread#0}."
}

# epoch_cost ПОКОЛЕНИЕ — «вызов» и «до готовности» эпохи первого и последнего поколения; базовые точки окон сюда не идут.
epoch_cost() {
    if (($1 == 1)); then
        FIRST_CALLS+=("$CALL_MS") FIRST_READY+=("$READY_MS")
        return
    fi
    (($1 == LAST_GENERATION)) || LAST_CALLS=() LAST_READY=()
    LAST_GENERATION=$1
    LAST_CALLS+=("$CALL_MS") LAST_READY+=("$READY_MS")
}
median() { printf '%s\n' "$@" | sort -n | awk '{ v[NR] = $1 } END { print v[int((NR + 1) / 2)] }'; }

# Дорожает ли эпоха с цепочкой диска (ADR-0023). Каждый Capture — слой диска, а в поколении их EXP1_EPOCHS.
disk_cost() {
    local layers=$(((LAST_GENERATION - 1) * EXP1_EPOCHS)) call ready call_last ready_last
    ((${#LAST_CALLS[@]})) || return 0
    call=$(median "${FIRST_CALLS[@]}") call_last=$(median "${LAST_CALLS[@]}")
    ready=$(median "${FIRST_READY[@]}") ready_last=$(median "${LAST_READY[@]}")
    say ""
    say "Эпоха с цепочкой диска, выдержка $WINDOW_WAIT с, медианы поколений 1 и $LAST_GENERATION: вызов $call и \
$call_last мс, до готовности $ready и $ready_last мс. Прибавка на 100 слоёв диска: вызов \
$((100 * (call_last - call) / layers)) мс, до готовности $((100 * (ready_last - ready) / layers)) мс."
    LAST_CALLS=()
}

verdict() { # [ПРИПИСКА]
    ((${#VERDICT[@]})) || return 0
    say ""
    say "## Вывод: 15 поколений с полной компактификацией без отказа и доля защищённого времени ≥ 90%${1:-}"
    say "«Нет» — отказ Capture, а по всей памяти — отказ на каждой выдержке. «Не доказано» — не «нет» и не «да»: условия \
выполнены не все, пропала связь с кластером или точка не готова, а причиной virtax не назвал её слои."
    say ""
    printf '%s\n' "${VERDICT[@]}" >>"$RESULT"
    VERDICT=()
}

# Прерванный прогон не теряет измеренное. Фоновый процесс не слышит Ctrl-C: снимаем сами, и только свой.
unfinished() {
    events_stop
    windows_table
    disk_cost
    verdict " (прогон прерван: здесь только законченное)"
}
events_stop() { [[ -z $EVENTS_PID ]] || kill "$EVENTS_PID" 2>/dev/null || true; }

# machine_up ЭПОХ — машина под записью; место в пуле — на все её эпохи: снятые точки его могут и не вернуть (A-37).
machine_up() {
    local machine start
    pool_has "$1" "$PLACE" 60
    start=$(now_ms)
    machine=$(redis_up "$MEMORY" "$NET" "$PLACE")
    MACHINE=$(jq -r .id <<<"$machine")
    DISK=$(jq -r '.shape.devices[] | select(.name == "boot") | .disk' <<<"$machine")
    ON=$(jq -r .on <<<"$machine")
    # exec: иначе kill попал бы в подоболочку, а сам vx остался бы.
    (exec vx cluster events --after 0 --machine "$MACHINE" --json) >"$OWNED/events" &
    EVENTS_PID=$!
    wait_load
    gaps_start
    snap
    say ""
    say "Машина $MACHINE на $ON, диск $DISK; от создания диска до идущей записи $(($(now_ms) - start)) мс. До первого \
снимка в пуле занято $USED, выдано $HANDED, слоёв у диска $LAYERS."
}

# Точки, машину и диск убираем сразу: место нужно следующей. Не вышло — доделает общая уборка.
machine_down() {
    say ""
    say "Нагрузка в конце: всего команд Redis $(load_count || echo '?')."
    events_stop
    wait "$EVENTS_PID" 2>/dev/null || true
    EVENTS_PID=''
    summary
    drop_all
    { machine_drop "$MACHINE" && vx disk remove "$DISK" --json >/dev/null; } ||
        say "Машина $MACHINE или её диск не убраны сразу: $(<"$VX_ERROR")"
}

series() {
    local wait
    MEMORY=$1 PASSED=() FAILED=()
    say ""
    say "## Память $MEMORY"
    machine_up "$CHAIN_EPOCHS"
    chain
    concurrent
    pin
    machine_down
    for wait in "${WAITS[@]}"; do
        machine_up "$WAIT_EPOCHS"
        generations "$wait"
        machine_down
    done
    if ((${#PASSED[@]})); then
        VERDICT+=("- $MEMORY: да (выдержки, с: ${PASSED[*]})")
    elif ((${#FAILED[@]} && ${#FAILED[@]} == ${#WAITS[@]})); then
        VERDICT+=("- $MEMORY: нет")
    else
        VERDICT+=("- $MEMORY: не доказано")
    fi
}

need_cmd awk
# shellcheck disable=SC2153
for memory in $EXP1_MEMORY; do mib "$memory" >/dev/null; done
read -ra WAITS <<<"$EXP1_MERGE_WAIT"
CHAIN_EPOCHS=$((EXP1_CHAIN_LIMIT + EXP1_CONCURRENT + 2)) WAIT_EPOCHS=$((1 + EXP1_GENERATIONS * EXP1_EPOCHS))
LAYERS_ERROR='' JOURNAL_ERROR='' WINDOWS=() VERDICT=() EVENTS_PID='' LAST_CALLS=() LAST_GENERATION=1
result_start exp-1
result_cleanup unfinished
machine_init
PLACE=$(place)
say "Параметры: память $EXP1_MEMORY; подряд $EXP1_CHAIN_LIMIT; поколений $EXP1_GENERATIONS по $EXP1_EPOCHS, полная \
каждое $EXP1_FULL_EVERY-е; период эпохи $EXP1_EPOCH_MS мс; выдержки в окне $EXP1_MERGE_WAIT с; срок готовности \
$EXP1_READY_TIMEOUT с; образ $REDIS_IMAGE."
say "Как мерили: «до готовности» — от вызова Capture до конца vx point wait с машины оператора, вместе с дорогой до \
кластера; без неё — в сводке по событиям кластера. Доля — оценка снизу: эпоха длится период из плана или, если точка \
шла дольше, её готовность по событиям кластера, а в окна дорога до кластера входит: чем он ближе, тем доля точнее. \
Пул — байты из vx cluster pool."
# Места на самую длинную серию — сразу, а не через полчаса.
pool_has $((CHAIN_EPOCHS > WAIT_EPOCHS ? CHAIN_EPOCHS : WAIT_EPOCHS)) "$PLACE"
NET=$(net_create)
for memory in $EXP1_MEMORY; do series "$memory"; done
verdict
echo "результат: $RESULT"

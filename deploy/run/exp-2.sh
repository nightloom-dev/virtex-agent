#!/usr/bin/env bash
# Эксперимент 2 (SPEC §6, ADR-0017, ADR-0018): живы ли TCP-соединения после смерти воркера (часть tcp) и наименьший
# dead_after без ложных смертей (часть dead-after). Нашего контроллера нет: шаги failover делает сам скрипт, воркер теряет
# питание. Результат — results/<время>-exp-2.md. Порядок, сроки и место в пуле — README.md рядом.
# «Нет» — это результат, а не ошибка скрипта. Ошибка — когда сломалось вокруг: тогда вывод «не доказано».
# shellcheck disable=SC2317 # функции отсюда зовут по имени
: "${AGENT_MEMORY:=1G}" # рядом с Redis в машине Postgres и sshd
# shellcheck source=deploy/run/unit.sh
. "$(dirname "$0")/unit.sh"

PLAN_RUNS=5 PLAN_EPOCHS=10 PLAN_AFTER_S=60 PLAN_DEAD_MIN=30
: "${EXP2_PARTS:=tcp dead-after}"
: "${EXP2_RUNS:=$PLAN_RUNS}" "${EXP2_EPOCHS:=$PLAN_EPOCHS}" "${EXP2_AFTER_S:=$PLAN_AFTER_S}" "${EXP2_PARKING:=yes}"
: "${EXP2_DEAD_AFTER:=3 5 8}" "${EXP2_DEAD_MIN:=$PLAN_DEAD_MIN}"
: "${EXP2_CONNECT_S:=300}"     # с на то, чтобы все клиенты получили первый ответ: вход по ssh — около двадцати эпох
: "${EXP2_READY_TIMEOUT:=60}"  # с ожидания готовности точки
: "${EXP2_DEAD_WAIT_S:=120}"   # с ожидания, что кластер назовёт воркер dead
: "${EXP2_STALL_S:=10}"        # выпуск после Promote стоял дольше — это сбой вокруг, а не ответ о соединениях
# --verify-s нагрузок: сколько ждать молчащее соединение и читать после конца. Меньше 120 с, после которых ssh сдаётся сам.
: "${EXP2_QUIET_S:=60}"
CONF=/etc/virtax/control.toml
BASE_IMAGE=$REDIS_IMAGE # demo_up подменяет образ
declare -A ALIVE=() TOTAL=()
declare -A GROUP=([plain]=keepalive [capped]="keepalive с пределом паузы" [no-keepalive]="без keepalive")
GOOD=0 SKIPPED=0 BAD=() TIMES=() DEAD_ROWS=() DEAD_ANSWER='' OLD_LINE='' RESTORE='' EVENTS='' LOGS=''

part() { [[ " $EXP2_PARTS " == *" $1 "* ]]; }
workers_alive() {
    vx node list --json | jq -e '[.members[] | select(.kind == "worker" and .health == "alive")] | length >= 2' >/dev/null
}

# --- события кластера -------------------------------------------------------------------------------------------------

# Когда событие дошло до нас — по этим часам меряем: опрос мог бы стоять на ssh к лежащему узлу.
stamp() {
    local line
    while IFS= read -r line; do echo "$(now_ms) $line"; done
}
events_follow() { # ФАЙЛ
    EVENTS_FILE=$1
    : >"$1"
    (exec vx cluster events --json) > >(stamp >"$1") 2>"$1.err" &
    EVENTS=$!
}
events_stop() {
    [[ -z $EVENTS ]] || kill "$EVENTS" 2>/dev/null || true
    EVENTS=''
}
# deaths — строки «воркер стал dead».
deaths() { grep '"what":"node-health"' "$EVENTS_FILE" | grep '"to":"dead"' || true; }

# --- часть tcp --------------------------------------------------------------------------------------------------------

loads_up() {
    local -a quiet=(--verify-s "$EXP2_QUIET_S")
    load_start redis --to "$TARGET" --clients 2 --no-keepalive 1 --pause-ms 250 "${quiet[@]}"
    load_start ssh --to "$SHELL_AT" --user root --key "$KEY" --no-keepalive 1 "${quiet[@]}"
    [[ -z $PG_AT ]] || load_start pg --to "$PG_AT" --user postgres --database postgres --clients 2 --no-keepalive 1 \
        --pause-ms 250 "${quiet[@]}"
}
# У каждого из трёх клиентов каждой нагрузки есть ответ «ok».
loads_ready() {
    local pid
    for pid in "${!LOAD[@]}"; do
        jq -es '[.[] | select(.op != "closed" and .outcome == "ok") | .client] | unique | length >= 3' \
            "$RUN/history-${LOAD[$pid]}.jsonl" >/dev/null 2>&1 || return
    done
}
# loads_reap — разобрать те, что уже кончили. Звать, пока ждём чего-то долго: pid кончившей достанется другой команде, и
# bash забудет её код.
loads_reap() {
    local pid
    for pid in "${!LOAD[@]}"; do
        kill -0 "$pid" 2>/dev/null || load_end "$pid"
    done
}
loads_done() {
    loads_reap
    ((${#LOAD[@]} == 0))
}
nothing_closed() { ! grep -qs '"op":"closed"' "$RUN"/history-*.jsonl; }

# epoch — одна эпоха по-настоящему: запечатать, снять, дождаться готовности и только тогда выпустить.
epoch() {
    try_for 30 seal_held || die "Seal: в очереди пусто или агент не ответил: $(<"$VX_ERROR")"
    capture "$MACHINE" "$EXP2_READY_TIMEOUT"
    [[ $CAPTURE_STATE == ready ]] || die "точка эпохи $GUARD_EPOCH не готова ($CAPTURE_STATE): $CAPTURE_ERROR"
    guard "$MACHINE" Release "$GUARD_TERM" "$GUARD_EPOCH" "$GUARD_RUN" || die "Release: $(<"$VX_ERROR")"
}

# route МАШИНА — все порты прогона на неё.
route() {
    local id port
    while read -r id port; do
        vx port route "$id" --to "$1:eth0:$port" --json </dev/null >/dev/null
    done <"$RUN/ports"
}

# lap — сколько мс прошло с прошлой отметки, в STEPS.
lap() {
    local now
    now=$(now_ms)
    STEPS+=($((now - MARK)))
    MARK=$now
}

# Порядок ADR-0017. REFUSED — чем агент отклонил Promote. Звать не в условии: там set -e внутри не действует.
failover_steps() {
    local rc=0
    REFUSED=''
    lap # от события dead до начала
    vx machine update "$MACHINE" --label "$RUN_LABEL" --label lazarus.protect=off --json >/dev/null
    vx machine stop "$MACHINE" --force --json >/dev/null
    lap
    [[ $EXP2_PARKING == no ]] || route "$PARKING"
    lap
    try_for "$AGENT_WAIT_S" vx machine remove "$MACHINE" --json >/dev/null || die "Remove: $(<"$VX_ERROR")"
    lap
    point_copy "$CAPTURE_ID"
    lap
    MACHINE=$(make machine create "$BOOT_DISK" --point "$CAPTURE_ID" --name lazarus-agent "${FROM_ARGS[@]}" \
        --on "$SPARE" --egress eth0=none "${MADE[@]}" | jq -r .id)
    lap
    route "$MACHINE"
    lap
    try_for "$AGENT_WAIT_S" guard "$MACHINE" Status || die "агент машины из точки не отвечает: $(<"$VX_ERROR")"
    [[ ${ANSWER[6]:-} == "$GUARD_BOOT" ]] || die "машина из точки загрузилась заново: boot_id другой"
    lap
    guard "$MACHINE" Promote 2 "$GUARD_EPOCH" || rc=$?
    ((rc == 0 || rc == 4)) || die "Promote: $(<"$VX_ERROR")"
    lap
    PROMOTED_US=$(now_us) GUARD_TERM=2
    ((rc == 0)) || REFUSED=$(<"$VX_ERROR")
}

# judge N — по сводкам и историям: кто жив. Жив — не оборван и получил ответ на запрос, посланный после Promote.
judge() {
    local file name history client group state first why report count rc
    local -a bad=() unsure=() checks=()
    local -A alive=() total=()
    local counted=''
    head_row "нагрузка" "клиент" "группа" "соединение" "первый ответ от отказа, мс" "почему"
    for file in "$RUN"/load-*.json; do
        name=${file##*/load-}
        name=${name%.json}
        history=$RUN/history-$name.jsonl
        while IFS=$'\t' read -r client group state first why; do
            row "$name" "$client" "${GROUP[$group]}" "$state" "$first" "$why"
            total[$group]=$((${total[$group]:-0} + 1))
            if [[ $state == живо ]]; then
                alive[$group]=$((${alive[$group]:-0} + 1))
            elif [[ $group != no-keepalive ]]; then
                bad+=("$name, клиент $client (${GROUP[$group]}): $state${why:+: $why}")
            fi
        done < <(jq -rn --slurpfile sum "$file" --slurpfile all "$history" --argjson fail "$FAILED_US" \
            --argjson promoted "$PROMOTED_US" '$sum[0].clients[] | . as $c |
            [$all[] | select(.client == $c.client)] as $mine |
            ([$mine[] | select(.op == "closed") | .value] + [$c.closed.why // empty] | .[0]) as $closed |
            [$mine[] | select(.op != "closed" and .outcome == "ok")] as $ok |
            ([$ok[] | select(.return_us > $fail) | .return_us] | min) as $first |
            [$c.client, $c.group,
                (if $closed then "оборвано" elif any($ok[]; .call_us > $promoted) then "живо"
                    else "молчит после Promote" end),
                (if $first then ($first - $fail) / 1000 | floor else "-" end), ($closed // "")] | @tsv')
        rc=0
        report=$(lazarus-bench check "$history") || rc=$?
        ((rc < 2)) || die "история $name не разобрана"
        count=$(jq '.violations | length' <<<"$report")
        checks+=("lazarus-bench check, $name: нарушений $count")
        ((count == 0)) || bad+=("история $name: нарушений $count, первое — $(jq -c '.violations[0]' <<<"$report")")
        jq -e '.same != false' "$file" >/dev/null || bad+=("$name: память оболочки не та (PID, boot_id или uptime)")
        jq -e '.unread == 0' "$file" >/dev/null || unsure+=("$name: не всё прочитано после прогона, потери не видны")
    done
    say ""
    for why in "${checks[@]}"; do say "- $why"; done
    say ""
    if ((STALL > EXP2_STALL_S * 1000)); then
        say "Попытка не засчитана: после Promote выпуск стоял $STALL мс — сбой вокруг."
    elif ((${#bad[@]})); then
        for why in "${bad[@]}"; do BAD+=("попытка $1: $why"); done
        counted=1
        say "Попытка засчитана: живы не все."
    elif ((${#unsure[@]})); then
        say "Попытка не засчитана: $(printf '%s; ' "${unsure[@]}")"
    else
        GOOD=$((GOOD + 1)) counted=1
        say "Попытка засчитана: все соединения с keepalive живы."
    fi
    if [[ -z $counted ]]; then
        SKIPPED=$((SKIPPED + 1))
        return
    fi
    for group in "${!total[@]}"; do
        TOTAL[$group]=$((${TOTAL[$group]:-0} + ${total[$group]}))
        ALIVE[$group]=$((${ALIVE[$group]:-0} + ${alive[$group]:-0}))
    done
}

after_over() {
    loads_reap # все соединения оборваны — нагрузка кончила сама
    (($(now_ms) >= AFTER_END))
}

attempt_end() {
    load_kill
    events_stop
    [[ -z $LOGS ]] || kill "$LOGS" 2>/dev/null || true
    LOGS=''
    [[ ! -s $OWNED/fault-$NODE ]] || node_back "$NODE" "$FAULT_BACK_S" >>"$RESULT"
    machine_sweep
    [[ -z $LEFT ]] || die "после попытки не всё убрано:$LEFT"
}

attempt() { # N
    local n=$1 i dead_at failed
    say ""
    say "### Попытка $n"
    within "$E2E_WAIT_S" "оба воркера alive" workers_alive
    pool_has 100 "$PLACE" 60
    pool_has 100 "$SPARE" 60
    RUN=$ALL/try-$n
    mkdir -p "$RUN"
    demo_up
    PG_AT=''
    [[ -z $PG ]] || PG_AT=$(public 5432)
    # Стоянка — до отказа: пустой диск делает один определённый воркер, и пока он мёртв, диск готов не станет.
    [[ $EXP2_PARKING == no ]] || PARKING=$(parking_up "$(labelled network)" "$SPARE")
    loads_up
    pump "$EXP2_CONNECT_S" loads_ready ||
        die "не все клиенты получили ответ за $EXP2_CONNECT_S с: $(cat "$RUN"/load-*.err)"
    for ((i = 1; i <= EXP2_EPOCHS; i++)); do epoch; done
    nothing_closed || die "соединение оборвалось ещё до отказа"
    events_follow "$RUN/cluster-events"
    fault_reboot "$NODE" >"$RUN/faults.jsonl"
    FAILED_US=$(jq -er '(.from_us + .to_us) / 2 | floor' "$RUN/faults.jsonl")
    if ! await_dead; then
        node_returned "$NODE" || die "не дождались: кластер не назвал $NODE dead за $EXP2_DEAD_WAIT_S с"
        SKIPPED=$((SKIPPED + 1))
        say "Попытка не засчитана: воркер вернулся раньше, чем кластер назвал его dead (A-25)."
        attempt_end
        return
    fi
    failed=$((FAILED_US / 1000))
    dead_at=${DEAD%% *}
    STEPS=($((dead_at - failed))) MARK=$dead_at
    failover_steps
    if [[ -z $REFUSED ]]; then
        AFTER_END=$(($(now_ms) + EXP2_AFTER_S * 1000))
        pump $((EXP2_AFTER_S * 3 + 60)) after_over || die "после Promote прошло втрое больше $EXP2_AFTER_S с"
        i=$STALL
        kill -TERM "${!LOAD[@]}" 2>/dev/null || true
        # Молчащая сессия ssh ждёт свой --verify-s дважды: ответ и чтение файла vim.
        pump $((EXP2_QUIET_S * 2 + 30)) loads_done || die "нагрузки не кончили за $((EXP2_QUIET_S * 2 + 30)) с"
        ((i <= STALL)) || STALL=$i
        TIMES+=("$n ${STEPS[*]}")
        judge "$n"
    else
        BAD+=("попытка $n: агент отклонил Promote: $REFUSED")
        say "Попытка засчитана: агент отклонил Promote."
    fi
    attempt_end
}
# await_dead — ждать событие dead о $PLACE, в DEAD. Узел не спрашивать: ssh к лежащему молчит и отодвинул бы failover.
await_dead() {
    local end=$(($(now_ms) + EXP2_DEAD_WAIT_S * 1000))
    while :; do
        DEAD=$(deaths | grep -F "\"node\":\"$PLACE\"" | head -n 1) || true
        [[ -z $DEAD ]] || return 0
        kill -0 "$EVENTS" 2>/dev/null || die "поток событий кластера оборвался: смерть воркера не видна: \
$(<"$EVENTS_FILE.err")"
        (($(now_ms) < end)) || return 1
        loads_reap
        sleep 0.1
    done
}

tcp_verdict() {
    local group line answer off=()
    say ""
    say "## Вывод: живы ли соединения (SPEC §6)"
    head_row "попытка" "до dead, мс" "dead → начало, мс" "Stop" "порты на стоянку" "Remove" "копии дисков" "Create" \
        "порты на новую" "агент ответил" "Promote"
    for line in "${TIMES[@]}"; do
        # shellcheck disable=SC2086 # по ячейке на число
        row $line
    done
    say ""
    for group in plain capped no-keepalive; do
        say "- ${GROUP[$group]}: живо ${ALIVE[$group]:-0} из ${TOTAL[$group]:-0}"
    done
    say "- незасчитанных попыток (в числа выше не входят): $SKIPPED"
    ((EXP2_EPOCHS == PLAN_EPOCHS)) || off+=(EXP2_EPOCHS)
    ((EXP2_AFTER_S >= PLAN_AFTER_S)) || off+=(EXP2_AFTER_S)
    if [[ $EXP2_PARKING == no ]]; then
        answer="без стоянки — только для сравнения: все с keepalive живы в $GOOD попытках"
        ((${#BAD[@]} == 0)) || answer+="; оборвано или молчит: $(printf '%s; ' "${BAD[@]}")"
    elif ((${#BAD[@]})); then
        answer="**нет** — $(printf '%s; ' "${BAD[@]}")"
    elif ((${#off[@]})); then
        answer="**не доказано** — параметры не по плану: ${off[*]}"
    elif ((GOOD >= PLAN_RUNS)); then
        answer="**да**, засчитанных попыток: $GOOD, во всех живы все соединения с keepalive"
    else
        answer="**не доказано**, засчитанных попыток с живыми соединениями $GOOD из $PLAN_RUNS"
    fi
    say "- Соединения с keepalive переживают смерть воркера: ${answer%; }"
}

tcp_part() {
    local n
    say ""
    say "## Часть tcp"
    say "dead_after на стенде: $(dead_after). Воркер $PLACE (узел $NODE), машина из точки — на $SPARE; память \
$AGENT_MEMORY; эпох до отказа $EXP2_EPOCHS, после Promote $EXP2_AFTER_S с; стоянка: $EXP2_PARKING; Postgres: \
$([[ -n $PG ]] && echo да || echo "нет такой нагрузки")."
    say "Как мерили: клиенты — на машине оператора, через публичные порты; времена — по её часам, вместе с дорогой до \
кластера."
    for ((n = 1; n <= EXP2_RUNS; n++)); do attempt "$n"; done
}

# --- часть dead-after -------------------------------------------------------------------------------------------------

set_dead_after() { # СТРОКА — меняется только она
    ssh_node control "sudo -n sed -i 's/^dead_after *=.*/$1/' $CONF && sudo -n systemctl restart virtax-control"
}

# До первого действия: значения и прежняя строка годятся, чтобы записать их и вернуть. Задаёт OLD_LINE.
dead_after_check() {
    local value lines
    [[ -n ${EXP2_DEAD_AFTER// /} ]] || die "EXP2_DEAD_AFTER пуст"
    for value in $EXP2_DEAD_AFTER; do
        [[ $value =~ ^[1-9][0-9]*$ ]] || die "EXP2_DEAD_AFTER: целые секунды больше нуля через пробел, а не '$value'"
    done
    lines=$(ssh_node control "sudo -n grep -c '^dead_after *=' $CONF || true")
    [[ $lines == 1 ]] || die "control: в $CONF строк dead_after: '$lines', а нужна одна — менять нечего"
    OLD_LINE=$(ssh_node control "sudo -n grep '^dead_after *=' $CONF")
    [[ $OLD_LINE =~ ^dead_after\ *=\ *[1-9][0-9]*\ *$ ]] ||
        die "control: нужна строка 'dead_after = <целое больше нуля>' без другого текста, а там '$OLD_LINE'"
}

# control_settled СТРОКА — после перезапуска virtax-control: сразу после него alive ничего не значит, и молчащего назовут
# dead только через dead_after (docs/architecture/virtax-0.1.18.md, «События и узлы»; проверка — раз в секунду, SPEC §3).
control_settled() {
    local lost
    sleep $((${1//[^0-9]/} + 5))
    ! try_for "$E2E_WAIT_S" workers_alive || return 0
    lost=$(vx node list --json |
        jq -r '[.members[] | select(.kind == "worker" and .health != "alive") | .name] | join(", ")') ||
        die "после перезапуска virtax-control кластер не отвечает: $(<"$VX_ERROR")"
    die "после перезапуска virtax-control воркер ${lost:-?} не вернулся за $E2E_WAIT_S с"
}
# death_came — воркер умер: его снимки уже падают, а событие, может быть, ещё идёт.
death_came() { [[ -n $(deaths) ]] || { sleep 2 && [[ -n $(deaths) ]]; }; }

# measure — EXP2_DEAD_MIN минут Capture на обеих машинах разом, пока нет смертей. Задаёт SHOTS.
measure() {
    local end machine i start
    local -a ids=() points=()
    SHOTS=0
    end=$(($(now_ms) + EXP2_DEAD_MIN * 60000))
    while (($(now_ms) < end)) && [[ -z $(deaths) ]]; do
        ids=()
        start=$(now_ms)
        for machine in "${LOADED[@]}"; do
            capture_start "$machine"
            [[ -n $CAPTURE_ID ]] || death_came || die "Capture ($CAPTURE_STATE): $CAPTURE_ERROR"
            [[ -z $CAPTURE_ID ]] || ids+=("$CAPTURE_ID")
        done
        for i in "${ids[@]}"; do
            capture_wait "$i" "$EXP2_READY_TIMEOUT" "$start"
            # Смерть воркера роняет его снимки: это ответ, а не сбой.
            [[ $CAPTURE_STATE == ready ]] || death_came || die "точка не готова ($CAPTURE_STATE): $CAPTURE_ERROR"
            points+=("$i")
        done
        SHOTS=$((SHOTS + 1))
        if ((SHOTS % 40 == 0)); then
            for i in "${points[@]}"; do point_drop "$i" || death_came; done
            points=()
            sleep 2
        fi
    done
    sleep 2 # последнее событие ещё идёт
    kill -0 "$EVENTS" 2>/dev/null || die "поток событий кластера оборвался: ложные смерти не видны: \
$(<"$EVENTS_FILE.err")"
    for i in "${points[@]}"; do point_drop "$i" || [[ -n $(deaths) ]]; done
}

dead_after_part() {
    local value net on count
    say ""
    say "## Часть dead-after"
    say "Было: $OLD_LINE; значения: $EXP2_DEAD_AFTER с; по $EXP2_DEAD_MIN мин на значение. Нагрузка: на каждом \
воркере Redis под записью и Capture подряд, каждые 40 снимков точки удаляются и пауза 2 с."
    REDIS_IMAGE=$BASE_IMAGE
    net=$(net_create)
    LOADED=()
    for on in "$PLACE" "$SPARE"; do
        pool_has 100 "$on" 60
        LOADED+=("$(redis_up 256M "$net" "$on" | jq -r .id)")
    done
    for value in $(tr ' ' '\n' <<<"$EXP2_DEAD_AFTER" | sort -n); do
        RESTORE=$OLD_LINE # раньше правки: прерванный прогон вернёт
        set_dead_after "dead_after = $value" || die "virtax-control с dead_after = $value не перезапустился"
        control_settled "dead_after = $value"
        events_follow "$ALL/events-$value" # после: смерть, названная раньше, — от перезапуска, а не от нагрузки
        measure
        count=$(deaths | grep -c . || true)
        events_stop
        DEAD_ROWS+=("$value $SHOTS $count")
        if ((count == 0)); then
            DEAD_ANSWER=$value
            return
        fi
    done
    DEAD_ANSWER=none
}

dead_verdict() {
    local line answer
    say ""
    say "## Вывод: наименьший dead_after без ложных смертей"
    head_row "dead_after, с" "снимков на машину" "ложных смертей"
    for line in "${DEAD_ROWS[@]}"; do
        # shellcheck disable=SC2086 # по ячейке на число
        row $line
    done
    say ""
    if ((EXP2_DEAD_MIN < PLAN_DEAD_MIN)); then
        answer="**не доказано** — параметры не по плану: EXP2_DEAD_MIN"
    else
        case $DEAD_ANSWER in
            '') answer="**не доказано** — замер не дошёл до значения без ложных смертей" ;;
            none) answer="ни одно из значений: ложные смерти были на каждом" ;;
            *) answer="**$DEAD_ANSWER с** — первое по возрастанию значение без них за $EXP2_DEAD_MIN мин" ;;
        esac
    fi
    say "- Наименьший dead_after: $answer"
}

restore() {
    [[ -n $RESTORE ]] || return 0
    if set_dead_after "$RESTORE"; then
        say "- dead_after возвращён: $RESTORE, virtax-control перезапущен."
        control_settled "$RESTORE"
    else
        say "- **dead_after не возвращён.** Сделай на control: sudo sed -i 's/^dead_after *=.*/$RESTORE/' $CONF && sudo \
systemctl restart virtax-control"
        return 1
    fi
}

# Вывод и прежний dead_after — при любом выходе.
exp2_cleanup() {
    load_kill
    events_stop
    [[ -z $LOGS ]] || kill "$LOGS" 2>/dev/null || true
    if part tcp; then tcp_verdict; fi
    if part dead-after; then dead_verdict; fi
    restore
}

# --- прогон -----------------------------------------------------------------------------------------------------------

[[ -n ${EXP2_PARTS// /} ]] || die "EXP2_PARTS пуст"
for p in $EXP2_PARTS; do
    [[ $p == tcp || $p == dead-after ]] || die "EXP2_PARTS: tcp и dead-after, а не '$p'"
done
[[ $EXP2_PARKING == yes || $EXP2_PARKING == no ]] || die "EXP2_PARKING: yes или no, а не '$EXP2_PARKING'"
[[ $EXP2_QUIET_S =~ ^[1-9][0-9]*$ ]] || die "EXP2_QUIET_S: целые секунды больше нуля, а не '$EXP2_QUIET_S'"
need LAZARUS_LAYOUT
[[ $LAZARUS_LAYOUT == cluster ]] || die "нужен кластер: на одном сервере машину поднимать негде"
if part tcp; then
    # shellcheck source=deploy/run/faults.sh
    . "$ROOT/deploy/run/faults.sh" # узлы — только из LAZARUS_FAULT_NODES
    need LAZARUS_PUBLIC_ADDRESS LAZARUS_DEMO_IMAGE
    need_cmd lazarus-bench ssh ssh-keygen openssl pkill
    read -r NODE _ <<<"$LAZARUS_FAULT_NODES"
    fault_allowed "$NODE"
    PG=''
    ! lazarus-bench postgres --help >/dev/null 2>&1 || PG=1
else
    NODE=worker1
fi
PLACE=${NODE/worker/worker-}
if part dead-after && [[ -n ${LAZARUS_CTRL:-} ]]; then
    need_cmd lazarus
    # Машину в FAILED ложная смерть уже не пересадит.
    units=$(lazarus status --json | jq -r '.units[] | select(.state != "FAILED") | "  \(.machine) (\(.name))"') || die "контроллер не отвечает, а LAZARUS_CTRL задан"
    [[ -z $units ]] || die "на стенде защищённые машины, ложная смерть их пересадит, сначала сними защиту:"$'\n'"$units"
fi

if part dead-after; then dead_after_check; fi

result_start exp-2
result_cleanup exp2_cleanup # раньше уборки машин
machine_init
SPARE=$(other_worker "$PLACE")
[[ -n $SPARE ]] || die "в кластере нет второго воркера"
ALL=$SECRETS/runs/${RUN_LABEL#*=}
mkdir -p "$ALL"
say "сырые файлы: .lazarus-state/runs/${ALL##*/}"
for p in tcp dead-after; do part "$p" || say "Часть $p не гонялась: EXP2_PARTS='$EXP2_PARTS'."; done
if part tcp; then tcp_part; fi
if part dead-after; then dead_after_part; fi
echo "результат: $RESULT"

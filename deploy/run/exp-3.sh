#!/usr/bin/env bash
# Эксперимент 3 (SPEC §6, ADR-0004): переживает ли ответ, удержанный в NFQUEUE, старт машины из точки. Агент настоящий,
# контроллера нет: эпохи ведёт сам скрипт. Результат — results/<время>-exp-3.md.
# «Нет» — это результат, а не ошибка скрипта. Ошибка — когда сломалось вокруг удержания: тогда вывод «не доказано».
# shellcheck source=deploy/run/agent.sh
. "$(dirname "$0")/agent.sh"

PLAN=3 # прогонов для «да»
: "${EXP3_RUNS:=$PLAN}"
: "${EXP3_HOLD_S:=3}"         # с, сколько смотрим, что наружу ничего не выходит
: "${EXP3_READY_TIMEOUT:=60}" # с ожидания готовности точки
: "${EXP3_REPLY_S:=150}"      # с ожидания выпущенного ответа: клиент повторяет запрос не реже раза в 120 с

# bad ПРИЧИНА — удержание не выдержало; дальше этот прогон не идёт.
bad() {
    BAD=$1
    say "- **Нет:** $1"
}

# Обрыв соединения — сбой вокруг, а не «нет»: RST мог послать и ingress, а не машина.
connected() { ! client_saw closed || die "соединение клиента закрылось; кто прислал RST, видно только на ingress"; }
replied() { connected; client_saw "reply :$COUNT"; }
counted() { connected; [[ $(guest "$MACHINE" 'redis-cli get lazarus') == "$COUNT" ]]; }
silent() { # КОГДА
    sleep "$EXP3_HOLD_S"
    ! replied || { bad "ответ вышел $1"; return 1; }
}
arrived() {
    pump "$EXP3_REPLY_S" replied && return
    guest "$MACHINE" true || die "машина не отвечает: $(<"$VX_ERROR")"
    bad "выпущенный ответ не дошёл до клиента за $EXP3_REPLY_S с"
    return 1
}

# ask — ещё один INCR от клиента. Redis его выполнил, значит, ответ :$COUNT либо в очереди, либо уже вышел.
ask() {
    COUNT=$((COUNT + 1))
    client_send "INCR lazarus"
    within "$AGENT_WAIT_S" "INCR в Redis" counted
    HELD=0 # от прошлого Seal: без нового удержанного нет
    try_for 10 seal_held || true
}

up() {
    local port
    agent_create "$NET" "$PLACE"
    within "$AGENT_WAIT_S" "Redis в машине" redis_answers
    within "$AGENT_WAIT_S" "агент в машине" guard "$MACHINE" Status
    [[ -z ${ANSWER[8]:-} ]] || { bad "правило или очередь не встали: ${ANSWER[8]}"; return; }
    within "$AGENT_WAIT_S" "очередь в /proc машины" queue
    [[ -n $SOCKET ]] || { bad "агент доволен, а очереди в ядре нет"; return; }
    say "- Машина $MACHINE на $PLACE: правило загрузилось, очередь привязана к агенту."
    port=$(port_open "$MACHINE" 6379)
    PORT=$(jq -er .id <<<"$port")
    client_open "${LAZARUS_PUBLIC_AT:-$(jq -er .address <<<"$port")}:$(jq -er .port <<<"$port")"
    pump "$AGENT_WAIT_S" client_saw connected ||
        die "клиент не подключился за $AGENT_WAIT_S с: публичный порт пускает только LAZARUS_CLIENTS"
}

hold() {
    ask
    silent "без Release" || return 0
    say "- Клиент послал INCR, Redis его выполнил; за $EXP3_HOLD_S с ответа у клиента нет."
}

point() {
    seal_held || die "Seal перед снимком: в очереди пусто или агент не ответил: $(<"$VX_ERROR")"
    within "$AGENT_WAIT_S" "очередь в /proc машины" queue
    capture "$MACHINE" "$EXP3_READY_TIMEOUT"
    [[ $CAPTURE_STATE == ready ]] || die "Capture кончился как $CAPTURE_STATE. $CAPTURE_ERROR"
    silent "без Release, когда точка готова" || return 0
    say "- Эпоха $GUARD_EPOCH запечатана, удержано пакетов: $HELD, в очереди ядра: $QUEUED. Точка готова за \
$READY_MS мс, ответа у клиента нет."
}

# Порядок шагов — из ADR-0017, только порт уходит на стоянку раньше остановки: эту машину никто не убивал.
start() {
    local begin took now
    begin=$(now_ms)
    vx port route "$PORT" --to "$PARKING:eth0:6379" --json >/dev/null
    machine_drop "$MACHINE" || die "машина $MACHINE не убрана: $(<"$VX_ERROR")"
    MACHINE=$(redis_from_point "$CAPTURE_ID" "$TARGET" '' --egress eth0=none | jq -er .id)
    vx port route "$PORT" --to "$MACHINE:eth0:6379" --json >/dev/null
    if ! try_for "$AGENT_WAIT_S" guard "$MACHINE" Status; then
        guest "$MACHINE" true || die "машина из точки не отвечает: $(<"$VX_ERROR")"
        bad "после старта из точки агент не отвечает"
        return
    fi
    took=$(($(now_ms) - begin))
    [[ ${ANSWER[6]:-} == "$GUARD_BOOT" ]] || die "машина из точки загрузилась заново: boot_id другой"
    within "$AGENT_WAIT_S" "очередь в /proc машины из точки" queue
    now="эпоха ${ANSWER[2]:-0}, удержано пакетов: ${ANSWER[4]:-0}, в очереди ядра: $QUEUED"
    # Эпоху помнит только прежний запуск агента, и без выпуска его учёт не убывает. Пропажу пакетов видно только в ядре, и
    # сверять очередь надо с нынешним числом агента: на место пропавших встают повторы TCP, до прежнего она дорастёт.
    ((ANSWER[2] == GUARD_EPOCH)) || { bad "агент не пережил старт из точки: $now${ANSWER[8]:+, ${ANSWER[8]}}"; return; }
    ((${ANSWER[4]:-0} >= HELD && QUEUED >= ${ANSWER[4]:-0})) || { bad "очередь не пережила старт из точки: $now"; return; }
    silent "раньше Promote" || return 0
    say "- Машина $MACHINE из точки на $TARGET ответила через $took мс после начала пересадки. Загрузка прежняя, $now. \
Ответа у клиента нет."
}

reply() {
    local begin released first rc=0
    # try_for кода vx не отдаёт, а «нет» — только отказ самого агента. Повтор Promote он принимает.
    try_for 10 guard "$MACHINE" Promote 2 "$GUARD_EPOCH" || guard "$MACHINE" Promote 2 "$GUARD_EPOCH" || rc=$?
    case $rc in
        0) ;;
        4) bad "Promote отклонён: $(<"$VX_ERROR")"; return ;;
        *) die "Promote: $(<"$VX_ERROR")" ;;
    esac
    begin=$(now_ms) released=${ANSWER[1]:-0} GUARD_TERM=2
    arrived || return 0
    first=$(($(now_ms) - begin))
    ask
    arrived || return 0
    say "- Promote выпустил пакетов: $released. Ответ пришёл через $first мс в том же соединении, на следующий INCR — \
тоже."
}

# Второй вопрос, не из SPEC §6: агента убили, когда эпоха запечатана, а ответ ещё в очереди.
death() {
    local begin took run rc=0
    ask
    ((HELD > 0)) || die "перед смертью агента в очереди пусто"
    run=$GUARD_RUN begin=$(now_ms)
    agent_kill "$MACHINE" || die "агент не убит: $(<"$VX_ERROR")"
    within "$AGENT_WAIT_S" "агент после SIGKILL" reborn
    took=$(($(now_ms) - begin))
    guard "$MACHINE" Release "$GUARD_TERM" "$GUARD_EPOCH" "$run" || rc=$?
    case $rc in
        0) bad "новый запуск агента выпустил эпоху прежнего" ;;
        4) say "- Агент убит и вернулся через $took мс; Release прежней эпохи отклонён: $(<"$VX_ERROR")" ;;
        *) die "Release: $(<"$VX_ERROR")" ;;
    esac
    [[ -z $BAD ]] || return 0
    silent "после смерти агента без Release" || return 0
    arrived || return 0
    say "- До новых эпох наружу ничего не вышло, потом ответ пришёл повтором TCP."
}
reborn() { guard "$MACHINE" Status && ((ANSWER[2] == 0)); }

round() {
    local step
    BAD='' COUNT=0
    say ""
    say "## Прогон $1"
    say ""
    for step in up hold point start reply; do [[ -n $BAD ]] || "$step"; done
    if [[ -n $BAD ]]; then
        HELD_BAD+=("прогон $1: $BAD")
    else
        HELD_GOOD=$((HELD_GOOD + 1))
        death
        if [[ -n $BAD ]]; then DEATH_BAD+=("прогон $1: $BAD"); else DEATH_GOOD=$((DEATH_GOOD + 1)); fi
    fi
    client_close
}

# Вывод пишется при любом выходе: прерванный прогон не теряет законченного.
verdict() {
    say ""
    say "## Вывод"
    say "«Нет» — не выдержало удержание. «Не доказано» — удачных прогонов меньше $PLAN."
    say ""
    conclude "$HELD_GOOD" "Удержанный ответ пришёл клиенту после старта из точки в том же соединении (SPEC §6)" \
        "${HELD_BAD[@]}"
    conclude "$DEATH_GOOD" "Агента убили: наружу ничего не вышло, ответ пришёл повтором" "${DEATH_BAD[@]}"
}
conclude() { # УДАЧНЫХ_ПРОГОНОВ ВОПРОС [ПРИЧИНА…]
    local answer="**да**, прогонов: $1"
    (($1 >= PLAN)) || answer="**не доказано**, удачных прогонов $1 из $PLAN"
    (($# == 2)) || answer="**нет** — $(printf '%s; ' "${@:3}")"
    say "- $2: ${answer%; }"
}

HELD_GOOD=0 HELD_BAD=() DEATH_GOOD=0 DEATH_BAD=()
result_start exp-3
result_cleanup verdict
machine_init
PLACE=$(place)
TARGET=$(other_worker "$PLACE")
TARGET=${TARGET:-$PLACE} # на одном сервере машина из точки встаёт там же
say "Параметры: прогонов $EXP3_RUNS; выдержка $EXP3_HOLD_S с; срок готовности $EXP3_READY_TIMEOUT с, ответа — \
$EXP3_REPLY_S с; память $AGENT_MEMORY; образ $REDIS_IMAGE."
say "Как мерили: клиент — одно TCP-соединение с машины оператора через публичный порт; что вышло наружу, видно по его \
ответам, пакеты на воркере не считали. Времена — вместе с дорогой до кластера."
for n in "$PLACE" "$TARGET"; do pool_has $((EXP3_RUNS * 2)) "$n"; done
NET=$(net_create)
PARKING=$(parking_up "$NET")
for ((n = 1; n <= EXP3_RUNS; n++)); do round "$n"; done
echo "результат: $RESULT"

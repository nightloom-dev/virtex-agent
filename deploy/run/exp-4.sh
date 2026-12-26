#!/usr/bin/env bash
# Эксперимент 4 (SPEC §4.6, ADR-0009): что делает смерть virtax-vmm, сколько машина после холодного старта отвечает без
# правила NFQUEUE и переживает ли она перезагрузку воркера. Контроллера нет. Результат — results/<время>-exp-4.md.
# shellcheck source=deploy/run/agent.sh
. "$(dirname "$0")/agent.sh"
# shellcheck source=deploy/run/faults.sh
. "$(dirname "$0")/faults.sh"

PLAN=10 # повторов SIGKILL и холодного старта
: "${EXP4_RUNS:=$PLAN}"
: "${EXP4_REBOOT_RUNS:=3}"   # перезагрузок каждого вида
: "${EXP4_WATCH_S:=60}"      # с ждём stopped после SIGKILL
: "${EXP4_RAISE_S:=60}"      # с ещё смотрим, не поднимет ли машину virtax сам
: "${EXP4_STEP_MS:=100}"     # клиент открывает новое соединение с этим шагом
: "${EXP4_PROBE_S:=2}"       # с ждём ответа на одно соединение; дольше — тишина
: "${EXP4_GAP_MS:=1000}"     # клиент молчал дольше — окно не измерено
: "${EXP4_QUIET_S:=3}"       # с наблюдения там, где должна быть тишина, и после подъёма
: "${EXP4_BACK_S:=300}"      # с ждём машину после перезагрузки воркера
: "${EXP4_STOP_S:=30}"       # с ждём stopped у машины, которая не запустилась
: "${EXP4_READY_TIMEOUT:=60}"

# --- клиент -----------------------------------------------------------------------------------------------------------

# attempt ФАЙЛ — одно новое соединение с HOST:PORT_NO и GET: строка «начало_мс ответ_мс что».
attempt() {
    local start at out rc=0 kind=error
    start=$(now_ms)
    # shellcheck disable=SC2016 # раскрывает внутренний bash
    out=$(LC_ALL=C timeout "$EXP4_PROBE_S" bash -c 'exec 3<>"/dev/tcp/$0/$1" || exit 7
        echo "${EPOCHREALTIME/./}"; printf "GET lazarus\r\n" >&3; IFS= read -r line <&3 || exit 8; echo "$line"' \
        "$HOST" "$PORT_NO" 2>&1) || rc=$?
    at=$(now_ms)
    if [[ $out =~ ^([0-9]+)($'\n'(.*))?$ ]]; then
        at=$((BASH_REMATCH[1] / 1000))
        case $rc:${BASH_REMATCH[3]} in
            0:'$-1'*) kind=empty ;;
            0:*) kind=data ;;
            124:*) kind=synack ;;
            *) kind="cut" ;;
        esac
    elif ((rc == 124)); then
        kind=silent
    elif [[ $out == *refused* ]]; then
        kind=rst
    fi
    echo "$start $at $kind" >>"$1"
}

# probes_start ФАЙЛ — новое соединение каждые EXP4_STEP_MS, пока не probes_stop или не кончился сам скрипт.
probes_start() {
    PROBE_FILE=$1
    (
        trap - EXIT
        while [[ -d $OWNED && ! -e $1.stop ]] && kill -0 $$ 2>/dev/null; do
            attempt "$1" &
            sleep "$(printf '%d.%03d' $((EXP4_STEP_MS / 1000)) $((EXP4_STEP_MS % 1000)))"
        done
        wait
    ) &
    PROBES=$!
}
ended() { while kill -0 "$1" 2>/dev/null; do sleep 0.1; done; } # и из уборки: там это не дочерний процесс
probes_stop() {
    [[ -n $PROBES ]] || return 0
    touch "$PROBE_FILE.stop"
    ended "$PROBES"
    PROBES=''
}
saw() { grep -qE " ($1)\$" "$PROBE_FILE" 2>/dev/null; }
# window С ПО NORST — что видел клиент, одной строкой; NORST — как в window.awk.
window() { sort -n "$PROBE_FILE" | awk -v from="$1" -v to="$2" -v limit="$EXP4_GAP_MS" -v norst="$3" \
    -f "$ROOT/deploy/run/window.awk"; }

# --- машина -----------------------------------------------------------------------------------------------------------

status() { GUEST_LIMIT=10 guard "$MACHINE" Status; }
# booted — агент отвечает из новой загрузки.
booted() { status && [[ ${ANSWER[6]:-} != "$BOOT" ]]; }
shape() { vx machine get "$MACHINE" --json | jq -r '"phase \(.phase), wanted \(.wanted), waiting: \(.waiting // "нет")"'; }

# up — новая машина с портом. Клиент обязан и достучаться до неё (эпохи выпускаем), и получить тишину без выпуска:
# иначе «ни одного ответа» ничего не значит.
up() {
    local port
    agent_create "$NET" "$PLACE"
    within "$AGENT_WAIT_S" "Redis в машине" redis_answers
    within "$AGENT_WAIT_S" "агент в машине" status
    [[ -z ${ANSWER[8]:-} ]] || die "правило или очередь не встали: ${ANSWER[8]}"
    port=$(port_open "$MACHINE" 6379)
    PORT_ID=$(jq -er .id <<<"$port")
    HOST=${LAZARUS_PUBLIC_AT:-$(jq -er .address <<<"$port")} PORT_NO=$(jq -er .port <<<"$port")
    probes_start "$OWNED/open-$MACHINE"
    pump "$AGENT_WAIT_S" saw 'synack|empty|data' ||
        die "клиент не достучался за $AGENT_WAIT_S с: публичный порт пускает только LAZARUS_CLIENTS"
    probes_stop
    quiet
}
quiet() {
    probes_start "$OWNED/quiet-$((++PROBE_N))"
    sleep "$EXP4_QUIET_S"
    probes_stop
    ! saw 'synack|empty|data' || die "клиент получил ответ без Release: правило не держит, окно мерить нечем"
}

# abandon — машина не запустилась: убрать, что даст virtax; что не даст — снять с неё карты и назвать (ADR-0022).
abandon() {
    local why nets name cut=''
    vx port release "$PORT_ID" --json >/dev/null || true
    vx machine update "$MACHINE" --label "$RUN_LABEL" --label lazarus.protect=off --json >/dev/null || true
    if vx machine stop "$MACHINE" --force --json >/dev/null && vx_wait "$EXP4_STOP_S" machine wait "$MACHINE" stopped &&
        vx machine remove "$MACHINE" --json >/dev/null; then
        say "- Машина $MACHINE удалена."
    else
        why=$(tr -s '\n ' ' ' <"$VX_ERROR")
        nets=$(vx machine get "$MACHINE" --json | jq -r '.shape.devices[] | select(.kind == "net") | .name') || nets=''
        for name in $nets; do
            if vx machine unplug "$MACHINE" "$name" --json >/dev/null; then cut+=" $name"; fi
        done
        # Без метки прогона общая уборка не станет ждать от неё stopped, которого не будет.
        vx machine update "$MACHINE" --label "lazarus-stuck=${RUN_LABEL#*=}" --json >/dev/null || true
        say "- **Машина осталась:** $MACHINE, virtax не дал её удалить ($why). Сняты карты:${cut:- ни одной}. Найти её: \
метка lazarus-stuck=${RUN_LABEL#*=}."
    fi
    MACHINE=''
}

# came_up С NORST ПОДПИСЬ [СРОК_С] — ждать новую загрузку и назвать окно, оно же в WINDOW. Не дождались — машину бросаем.
came_up() {
    local from=$1 norst=$2 label=$3 limit=${4:-$AGENT_WAIT_S} to seen ok=1
    try_for "$limit" booted || ok=''
    to=$(now_ms)
    [[ -z $ok ]] || sleep "$EXP4_QUIET_S"
    probes_stop
    seen=$(window "$from" "$to" "$norst")
    WINDOW=$seen
    if [[ -z $ok ]]; then
        say "- $label: **машина не запустилась**, ждали $(((to - from) / 1000)) с: $(shape). Клиент: $seen."
        abandon
        return 1
    fi
    say "- $label: агент ответил через $(((to - from) / 1000)) с; $(shape)${ANSWER[8]:+; правило не встало: ${ANSWER[8]}}. \
Окно без правила: $seen."
}

# measured ОКНО — это замер, а не его отсутствие: в «Вывод» идёт только такое.
measured() { [[ $1 != "не измерено"* && $1 != "не кончилось"* ]]; }

# fault_node — в NODE узел воркера, на котором машина сейчас: после vx machine start он может быть другим.
fault_node() {
    local on
    on=$(vx machine get "$MACHINE" --json | jq -er '.on // "" | select(. != "")') ||
        die "у машины $MACHINE нет воркера: ронять нечего"
    NODE=$(worker_node "$on")
    [[ " $LAZARUS_FAULT_NODES " == *" $NODE "* ]] || die "машина прогона $MACHINE на воркере $on (узел $NODE), а \
в LAZARUS_FAULT_NODES только '$LAZARUS_FAULT_NODES': этот узел не роняем"
}

# --- SIGKILL virtax-vmm и холодный старт ------------------------------------------------------------------------------

# watch_kill С — что стало с машиной: STOPPED_MS или RAISED_MS от сбоя.
watch_kill() {
    local kill=$1 phase pid end
    end=$(($(now_ms) + EXP4_WATCH_S * 1000))
    STOPPED_MS='' RAISED_MS=''
    while (($(now_ms) < end)); do
        phase=$(vx machine get "$MACHINE" --json | jq -er .phase)
        if [[ $phase == stopped && -z $STOPPED_MS ]]; then
            STOPPED_MS=$(($(now_ms) - kill)) end=$(($(now_ms) + EXP4_RAISE_S * 1000))
        fi
        pid=$(vmm_at "$NODE" "$MACHINE") || pid=-
        if [[ $pid != - || ($phase == running && -n $STOPPED_MS) ]]; then
            RAISED_MS=$(($(now_ms) - kill))
            return
        fi
        sleep 1
    done
}

vmm_round() {
    local fault kill events since norst=''
    [[ -n $MACHINE ]] || up
    status || die "агент не отвечает перед отказом: $(<"$VX_ERROR")"
    BOOT=${ANSWER[6]}
    fault_node
    command vx cluster events --machine "$MACHINE" --json >"$OWNED/events" 2>/dev/null &
    EVENTS=$!
    probes_start "$OWNED/vmm-$1"
    sleep 1
    fault=$(fault_vmm "$MACHINE")
    kill=$(($(jq -er .from_us <<<"$fault") / 1000 + 500))
    watch_kill "$kill"
    events_stop
    events=$(jq -r 'select(.what == "machine-phase") | "\(.from) → \(.to)"' "$OWNED/events" | paste -sd, -)
    VMM_N=$((VMM_N + 1))
    say "- SIGKILL $1: $(shape); stopped не позже чем через ${STOPPED_MS:-—} мс; события фаз: ${events:-нет}."
    [[ ,$events != *"→ running"* ]] || RAISED_MS=${RAISED_MS:-0}
    if [[ -n $RAISED_MS ]]; then
        RAISED=$((RAISED + 1))
        say "- SIGKILL $1: **virtax поднял машину сам** (замечено через $RAISED_MS мс) — расхождение с эмуляцией (A-41)."
        UNMEASURED+=("холодный старт $1 — virtax поднял машину сам, vx machine start не звали")
        came_up "$kill" '' "Подъём самим virtax $1" || true
        return
    fi
    if [[ -z $STOPPED_MS ]]; then
        say "- SIGKILL $1: за $EXP4_WATCH_S с stopped не стала; останавливаем сами."
        vx machine stop "$MACHINE" --force --json >/dev/null
        vx_wait 120 machine wait "$MACHINE" stopped || die "машина $MACHINE не остановилась: $(<"$VX_ERROR")"
    fi
    since=$(now_ms)
    sleep "$EXP4_QUIET_S"
    ! awk -v since="$since" '$1 >= since && $3 == "rst" { found = 1 } END { exit !found }' "$PROBE_FILE" || norst=$FOREIGN
    since=$(now_ms)
    vx machine start "$MACHINE" --json >/dev/null || die "vx machine start: $(<"$VX_ERROR")"
    if ! came_up "$since" "$norst" "Холодный старт $1"; then
        UNMEASURED+=("холодный старт $1 — машина не запустилась")
    elif measured "$WINDOW"; then
        WINDOWS+=("$1: $WINDOW")
    else
        UNMEASURED+=("холодный старт $1 — $WINDOW")
    fi
}

# --- перезагрузка воркера ---------------------------------------------------------------------------------------------

# epochs — эпоха за эпохой, в фоне: Seal, Capture, Release. В $OWNED/epochs — «мс начал|готова точка».
epochs() {
    local last=''
    VX_ERROR=$OWNED/err-epochs
    while [[ -d $OWNED && ! -e $OWNED/epochs.stop ]] && kill -0 $$ 2>/dev/null; do
        seal || { sleep 1; continue; }
        capture_start "$MACHINE"
        [[ -n $CAPTURE_ID ]] || { sleep 1; continue; }
        echo "$(now_ms) начал $CAPTURE_ID" >>"$OWNED/epochs"
        capture_wait "$CAPTURE_ID" "$EXP4_READY_TIMEOUT" "$(now_ms)"
        [[ $CAPTURE_STATE == ready ]] || continue
        echo "$(now_ms) готова $CAPTURE_ID" >>"$OWNED/epochs"
        guard "$MACHINE" Release "$GUARD_TERM" "$GUARD_EPOCH" "$GUARD_RUN" || true
        [[ -z $last ]] || point_drop "$last" || true
        last=$CAPTURE_ID
    done
}
epochs_stop() {
    [[ -n $EPOCHS ]] || return 0
    touch "$OWNED/epochs.stop"
    kill "$EPOCHS" 2>/dev/null || true
    ended "$EPOCHS"
    EPOCHS=''
}

capturing() { [[ $(tail -n 1 "$OWNED/epochs") == *начал* ]]; }

reboot_round() { # ВИД НОМЕР
    local fault at up_at back note up=да norst=''
    # На одном сервере публичный адрес у него самого: пока не встал ingress, RST шлёт ядро сервера, а не машина.
    [[ $LAZARUS_LAYOUT == cluster ]] || norst=$FOREIGN
    [[ -n $MACHINE ]] || up
    status || die "агент не отвечает перед отказом: $(<"$VX_ERROR")"
    BOOT=${ANSWER[6]} GUARD_EPOCH=${ANSWER[2]:-0}
    fault_node
    if [[ $1 == простой ]]; then
        seal || die "Seal: $(<"$VX_ERROR")"
        capture "$MACHINE" "$EXP4_READY_TIMEOUT"
        [[ $CAPTURE_STATE == ready ]] || die "Capture кончился как $CAPTURE_STATE. $CAPTURE_ERROR"
        guard "$MACHINE" Release "$GUARD_TERM" "$GUARD_EPOCH" "$GUARD_RUN" || die "Release: $(<"$VX_ERROR")"
    else
        rm -f "$OWNED/epochs.stop"
        : >"$OWNED/epochs"
        epochs </dev/null >/dev/null 2>&1 &
        EPOCHS=$!
        within "$EXP4_READY_TIMEOUT" "первая точка под эпохами" grep -q готова "$OWNED/epochs"
        try_for "$EXP4_READY_TIMEOUT" capturing || true # не начался — так и скажет строка результата
    fi
    probes_start "$OWNED/reboot-$1-$2"
    SUSPECT=1
    fault=$(fault_reboot "$NODE")
    epochs_stop # вернувшейся машине выпускать нечего: ответ клиенту с этого мига — окно
    at=$(($(jq -er .from_us <<<"$fault") / 1000 + 500)) up_at=$(($(jq -er .to_us <<<"$fault") / 1000))
    note="все точки готовы"
    if [[ $1 == эпохи ]]; then
        note=$(awk -v at="$at" '$1 <= at { if ($2 == "начал") id = $3; else ready[$3] = 1 } END {
            print (id != "" && !ready[id]) ? "шёл Capture" : "Capture не шёл: это не замер под эпохами" }' "$OWNED/epochs")
    fi
    back=$(node_back "$NODE" "$FAULT_BACK_S")
    say "- Перезагрузка $1 $2 ($note): $back."
    came_up "$up_at" "$norst" "Перезагрузка $1 $2" "$EXP4_BACK_S" || up=нет
    if [[ $1 == эпохи && $note != "шёл Capture" ]]; then
        UNMEASURED+=("перезагрузка эпохи $2 — Capture не шёл, машина запустилась: $up")
    else
        BACK[$1]+="$up "
    fi
    SUSPECT=''
}

# --- вывод и уборка ---------------------------------------------------------------------------------------------------

events_stop() {
    [[ -n $EVENTS ]] || return 0
    kill "$EVENTS" 2>/dev/null || true
    ended "$EVENTS"
    EVENTS=''
}
exp4_cleanup() {
    [[ -n ${OWNED:-} ]] || return 0
    probes_stop
    epochs_stop
    events_stop
    [[ -z $SUSPECT || -z $MACHINE ]] || abandon
}
verdict() {
    local kind n
    say ""
    say "## Вывод"
    say ""
    ((VMM_N >= PLAN)) || say "- **Не доказано:** повторов SIGKILL $VMM_N из $PLAN."
    if ((RAISED)); then
        say "- SIGKILL virtax-vmm: **virtax поднял машину сам** $RAISED раз из $VMM_N — расхождение с эмуляцией (A-41)."
    else
        say "- SIGKILL virtax-vmm: virtax сам машину не поднял ни разу из $VMM_N."
    fi
    ((${#WINDOWS[@]} >= PLAN)) ||
        say "- **Не доказано:** холодных стартов с измеренным окном ${#WINDOWS[@]} из $PLAN."
    for n in "${WINDOWS[@]}"; do say "- Окно после холодного старта $n."; done
    for kind in простой эпохи; do
        say "- Перезагрузка воркера, $kind: запустилась машина — ${BACK[$kind]:-не мерили}"
    done
    for n in "${UNMEASURED[@]}"; do say "- Не в счёт: $n."; done
    [[ $LAZARUS_LAYOUT == cluster ]] ||
        say "- Здесь вместе с воркером перезагружался и пул, файл того же сервера: о кластере эти перезагрузки не говорят. \
Диск после них может не читаться: вернувшийся воркер virtax отдаёт испорченные локальные копии слоёв (ADR-0024, в \
эмуляции). Догадка: здесь вдобавок теряет питание и файл пула."
}

MACHINE='' PORT_ID='' PROBES='' EPOCHS='' EVENTS='' SUSPECT='' PROBE_N=0 VMM_N=0 RAISED=0 WINDOWS=() UNMEASURED=()
declare -A BACK=()
result_start exp-4
result_cleanup verdict
result_cleanup exp4_cleanup # раньше machine_init: фон гасим и брошенную машину убираем до общей уборки
machine_init
PLACE=$(place)
# Чей ещё может быть RST, когда машины нет: подставляется в строку «не отличить от RST…».
FOREIGN=" самого сервера"
[[ $LAZARUS_LAYOUT != cluster ]] || FOREIGN=", приходящих и без неё"
say "Параметры: SIGKILL и холодных стартов $EXP4_RUNS, перезагрузок каждого вида $EXP4_REBOOT_RUNS; память \
$AGENT_MEMORY; образ $REDIS_IMAGE."
say "Как мерили: клиент с машины оператора каждые $EXP4_STEP_MS мс открывает новое соединение через публичный порт и шлёт \
GET; тишина — $EXP4_PROBE_S с без ответа. Окно — от первого ответа до последнего. Кто прислал RST, машина или ingress, \
клиент не видит. Моменты — по часам оператора, вместе с дорогой до кластера."
pool_has $((8 + 3 * EXP4_REBOOT_RUNS)) "$PLACE" # точки перезагрузок живут до уборки: до трёх на пару
NET=$(net_create)
for ((n = 1; n <= EXP4_RUNS; n++)); do vmm_round "$n"; done
for kind in простой эпохи; do
    for ((n = 1; n <= EXP4_REBOOT_RUNS; n++)); do reboot_round "$kind" "$n"; done
done
echo "результат: $RESULT"

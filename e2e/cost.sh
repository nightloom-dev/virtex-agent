# shellcheck shell=bash
# Общее для ac-13.sh и ac-14.sh: нагрузка с выборками раз в несколько секунд и отчёт lazarus-bench по папке прогона. Что
# в папке — docs/modules/bench.md.
# shellcheck source=e2e/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
: "${COST_SAMPLE_S:=10}"
: "${COST_SPARE:=320}" # эпох: осталось в пуле меньше — нагрузку кончаем, полный пул остановил бы и чужие машины

# ctrl_number ИМЯ ЧИСЛО — с какой настройкой поставлен контроллер: спрашиваем узел, а не свой .env. Только эта строка,
# рядом в файле токены. Её нет — контроллер берёт ЧИСЛО.
ctrl_number() {
    local value
    value=$(ssh_node control "sudo -n sed -n 's/^$1=//p' /etc/lazarus/ctrl.env")
    [[ ${value:=$2} =~ ^[0-9]+$ ]] || die "control: в ctrl.env не число: $1='$value'"
    echo "$value"
}
# Окно коалесцинга (ADR-0004) и раз в сколько эпох плановый переезд, 0 — выключен (ADR-0023).
window_ms() { ctrl_number LAZARUS_WINDOW_MS 20; }
relocate_epochs() { ctrl_number LAZARUS_RELOCATE_EPOCHS 0; }

# cost_start true|false — описать прогон в $RUN: под защитой он или без неё. Отказов в нём нет.
cost_start() {
    local window=null meta
    GUARDED=$1
    [[ $GUARDED == false ]] || window=$(window_ms)
    run_meta "$RUN" "$GUARDED"
    meta=$(jq --argjson window "$window" --argjson memory "$(mib "$AGENT_MEMORY")" \
        '. + {window_ms: $window, memory_mib: $memory}' "$RUN/meta.json")
    echo "$meta" >"$RUN/meta.json"
    : >"$RUN/faults.jsonl"
}

# cost_load СЕКУНД ФЛАГИ… — держать столько нагрузку redis, считая от первой записи: под защитой клиенты подключаются по
# эпохам, и это не нагрузка. Кончает раньше, если она умерла или в пуле мало места:
# причина остаётся в файле результата, а отчёт — по тому, что успели.
cost_load() {
    local left=$((($1 + COST_SAMPLE_S - 1) / COST_SAMPLE_S))
    [[ $GUARDED == false ]] || clock_follow "$RUN/clock.jsonl"
    load_start redis --to "$TARGET" "${@:2}"
    loads_written
    sample || true
    while ((left > 0)); do
        sleep "$COST_SAMPLE_S"
        left=$((left - 1))
        (load_alive) || break
        if sample; then (pool_has "$COST_SPARE" "$PLACE") || break; fi
    done
    load_stop
    within "$E2E_WAIT_S" "выборка после нагрузки" sample # без последних событий журнал в папке был бы неполным
    [[ $GUARDED == false ]] || clock_stop
}

# sample — строка samples.jsonl. Не ответил контроллер или кластер — строки нет, а события доберёт следующая.
sample() {
    local at status=null used sent=null
    at=$(now_us)
    if [[ $GUARDED == true ]]; then
        events_more || return
        status=$(timeout 30 lazarus status --json "$MACHINE" 2>/dev/null) || return
    fi
    used=$(vx cluster pool --json 2>/dev/null | jq -e '[.volumes[].used] | add') || return
    [[ -z ${LAZARUS_NVME_PATH:-} ]] || sent=$(pool_sent) || sent=null
    jq -nc --argjson at "$at" --argjson status "$status" --argjson used "$used" --argjson sent "$sent" \
        '{at_us: $at, status: $status, pool_used: $used, pool_sent: $sent}' >>"$RUN/samples.jsonl"
}

# events_more — события контроллера, которых ещё нет в папке. Все за долгий прогон в его памяти не поместятся.
events_more() {
    local -a from=()
    if [[ -s $RUN/events.jsonl ]]; then
        mapfile -t from < <(tail -n 1 "$RUN/events.jsonl" | jq -r '"--after", .at, "--run", .run')
    fi
    timeout 30 lazarus events "${from[@]}" >"$OWNED/events" 2>/dev/null || return
    cat "$OWNED/events" >>"$RUN/events.jsonl"
}

# pool_sent — сколько байт воркер машины отправил в пул по соединениям, которые у него сейчас есть.
pool_sent() {
    ssh_node "$NODE" "ss -tinH dst $LAZARUS_NVME_PATH" 2>/dev/null | grep -o 'bytes_acked:[0-9]*' |
        awk -F: '{ sum += $2 } END { printf "%.0f\n", sum }'
}

# cost_report soak|curve ПАПКА… — отчёт в файл результата, рядом с ним те же числа в JSON и график. Вердикт — judge_report.
cost_report() {
    local code=0 kind out=$OWNED/report
    lazarus-bench "$1" "${@:2}" --out "$out" 2>"$out.err" || code=$?
    ((code < 2)) || die "отчёта нет: $(<"$out.err")"
    cat "$out.md" >>"$RESULT"
    for kind in json svg; do cp "$out.$kind" "${RESULT%.md}.$kind"; done
    printf '\n![chart](%s.svg)\n' "$(basename "$RESULT" .md)" >>"$RESULT"
}

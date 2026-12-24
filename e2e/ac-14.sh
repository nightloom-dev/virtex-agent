#!/usr/bin/env bash
# AC-14: цена защиты — одна и та же нагрузка на машину без агента и на защищённую при разных окнах коалесцинга.
# shellcheck source=e2e/cost.sh
. "$(dirname "$0")/cost.sh"
: "${AC14_WINDOWS:=20 50 100 250}" # мс
: "${AC14_SECONDS:=30}"
: "${AC14_CLIENTS:=32}"

# window_set МС — контроллер с этим окном, как после just ctrl. Настройку оператора вернёт уборка.
window_set() {
    MOVED=1
    LAZARUS_WINDOW_MS=$1 "$ROOT/deploy/ctrl-unit.sh"
    within "$E2E_WAIT_S" "контроллер и оба воркера" workers_linked
    [[ $(window_ms) == "$1" ]] || die "контроллер не взял окно $1 мс"
}
window_back() { [[ -z ${MOVED:-} ]] || "$ROOT/deploy/ctrl-unit.sh"; }
workers_linked() { lazarus status --json | jq -e '[.workers[] | select(.alive and .linked)] | length > 1' >/dev/null; }

# point ИМЯ true|false — точка кривой, под защитой или без неё. У каждой своя папка и свежая машина: пул и счёт слоёв
# у всех начинаются одинаково.
point() {
    local -a agent=("${AGENT_SERVICE[@]}")
    [[ $2 == true ]] || agent=()
    local -a AGENT_SERVICE=("${agent[@]}")
    RUN=$ALL/$1
    mkdir "$RUN"
    pool_has "$COST_SPARE" "$PLACE" 60
    machine_up
    cost_start "$2"
    [[ $2 == false ]] || protect
    cost_load "$AC14_SECONDS" --clients "$AC14_CLIENTS"
    load_whole || die "$1: соединения обрывались, точка не годится"
    [[ $2 == false || $(unit .term) == 1 ]] || die "$1: посреди точки был failover"
    machine_gone
}

# machine_gone — убрать машину вместе с диском: место в пуле отдаёт только он (A-37).
machine_gone() {
    local disk
    disk=$(vx machine get "$MACHINE" --json | jq -er '.shape.devices[] | select(.name == "boot") | .disk')
    kill "$LOGS" 2>/dev/null || true
    machine_drop "$MACHINE" || die "машина $MACHINE не убрана: $(<"$VX_ERROR")"
    vx disk remove "$disk" --json >/dev/null
}

need LAZARUS_NVME_PATH LAZARUS_CTRL_BIN LAZARUS_CONTROL_AT
e2e_start ac-14
ALL=$RUN
result_cleanup window_back # после уборки машин
point bare false
for window in $AC14_WINDOWS; do
    window_set "$window"
    point "$window" true
done
cost_report curve "$ALL"/*/
judge_report AC-14 "${RESULT%.md}.json"

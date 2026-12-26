#!/usr/bin/env bash
# just bench [--failures N] [--per-machine K] — серия отказов под Lazarus и контрольный прогон без него (SPEC §7, AC-7,
# AC-8, AC-10). Отказы вызывает этот скрипт, судит lazarus-bench report. Порядок, срок и место в пуле — README.md рядом.
# shellcheck disable=SC2317 # функции отсюда зовут по имени
: "${AGENT_MEMORY:=1G}" # рядом с Redis в машине Postgres и sshd
# shellcheck source=deploy/run/unit.sh
. "$(dirname "$0")/unit.sh"
: "${BENCH_SPARE:=640}" # эпох по 64 МиБ должно быть свободно в пуле перед каждой машиной (A-37)
: "${BENCH_WARM_S:=10}" # столько нагрузка пишет до отказа в контрольном прогоне
KINDS=(reboot vmm cut)
FULL_LOSS_COUNTS=1

FAILURES=50 PER_MACHINE=5
while (($#)); do
    [[ $1 =~ ^--(failures|per-machine)$ && ${2:-} =~ ^[1-9][0-9]*$ ]] ||
        die "запуск: just bench [--failures N] [--per-machine K], а не '$*'"
    if [[ $1 == --failures ]]; then FAILURES=$2; else PER_MACHINE=$2; fi
    shift 2
done

# --- нагрузка и отказ -------------------------------------------------------------------------------------------------

# loads_up [ФЛАГИ…] — Redis, Postgres и SSH с keepalive и без него.
loads_up() {
    load_start redis --to "$TARGET" --clients 4 --no-keepalive 2 --pause-ms 250 "$@"
    load_start pg --to "$PG_AT" --user postgres --database postgres --clients 4 --no-keepalive 1 --pause-ms 250 "$@"
    load_start ssh --to "$SHELL_AT" --user root --key "$KEY" "$@"
}
# loads_whole — все нагрузки идут и ни одно их соединение не оборвано.
loads_whole() {
    local pid
    for pid in "${!LOAD[@]}"; do
        kill -0 "$pid" 2>/dev/null || return
        ! grep -qs '"op":"closed"' "$RUN/history-${LOAD[$pid]}.jsonl" || return
    done
}
loads_again() {
    load_stop
    loads_up
}

# machine_start — машина из lazarus-demo со всеми тремя портами; dead_after берёт из meta.json прогона.
machine_start() {
    CUT_S=$(($(jq -er .dead_after_s "$RUN/meta.json") + 60))
    demo_up
    PG_AT=$(public 5432)
}

# strike ВИД — отказ машины под защитой и возвращение под неё, а для узла — и его самого. После vmm и быстрой
# перезагрузки соединения рвутся законно (A-25): ставит AGAIN, и нагрузку запускают заново.
strike() {
    local on node
    on=$(unit .worker)
    node=$(worker_node "$on")
    AGAIN=''
    case $1 in
        vmm)
            failover fault_vmm "$(unit .machine)"
            AGAIN=1
            ;;
        cut)
            failover fault_cut "$node" "$CUT_S"
            node_back "$node" $((CUT_S + E2E_WAIT_S))
            ;;
        reboot)
            health_follow "$on"
            failover fault_reboot "$node"
            health_sample "$on" >>"$RUN/health"
            node_back "$node" "$E2E_WAIT_S"
            kill "$HEALTH"
            [[ -s $RUN/health ]] || die "неизвестно, счёл ли кластер воркер мёртвым"
            # Вернулся раньше dead_after: кластер сам запустил машину с диска, и это другой вид отказа.
            if ! grep -qx dead "$RUN/health"; then
                sed -i '$ s/"kind": *"reboot"/"kind":"reboot-fast"/' "$RUN/faults.jsonl"
                AGAIN=1
            fi
            ;;
    esac
}

# --- раунды -----------------------------------------------------------------------------------------------------------

# series_round ОТКАЗОВ БЫЛО — одна машина под защитой от начала до конца; БЫЛО — отказы прежних раундов: виды по кругу.
series_round() {
    local i
    pool_has "$BENCH_SPARE" "$PLACE" 60
    run_meta "$RUN" true
    machine_start
    protect
    clock_follow "$RUN/clock.jsonl"
    loads_up
    for ((i = 0; i < $1; i++)); do
        loads_whole || loads_again
        strike "${KINDS[($2 + i) % ${#KINDS[@]}]}"
        [[ -z $LOST ]] || break # машины больше нет: остальные отказы — следующей
        [[ -z $AGAIN ]] || ((i + 1 == $1)) || loads_again
    done
    if [[ -z $LOST ]]; then
        identity
    else
        say "раунд ${RUN##*/}: машина потеряна в полном окне (SPEC §4.4): $(unit .alarm)"
        echo "$i" >"$RUN/lost" # столько отказов раунда кончились failover
    fi
    load_stop
    journal
}

# После kill -9 VMM машину без агента поднимаем сами, после перезагрузки узла её поднимает virtax.
revived() {
    [[ $1 != vmm ]] || vx machine start "$MACHINE" --json >/dev/null 2>&1 || true
    redis_answers
}
# Свежему порту ingress первое время отвечает RST, а Postgres пробует подключиться один раз (agent.sh, client).
# shellcheck disable=SC2016 # $0 и $1 подставляет вложенная оболочка
answers() { timeout 5 bash -c ': <>"/dev/tcp/$0/$1"' "${1%:*}" "${1##*:}" 2>/dev/null; }
# control_round — та же машина без агента и защиты, по отказу каждого вида, на каждый — своя нагрузка.
control_round() {
    local kind node at
    AGENT_SERVICE=()
    pool_has "$BENCH_SPARE" "$PLACE" 60
    run_meta "$RUN" false
    machine_start
    node=$(worker_node "$PLACE")
    for at in "$TARGET" "$PG_AT" "$SHELL_AT"; do
        within "$E2E_WAIT_S" "порт машины снаружи" answers "$at"
    done
    for kind in "${KINDS[@]}"; do
        # Сверка начинается, когда оборвались все соединения, — возможно, задолго до возвращения узла.
        loads_up --verify-s $((CUT_S + E2E_WAIT_S))
        loads_written
        sleep "$BENCH_WARM_S"
        case $kind in
            reboot) fault_reboot "$node" >>"$RUN/faults.jsonl" ;;
            vmm) fault_vmm "$MACHINE" >>"$RUN/faults.jsonl" ;;
            cut) fault_cut "$node" "$CUT_S" >>"$RUN/faults.jsonl" ;;
        esac
        [[ $kind == vmm ]] || node_back "$node" $((CUT_S + E2E_WAIT_S))
        within "$E2E_WAIT_S" "машина после отказа $kind" revived "$kind"
        within "$E2E_WAIT_S" "sshd в машине" listens 22
        load_stop
    done
}

# Всё, что завёл раунд, убирается вместе с ним: место в пуле возвращает только удаление дисков (A-37).
round_end() {
    local code=$? rc
    trap '' INT TERM HUP
    set +e
    ((code == 0)) || say "раунд ${RUN##*/} прерван, код $code${WHY:+ — $WHY}"
    [[ -z ${CLOCK:-} ]] || clock_stop
    [[ -z ${HEALTH:-} ]] || kill "$HEALTH" 2>/dev/null
    unit_cleanup >>"$RESULT" 2>&1
    (
        set -e
        faults_cleanup
    ) >>"$RESULT" 2>&1
    rc=$?
    machine_sweep >>"$RESULT" 2>&1
    [[ -z $LEFT ]] || say "раунд ${RUN##*/}: не убрано:$LEFT"
    ((code || (rc == 0 && ${#LEFT} == 0))) || code=1
    exit "$code"
}

# in_round ПАПКА КОМАНДА… — раунд в подоболочке: его провал не кончает серию. Код — в ROUND_CODE, законченный раунд
# помечен файлом done. Звать не в условии: там set -e внутри не действует. В фоне — чтобы скрипт принял сигнал, не
# дожидаясь конца раунда; сам раунд получит TERM, когда кончится его текущая команда (так и vx machine create --wait).
in_round() {
    RUN=$ALL/$1
    mkdir "$RUN"
    (
        trap round_end EXIT
        trap 'exit 143' TERM
        "${@:2}"
        touch "$RUN/done"
    ) &
    ROUND=$!
    ROUND_CODE=0
    wait "$ROUND" || ROUND_CODE=$?
    ROUND=''
}

# --- отчёт ------------------------------------------------------------------------------------------------------------

# report_of БАЗА ПАПКА… — отчёт lazarus-bench; код 1 — в главной строке есть нарушения, больше — отчёта нет.
report_of() {
    local code=0 kind
    lazarus-bench report "${@:2}" --out "$1" || code=$?
    for kind in json md; do [[ ! -s $1.$kind ]] || scrub "$1.$kind"; done
    return "$code"
}

# bench_report — рядом с этим файлом результата: <время>-bench.json и …-bench-control.{json,md}. Код 1 — прогон не годится.
bench_report() {
    local code=0 rc=0 lost=0 done_file control=${RESULT%.md}-control
    local -a rounds=()
    touch "$OWNED/reported"
    for done_file in "$ALL"/series-*/done; do
        [[ ! -e $done_file ]] || rounds+=("${done_file%/done}")
        [[ ! -e $done_file || ! -e ${done_file%/done}/lost ]] || lost=$((lost + 1))
    done
    say "машин потеряно в полном окне: $lost"
    say ""
    if ((${#rounds[@]} == 0)); then
        say "законченных раундов нет, отчёта нет"
        return 1
    fi
    report_of "$OWNED/report" "${rounds[@]}" || rc=$?
    ((rc < 2)) || { say "отчёта серии нет: lazarus-bench, код $rc" && return 1; }
    ((rc == 0)) || code=1
    cp "$OWNED/report.json" "${RESULT%.md}.json" || return
    cat "$OWNED/report.md" >>"$RESULT" || return
    [[ -e $ALL/control/done ]] || { say "контрольного прогона нет" && return 1; }
    rc=0
    report_of "$control" "$ALL/control" || rc=$?
    ((rc < 2)) || { say "отчёта контрольного прогона нет: lazarus-bench, код $rc" && return 1; }
    if ! jq -e '.losses.outside > 0' "$control.json" >/dev/null; then
        say "ПРОВАЛ: контроль без Lazarus ничего не потерял — верификатор ничего не доказал"
        code=1
    fi
    return "$code"
}

# Прерванный прогон: сперва кончить раунд (он убирает за собой), потом отчёт по законченным.
bench_stop() {
    if [[ -n ${ROUND:-} ]]; then
        kill -TERM "$ROUND" 2>/dev/null || true
        while kill -0 "$ROUND" 2>/dev/null; do sleep 1; done
    fi
    [[ -z ${ALL:-} || -e $OWNED/reported ]] || bench_report || true
}

# --- прогон -----------------------------------------------------------------------------------------------------------

result_cleanup bench_stop # раньше уборки узлов и машин из faults.sh и machine.sh
# shellcheck source=deploy/run/faults.sh
. "$ROOT/deploy/run/faults.sh"
need LAZARUS_CTRL LAZARUS_TOKEN LAZARUS_PUBLIC_ADDRESS LAZARUS_DEMO_IMAGE
need_cmd lazarus lazarus-bench jq ssh-keygen openssl pkill
[[ $LAZARUS_LAYOUT == cluster ]] || die "нужен кластер: на одном сервере машину поднимать негде"
list=$(workers)
for node in $list; do fault_allowed "$node"; done # машина переезжает с воркера на воркер
lazarus status --json >/dev/null || die "контроллер не отвечает: just ctrl"

result_start bench
machine_init
PLACE=$(place)
pool_has "$BENCH_SPARE" "$PLACE"
ALL=$SECRETS/runs/${RUN_LABEL#*=}
mkdir -p "$ALL"
say "сырые файлы: .lazarus-state/runs/${ALL##*/}"
say "отказов: $FAILURES, на машину: $PER_MACHINE"
say ""

finished=0 round=0 in_a_row=0 code=0
while ((finished < FAILURES && in_a_row < 3)); do
    round=$((round + 1))
    count=$((FAILURES - finished < PER_MACHINE ? FAILURES - finished : PER_MACHINE))
    in_round "$(printf 'series-%03d' "$round")" series_round "$count" "$finished"
    ((ROUND_CODE == 0)) || code=1
    if [[ -e $RUN/done ]]; then
        # Потерянная машина: в счёт идут только отказы с failover, остальные добирают следующие.
        [[ ! -e $RUN/lost ]] || count=$(<"$RUN/lost")
        finished=$((finished + count))
        # Теряющая каждую машину на первом же отказе серия иначе не кончилась бы.
        if ((count)); then in_a_row=0; else in_a_row=$((in_a_row + 1)); fi
    else
        in_a_row=$((in_a_row + 1))
        say "раунд ${RUN##*/} провален и в отчёт не входит, его папка остаётся"
    fi
done
if ((in_a_row >= 3)); then
    say "три раунда подряд провалены или потеряли машину до первого failover — стоп"
    code=1
else
    in_round control control_round
    ((ROUND_CODE == 0)) || code=1
fi
say ""
bench_report || code=1
exit "$code"

# shellcheck shell=bash
# shellcheck disable=SC2034 # AHEAD читают ac-*.sh
# Общее для e2e/ac-*.sh: пакеты машины на воркере, паузы контроллера и вердикт. Всё, что ведёт защищённую машину, —
# deploy/run/unit.sh. Порядок — e2e/README.md.
: "${AGENT_MEMORY:=512M}"
# shellcheck source=deploy/run/unit.sh
. "$(dirname "${BASH_SOURCE[0]}")/../deploy/run/unit.sh"
: "${E2E_SETTLE_S:=2}" # столько даём уже начатому Release, прежде чем трогать агента
CLOCK_PORT=7699

# e2e_start ИМЯ — проверки, файл результата, папка сырых файлов $RUN (в git не попадает).
e2e_start() {
    need LAZARUS_CTRL LAZARUS_TOKEN LAZARUS_PUBLIC_ADDRESS
    need_cmd lazarus lazarus-bench python3 jq
    lazarus status --json >/dev/null || die "контроллер не отвечает: just ctrl"
    result_start "$1"
    result_cleanup e2e_cleanup # раньше уборки машин
    machine_init
    PLACE=$(place)
    RUN=$SECRETS/runs/${RUN_LABEL#*=}
    mkdir -p "$RUN"
    printf 'сырые файлы: .lazarus-state/runs/%s\n\n' "${RUN##*/}" >>"$RESULT"
}

# --- контроллер -------------------------------------------------------------------------------------------------------

# Часы контроллера, когда он стоит на паузе и сам не ответит.
ctrl_clock() { ssh_node control 'date +%s%6N'; }

# Контроллер на паузе и снова в работе; прерванный прогон снимет паузу при уборке.
ctrl_pause() { PAUSED=1 && ssh_node control 'sudo -n systemctl kill --signal=STOP lazarus-ctrl'; }
ctrl_resume() { ssh_node control 'sudo -n systemctl kill --signal=CONT lazarus-ctrl' && PAUSED=''; }

# --- пакеты на воркере ------------------------------------------------------------------------------------------------

# need_tcpdump УЗЕЛ — звать до machine_up: иначе прогон сорвётся, когда машина уже заведена.
need_tcpdump() { ssh_node "$1" 'command -v tcpdump >/dev/null' || die "$1: нет tcpdump"; }

# wire_start — tcpdump на воркере машины, до protect и до клиентов. AHEAD — на сколько мкс часы воркера впереди часов
# контроллера.
wire_start() {
    clock_ahead
    sniff "$NODE" "$(python3 "$ROOT/e2e/verdict.py" filter "$ADDRESS" "$DOOR")"
}
# ingress_start УЗЕЛ — tcpdump на control (ingress там же): всё, что приходит туннелем virtax с этого воркера. Часы —
# те же, что у контроллера.
ingress_start() {
    local at=LAZARUS_${1^^}_AT
    need "$at"
    # Чья машина, видно только внутри туннеля: печатаем и сами байты, а берём больше — впереди чужие заголовки.
    sniff control "$(python3 "$ROOT/e2e/verdict.py" tunnel "${!at}")" -x -s 256
}
# sniff УЗЕЛ ФИЛЬТР [ФЛАГИ…] — $RUN/packets до wire_stop. Вывод идёт через ssh, а не в файл узла: под AppArmor tcpdump
# пишет не везде.
sniff() {
    local flags="--immediate-mode -s 128 -B 32768 -n -tt ${*:3} -i any" # без -s 128 теряет пакеты сам tcpdump
    WIRE=/tmp/${RUN_LABEL#*=}.pid WIRE_NODE=$1
    ssh_node "$1" "sudo -n sh -c 'echo \$\$ >$WIRE; exec tcpdump $flags \"$2\"'" \
        >"$RUN/packets" 2>"$RUN/tcpdump.log" &
    WIRE_SSH=$!
    within "$E2E_WAIT_S" "tcpdump на $1" grep -q 'listening on' "$RUN/tcpdump.log"
    sleep 1
    wire_signal USR1 # промежуточный итог отделяет пакеты, посчитанные до установки фильтра
}
wire_signal() { ssh_node "$WIRE_NODE" "sudo -n kill -$1 \$(cat $WIRE)"; }
wire_stop() {
    wire_signal INT
    wait "$WIRE_SSH" || die "tcpdump: $(<"$RUN/tcpdump.log")"
    ssh_node "$WIRE_NODE" "sudo -n rm -f $WIRE"
    WIRE=''
}

clock_ahead() {
    local at
    AHEAD=0
    [[ $NODE != control ]] || return 0
    at=LAZARUS_${NODE^^}_AT
    need "$at"
    ssh_node "$NODE" "timeout 60 python3 - serve $CLOCK_PORT" <"$ROOT/e2e/clock.py" >/dev/null 2>&1 &
    AHEAD=$(ssh_node control "python3 - ask ${!at} $CLOCK_PORT" <"$ROOT/e2e/clock.py") || die "часы $NODE не измерены"
}

# --- вывод ------------------------------------------------------------------------------------------------------------

# verdict СЦЕНАРИЙ АРГУМЕНТЫ… — числа и нарушения в файл результата и на экран; код выхода — от вердикта.
verdict() {
    local out code=0
    out=$(python3 "$ROOT/e2e/verdict.py" "$@" --unit "$MACHINE") || code=$?
    printf '%s\n' "$out" | tee -a "$RESULT"
    return "$code"
}

# losses — отчёт lazarus-bench по папке прогона; код выхода не 0 — вне окон есть потери или их было бы не видно.
losses() {
    local gaps code=0
    lazarus-bench report "$RUN" --out "$RUN/report" || code=$?
    [[ ! -s $RUN/report.md ]] || cat "$RUN/report.md" >>"$RESULT"
    # Код отчёта — о потерях, которые видно. Непрочитанное могло и пропасть, а неподключённый клиент ничего не проверил.
    gaps=$(jq -r '(.losses.unread | select(. != 0) | "не прочитано ключей: \(.) — потери в них не видны"),
        ([.connections[].never_connected] | add // 0 | select(. != 0) | "не подключилось клиентов: \(.)")
        | "НАРУШЕНИЕ: " + .' "$RUN/report.json") || code=1
    [[ -z $gaps ]] || { printf '%s\n' "$gaps" | tee -a "$RESULT" && code=1; }
    return "$code"
}

# judge_report AC-<n> ОТЧЁТ [АРГУМЕНТЫ series.py…] — вердикт по отчёту lazarus-bench на экран и в .md рядом с ним; код — от
# вердикта.
judge_report() {
    local what=$1 report=$2 out code=0
    [[ -n $report ]] || die "в results/ нет отчёта серии: сначала just bench"
    out=$(python3 "$ROOT/e2e/series.py" "$what" "$report" "${@:3}") || code=$?
    printf '\n## %s\n\n%s\n' "$what" "${out//$'\n'/$'\n\n'}" | tee -a "${report%.json}.md"
    return "$code"
}

# series_last — отчёт последней серии `just bench`, пусто — её ещё не было. Имена в results/ начинаются со времени;
# контрольный прогон лежит рядом: …-bench-control.json.
series_last() {
    local all=("$ROOT"/results/*-bench.json)
    [[ ! -e ${all[-1]} ]] || echo "${all[-1]}"
}

e2e_cleanup() {
    [[ -z ${PAUSED:-} ]] || ctrl_resume
    unit_cleanup
    [[ -z ${FOLLOW:-} ]] || kill "$FOLLOW" 2>/dev/null || true
    [[ -z ${WIRE:-} ]] || ssh_node "$WIRE_NODE" "sudo -n sh -c 'kill -INT \$(cat $WIRE); rm -f $WIRE'" || true
}

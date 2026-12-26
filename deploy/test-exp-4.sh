#!/usr/bin/env bash
# Прогон deploy/run/exp-4.sh. Настоящие: клиент, TCP и iptables ядра этой машины в своём сетевом namespace, Redis.
# Подставные: vx и ssh. «Машина» — Redis: снаружи это 127.0.0.2, и правило агента, как и выключенная машина, — DROP на
# этот адрес, а изнутри — 127.0.0.1. Ядро без Redis отвечает RST. Это не virtax, не агент и не гостевое ядро.
# shellcheck source=deploy/test-stand.sh
. "$(dirname "$0")/test-stand.sh"
need_cmd ip iptables-legacy redis-server redis-cli awk
((EUID == 0)) || die "сетевые namespace делает только root"

# window.awk на известных данных: «начало ответ что».
window() { # ОЖИДАНИЕ NORST СТРОКИ…
    local want=$1 norst=$2 got
    shift 2
    got=$(printf '%s\n' "$@" | sort -n | awk -v from=1000 -v to=1600 -v limit=300 -v norst="$norst" -f "$ROOT/deploy/run/window.awk")
    [[ $got == "$want" ]] || die "window.awk: '$got' вместо '$want'"
}
dense=("900 901 rst" "1100 1101 silent" "1300 1302 silent")
after=("1500 3500 silent" "1600 3600 silent")
window "250 мс; RST: 1, пустая база: 2" 0 "1050 1100 rst" "1200 1201 empty" "1340 1350 empty" "${after[@]}"
window "149 мс; пустая база: 2" 1 "1050 1100 rst" "1200 1201 empty" "1340 1350 empty" "${after[@]}"
window "окна не видно: ни одного ответа, попыток 4, между ними не больше 200 мс" 0 "${dense[@]:1}" "${after[@]}"
window "не измерено: клиент не пробовал 500 мс подряд" 0 "1100 1101 silent" "1600 3600 silent"
window "не измерено: клиент не пробовал 600 мс подряд" 0
window "один ответ, окно короче 400 мс; SYN-ACK без ответа: 1" 0 "${dense[@]}" "1200 1201 synack" "${after[@]}"
window "не кончилось: отвечала и последняя проба; пустая база: 2" 0 "${dense[@]}" "1500 1501 empty" "1600 1601 empty"

mv "$copy/stub/vx" "$copy/stub/vx-base"
mv "$copy/stub/ssh" "$copy/stub/ssh-base"
# Гость: off — выключена (пакеты пропадают), bare — ядро без Redis, up — Redis без правила, covered — с правилом.
cat >"$copy/stub/guest" <<'STUB_GUEST'
#!/usr/bin/env bash
rule=(INPUT -d 127.0.0.2 -p tcp --dport 6379 -j DROP)
drop() { iptables-legacy -w 5 -C "${rule[@]}" 2>/dev/null || iptables-legacy -w 5 -A "${rule[@]}"; }
pass() { ! iptables-legacy -w 5 -C "${rule[@]}" 2>/dev/null || iptables-legacy -w 5 -D "${rule[@]}"; }
kill_redis() {
    [[ ! -s $STUB/redis-pid ]] || kill -9 "$(<"$STUB/redis-pid")" 2>/dev/null || true
    for _ in {1..50}; do redis-cli ping >/dev/null 2>&1 || break; sleep 0.1; done
}
redis() {
    redis-server --save '' --appendonly no --protected-mode no --bind 127.0.0.1 127.0.0.2 --daemonize yes \
        --dir "$STUB" --pidfile "$STUB/redis-pid" >/dev/null
    for _ in {1..50}; do redis-cli ping >/dev/null 2>&1 && break; sleep 0.1; done
}
phase() { echo "$1" >"$STUB/phase"; }
case $1 in
    off) drop; kill_redis; phase "${2:-stopped}"; rm -f "$STUB/agent" ;;
    # Загрузка: ядро, потом Redis, потом правило агента. STUB_BOOT=covered — правило раньше всех, open — без него.
    boot)
        echo $(($(cat "$STUB/boot" 2>/dev/null || echo 0) + 1)) >"$STUB/boot"
        kill_redis; phase running
        if [[ ${STUB_BOOT:-} != covered ]]; then pass; sleep 0.7; fi
        redis
        if [[ ${STUB_BOOT:-} == covered ]]; then sleep 0.5; else sleep 0.7; fi
        [[ ${STUB_BOOT:-} == open ]] || drop
        touch "$STUB/agent" ;;
    # Агент выпускает накопленное, а новое снова держит.
    release) pass; sleep "${STUB_RELEASE_S:-0.3}"; [[ ${STUB_BOOT:-} == open ]] || drop ;;
    seal) [[ ${STUB_BOOT:-} == open ]] || drop ;;
esac
STUB_GUEST
cat >"$copy/stub/vx" <<'STUB_VX'
#!/usr/bin/env bash
set -eu
what="$1 $2"
refuse() { echo "error: $2" >&2; exit "$1"; }
base() { "$(dirname "$0")/vx-base" "$@"; }
guest() { "$(dirname "$0")/guest" "$@" </dev/null >/dev/null 2>&1; }
case $what in
    "machine create")
        out=$(base "$@")
        if [[ " $* " == *" lazarus-agent "* ]]; then
            jq -r .id <<<"$out" >"$STUB/machine"
            rm -f "$STUB/stuck-now"
            guest boot
        fi
        jq '(.shape.devices[] | select(.kind == "net")).address = "127.0.0.2"' <<<"$out" ;;
    "port allocate") base "$@" | jq '.address = "127.0.0.2" | .port = 6379' ;;
    "machine get")
        [[ $3 == "$(<"$STUB/machine")" ]] || { base "$@"; exit; }
        base "$@" | jq --arg phase "$(<"$STUB/phase")" --arg waiting "$(cat "$STUB/waiting" 2>/dev/null || true)" \
            '.on = "worker-1" | .phase = $phase | if $waiting == "" then . else .waiting = $waiting end' ;;
    "machine start")
        [[ -z ${STUB_CTRL_C:-} ]] || kill -INT 0 # посреди опыта: клиент и подписка на события в фоне
        echo '{}'; guest boot & ;;
    "machine exec")
        case ${*: -1} in
            'redis-cli ping') redis-cli ping ;;
            *) refuse 2 "заглушка не знает: $*" ;;
        esac ;;
    "machine call")
        [[ -e $STUB/agent && $3 == "$(<"$STUB/machine")" ]] || refuse 7 "init in the machine does not answer"
        cat >/dev/null
        boot="b$(<"$STUB/boot")"
        case $5 in
            */Status) printf '\x32\x02%s' "$boot" ;;
            */Seal) guest seal; printf '\x08\x01\x12\x02%s\x1a\x01r' "$boot" ;;
            */Release) guest release; printf '\x08\x01' ;;
        esac ;;
    "machine capture")
        [[ -z ${STUB_CAPTURES:-} ]] || (($(cat "$STUB/n-capture" 2>/dev/null || echo 0) < STUB_CAPTURES)) || refuse 4 "no more points"
        base "$@" >"$STUB/captured"
        [[ -z ${STUB_SLOW_CAPTURE:-} || ! -e $STUB/captured-once ]] || touch "$STUB/slow"
        touch "$STUB/captured-once"
        cat "$STUB/captured" ;;
    "point wait") [[ ! -e $STUB/slow ]] || exec /bin/sleep 5; base "$@" ;;
    "cluster events")
        echo $$ >"$STUB/events-pid"
        while :; do
            [[ ! -s $STUB/events ]] || { cat "$STUB/events"; : >"$STUB/events"; }
            /bin/sleep 0.1
        done ;;
    "machine stop")
        [[ $3 != "$(<"$STUB/machine")" || -e $STUB/stuck-now ]] || guest off
        base "$@" ;;
    "machine wait") [[ ! -e $STUB/stuck-now ]] || refuse 1 "it still runs"; base "$@" ;;
    "machine remove") [[ ! -e $STUB/stuck-now ]] || refuse 4 "the machine cannot do this in the phase it is in"; base "$@" ;;
    "machine unplug") echo "$3 $4" >>"$STUB/unplugged"; echo '{}' ;;
    *) base "$@" ;;
esac
STUB_VX
cat >"$copy/stub/ssh" <<'STUB_SSH'
#!/usr/bin/env bash
last=${*: -1}
guest() { "$(dirname "$0")/guest" "$@" </dev/null >/dev/null 2>&1; }
case $last in
    'sudo -n bash -s -- state') cat >/dev/null; echo "node-boot-$(cat "$STUB/node-boot" 2>/dev/null || echo 0) - active" ;;
    'sudo -n bash -s -- vmm '*)
        cat >/dev/null
        echo
        guest off
        printf '{"what":"machine-phase","from":"running","to":"stopped"}\n' >>"$STUB/events"
        # virtax сам поднимает машину — только на этом повторе.
        if [[ -n ${STUB_RAISE:-} ]]; then
            (sleep 2.5; printf '{"what":"machine-phase","from":"stopped","to":"running"}\n' >>"$STUB/events"; guest boot) \
                </dev/null >/dev/null 2>&1 &
        fi ;;
    'sudo -n bash -s -- vmm-at '*) cat >/dev/null; [[ -e $STUB/agent ]] && echo 77 || echo - ;;
    'sudo -n bash -s -- reboot')
        cat >/dev/null
        /bin/sleep 1
        echo
        guest off running
        echo $(($(cat "$STUB/node-boot" 2>/dev/null || echo 0) + 1)) >"$STUB/node-boot"
        if [[ -n ${STUB_STUCK:-} ]]; then
            echo "disk layer lyr_1 is not whole in the pool" >"$STUB/waiting"
            touch "$STUB/stuck-now"
        elif [[ -z ${STUB_GONE:-} ]]; then
            (sleep 2; guest boot) </dev/null >/dev/null 2>&1 &
        fi
        exit 255 ;;
    *) exec "$(dirname "$0")/ssh-base" "$@" ;;
esac
STUB_SSH
chmod +x "$copy"/stub/{vx,ssh,guest}

spaces=lazarus-exp4-$$
trap 'for ns in $(ip netns list | grep -o "^$spaces-[^ ]*"); do
        ip netns pids "$ns" | xargs -r kill -9 2>/dev/null || true # умер сам — не беда
        ip netns del "$ns" || true
    done
    rm -rf "$copy"' EXIT

fast=(EXP4_RUNS=1 EXP4_REBOOT_RUNS=1 EXP4_QUIET_S=1 EXP4_PROBE_S=1 EXP4_WATCH_S=10 EXP4_RAISE_S=1 EXP4_BACK_S=6
    EXP4_STOP_S=1 AGENT_WAIT_S=15 LAZARUS_FAULT_NODES=worker1 LAZARUS_CONTROL_AT=192.0.2.1 EXP4_GAP_MS=1500)

# try ИМЯ КОД ПЕРЕМЕННЫЕ… — свой стенд для каждого прогона: они идут разом. Чего ждём — образцами [[ == ]] со stdin.
try() (
    trap - EXIT
    name=$1 want=$2 ns=$spaces-$1
    shift 2
    mkdir -p "$copy/cases/$name"
    cp -r "$copy"/{deploy,stub,.git,.gitignore} "$copy/cases/$name/"
    copy=$copy/cases/$name
    ip netns add "$ns"
    ip -n "$ns" link set lo up
    run_in=(ip netns exec "$ns")
    run deploy/run/exp-4.sh "${fast[@]}" "$@"
    ((code == want)) || fail "$name: код не $want"
    # shellcheck disable=SC2053 # справа образец
    while IFS= read -r line; do [[ $report == *$line* ]] || fail "$name: в файле результата нет «$line»"; done
    [[ $name == застряла ]] || all_removed
    [[ -z $(ip netns pids "$ns" | xargs -r ps -o cmd= -p | grep -v redis-server || true) ]] || fail "$name: остались процессы"
    echo "exp-4, $name: ок"
)

try целый 0 EXP4_RUNS=2 <<'EOF' &
SIGKILL 1: phase stopped, wanted running, waiting: нет; stopped через
события фаз: running → stopped.
Холодный старт 2: агент ответил
Окно после холодного старта 1: [0-9]* мс; RST: [0-9]*, пустая база: [0-9]*.
virtax сам машину не поднял ни разу из 2.
Не доказано:** повторов SIGKILL 2 из 10.
Перезагрузка простой 1 (все точки готовы): worker1 вернулся за
Перезагрузка эпохи 1 (
Перезагрузка воркера, простой: запустилась машина — да
итог: успех
EOF
try без-окна 0 STUB_BOOT=covered <<'EOF' &
Окно после холодного старта 1: окна не видно: ни одного ответа, попыток
EOF
# Release длится дольше, чем отказ идёт до узла: без ожидания следующего Capture перезагрузка пришлась бы на него.
try под-эпохами 0 EXP4_RUNS=0 STUB_SLOW_CAPTURE=1 STUB_RELEASE_S=3 <<'EOF' &
Перезагрузка эпохи 1 (шёл Capture)
EOF
try один-сервер 0 LAZARUS_LAYOUT=single STUB_NODES=single LAZARUS_FAULT_NODES=control EXP4_RUNS=0 <<'EOF' &
Перезагрузка простой 1 (все точки готовы): control вернулся за
Окно без правила: [0-9]* мс; пустая база: [0-9]* (RST приходил и без машины: в окно не входит).
вместе с воркером перезагружался и пул
EOF
try без-снимка 0 STUB_CAPTURES=2 <<'EOF' &
Перезагрузка эпохи 1 (Capture не шёл: это не замер под эпохами)
EOF
try сам-поднял 0 STUB_RAISE=1 EXP4_RAISE_S=10 <<'EOF' &
SIGKILL 1: **virtax поднял машину сам**
расхождение с эмуляцией (A-41)
Подъём самим virtax 1: агент ответил
virtax поднял машину сам** 1 раз из 1
EOF
try не-вернулась 0 STUB_GONE=1 <<'EOF' &
Перезагрузка простой 1: **машина не запустилась**, ждали
Машина mch_* удалена.
Перезагрузка воркера, простой: запустилась машина — нет
EOF
try застряла 1 STUB_STUCK=1 <<'EOF' &
waiting: disk layer lyr_1 is not whole in the pool
**Машина осталась:** mch_*, virtax не дал её удалить (*). Сняты карты: eth0.
не всё убрано, метка прогона
EOF
try прерван 130 STUB_CTRL_C=1 <<'EOF' &
убрано всё с меткой
итог: ПРОВАЛ, код 130
EOF
# Правила нет вовсе: мерить окно нечем.
try дырявая 1 STUB_BOOT=open <<'EOF' &
ошибка: клиент получил ответ без Release: правило не держит
EOF

bad=0
for job in $(jobs -p); do wait "$job" || bad=1; done
((bad == 0)) || die "exp-4: есть непройденные прогоны"
echo "exp-4: прогон с подставным vx и настоящим клиентом прошёл"

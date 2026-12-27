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
window "250 мс; RST: 1, пустая база: 2" '' "1050 1100 rst" "1200 1201 empty" "1340 1350 empty" "${after[@]}"
foreign="; RST не в счёт: 1 (приходят и без машины), окно может быть длиннее"
window "149 мс; пустая база: 2$foreign" " X" "1050 1100 rst" "1200 1201 empty" "1340 1350 empty" "${after[@]}"
window "окна не видно: ни одного ответа, попыток 4, между ними не больше 200 мс" '' "${dense[@]:1}" "${after[@]}"
window "не измерено: клиент не пробовал 500 мс подряд" '' "1100 1101 silent" "1600 3600 silent"
window "не измерено: клиент не пробовал 600 мс подряд" ''
window "один ответ, окно короче 400 мс; SYN-ACK без ответа: 1" '' "${dense[@]}" "1200 1201 synack" "${after[@]}"
window "не кончилось: отвечала и последняя проба; пустая база: 2" '' "${dense[@]}" "1500 1501 empty" "1600 1601 empty"

window "не измерено: RST машины не отличить от RST самого сервера (таких 2)" " самого сервера" "${dense[@]:1}" \
    "1200 1201 rst" "1340 1350 rst" "${after[@]}"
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
    rm -f "$STUB/redis-pid" # pid_max мал: старый номер скоро достанется чужому процессу
    for _ in {1..50}; do redis-cli ping >/dev/null 2>&1 || break; sleep 0.1; done
}
redis() {
    redis-server --save '' --appendonly no --protected-mode no --bind 127.0.0.1 127.0.0.2 --daemonize yes \
        --dir "$STUB" --pidfile "$STUB/redis-pid" >/dev/null
    for _ in {1..50}; do redis-cli ping >/dev/null 2>&1 && break; sleep 0.1; done
}
phase() { echo "$1" >"$STUB/phase"; }
case $1 in
    # STUB_OFF=rst — и от выключенной машины приходит RST, как от ingress без цели.
    off) if [[ ${STUB_OFF:-} == rst ]]; then pass; else drop; fi; kill_redis; phase "${2:-stopped}"; rm -f "$STUB/agent" ;;
    # Загрузка: ядро, потом Redis, потом правило агента. STUB_BOOT=covered — правило раньше всех, open — без него,
    # rst — раньше Redis: клиент до правила видит только RST.
    boot)
        echo $(($(cat "$STUB/boot" 2>/dev/null || echo 0) + 1)) >"$STUB/boot"
        kill_redis; phase running
        if [[ ${STUB_BOOT:-} != covered ]]; then pass; sleep 0.7; fi
        [[ ${STUB_BOOT:-} != rst ]] || drop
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
            rm -f "$STUB/stuck-now" "$STUB/on"
            guest boot
        fi
        jq '(.shape.devices[] | select(.kind == "net")).address = "127.0.0.2"' <<<"$out" ;;
    "port allocate") base "$@" | jq '.address = "127.0.0.2" | .port = 6379' ;;
    "machine get")
        [[ $3 == "$(<"$STUB/machine")" ]] || { base "$@"; exit; }
        base "$@" | jq --arg phase "$(<"$STUB/phase")" --arg waiting "$(cat "$STUB/waiting" 2>/dev/null || true)" \
            --arg on "$(cat "$STUB/on" 2>/dev/null || echo worker-1)" \
            '.on = $on | .phase = $phase | if $waiting == "" then . else .waiting = $waiting end' ;;
    "machine start")
        [[ -z ${STUB_CTRL_C:-} ]] || kill -INT 0 # посреди опыта, всей группе, как из терминала
        [[ -z ${STUB_MOVE:-} ]] || echo worker-2 >"$STUB/on" # virtax сам выбрал воркер: у start нет --on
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
    # Уборка за машины берётся с портов: фона у скрипта к этому времени быть не должно, ребёнок у него один — сама уборка.
    "port list")
        script=$(ps -o pgid= -p $$ | tr -d ' ')
        children=$(ps -o stat=,args= --ppid "$script" | grep -v '^Z')
        (($(wc -l <<<"$children") == 1)) || echo "$children" >>"$STUB/alive"
        base "$@" ;;
    "node list") base "$@" | jq '.members += [.members[1] | .name = "worker-2"]' ;; # в записи воркер с машинами один
    "machine unplug") echo "$3 $4" >>"$STUB/unplugged"; echo '{}' ;;
    *) base "$@" ;;
esac
STUB_VX
cat >"$copy/stub/ssh" <<'STUB_SSH'
#!/usr/bin/env bash
last=${*: -1}
guest() { "$(dirname "$0")/guest" "$@" </dev/null >/dev/null 2>&1; }
# term КОГДА — TERM одному скрипту, а не всей группе: фон сам от этого не умрёт.
term() { [[ ${STUB_TERM:-} != "$1" ]] || kill -TERM "$(ps -o pgid= -p $$ | tr -d ' ')"; }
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
    'sudo -n bash -s -- vmm-at '*) cat >/dev/null; term vmm-at; [[ -e $STUB/agent ]] && echo 77 || echo - ;;
    'sudo -n bash -s -- reboot')
        cat >/dev/null
        /bin/sleep 1
        echo
        guest off running
        boot=$(($(cat "$STUB/node-boot" 2>/dev/null || echo 0) + 1))
        echo "$boot" >"$STUB/node-boot"
        term "reboot$boot"
        if [[ -n ${STUB_STUCK:-} ]] && ((boot >= STUB_STUCK)); then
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

# Переживший прогон vx cluster events замечен, в обоих видах: заглушки выше и test-vx.sh.
for stub in vx vx-base; do
    cat >"$copy/deploy/run/leak.sh" <<LEAK
$stub cluster events --after 0 --json >/dev/null 2>&1 &
until [[ -s \$STUB/events-pid ]]; do /bin/sleep 0.01; done
LEAK
    if (trap - EXIT && run deploy/run/leak.sh) 2>/dev/null; then die "$stub cluster events пережил прогон незамеченным"; fi
    kill "$(<"$copy/state/events-pid")"
done
# Под его номером уже чужой процесс — это не он: ни другая команда этого стенда, ни такая же команда соседнего.
for foreign in "/bin/sleep 30" "env STUB=/nowhere /bin/sleep 600"; do
    # shellcheck disable=SC2016 # $! и $STUB подставит сам foreign.sh
    printf '%s >/dev/null 2>&1 &\necho $! >"$STUB/events-pid"\n' "$foreign" >"$copy/deploy/run/foreign.sh"
    run deploy/run/foreign.sh
    kill "$(<"$copy/state/events-pid")"
    ((code == 0)) || fail "чужой процесс '$foreign'"
done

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
    [[ ! -s $copy/state/alive ]] || fail "$name: уборка взялась за машины при живом фоне: $(<"$copy/state/alive")"
    if [[ $name == *застряла ]]; then
        grep -q '^lazarus-stuck=' "$copy/state/live/$(<"$copy/state/machine")" || fail "$name: нет метки lazarus-stuck"
    else
        all_removed
    fi
    [[ -z $(ip netns pids "$ns" | xargs -r ps -o cmd= -p | grep -v redis-server || true) ]] || fail "$name: остались процессы"
    echo "exp-4, $name: ок"
)

try целый 0 EXP4_RUNS=2 <<'EOF' &
SIGKILL 1: phase stopped, wanted running, waiting: нет; stopped не позже чем через
события фаз: running → stopped.
Холодный старт 2: агент ответил
Окно после холодного старта 1: [0-9]* мс; RST: [0-9]*, пустая база: [0-9]*.
virtax сам машину не поднял ни разу из 2.
Не доказано:** повторов SIGKILL 2 из 10.
Не доказано:** холодных стартов с измеренным окном 2 из 10.
Окно после холодного старта 2: [0-9]* мс; RST: [0-9]*, пустая база: [0-9]*.
Перезагрузка простой 1 (все точки готовы): worker1 came back after
Перезагрузка эпохи 1 (
Перезагрузка воркера, простой: запустилась машина — да
result: success
EOF
try без-окна 0 STUB_BOOT=covered <<'EOF' &
Окно после холодного старта 1: окна не видно: ни одного ответа, попыток
EOF
# Release длится дольше, чем отказ идёт до узла: без ожидания следующего Capture перезагрузка пришлась бы на него.
try под-эпохами 0 EXP4_RUNS=0 STUB_SLOW_CAPTURE=1 STUB_RELEASE_S=3 <<'EOF' &
Перезагрузка эпохи 1 (шёл Capture)
EOF
try один-сервер 0 LAZARUS_LAYOUT=single STUB_NODES=single LAZARUS_FAULT_NODES=control EXP4_RUNS=0 <<'EOF' &
Перезагрузка простой 1 (все точки готовы): control came back after
Окно без правила: [0-9]* мс; пустая база: [0-9]*; RST не в счёт: [0-9]* (приходят и без машины), окно может быть длиннее.
вместе с воркером перезагружался и пул
отдаёт испорченные локальные копии слоёв (ADR-0024, в эмуляции). Догадка:
EOF
# Машина до правила шлёт только RST: на одном сервере после перезагрузки это не замер, а не «окна нет».
try только-rst 0 LAZARUS_LAYOUT=single STUB_NODES=single LAZARUS_FAULT_NODES=control STUB_BOOT=rst <<'EOF' &
Окно после холодного старта 1: [0-9]* мс; RST: [0-9]*.
Перезагрузка простой 1 (все точки готовы): control came back after
Окно без правила: не измерено: RST машины не отличить от RST самого сервера (таких [0-9]*).
EOF
# RST идёт и от выключенной машины: в окно холодного старта не входит и в счёт «Вывода» такой старт не идёт.
try rst-без-машины 0 STUB_BOOT=rst STUB_OFF=rst EXP4_REBOOT_RUNS=0 <<'EOF' &
холодных стартов с измеренным окном 0 из 10.
Не в счёт: холодный старт 1 — не измерено: RST машины не отличить от RST, приходящих и без неё (таких [0-9]*).
EOF
try без-снимка 0 STUB_CAPTURES=2 <<'EOF' &
Перезагрузка эпохи 1 (Capture не шёл: это не замер под эпохами)
Перезагрузка воркера, эпохи: запустилась машина — не мерили
Не в счёт: перезагрузка эпохи 1 — Capture не шёл, машина запустилась: да.
EOF
try сам-поднял 0 STUB_RAISE=1 EXP4_RAISE_S=10 <<'EOF' &
SIGKILL 1: **virtax поднял машину сам**
расхождение с эмуляцией (A-41)
Подъём самим virtax 1: агент ответил
virtax поднял машину сам** 1 раз из 1
Не в счёт: холодный старт 1 — virtax поднял машину сам
EOF
try не-вернулась 0 STUB_GONE=1 <<'EOF' &
Перезагрузка простой 1: **машина не запустилась**, ждали
Машина mch_* удалена.
Перезагрузка воркера, простой: запустилась машина — нет
EOF
# vx machine start увёл машину на другой воркер: роняют тот, где она теперь, а чужой для LAZARUS_FAULT_NODES — нет.
try переехала 0 STUB_MOVE=1 'LAZARUS_FAULT_NODES=worker1 worker2' <<'EOF' &
Перезагрузка простой 1 (все точки готовы): worker2 came back after
EOF
try переехала-нельзя 1 STUB_MOVE=1 EXP4_RUNS=2 <<'EOF' &
на воркере worker-2 (узел worker2), а в LAZARUS_FAULT_NODES только 'worker1': этот узел не роняем
EOF
try застряла 1 STUB_STUCK=1 <<'EOF' &
waiting: disk layer lyr_1 is not whole in the pool
**Машина осталась:** mch_*, virtax не дал её удалить (*). Сняты карты: eth0.
not everything was removed, run label
EOF
try прерван 130 STUB_CTRL_C=1 <<'EOF' &
removed everything labelled
result: FAILED, code 130
EOF
# TERM одному скрипту: посреди watch_kill живы клиент и подписка на события, посреди перезагрузки под эпохами — клиент и
# эпохи, а машина не вернётся.
try term-после-sigkill 143 STUB_TERM=vmm-at EXP4_RAISE_S=10 <<'EOF' &
removed everything labelled
result: FAILED, code 143
EOF
try term-застряла 143 STUB_TERM=reboot2 STUB_STUCK=2 EXP4_RUNS=0 <<'EOF' &
**Машина осталась:** mch_*, virtax не дал её удалить (*). Сняты карты: eth0.
result: FAILED, code 143
EOF
# Правила нет вовсе: мерить окно нечем.
try дырявая 1 STUB_BOOT=open <<'EOF' &
error: клиент получил ответ без Release: правило не держит
EOF

bad=0
for job in $(jobs -p); do wait "$job" || bad=1; done
((bad == 0)) || die "exp-4: есть непройденные прогоны"
echo "exp-4: прогон с подставным vx и настоящим клиентом прошёл"

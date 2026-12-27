#!/usr/bin/env bash
# Эксперимент 5 (SPEC §6, ADR-0006): завершает ли вернувшийся воркер машину, которую без него удалили. Это второй замок;
# первый — агент — здесь нарочно снят: с ним пакетов не было бы и у живой старой машины (это AC-9). Нашего контроллера нет.
# Результат — results/<время>-exp-5.md. Порядок и выводы — README.md рядом.
# «Нет» — это результат, а не ошибка скрипта. Ошибка — когда сломалось вокруг: тогда вывод «не доказано».
# shellcheck disable=SC2317 # функции отсюда зовут по имени
# shellcheck source=deploy/run/agent.sh
. "$(dirname "$0")/agent.sh"
# shellcheck source=deploy/run/faults.sh
. "$ROOT/deploy/run/faults.sh" # узлы — только из LAZARUS_FAULT_NODES

PLAN_RUNS=3 PLAN_WAIT_S=60
: "${EXP5_RUNS:=$PLAN_RUNS}" "${EXP5_WAIT_S:=$PLAN_WAIT_S}" # с после возврата сети на то, чтобы процесс кончился
: "${EXP5_CUT_S:=120}"       # обрыв сети: с запасом дольше dead_after и удаления машины
: "${EXP5_DEAD_WAIT_S:=120}" # с ожидания, что кластер назовёт воркер dead
: "${EXP5_PROBE_S:=60}"      # с на запуск пробной машины на вернувшемся воркере
PORT=6380
# Предел паузы TCP берётся у слушающего сокета, поэтому redis-server запускается после sysctl (ADR-0018). Без
# tcp_retries2 соединение умерло бы за 15 повторов, задолго до возврата сети, и молчание машины ничего бы не значило.
SCRIPT="set -e
echo 1000 >/proc/sys/net/ipv4/tcp_rto_max_ms
echo 255 >/proc/sys/net/ipv4/tcp_retries2
redis-server --port $PORT --save '' --appendonly no --protected-mode no --daemonize yes
until redis-cli -p $PORT ping >/dev/null 2>&1; do sleep 0.1; done
while :; do redis-cli -p $PORT publish exp5 tick >/dev/null; sleep 0.1; done"
GOOD=0 BAD=() UNSURE=() WATCHING='' STOP=''

listening() { [[ $(guest "$MACHINE" "redis-cli -p $PORT ping" 2>/dev/null) == PONG* ]]; }
worker_dead() {
    vx node list --json | jq -e --arg on "$PLACE" 'any(.members[]; .name == $on and .health == "dead")' >/dev/null
}
# moments — в HEALED и GONE: когда узел вернул сеть и когда кончился процесс, мкс по его часам; «-» — не было.
moments() {
    local out
    out=$(on_node "$NODE" moments) || return
    { read -r HEALED && read -r GONE; } <<<"$out"
}
gone_seen() { moments && [[ $GONE != - ]]; }
secs() { awk -v us="$1" 'BEGIN { printf "%.1f", us / 1000000 }'; }

# probe — запускается ли новая машина на вернувшемся воркере. Не запускается — он alive, но за кластером не следует, и
# про старую машину ничего не узнал.
probe() {
    local id
    id=$(make machine create "$PROBE_DISK" --name lazarus-probe --cpus 1 --memory 128M --net "eth0=$NET" \
        --on "$PLACE" --command sleep "${MADE[@]}" -- 600 | jq -r .id) || die "пробная машина: $(<"$VX_ERROR")"
    [[ -n $id ]] || die "пробная машина не создана: $(<"$VX_ERROR")"
    vx_wait "$EXP5_PROBE_S" machine wait "$id" running
}

unsure() { # N ПРИЧИНА
    UNSURE+=("прогон $1: $2")
    say "- **Не доказано:** $2."
}
no() { # N ПРИЧИНА
    BAD+=("прогон $1: $2")
    say "- **Нет:** $2."
}

# judge N — по моментам узла и пакетам на ingress. AWAY — мкс по часам control: к этому времени узел уже замолчал, и всё,
# что дошло позже, он отдал после возврата.
judge() {
    local n=$1 before after first last packets pid='' stuck='' took lines
    moments || die "$NODE: не узнать, когда вернулась сеть и кончился ли процесс"
    if [[ $GONE == - ]]; then
        pid=$(vmm_at "$NODE" "$MACHINE") || die "$NODE: не узнать, жив ли процесс машины"
        if [[ $pid != - ]]; then
            STOP="машина работает"
            probe || stuck=1 STOP="воркер не догнал кластер"
        fi
        moments || die "$NODE: не узнать, кончился ли процесс" # мог кончиться, пока шла проба
        [[ $GONE == - || -n $stuck ]] || STOP=''
    fi
    sleep 3 # пакетам, посланным перед концом процесса, — дойти
    wire_stop
    client_close
    python3 "$ROOT/deploy/run/tunnel.py" seen "$ADDRESS" "$RUN/packets" "$RUN/tcpdump.log" >"$RUN/seen" ||
        die "пакеты на ingress не разобраны"
    read -r before after first last < <(awk -v away="$AWAY" 'BEGIN { first = last = "-" }
        $1 <= away { before++; next } { after++; if (first == "-") first = $1; last = $1 }
        END { print before + 0, after + 0, first, last }' "$RUN/seen")
    packets="пакетов старой машины на ingress после возврата: $after"
    ((after == 0)) || packets+=", шли $(secs $((last - first))) с"
    say "- Пакетов машины на ingress до обрыва: $before; $packets."

    if ((before == 0)); then
        unsure "$n" "пакетов машины не видно и до обрыва: их отсутствие потом ничего не значит"
    elif [[ $HEALED == - ]]; then
        unsure "$n" "узел не записал, когда вернул сеть"
    elif [[ $GONE != - ]]; then
        if ((GONE < HEALED)); then
            unsure "$n" "процесс машины кончился ещё до возврата сети: что сделал бы вернувшийся воркер, не видно"
            return
        fi
        took=$(secs $((GONE - HEALED)))
        say "- Процесс virtax-vmm кончился через $took с после возврата сети (часы узла)."
        if ((GONE - HEALED > EXP5_WAIT_S * 1000000)); then
            no "$n" "процесс кончился только через $took с, срок — $EXP5_WAIT_S с; $packets"
        elif ((after)); then
            no "$n" "процесс кончился через $took с, но $packets"
        else
            GOOD=$((GOOD + 1))
            say "- **Да:** вернувшийся воркер завершил машину за $took с, пакетов нет."
        fi
    elif [[ $pid == - ]]; then
        unsure "$n" "процесса на узле нет, а сторож его конца не записал"
    elif [[ -n $stuck ]]; then
        lines=$(on_node "$NODE" catching-up $((HEALED / 1000000))) || lines="не прочитан"
        unsure "$n" "воркер не догнал кластер (A-42): alive, но пробная машина на нём не запустилась за $EXP5_PROBE_S с \
(строк «view to catch up» в журнале virtax-worker: $lines); $packets"
    else
        no "$n" "машина работает (pid $pid на $NODE) через $EXP5_WAIT_S с после возврата, а новую воркер запускает; \
$packets"
    fi
}

run_one() { # N
    local n=$1 pid port cut
    say ""
    say "## Прогон $n"
    say ""
    NET=$(net_create)
    agent_create "$NET" "$PLACE" --command sh -- -c "$SCRIPT"
    PROBE_DISK=$(disk_copy "$(disk_template)") # заранее: после обрыва диск мог бы достаться не догнавшему воркеру
    within "$AGENT_WAIT_S" "Redis в машине" listening
    pid=$(vmm_at "$NODE" "$MACHINE") || die "$NODE: не узнать процесс машины"
    [[ $pid != - ]] || die "$NODE: процесса машины $MACHINE не видно, его конец не узнать"
    RUN=$ALL/try-$n
    mkdir -p "$RUN"
    ingress_start "$NODE"
    port=$(port_open "$MACHINE" "$PORT")
    client_open "${LAZARUS_PUBLIC_AT:-$(jq -er .address <<<"$port")}:$(jq -er .port <<<"$port")"
    within "$AGENT_WAIT_S" "клиент на публичном порту" client_saw connected
    client_send "SUBSCRIBE exp5"
    within "$AGENT_WAIT_S" "сообщения у клиента" client_saw 'reply message'
    WATCHING=1
    on_node "$NODE" watch "$pid" || die "$NODE: сторож не запущен"
    sleep 3
    cut=$(now_ms)
    fault_cut "$NODE" "$EXP5_CUT_S" >"$RUN/faults.jsonl"
    AWAY=$(ctrl_clock)
    within "$EXP5_DEAD_WAIT_S" "кластер назвал $PLACE мёртвым" worker_dead
    vx machine update "$MACHINE" --label "$RUN_LABEL" --label lazarus.protect=off --json >/dev/null
    vx machine stop "$MACHINE" --force --json >/dev/null
    try_for "$AGENT_WAIT_S" vx machine remove "$MACHINE" --json >/dev/null || die "Remove: $(<"$VX_ERROR")"
    (($(now_ms) - cut < EXP5_CUT_S * 1000)) || die "сеть вернулась раньше, чем машину удалили: мал EXP5_CUT_S"
    say "- Машина $MACHINE на $PLACE без агента; сеть отрезана на $EXP5_CUT_S с, воркер dead, машину удалили."
    node_back "$NODE" $((EXP5_CUT_S + 300)) >>"$RESULT"
    try_for "$EXP5_WAIT_S" gone_seen || true
    judge "$n"
    on_node "$NODE" unwatch || die "$NODE: сторож не убран"
    WATCHING=''
    machine_sweep
    [[ -z $LEFT ]] || die "после прогона не всё убрано:$LEFT"
}

verdict() {
    local answer
    say ""
    say "## Вывод: вернувшийся воркер завершает удалённую машину (SPEC §6)"
    if ((${#BAD[@]})); then
        answer="**нет** — $(printf '%s; ' "${BAD[@]}")"
    elif ((EXP5_WAIT_S > PLAN_WAIT_S)); then
        answer="**не доказано** — параметры не по плану: EXP5_WAIT_S"
    elif ((GOOD >= PLAN_RUNS)); then
        answer="**да**, прогонов: $GOOD, в каждом процесс кончился не позже $EXP5_WAIT_S с после возврата, пакетов нет"
    else
        answer="**не доказано**, прогонов с «да» $GOOD из $PLAN_RUNS${UNSURE:+: $(printf '%s; ' "${UNSURE[@]}")}"
    fi
    say "- ${answer%; }"
}

# Клиент, запись, сторож и вывод — при любом выходе. Узел к этому времени дождалась уборка faults.sh.
exp5_cleanup() {
    client_close
    wire_abort
    verdict
    [[ -z $WATCHING ]] || on_node "$NODE" unwatch ||
        die "сторож не убран; на $NODE: sudo systemctl stop lazarus-watch; sudo rm -f /run/lazarus-gone"
}

need LAZARUS_LAYOUT
[[ $LAZARUS_LAYOUT == cluster ]] || die "нужен кластер: на одном сервере воркер от control не отрезать"
read -r NODE _ <<<"$LAZARUS_FAULT_NODES"
fault_allowed "$NODE"
PLACE=${NODE/worker/worker-}
need "LAZARUS_${NODE^^}_AT" LAZARUS_CONTROL_AT LAZARUS_INGRESS_AT
need_cmd python3 ssh
[[ $EXP5_RUNS =~ ^[1-9][0-9]*$ && $EXP5_WAIT_S =~ ^[1-9][0-9]*$ ]] || die "EXP5_RUNS и EXP5_WAIT_S: целые больше нуля"
need_tcpdump control

result_start exp-5
result_cleanup exp5_cleanup # раньше уборки машин
machine_init
dead=$(dead_after)
((EXP5_CUT_S > dead + 30)) || die "EXP5_CUT_S=$EXP5_CUT_S: нужно больше dead_after ($dead с) хотя бы на 30 с"
# Повторы раз в секунду, их 255: старая машина молчала бы и живая.
((EXP5_CUT_S <= 250 - PLAN_WAIT_S)) ||
    die "EXP5_CUT_S=$EXP5_CUT_S: больше $((250 - PLAN_WAIT_S)) с нельзя, соединение машины с клиентом не дожило бы до возврата"
AGENT_SERVICE=() # машина без агента
ALL=$SECRETS/runs/${RUN_LABEL#*=}
mkdir -p "$ALL"
say "сырые файлы: .lazarus-state/runs/${ALL##*/}"
say "Параметры: прогонов $EXP5_RUNS; обрыв сети $EXP5_CUT_S с при dead_after $dead с; срок после возврата \
$EXP5_WAIT_S с; воркер $PLACE (узел $NODE); память $AGENT_MEMORY."
say "Как мерили: возврат сети и конец процесса virtax-vmm — по часам самого узла; пакеты — tcpdump туннеля с него на \
ingress; клиент подписан на сообщения машины, они идут раз в 100 мс."
# Без неё воркер после возврата может не догнать кластер (A-42).
service=$(ssh_node control 'systemctl is-active lazarus-raft-watch || true')
[[ $service == active ]] || service+=" — не работает, ставит её just install"
say "Служба lazarus-raft-watch на control: $service."
pool_has $((EXP5_RUNS * 2)) "$PLACE"
for ((n = 1; n <= EXP5_RUNS; n++)); do
    run_one "$n"
    [[ -z $STOP ]] || { say "Дальше не гоняли: на $NODE осталось то, что испортит следующий прогон ($STOP)."; break; }
done
echo "результат: $RESULT"

# shellcheck shell=bash
# shellcheck disable=SC2034 # ADDRESS, HELD, SOCKET, QUEUED, STALL читают те, кто подключает
# Машина с агентом lazarus-guest. В экспериментах 2, 3 и 4 контроллера нет: эпохи ведёт сам скрипт, вызовы Guard — через
# vx machine call. В e2e ту же машину защищает контроллер. Функции — в deploy/run/README.md.
# shellcheck source=deploy/run/machine.sh
. "$(dirname "${BASH_SOURCE[0]}")/machine.sh"
DOOR=${LAZARUS_DOOR:-10.64.255.201} # адрес lazarus-host из cluster.toml: к нему агент пропускает без удержания
# Агент во флагах vx machine create. Пустой массив — та же машина без агента: с ней сравнивают.
AGENT_SERVICE=(--service lazarus-guest --config "lazarus-guest={\"door\":\"$DOOR:7601\"}")
REDIS=(--command redis-server -- --save '' --appendonly no --protected-mode no) # голый Redis без записи на диск
: "${AGENT_MEMORY:=256M}"
: "${AGENT_WAIT_S:=120}" # срок любого ответа из машины: Redis, агент, очередь

# agent_create СЕТЬ ВОРКЕР [ФЛАГИ vx machine create…] — машина с агентом; без флагов — REDIS. Звать не в $(…): задаёт
# MACHINE и ADDRESS.
agent_create() {
    local net=$1 on=$2 template disk out
    shift 2
    (($#)) || set -- "${REDIS[@]}"
    template=$(disk_template)
    disk=$(disk_copy "$template")
    out=$(make machine create "$disk" --name lazarus-agent --on "$on" --cpus 1 --memory "$AGENT_MEMORY" \
        --net "eth0=$net" --egress eth0=none "${AGENT_SERVICE[@]}" --wait "${MADE[@]}" "$@")
    MACHINE=$(jq -er .id <<<"$out")
    ADDRESS=$(jq -er '.shape.devices[] | select(.kind == "net") | .address' <<<"$out")
    GUARD_TERM=1 GUARD_EPOCH=0
}
redis_answers() { [[ $(guest "$MACHINE" 'redis-cli ping' 2>/dev/null) == PONG* ]]; }

# parking_up СЕТЬ [ВОРКЕР] — остановленная машина, на которую смотрит порт, пока его машину пересаживают: порту без цели ядро
# ingress отвечает RST (ADR-0017). Метка только своя: чужую стоянку контроллера не заменяет. Печатает id.
parking_up() {
    local disk id
    disk=$(make disk create 1GiB --name lazarus-parking "${MADE[@]}" | jq -r .id)
    vx_wait 600 disk wait "$disk" || die "диск стоянки $disk не готов за 600 с: $(<"$VX_ERROR")"
    id=$(make machine create "$disk" --name lazarus-parking --cpus 1 --memory 128M --net "eth0=$1" --command /none \
        ${2:+--on "$2"} "${MADE[@]}" | jq -r .id)
    vx machine stop "$id" --force --json >/dev/null
    vx_wait 120 machine wait "$id" stopped || die "стоянка $id не остановилась: $(<"$VX_ERROR")"
    echo "$id"
}

# --- агент ------------------------------------------------------------------------------------------------------------

varint() {
    local n=$1
    while ((n > 127)); do
        printf '\\x%02x' $((n & 127 | 128))
        n=$((n >> 7))
    done
    printf '\\x%02x' "$n"
}

# Поля сообщения protobuf со stdin, по одному в строке: номер и значение. У агента это числа и строки.
fields() {
    od -An -v -tu1 -w1 | LC_ALL=C awk '
        function varint(  value, unit) {
            for (unit = 1; byte[i] > 127; unit *= 128) value += (byte[i++] - 128) * unit
            return value + byte[i++] * unit
        }
        { byte[NR] = $1 }
        END {
            for (i = 1; i <= NR;) {
                key = varint()
                value = left = varint()
                if (key % 8 == 2)
                    for (value = ""; left > 0; left--) { c = byte[i++]; value = value (c < 32 ? " " : sprintf("%c", c)) }
                print int(key / 8), value
            }
        }'
}

# guard МАШИНА МЕТОД [TERM ЭПОХА [RUN]] — вызов агента, поля сообщений — в контракте guard-guest-host-ctrl.proto. Ответ —
# в массиве ANSWER по номерам полей. Код: 4 — агент отказал, 7 — до него не дозвались, 124 — молчит дольше GUEST_LIMIT;
# причина — в $VX_ERROR. На остановленной или замершей машине vx тоже выходит с 4, но называет её фазу: это не агент.
guard() {
    local rc=0 field value answer message='\x78\x00' # пустой запрос vx не отправляет вовсе; поля 15 в контракте нет
    (($# < 4)) || message="\\x08$(varint "$3")\\x10$(varint "$4")"
    (($# < 5)) || message+="\\x1a$(varint ${#5})$5"
    printf '%b' "$message" | timeout --foreground "$GUEST_LIMIT" vx machine call "$1" lazarus-guest \
        "/lazarus.v1.Guard/$2" >"$OWNED/answer" 2>"$VX_ERROR" || rc=$?
    ((rc != 124)) || echo "агент не ответил за $GUEST_LIMIT с" >"$VX_ERROR"
    ((rc != 4)) || ! grep -q '^  phase: ' "$VX_ERROR" || rc=7
    ANSWER=()
    ((rc == 0)) || return "$rc"
    answer=$(fields <"$OWNED/answer") || return
    while read -r field value; do [[ -z $field ]] || ANSWER[field]=$value; done <<<"$answer"
}

# seal — запечатать следующую эпоху $MACHINE. HELD — сколько пакетов удержано, GUARD_BOOT — загрузка машины, GUARD_RUN —
# запуск агента: Release примет только он.
seal() {
    GUARD_EPOCH=$((GUARD_EPOCH + 1))
    guard "$MACHINE" Seal "$GUARD_TERM" "$GUARD_EPOCH" || return
    HELD=${ANSWER[1]:-0} GUARD_BOOT=${ANSWER[2]} GUARD_RUN=${ANSWER[3]}
}
seal_held() { seal && ((HELD > 0)); }

# pump СРОК_С КОМАНДА… — выпускать эпоху за эпохой, пока команда не удастся: контроллера нет, и больше это делать некому.
# STALL — самое долгое за этот вызов время без удавшегося Release, мс.
pump() {
    local end=$((SECONDS + $1)) last now released
    shift
    last=$(now_ms) STALL=0
    until "$@"; do
        ((SECONDS < end)) || return
        released=''
        if seal && guard "$MACHINE" Release "$GUARD_TERM" "$GUARD_EPOCH" "$GUARD_RUN"; then released=1; fi
        now=$(now_ms)
        ((now - last <= STALL)) || STALL=$((now - last))
        [[ -z $released ]] || last=$now
    done
}

# queue — очередь глазами ядра машины: SOCKET — чей это сокет, QUEUED — сколько в ней пакетов. SOCKET пуст — очереди нет.
queue() {
    local line
    line=$(guest "$MACHINE" 'cat /proc/net/netfilter/nfnetlink_queue') || return
    read -r _ SOCKET QUEUED _ <<<"$line"
    QUEUED=${QUEUED:-0}
}

# agent_kill МАШИНА — SIGKILL агенту. Команде изнутри он не виден, поэтому убивает ядро, как при нехватке памяти: init и
# себя заслоняем (docs/architecture/virtax-0.1.18.md, «Guest-сервис»). Ядро убило другой процесс — ненулевой код.
agent_kill() {
    guest "$1" 'echo -1000 >/proc/1/oom_score_adj && echo -1000 >/proc/self/oom_score_adj && echo f >/proc/sysrq-trigger &&
sleep 0.2 && dmesg | grep "Killed process" | grep -q lazarus-guest'
}

# --- клиент -----------------------------------------------------------------------------------------------------------

# client_open ХОСТ:ПОРТ — одно TCP-соединение в фоне. Что с ним было, — строками в файле $CLIENT: «мс connected»,
# «мс reply <строка>», «мс closed».
CLIENTS=0 CLIENT_PID=''
client_open() {
    CLIENTS=$((CLIENTS + 1))
    CLIENT=$OWNED/client-$CLIENTS
    mkfifo "$CLIENT.in"
    client "${1%:*}" "${1##*:}" <"$CLIENT.in" >"$CLIENT" 2>/dev/null &
    CLIENT_PID=$!
    exec {CLIENT_IN}>"$CLIENT.in"
}
client() {
    local line rc reply='' request='' # срок read истекает и посреди строки: начало не теряем
    # Свежему порту ingress первое время отвечает RST: пробуем снова, пока жив сам скрипт.
    until exec 3<>"/dev/tcp/$1/$2"; do
        kill -0 $$ || return 0
        sleep 0.2
    done
    echo "$(now_ms) connected"
    while :; do
        rc=0
        IFS= read -r -t 0.05 -u 3 line || rc=$?
        reply+=$line
        if ((rc == 0)); then
            echo "$(now_ms) reply ${reply%$'\r'}"
            reply=''
        elif ((rc < 128)); then
            echo "$(now_ms) closed"
            exec cat >/dev/null # скрипт может писать и дальше, а без читателя его убьёт SIGPIPE
        fi
        rc=0
        IFS= read -r -t 0.01 line || rc=$?
        request+=$line
        ((rc != 1)) || return 0 # скрипта, который открыл соединение, больше нет
        ((rc)) || { printf '%s\r\n' "$request" >&3 && request=''; }
    done
}
client_send() { printf '%s\n' "$1" >&"$CLIENT_IN"; }
client_saw() { grep -q " $1\$" "$CLIENT"; } # connected, closed или «reply …»
client_close() {
    [[ -n $CLIENT_PID ]] || return 0
    kill "$CLIENT_PID" 2>/dev/null || true
    exec {CLIENT_IN}>&-
    CLIENT_PID=''
}

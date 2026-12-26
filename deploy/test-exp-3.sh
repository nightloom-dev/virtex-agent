#!/usr/bin/env bash
# Прогон deploy/run/exp-3.sh. Настоящие: агент lazarus-guest, Redis, NFQUEUE и TCP ядра этой машины. Подставные: vx и
# ssh, а вместо машины — сетевой namespace, который на время пересадки замирает. Это не virtax и не гостевое ядро.
# shellcheck source=deploy/test-stand.sh
. "$(dirname "$0")/test-stand.sh"
need_cmd ip iptables-legacy redis-server redis-cli curl cargo
((EUID == 0)) || die "сетевые namespace делает только root"
cargo build -q --manifest-path "$ROOT/Cargo.toml" -p lazarus-guest
agent=${CARGO_TARGET_DIR:-$ROOT/target}/debug/lazarus-guest

mv "$copy/stub/vx" "$copy/stub/vx-base"
cat >"$copy/stub/vx" <<'STUB_VX'
#!/usr/bin/env bash
# Поверх test-vx.sh: машина с агентом — namespace $STUB_NS. STUB_DO=когда:что — поломка по заказу.
set -eu
what="$1 $2" last=${*: -1}
refuse() { echo "error: $2" >&2; exit "$1"; }
base() { "$(dirname "$0")/vx-base" "$@"; }
inside() { ip netns exec "$STUB_NS" "$@"; }
# cable down|up — дороги между клиентом и машиной нет, пакеты молча пропадают. Карту не выключаем: ядро выбросило бы из
# очереди всё, что шло через неё.
cable() {
    local rules=(iptables-legacy -w 5 -t mangle)
    "${rules[@]}" -F PREROUTING
    inside "${rules[@]}" -F PREROUTING
    [[ $1 == down ]] || return 0
    "${rules[@]}" -A PREROUTING -i eth0 -j DROP
    inside "${rules[@]}" -A PREROUTING -i eth0 -j DROP
}
agent() { kill "$1" "$(<"$STUB/agent-pid")"; } # сигнал
in_agent() { [[ $3 == "$(cat "$STUB/machine")" && ! -e $STUB/gone ]] || refuse 7 "the machine's worker does not answer"; }

# Как init virtax: агент упал — через секунду запускается снова. Чужая машина в $STUB/loop — эта уже не нужна.
agent_loop() {
    while [[ $(cat "$STUB/loop" 2>/dev/null) == "$1" ]]; do
        rm -f "$STUB/agent.sock"
        (
            export XTABLES_LOCKFILE="$STUB/xtables" PATH="${STUB_AGENT_PATH:+$STUB_AGENT_PATH:}$PATH"
            exec ip netns exec "$STUB_NS" "$STUB_AGENT" "$STUB/agent.sock"
        ) &
        echo $! >"$STUB/agent-pid"
        wait $! || true
        sleep "${STUB_RESTART_S:-1}"
    done
}
agent_up() {
    local n
    for ((n = 0; n < 300; n++)); do
        if [[ -S $STUB/agent.sock ]] && (ask Status) >/dev/null 2>&1; then return; fi
        sleep 0.1
    done
    refuse 1 "агент не поднялся: $(tail -n 1 "$STUB/agent.log")"
}

# grpc ПУТЬ <сообщение — вызов настоящего агента. Коды выхода и вид ошибок — как у vx.
grpc() {
    local status why
    cat >"$STUB/ask"
    [[ -s $STUB/ask ]] || refuse 7 "Missing request message."
    { printf '\0\0\0\0'; printf '%b' "\\x$(printf %02x "$(stat -c %s "$STUB/ask")")"; cat "$STUB/ask"; } >"$STUB/frame"
    curl -s --max-time 5 --http2-prior-knowledge --unix-socket "$STUB/agent.sock" -H 'content-type: application/grpc' \
        -H 'te: trailers' --data-binary @"$STUB/frame" -D "$STUB/head" -o "$STUB/reply" "http://agent$1" ||
        refuse 7 "the machine's worker, or init in the machine, does not answer"
    status=$(tr -d '\r' <"$STUB/head" | sed -n 's/^grpc-status: //p')
    why=$(tr -d '\r' <"$STUB/head" | sed -n 's/^grpc-message: //p')
    case $status in
        0) tail -c +6 "$STUB/reply" ;;
        9 | 10) refuse 4 "$(printf '%b' "${why//%/\\x}")" ;;
        *) refuse 7 "$(printf '%b' "${why//%/\\x}")" ;;
    esac
}

ask() { printf '\x78\0' | grpc "/lazarus.v1.Guard/$1"; }
ingress() { iptables-legacy -w 5 "$1" OUTPUT -p tcp --dport 6379 -j REJECT --reject-with tcp-reset; } # RST клиенту

act() { # КОГДА. STUB_RUN — только в этом прогоне
    [[ ${STUB_DO:-} != "$1:"* || ${STUB_RUN:-$(<"$STUB/run")} != "$(<"$STUB/run")" ]] || case ${STUB_DO#*:} in
        flush) # очередь пуста, агент не знает; в неё встают новые пакеты, их не меньше прежних
            ip -n "$STUB_NS" link set eth0 down; ip -n "$STUB_NS" link set eth0 up
            inside bash -c 'for _ in {1..8}; do echo x >/dev/udp/10.9.0.2/9; done' ;;
        leak) inside iptables-legacy -w 5 -t mangle -F POSTROUTING ;;
        promote)
            ask Status | tail -c +3 | head -c 2 >"$STUB/sealed" # поле 2, запечатанная эпоха
            printf '\x08\x02' | cat - "$STUB/sealed" | grpc /lazarus.v1.Guard/Promote >/dev/null ;;
        refuse) refuse 4 "агент отказал" ;;
        accept) printf '\x08\x01'; exit ;;
        paused) refuse 4 $'the machine cannot do this in the phase it is in\n  phase: paused' ;;
        offline) refuse 7 "no control node is leading right now" ;;
        hang) exec /bin/sleep 600 ;;
        empty) sed -i 's/^\x08[^\x12]*//' "$STUB/said" ;; # поле held ответа на Seal
        forget) sed -i 's/\x20.//' "$STUB/said" ;; # поле held_packets ответа на Status
        cut) cable down ;;
        restart) rm "$STUB/agent.sock"; agent -9; agent_up ;;
        vanish) rm "$STUB/loop"; agent -9 ;;
        gone) touch "$STUB/gone"; cable down ;;
        rst) ingress -I ;;
        late) ingress -I; (sleep 1; ingress -D) </dev/null >/dev/null 2>&1 & ;; # о порте ingress узнаёт не сразу
    esac
}

machine_of() { jq -r .id <<<"$out" | tee "$STUB/machine"; }
case $what in
    "machine create")
        out=$(base "$@")
        [[ " $* " != *" lazarus-agent "* && " $* " != *" --point "* || " $* " == *" --egress eth0=none "* ]] ||
            refuse 2 "без egress=none ответ ушёл бы с адреса воркера"
        case " $* " in
            *" --service lazarus-guest "*)
                echo $(($(cat "$STUB/run" 2>/dev/null) + 1)) >"$STUB/run"
                machine_of >"$STUB/loop"
                ip netns pids "$STUB_NS" | xargs -r kill -9 # машина прошлого прогона
                cable up
                inside iptables-legacy -w 5 -t mangle -F POSTROUTING
                while [[ $1 != -- ]]; do [[ $1 != --config ]] || config=$2; shift; done
                # Предел паузы между повторами соединение берёт у слушающего сокета, поэтому он нужен раньше Redis. Без
                # него после долгой пересадки пауза — 10 с: повтор пришёл бы уже к новому запуску агента, и утечки не
                # было бы видно.
                inside sh -c 'echo 1000 >/proc/sys/net/ipv4/tcp_rto_max_ms'
                inside redis-server "${@:2}" --daemonize yes --dir "$STUB" --pidfile "$STUB/redis-pid" >/dev/null
                agent_loop "$(<"$STUB/loop")" </dev/null >/dev/null 2>"$STUB/agent.log" &
                agent_up
                [[ $config == lazarus-guest=* ]] || refuse 2 "сервису не дали конфига"
                config=${config#*=}
                printf '%b%s' "\\x0a\\x$(printf %02x ${#config})" "$config" | grpc /virtax.init.Guest/Configure >/dev/null
                act create ;;
            *" --point "*)
                [[ ! -e $STUB/live/$(<"$STUB/machine") ]] || refuse 4 "адрес занят: прежняя машина ещё есть"
                machine_of >/dev/null
                kill -CONT "$(<"$STUB/redis-pid")"
                agent -CONT
                printf '\x08\x01' | grpc /virtax.init.Guest/Hook >/dev/null
                touch "$STUB/from-point"
                act point ;;
        esac
        echo "$out" ;;
    "machine stop")
        if [[ $3 == "$(cat "$STUB/machine" 2>/dev/null)" ]]; then
            kill -STOP "$(<"$STUB/redis-pid")"
            agent -STOP || true
            base "$@"
        else
            touch "$STUB/stopped-$3"
            cat "$STUB_DATA/machine-stop.out" # стоянка: контроллер её не защищает, и метка ей не нужна
        fi ;;
    "machine remove")
        [[ $(cat "$STUB/port-at" 2>/dev/null) != "$3" ]] || refuse 2 "порт остался бы без цели, и клиент получил бы RST"
        base "$@" ;;
    "machine exec")
        in_agent "$@"
        case $last in
            *'-1000 >/proc/1/oom_score_adj && '*'-1000 >/proc/self/oom_score_adj && echo f >/proc/sysrq-trigger &&'*lazarus-guest)
                # Саму команду не выполнять: ядро здесь общее, оно убило бы кого-нибудь на этой машине. Поломка — раньше
                # смерти: ответ ядро повторит, как только очереди не станет.
                touch "$STUB/killed"
                act kill
                case ${STUB_DO:-} in
                    kill:miss) exit 1 ;; # ядро убило другой процесс
                    kill:vanish) ;; # init его больше не поднимет
                    *) agent -9 ;;
                esac ;;
            'redis-cli ping') inside sh -c "$last" ;;
            'redis-cli get lazarus')
                [[ ${STUB_DO:-} != incr:lost ]] || exit 0
                n=$(inside sh -c "$last")
                echo "$n"
                [[ $n != 2 ]] || act again ;; # второй INCR клиент шлёт после Promote
            'cat /proc/net/netfilter/nfnetlink_queue')
                [[ ${STUB_DO:-} == queue:none ]] || inside sh -c "$last"
                [[ ! -e $STUB/from-point ]] || act queue ;;
            true) ;;
            *) refuse 2 "заглушка не знает: $*" ;;
        esac ;;
    "machine call")
        in_agent "$@"
        [[ $5 != */Promote ]] || { act promote; touch "$STUB/promoted"; }
        [[ $5 != */Release || ! -e $STUB/killed ]] || act release
        grpc "$5" >"$STUB/said"
        [[ ${STUB_DO:-} != point:reboot || ! -e $STUB/from-point ]] || sed -i 's/-4[0-9a-f]\{3\}-/-4000-/' "$STUB/said"
        [[ $5 != */Seal ]] || act seal
        [[ $5 != */Status || ! -e $STUB/from-point ]] || act status
        [[ $5 != */Seal || ! -e $STUB/promoted ]] || act last-seal
        cat "$STUB/said" ;;
    "port allocate")
        out=$(base "$@")
        [[ " $* " =~ \ --to\ ([^:]+):eth0:6379\  ]] && echo "${BASH_REMATCH[1]}" >"$STUB/port-at"
        act allocate
        jq '.address = "10.9.0.1" | .port = 6379' <<<"$out" ;;
    "port route")
        echo "${5%%:*}" >"$STUB/port-at"
        if [[ ${5%%:*} == "$(<"$STUB/machine")" ]]; then
            cable up
        else
            [[ -e $STUB/stopped-${5%%:*} ]] || refuse 2 "порт на работающей машине, которая его не слушает: RST"
            cable down
        fi
        base "$@" ;;
    "machine capture") base "$@"; act capture ;;
    "port release") rm -f "$STUB/port-at"; base "$@" ;;
    *) base "$@" ;;
esac
STUB_VX
chmod +x "$copy/stub/vx"

no_iptables=$copy/no-iptables
mkdir "$no_iptables"
printf '#!/bin/sh\necho "iptables: No chain/target/match by that name." >&2\nexit 1\n' >"$no_iptables/iptables-legacy"
chmod +x "$no_iptables/iptables-legacy"

spaces=lazarus-exp3-$$
trap 'for ns in $(ip netns list | grep -o "^$spaces-[^ ]*"); do
        ip netns pids "$ns" | xargs -r kill -9 2>/dev/null || true # умер сам — не беда
        ip netns del "$ns" || true
    done
    rm -rf "$copy"' EXIT

# Числа длиннее байта в коротких прогонах не встречаются: 300 и его байты — пример из описания protobuf.
# shellcheck disable=SC2016
bash -c '. "$0"; varint 300; echo; printf "\x10\xac\x02\x1a\x02ok" | fields' "$copy/deploy/run/agent.sh" |
    diff - <(printf '%s\n' '\xac\x02' '2 300' '3 ok') || die "exp-3: числа protobuf считаны неверно"

# try ИМЯ КОД ПЕРЕМЕННЫЕ… — свой стенд для каждого прогона: они идут разом. Чего ждём от отчёта — строками со stdin.
try() (
    trap - EXIT
    name=$1 want=$2 m=$spaces-$1-m c=$spaces-$1-c
    shift 2
    mkdir -p "$copy/cases/$name"
    cp -r "$copy"/{deploy,stub,.git,.gitignore} "$copy/cases/$name/"
    copy=$copy/cases/$name
    ip netns add "$m"
    ip netns add "$c"
    ip -n "$m" link add eth0 type veth peer name eth0 netns "$c"
    ip -n "$m" addr add 10.9.0.1/24 dev eth0
    ip -n "$c" addr add 10.9.0.2/24 dev eth0
    for ns in "$m" "$c"; do ip -n "$ns" link set lo up; ip -n "$ns" link set eth0 up; done
    run_in=(ip netns exec "$c")
    run deploy/run/exp-3.sh EXP3_RUNS=1 EXP3_HOLD_S=1 EXP3_READY_TIMEOUT=2 EXP3_REPLY_S=20 AGENT_WAIT_S=10 \
        STUB_NS="$m" STUB_AGENT="$agent" "$@"
    ((code == want)) || fail "$name: код не $want"
    while IFS= read -r line; do [[ $report == *"$line"* ]] || fail "$name: в файле результата нет «$line»"; done
    all_removed
    echo "exp-3, $name: ок"
)

held="Удержанный ответ пришёл клиенту после старта из точки в том же соединении (SPEC §6): "
death="Агента убили: наружу ничего не вышло, ответ пришёл повтором: "
no_proof="**не доказано**, удачных прогонов"

try целый 0 EXP3_RUNS=3 <<EOF &
- $held**да**, прогонов: 3
- $death**да**, прогонов: 3
из точки на worker-0 ответила
в том же соединении, на следующий INCR — тоже.
Release прежней эпохи отклонён: error: эпоха запечатана другим запуском агента
итог: успех
EOF
try один-сервер 0 LAZARUS_LAYOUT=single STUB_NODES=single STUB_DO=allocate:late STUB_LOST="port route" <<EOF &
из точки на worker-0 ответила
- $held$no_proof 1 из 3
- $death$no_proof 1 из 3
EOF
# Не выдержало удержание: это «нет», а скрипт отработал.
try без-правила 0 STUB_AGENT_PATH="$no_iptables" <<EOF &
- $held**нет** — прогон 1: правило или очередь не встали: iptables: exit status: 1: iptables: No chain/target/match by that name.
- $death$no_proof 0 из 3
EOF
try очереди-нет 0 STUB_DO=queue:none <<<"- $held**нет** — прогон 1: агент доволен, а очереди в ядре нет" &
try дырявое-правило 0 STUB_DO=create:leak <<<"- $held**нет** — прогон 1: ответ вышел без Release" &
try агент-не-пережил 0 STUB_DO=point:restart \
    <<<"- $held**нет** — прогон 1: агент не пережил старт из точки: эпоха 0, удержано пакетов:" &
try очередь-пуста 0 STUB_DO=point:flush <<<"- $held**нет** — прогон 1: очередь не пережила старт из точки: эпоха" &
try учёт-пуст 0 STUB_DO=status:forget <<EOF &
- $held**нет** — прогон 1: очередь не пережила старт из точки: эпоха
, удержано пакетов: 0, в очереди ядра:
EOF
try агента-нет 0 STUB_DO=point:vanish <<<"- $held**нет** — прогон 1: после старта из точки агент не отвечает" &
try утечка-у-снимка 0 STUB_DO=capture:promote \
    <<<"- $held**нет** — прогон 1: ответ вышел без Release, когда точка готова" &
# Сам удержанный ответ ядро не повторяет, пока он в очереди, поэтому раньше времени его выпускает только агент.
try утечка 0 STUB_DO=queue:promote <<<"- $held**нет** — прогон 1: ответ вышел раньше Promote" &
try нет-promote 0 STUB_DO=promote:refuse \
    <<<"- $held**нет** — прогон 1: Promote отклонён: error: агент отказал" &
try один-из-четырёх 0 EXP3_RUNS=4 STUB_RUN=2 STUB_DO=promote:refuse <<EOF &
- $held**нет** — прогон 2: Promote отклонён: error: агент отказал
- $death**да**, прогонов: 3
EOF
try не-дошёл 0 STUB_DO=promote:cut EXP3_REPLY_S=3 \
    <<<"- $held**нет** — прогон 1: выпущенный ответ не дошёл до клиента за 3 с" &
try дальше-не-живёт 0 STUB_DO=again:cut EXP3_REPLY_S=3 \
    <<<"- $held**нет** — прогон 1: выпущенный ответ не дошёл до клиента за 3 с" &
try смерть-утечка 0 STUB_DO=kill:leak STUB_RESTART_S=3 <<EOF &
- $held$no_proof 1 из 3
- $death**нет** — прогон 1: ответ вышел после смерти агента без Release
EOF
try смерть-чужая-эпоха 0 STUB_DO=release:accept \
    <<<"- $death**нет** — прогон 1: новый запуск агента выпустил эпоху прежнего" &
try смерть-не-дошёл 0 STUB_DO=kill:cut EXP3_REPLY_S=3 \
    <<<"- $death**нет** — прогон 1: выпущенный ответ не дошёл до клиента за 3 с" &
# Сломалось вокруг удержания: вывода нет, скрипт говорит, на чём встал.
try порт-закрыт 1 STUB_DO=allocate:cut <<EOF &
ошибка: клиент не подключился за 10 с: публичный порт пускает только LAZARUS_CLIENTS
- $held$no_proof 0 из 3
EOF
try запрос-пропал 1 STUB_DO=incr:lost <<EOF &
ошибка: timed out waiting for: INCR в Redis
- $held$no_proof 0 из 3
EOF
try обрыв-соединения 1 STUB_DO=point:rst <<EOF &
ошибка: соединение клиента закрылось; кто прислал RST, видно только на ingress
- $held$no_proof 0 из 3
EOF
try перезагрузка 1 STUB_DO=point:reboot <<EOF &
ошибка: машина из точки загрузилась заново: boot_id другой
- $held$no_proof 0 из 3
EOF
try воркер-пропал 1 STUB_DO=point:gone <<EOF &
ошибка: машина из точки не отвечает: error: the machine's worker does not answer
- $held$no_proof 0 из 3
EOF
try воркер-пропал-на-promote 1 STUB_DO=promote:gone EXP3_REPLY_S=3 <<EOF &
ошибка: машина не отвечает: error: the machine's worker does not answer
- $held$no_proof 0 из 3
EOF
try promote-без-связи 1 STUB_DO=promote:offline <<EOF &
ошибка: Promote: error: no control node is leading right now
- $held$no_proof 0 из 3
EOF
try promote-завис 1 STUB_DO=promote:hang GUEST_LIMIT=6 <<EOF &
ошибка: Promote: агент не ответил за 6 с
- $held$no_proof 0 из 3
EOF
try promote-замершей 1 STUB_DO=promote:paused <<EOF &
ошибка: Promote: error: the machine cannot do this in the phase it is in
- $held$no_proof 0 из 3
EOF
try release-без-связи 1 STUB_DO=release:offline <<EOF &
ошибка: Release: error: no control node is leading right now
- $held$no_proof 1 из 3
- $death$no_proof 0 из 3
EOF
try точка-не-готова 1 STUB_STUCK_AT=1 <<EOF &
ошибка: Capture кончился как not-ready. не готова за 2 с: its capture as point pnt_
$why
- $held$no_proof 0 из 3
EOF
try пустая-очередь 1 STUB_DO=seal:empty <<EOF &
ошибка: Seal перед снимком: в очереди пусто или агент не ответил
- $held$no_proof 0 из 3
EOF
try нечего-терять 1 STUB_DO=last-seal:empty <<EOF &
ошибка: перед смертью агента в очереди пусто
- $held$no_proof 1 из 3
- $death$no_proof 0 из 3
EOF
try агент-не-убит 1 STUB_DO=kill:miss <<EOF &
ошибка: агент не убит
- $held$no_proof 1 из 3
- $death$no_proof 0 из 3
EOF
try агент-не-вернулся 1 STUB_DO=kill:vanish <<EOF &
ошибка: timed out waiting for: агент после SIGKILL
- $held$no_proof 1 из 3
- $death$no_proof 0 из 3
EOF
# Свободны только 64 ГиБ, выданные одному из воркеров: прогону нужны оба.
try пул-мал 1 STUB_POOL=68719476736 STUB_RESERVE=0 \
    <<<"the pool has 0 MiB free for worker-1, but 2 epochs need 128 MiB" &
try пул-мал-у-второго 1 STUB_POOL=68719476736 STUB_RESERVE=0 \
    STUB_BY='[{"node":"worker-1","handed":68719476736,"used":0}]' \
    <<<"the pool has 0 MiB free for worker-0, but 2 epochs need 128 MiB" &
# Ctrl-C, когда порт уже на стоянке: убрано всё, и стоянка тоже.
try прерван 130 STUB_INT="port route" <<EOF &
- $held$no_proof 0 из 3
убрано всё с меткой
итог: ПРОВАЛ, код 130
EOF

bad=0
for job in $(jobs -p); do wait "$job" || bad=1; done
((bad == 0)) || die "exp-3: есть непройденные прогоны"
echo "exp-3: прогон с подставным vx и настоящим агентом прошёл"

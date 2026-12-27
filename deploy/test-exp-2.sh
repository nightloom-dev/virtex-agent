#!/usr/bin/env bash
# Прогон deploy/run/exp-2.sh с подставными vx, ssh, lazarus-bench и lazarus — это не virtax: никто не падает и ни одного
# TCP-соединения нет. Часы подставные: date и sleep из папки заглушек, и каждый шаг failover стоит известное время.
# shellcheck disable=SC2016,SC2030,SC2031 # переменные в заглушках раскрывают они сами; случай живёт в своей подоболочке
# shellcheck source=deploy/test-stand.sh
. "$(dirname "$0")/test-stand.sh"

mv "$copy/stub/vx" "$copy/stub/vx-base"
mv "$copy/stub/ssh" "$copy/stub/ssh-base"
cat >"$copy/stub/vx" <<'STUB_VX'
#!/usr/bin/env bash
# Поверх test-vx.sh: цена шагов по подставным часам, агент в машине и события кластера из $STUB/cluster-events.
set -eu
what="$1 $2"
base() { exec "$(dirname "$0")/vx-base" "$@"; }
tick() { echo $(($(cat "$STUB/clock") + $1)) >"$STUB/clock"; }
refuse() { echo "error: $2" >&2; exit "$1"; }
log() { echo "$*" >>"$STUB/log"; }
# Подписка открыта: всё, что записано после этого, до скрипта дойдёт.
subscribed() { until [[ -e $STUB/events-pid ]]; do /bin/sleep 0.01; done; }
# Воркер, который после перезапуска virtax-control числится dead (systemctl ниже).
lost() {
    [[ -e $STUB/slow ]] || return
    read -r from to <"$STUB/slow"
    (($(<"$STUB/clock") >= from && $(<"$STUB/clock") < to))
}
# STUB_DYING — команда, которую кластер отклонит из-за смерти воркера раньше, чем скажет о ней.
if [[ ${STUB_DYING:-} == "$what" && ! -e $STUB/dying ]]; then
    subscribed
    touch "$STUB/dying"
    cp "$STUB/clock" "$STUB/dead-at"
    refuse 4 "the machine's worker is dead"
fi
case $what in
    "cluster events")
        touch "$STUB/cluster-events"
        from=$(stat -c %s "$STUB/cluster-events")
        echo $$ >"$STUB/events-pid"
        [[ -z ${STUB_EVENTS_DIE:-} ]] || refuse 7 "поток событий закрыт"
        exec tail -c +$((from + 1)) -f "$STUB/cluster-events" ;;
    "node list")
        lost || base "$@"
        base "$@" | jq '(.members[] | select(.name == "worker-1")).health = "dead"' ;;
    "machine capture") ! lost || refuse 4 "the machine's worker is dead"; base "$@" ;;
    "machine exec")
        log "$@"
        case ${*: -1} in
            'redis-cli ping') echo PONG ;;
            'cat /proc/net/tcp /proc/net/tcp6') echo '  0: 00000000:0016 00000000:0000 0A' ;;
            *) refuse 2 "заглушка не знает: $*" ;;
        esac ;;
    "machine call")
        cat >/dev/null
        log "$@"
        case $5 in
            */Seal) [[ ! -e $STUB/promoted ]] || tick "${STUB_SEAL_MS:-5000}"; printf '\x08\x01\x12\x01b\x1a\x01r' ;;
            */Status)
                [[ ! -e $STUB/from-point ]] || { tick 60; boot=${STUB_BOOT:-}; }
                printf '\x32\x01%s' "${boot:-b}" ;;
            */Release) ;;
            */Promote)
                [[ -z ${STUB_REFUSE_PROMOTE:-} ]] || refuse 4 "эпоха не запечатана"
                tick 70
                cp "$STUB/clock" "$STUB/promoted" ;;
        esac ;;
    "machine stop")
        # До отказа останавливают только стоянку: её никто не защищает, и метка ей не нужна.
        [[ -e $STUB/fell ]] || { log "$@"; exec cat "$STUB_DATA/machine-stop.out"; }
        tick 100
        base "$@" ;;
    "machine remove") [[ ! -e $STUB/fell ]] || tick 300; base "$@" ;;
    "disk copy") [[ ! -e $STUB/fell ]] || tick 400; base "$@" ;;
    "port route") [[ ! -e $STUB/fell ]] || tick 10; base "$@" ;;
    "machine create")
        [[ " $* " == *" --point "* ]] || { rm -f "$STUB/fell" "$STUB/promoted" "$STUB/from-point"; base "$@"; }
        [[ " $* " == *" --egress eth0=none "* && " $* " != *" --wait "* ]] ||
            refuse 2 "машина из точки: без egress=none или с ожиданием запуска до портов"
        [[ -z ${STUB_OFFLINE:-} ]] || refuse 7 "no control node is leading right now"
        tick 500
        touch "$STUB/from-point"
        base "$@" ;;
    "point wait")
        # STUB_FALSE — при каких dead_after кластер ошибётся.
        value=$(sed -n 's/^dead_after *= *\([0-9]*\).*/\1/p' "$STUB/control.toml")
        [[ " ${STUB_FALSE:-} " != *" $value "* || -e $STUB/false-$value ]] || {
            touch "$STUB/false-$value"
            subscribed
            echo '{"at":1,"node":"worker-0","to":"dead","what":"node-health"}' >>"$STUB/cluster-events"
            /bin/sleep 0.3
        }
        [[ -z ${STUB_EVENTS_CUT:-} ]] || { subscribed; kill "$(<"$STUB/events-pid")" 2>/dev/null || true; }
        base "$@" ;;
    *) base "$@" ;;
esac
STUB_VX
cat >"$copy/stub/ssh" <<'STUB_SSH'
#!/usr/bin/env bash
# Поверх test-ssh.sh: воркер, который теряет питание, и control с control.toml и virtax-control.
[[ $1 != -G ]] || exit 0
for last; do :; done
clock() { cat "$STUB/clock"; }
case $last in
    *'bash -s -- state'*)
        boot=boot-1
        if [[ -e $STUB/back-at ]]; then
            # Лежащий узел отвечает не сразу: ssh ждёт свой срок.
            (($(clock) >= $(<"$STUB/back-at"))) ||
                { echo $(($(clock) + 10000)) >"$STUB/clock"; echo "Connection timed out" >&2; exit 255; }
            boot=boot-2-$(<"$STUB/back-at")
        fi
        echo "$boot - active" ;;
    *'bash -s -- reboot'*)
        echo "reboot ${*: -2:1}" >>"$STUB/log"
        touch "$STUB/fell"
        now=$(clock)
        if [[ -n ${STUB_FAST:-} ]]; then
            echo $((now + 2000)) >"$STUB/back-at"
        else
            echo $((now + 5000)) >"$STUB/dead-at"
            echo $((now + 20000)) >"$STUB/back-at"
        fi
        echo
        exit 255 ;;
    *control.toml*)
        sed_in=${last//\/etc\/virtax/$STUB}
        sed_in=${sed_in//sudo -n /}
        PATH="$(dirname "$0")/control:$PATH" sh -c "$sed_in" ;;
    *) exec "$(dirname "$0")/ssh-base" "$@" ;;
esac
STUB_SSH
mkdir "$copy/stub/control"
cat >"$copy/stub/control/systemctl" <<'STUB_SYSTEMCTL'
#!/bin/sh
# STUB_RESTART_FAIL — не поднимается: always или once. STUB_SLOW — worker-1 не успел переподключиться: сразу alive, через
# dead_after — dead, ещё через столько секунд снова alive.
[ "$*" = "restart virtax-control" ] || exit 2
value=$(sed -n 's/^dead_after *= *\([0-9]*\).*/\1/p' "$STUB/control.toml")
echo "restart $value" >>"$STUB/log"
if [ -n "${STUB_SLOW:-}" ]; then
    dead=$(($(cat "$STUB/clock") + value * 1000))
    echo "$dead" >"$STUB/dead-at"
    echo "$dead $((dead + STUB_SLOW * 1000))" >"$STUB/slow"
fi
case ${STUB_RESTART_FAIL:-} in
    always) exit 1 ;;
    once) [ -e "$STUB/restart-failed" ] || { : >"$STUB/restart-failed"; exit 1; } ;;
esac
STUB_SYSTEMCTL
cat >"$copy/stub/date" <<'STUB_DATE'
#!/bin/sh
[ "$*" = +%s%3N ] && exec cat "$STUB/clock"
[ "$*" = +%s%6N ] && { echo "$(cat "$STUB/clock")000"; exit 0; }
exec /bin/date "$@"
STUB_DATE
cat >"$copy/stub/sleep" <<'STUB_SLEEP'
#!/bin/sh
t=$(awk -v s="$1" -v t="$(cat "$STUB/clock")" 'BEGIN { printf "%.0f", t + s * 1000 }')
echo "$t" >"$STUB/clock"
# Кластер называет воркер мёртвым; ждём, пока событие дойдёт до скрипта при этих же часах. Замечает он его на 700 мс позже.
if [ -e "$STUB/dead-at" ] && [ "$t" -ge "$(cat "$STUB/dead-at")" ]; then
    rm "$STUB/dead-at"
    echo '{"at":150,"node":"worker-1","to":"dead","what":"node-health"}' >>"$STUB/cluster-events"
    /bin/sleep 0.5
    echo $((t + 700)) >"$STUB/clock"
fi
STUB_SLEEP
cat >"$copy/stub/lazarus-bench" <<'STUB_BENCH'
#!/usr/bin/env bash
# Нагрузка: три клиента отвечают до отказа и, если их не трогать, после Promote. STUB_CLOSE, STUB_QUIET, STUB_STALE —
# «нагрузка:клиент»: оборван, молчит, получил после Promote ответ на старый запрос и молчит. Молчащего, как lazarus-bench,
# ждёт --verify-s настоящих секунд, ssh — дважды: ещё чтение файла vim. STUB_LOSS, STUB_UNREAD — нагрузка с потерей и с
# непрочитанным; STUB_SAME — same у ssh; STUB_EARLY — нагрузка, у которой соединение оборвано ещё до отказа.
kind=$1
shift
if [[ $kind == check ]]; then
    [[ ${1##*/} != "history-${STUB_LOSS:-none}-"* ]] || { echo '{"violations":[{"kind":"LostWrite","key":"k1"}]}'; exit 1; }
    echo '{"violations":[]}'
    exit 0
fi
[[ $1 != --help ]] || exit 0
[[ $kind != postgres ]] || kind=pg
while (($#)); do
    [[ $1 != --history ]] || history=$2
    [[ $1 != --verify-s ]] || verify=$2
    shift
done
echo "$kind --verify-s $verify" >>"$STUB/bench-args"
started=$(<"$STUB/clock")
record() { # КЛИЕНТ ПОСЛАН_МС ОТВЕТ_МС
    printf '{"client":%s,"conn":1,"op":"write","value":"v","key":"k","call_us":%s000,"return_us":%s000,"outcome":"ok"}\n' \
        "$1" "$2" "$3" >>"$history"
}
broken() { # КЛИЕНТ
    echo "{\"client\":$1,\"conn\":1,\"op\":\"closed\",\"value\":\"Connection reset by peer\",\"key\":\"\",\
\"call_us\":1,\"return_us\":1,\"outcome\":\"ok\"}" >>"$history"
}
: >"$history"
for c in 1 2 3; do record "$c" "$(<"$STUB/clock")" "$(<"$STUB/clock")"; done
[[ ${STUB_EARLY:-} != "$kind" ]] || broken 1
finish() {
    local c closed sum=() group=(plain capped no-keepalive) unread=0 same=''
    [[ $kind != ssh ]] || group=(plain plain no-keepalive) same=",\"same\":${STUB_SAME:-true}"
    [[ ${STUB_UNREAD:-} != "$kind" ]] || unread=1
    if [[ ${STUB_QUIET:-} == "$kind":* || ${STUB_STALE:-} == "$kind":* ]]; then
        /bin/sleep "$verify"
        [[ $kind != ssh ]] || /bin/sleep "$verify"
    fi
    for c in 1 2 3; do
        closed=null
        if [[ ${STUB_CLOSE:-} == "$kind:$c" ]]; then
            closed='{"at_us":1,"why":"Connection reset by peer"}'
            broken "$c"
        elif [[ ${STUB_STALE:-} == "$kind:$c" && -e $STUB/promoted ]]; then
            record "$c" "$started" $(($(<"$STUB/promoted") + 1500))
        elif [[ ${STUB_QUIET:-} != "$kind:$c" && -e $STUB/promoted ]]; then
            record "$c" $(($(<"$STUB/promoted") + 1000)) $(($(<"$STUB/promoted") + 1500))
        fi
        sum+=("{\"client\":$c,\"group\":\"${group[c - 1]}\",\"closed\":$closed}")
    done
    (IFS=,; echo "{\"clients\":[${sum[*]}],\"unread\":$unread,\"refused\":{\"count\":0,\"first\":null}$same}")
    exit 0
}
trap finish TERM
while kill -0 "$PPID" 2>/dev/null; do /bin/sleep 0.05; done
STUB_BENCH
cat >"$copy/stub/lazarus" <<'STUB_LAZARUS'
#!/bin/sh
[ "$1" = status ] || exit 2
echo "{\"units\":[${STUB_UNITS:-}],\"now_us\":1}"
STUB_LAZARUS
chmod +x "$copy/stub/vx" "$copy/stub/ssh" "$copy/stub/control/systemctl" "$copy/stub/date" "$copy/stub/sleep" \
    "$copy/stub/lazarus-bench" "$copy/stub/lazarus"
trap 'rm -rf "$copy"' EXIT

# Переживший прогон vx cluster events этой заглушки (tail) замечен.
cat >"$copy/deploy/run/leak.sh" <<'LEAK'
vx cluster events --after 0 --json >/dev/null 2>&1 &
until [[ -s $STUB/events-pid ]]; do /bin/sleep 0.01; done
LEAK
if (trap - EXIT && run deploy/run/leak.sh) 2>/dev/null; then die "vx cluster events пережил прогон незамеченным"; fi
kill "$(<"$copy/state/events-pid")"

# try ИМЯ ПРОВЕРКА ПЕРЕМЕННЫЕ… — свой стенд на случай: они идут разом. ПРОВЕРКА — функция, ей виден report и $copy.
try() (
    trap - EXIT
    name=$1 check=$2
    shift 2
    mkdir -p "$copy/cases/$name"
    cp -r "$copy"/{deploy,stub,.git,.gitignore} "$copy/cases/$name/"
    copy=$copy/cases/$name
    printf 'node = "ctl-0"\nsecret = "ключ кластера"\n%s\n' "${TOML-dead_after = 12}" >"$copy/control.toml"
    # run чистит state, поэтому control.toml кладёт туда обёртка.
    cat >"$copy/start" <<START
#!/bin/sh
cp "$copy/control.toml" "$copy/state/"
exec "\$@"
START
    chmod +x "$copy/start"
    run_in=("$copy/start")
    run deploy/run/exp-2.sh LAZARUS_FAULT_NODES=worker1 LAZARUS_PUBLIC_ADDRESS=192.0.2.100 LAZARUS_DEMO_IMAGE=demo "$@"
    log=$(cat "$copy/state/log" 2>/dev/null || true)
    "$check"
    echo "exp-2, $name: ок"
)
ok() { ((code == 0)) || fail "$name: код не 0"; }
toml_is() { grep -qx "dead_after = $1" "$copy/state/control.toml" || fail "$name: dead_after $(<"$copy/state/control.toml")"; }
tcp=EXP2_PARTS=tcp
alive="Соединения с keepalive переживают смерть воркера: "

whole() {
    local want
    ok
    has "$alive**да**, засчитанных попыток: 5, во всех живы все соединения с keepalive"
    has "- keepalive: живо 20 из 20"
    has "- keepalive с пределом паузы: живо 10 из 10"
    has "- без keepalive: живо 15 из 15"
    has "Часть dead-after не гонялась"
    # dead через 5 с после отказа, начало — ещё через 0,7 с; дальше — цена каждого шага по заглушке; порты — по 10 мс на
    # каждый из трёх. Ответ на запрос после Promote — через 1,5 с после него:
    # 5000 + 700 + 100 + 30 + 300 + 400 + 500 + 30 + 60 + 70 + 1500.
    for want in 1 5; do has "| $want | 5000 | 700 | 100 | 30 | 300 | 400 | 500 | 30 | 60 | 70 |"; done
    has "| redis-1 | 1 | keepalive | живо | 8690 |  |"
    has "незасчитанных попыток (в числа выше не входят): 0"
    [[ $(sort -u "$copy/state/bench-args") == $'pg --verify-s 60\nredis --verify-s 60\nssh --verify-s 60' ]] ||
        fail "сроки нагрузок: $(<"$copy/state/bench-args")"
    has "- lazarus-bench check, pg-3: нарушений 0"
    want=$(awk '/^\| (pg|redis|ssh)-/ { if (NR != last + 1) n++; last = NR } END { print n }' <<<"$report")
    [[ $want == 5 ]] || fail "таблица соединений порвана: кусков $want на 5 попыток"
    has "removed everything labelled"
    all_removed
    # Порядок одной попытки: стоянка и эпохи, отказ, Stop, порты на стоянку, Remove, копия, Create, порты, агент, Promote.
    want=$(awk '/^reboot /{on=1} on' <<<"$log" | awk '
        /^reboot/ { print "reboot" }
        /^machine stop/ { print "stop" }
        /^port route/ { split($5, to, ":"); print "route-" (to[1] == parked ? "parking" : "new") }
        /^machine remove/ { print "remove" }
        /^disk copy/ { print "copy" }
        /^machine create .*--point/ { print "create" }
        /Guard\/Status/ { print "status" }
        /Guard\/Promote/ { print "promote"; exit }' parked="$(awk '/^port route/ { split($5, to, ":"); print to[1]; exit }' \
        <<<"$log")" | uniq -c | awk '{ printf "%s%s ", $2, ($1 > 1 ? "x" $1 : "") }')
    [[ $want == "reboot stop route-parkingx3 remove copy create route-newx3 status promote " ]] ||
        fail "порядок шагов: $want"
    # Стоянка — на другом воркере и до отказа; перед отказом десять точек, и каждая выпущена после готовности.
    [[ ${log%%reboot *} == *"machine create dsk_"*"--name lazarus-parking"*"--on worker-0"* ]] || fail "стоянка"
    want=$(sed '/^reboot /q' <<<"$log" | grep -E '^machine capture|^point wait|Guard/Release' | tail -n 30 |
        awk '{ print ($2 == "call" ? "release" : $2) }' | paste -sd' ')
    [[ $want == "$(printf 'capture wait release %.0s' {1..10} | sed 's/ $//')" ]] || fail "эпохи: $want"
}
closed() { ok; has "$alive**нет** — попытка 1: redis-1, клиент 2 (keepalive с пределом паузы): оборвано: Connection reset"; }
quiet_one() {
    ok
    has "$alive**нет** — попытка 1: ssh-2, клиент 1 (keepalive): молчит после Promote"
    grep -qx 'ssh --verify-s 4' "$copy/state/bench-args" || fail "срок нагрузки: $(<"$copy/state/bench-args")"
}
# uncounted — одна попытка, и она не в счёт: ни в выводе, ни в суммах.
uncounted() {
    ok
    has "Попытка не засчитана: $1"
    has "$alive**не доказано**, засчитанных попыток с живыми соединениями 0 из 5"
    has "- keepalive: живо 0 из 0"
    has "незасчитанных попыток (в числа выше не входят): 1"
}
stalled() { uncounted "после Promote выпуск стоял 20000 мс"; }
unread() { uncounted "redis-1: не всё прочитано"; }
other_shell() { ok; has "$alive**нет** — попытка 1: ssh-2: память оболочки не та"; }
no_events() {
    ((code != 0)) || fail "поток событий умер, а прогон успешен"
    has "поток событий кластера оборвался: смерть воркера не видна"
    has "$alive**не доказано**"
    [[ $report != *A-25* ]] || fail "обрыв потока назван ранним возвращением"
    all_removed
}
# before_fault ПРИЧИНА — прервано до отказа, вывода о соединениях нет.
before_fault() {
    ((code != 0)) || fail "$name: прогон успешен"
    has "$1"
    has "$alive**не доказано**"
    [[ $log != *reboot* ]] || fail "$name: отказ всё равно устроен"
    all_removed
}
closed_early() { before_fault "соединение оборвалось ещё до отказа"; }
not_ready() {
    before_fault "точка эпохи "
    has " не готова ("
    [[ ${log##*machine capture} != *Guard/Release* ]] || fail "$name: выпущено без точки"
}
other_boot() {
    ((code != 0)) || fail "$name: прогон успешен"
    has "машина из точки загрузилась заново: boot_id другой"
    has "$alive**не доказано**"
    [[ $log != *Guard/Promote* ]] || fail "$name: Promote машине с другим boot_id"
    all_removed
}
loss() { ok; has "$alive**нет** — попытка 1: история redis-1: нарушений 1, первое — {\"kind\":\"LostWrite\""; }
bare_closed() {
    ok
    has "- без keepalive: живо 10 из 15"
    has "$alive**да**"
}
early() {
    ok
    has "Попытка не засчитана: воркер вернулся раньше, чем кластер назвал его dead (A-25)."
    has "$alive**не доказано**, засчитанных попыток с живыми соединениями 0 из 5"
    has "незасчитанных попыток (в числа выше не входят): 1"
    [[ $log != *--point* ]] || fail "failover после быстрого возвращения"
    all_removed
}
offline() {
    ((code != 0)) || fail "связь пропала, а прогон успешен"
    has "$alive**не доказано**"
    [[ $report != *"**нет**"* ]] || fail "обрыв связи назван «нет»"
    all_removed
}
unlisted() {
    ((code != 0)) || fail "чужой узел принят"
    [[ $(<"$copy/state/out") == *"'control' is not a worker of the stand"* ]] || fail "$name: не та причина"
    [[ $log != *create* && $log != *reboot* && -z $report ]] || fail "до отказа что-то сделано: $log"
}
refused() { ok; has "$alive**нет** — попытка 1: агент отклонил Promote: error: эпоха не запечатана"; }
plain_no() {
    ok
    has "без стоянки — только для сравнения: все с keepalive живы в 1 попытках"
    [[ $log != *lazarus-parking* ]] || fail "стоянка при EXP2_PARKING=no"
}

deaths="Наименьший dead_after: "
second() {
    ok
    has "Часть tcp не гонялась"
    has "| 3 | 1 | 1 |"
    has "$deaths**5 с** — первое по возрастанию значение без них за 30 мин"
    has "dead_after возвращён: dead_after=12"
    [[ $(grep '^restart' <<<"$log" | paste -sd' ') == "restart 3 restart 5 restart 12" ]] || fail "перезапуски: $log"
    grep -qx 'secret = "ключ кластера"' "$copy/state/control.toml" || fail "control.toml испорчен"
    [[ $report != *"ключ кластера"* ]] || fail "control.toml в файле результата"
    grep -qx 'dead_after=12' "$copy/state/control.toml" || fail "строка не та: $(<"$copy/state/control.toml")"
    all_removed
}
# settled — воркер, не успевший за перезапуском, снова alive раньше замера: смерть не ложная.
settled() {
    ok
    has "$deaths**3 с**"
    toml_is 12
    all_removed
}
not_back() {
    ((code != 0)) || fail "$name: прогон успешен"
    # И с новым значением, и с прежним.
    [[ $(grep -c "error: после перезапуска virtax-control воркер worker-1 не вернулся за 3 с" <<<"$report") == 2 ]] ||
        fail "$name: не назван воркер"
    has "$deaths**не доказано**"
    toml_is 12
    all_removed
}
cut_off() {
    ((code != 0)) || fail "$name: прогон успешен"
    has "поток событий кластера оборвался: ложные смерти не видны"
    has "$deaths**не доказано**"
    toml_is 12
    all_removed
}
# many — точки удаляются каждые 40 снимков: живых не больше 40 на машину.
many() {
    local most
    ok
    has "$deaths**3 с**"
    most=$(sort -n "$copy/state/points-before" | tail -n 1)
    [[ $most == 79 && $(grep -c '^machine capture' <<<"$log") -gt 80 ]] || fail "$name: точек перед снимком до $most"
    all_removed
}
interrupted() {
    ((code == 130)) || fail "$name: код не 130"
    has "$deaths**не доказано**"
    has "dead_after возвращён: dead_after = 12"
    toml_is 12
    all_removed
}
restart_once() {
    ((code != 0)) || fail "перезапуск не удался, а прогон успешен"
    has "virtax-control с dead_after = 3 не перезапустился"
    has "dead_after возвращён: dead_after = 12"
    toml_is 12
    all_removed
}
restart_never() {
    ((code != 0)) || fail "перезапуск не удался, а прогон успешен"
    has "**dead_after не возвращён.** Сделай на control: sudo sed -i 's/^dead_after *=.*/dead_after = 12/' \
/etc/virtax/control.toml && sudo systemctl restart virtax-control"
    all_removed
}
# untouched ПРИЧИНА — отказ до первого действия: control.toml тот же, ничего не создано.
untouched() {
    ((code != 0)) || fail "$name: прогон прошёл"
    [[ $(<"$copy/state/out") == *"$1"* && -z $log && -z $report ]] || fail "$name: не тот отказ или что-то сделано: $log"
    cmp -s "$copy/control.toml" "$copy/state/control.toml" || fail "$name: control.toml изменён"
}
no_line() { untouched "строк dead_after: '0', а нужна одна"; }
commas() { untouched "а не '3,5,8'"; }
fraction() { untouched "а не '2.5'"; }
old_value() { untouched "а там 'dead_after = 12, 5'"; }
protected() {
    ((code != 0)) || fail "защищённые машины не замечены"
    [[ $(<"$copy/state/out") == *"сначала сними защиту:"$'\n'"  mch_7 (db)"* && -z $log ]] || fail "$name: не тот отказ"
}

one=("$tcp" EXP2_RUNS=1)
dead=(EXP2_PARTS=dead-after STUB_WAIT=60000 STUB_FALSE=3)
jobs=()
try целый whole "$tcp" & jobs+=($!)
try оборвано closed "${one[@]}" STUB_CLOSE=redis:2 & jobs+=($!)
# E2E_WAIT_S меньше, чем ждёт молчащая сессия: ждать её им нельзя.
try молчит quiet_one "${one[@]}" STUB_QUIET=ssh:1 EXP2_QUIET_S=4 E2E_WAIT_S=3 & jobs+=($!)
try старый-ответ quiet_one "${one[@]}" STUB_STALE=ssh:1 EXP2_QUIET_S=4 & jobs+=($!)
try сбой-вокруг stalled "${one[@]}" STUB_SEAL_MS=20000 STUB_CLOSE=redis:2 & jobs+=($!)
try не-прочитано unread "${one[@]}" STUB_UNREAD=redis & jobs+=($!)
try другая-оболочка other_shell "${one[@]}" STUB_SAME=false & jobs+=($!)
try события-умерли no_events "${one[@]}" STUB_EVENTS_DIE=1 & jobs+=($!)
try потеря loss "${one[@]}" STUB_LOSS=redis & jobs+=($!)
try без-keepalive bare_closed "$tcp" STUB_CLOSE=redis:3 & jobs+=($!)
try раньше-dead early "${one[@]}" STUB_FAST=1 EXP2_DEAD_WAIT_S=5 & jobs+=($!)
try связь offline "${one[@]}" STUB_OFFLINE=1 & jobs+=($!)
try promote refused "${one[@]}" STUB_REFUSE_PROMOTE=1 & jobs+=($!)
try оборвано-до-отказа closed_early "${one[@]}" STUB_EARLY=redis & jobs+=($!)
try точка-не-готова not_ready "${one[@]}" STUB_STUCK_AT=3 EXP2_READY_TIMEOUT=2 & jobs+=($!)
try другой-boot_id other_boot "${one[@]}" STUB_BOOT=c & jobs+=($!)
try чужой-узел unlisted "$tcp" LAZARUS_FAULT_NODES=control & jobs+=($!)
try без-стоянки plain_no "${one[@]}" EXP2_PARKING=no & jobs+=($!)
TOML='dead_after=12' try ложная-смерть second "${dead[@]}" & jobs+=($!)
TOML='dead_after=12' try не-по-порядку second "${dead[@]}" "EXP2_DEAD_AFTER=8 3 5" & jobs+=($!)
TOML='dead_after=12' try потерянная-машина second "${dead[@]}" LAZARUS_CTRL=https://stand.invalid \
    'STUB_UNITS={"state":"FAILED"}' & jobs+=($!)
TOML='dead_after=12' try отказ-Capture second "${dead[@]}" STUB_FALSE= "STUB_DYING=machine capture" & jobs+=($!)
TOML='dead_after=12' try упавшая-точка second "${dead[@]}" STUB_FALSE= "STUB_DYING=point wait" & jobs+=($!)
try воркер-не-успел settled "${dead[@]}" STUB_FALSE= STUB_SLOW=10 & jobs+=($!)
try воркер-не-вернулся not_back "${dead[@]}" STUB_FALSE= STUB_SLOW=9999 E2E_WAIT_S=3 & jobs+=($!)
try события-оборвались cut_off "${dead[@]}" STUB_FALSE= STUB_EVENTS_CUT=1 & jobs+=($!)
try сорок-снимков many "${dead[@]}" STUB_FALSE= STUB_WAIT=20000 & jobs+=($!)
try обрыв interrupted "${dead[@]}" "STUB_INT=point wait" & jobs+=($!)
try перезапуск-раз restart_once "${dead[@]}" STUB_RESTART_FAIL=once & jobs+=($!)
try перезапуск-никак restart_never "${dead[@]}" STUB_RESTART_FAIL=always & jobs+=($!)
TOML='' try нет-строки no_line "${dead[@]}" & jobs+=($!)
try через-запятую commas "${dead[@]}" EXP2_DEAD_AFTER=3,5,8 & jobs+=($!)
try дробное fraction "${dead[@]}" "EXP2_DEAD_AFTER=2.5 3" & jobs+=($!)
TOML='dead_after = 12, 5' try прежнее-не-целое old_value "${dead[@]}" & jobs+=($!)
try защищённые protected "${dead[@]}" LAZARUS_CTRL=https://stand.invalid 'STUB_UNITS={"state":"PROTECTED","machine":"mch_7","name":"db"},{"state":"FAILED","machine":"mch_8","name":"old"}' & jobs+=($!)
failed=0
for job in "${jobs[@]}"; do wait "$job" || failed=1; done
((failed == 0)) || die "exp-2: есть проваленные случаи"
echo "exp-2: прогон с подставными vx, ssh и lazarus-bench прошёл"

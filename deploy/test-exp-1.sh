#!/usr/bin/env bash
# Прогон deploy/run/exp-1.sh и machine.sh с подставными vx и ssh — это не virtax. Ответы vx — из testdata/vx (дословные),
# меняются только id. Часы подставные: date и sleep из папки заглушек, поэтому доля защиты известна заранее.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"
need_cmd jq git timeout

copy=$(mktemp -d)
trap 'rm -rf "$copy"' EXIT
cp -r "$ROOT/deploy" "$copy/"
mkdir "$copy/stub" "$copy/state"
printf '/stub/\n/state/\n' >"$copy/.gitignore"
git -C "$copy" init -q
git -C "$copy" add .gitignore deploy
git -C "$copy" -c user.name=t -c user.email=t@example.com commit -q -m t

cat >"$copy/stub/date" <<'STUB_DATE'
#!/bin/sh
[ "$*" = +%s%3N ] && exec cat "$STUB/clock"
exec /bin/date "$@"
STUB_DATE
cat >"$copy/stub/sleep" <<'STUB_SLEEP'
#!/bin/sh
awk -v s="$1" -v t="$(cat "$STUB/clock")" 'BEGIN { printf "%.0f\n", t + s * 1000 }' >"$STUB/clock"
STUB_SLEEP
cat >"$copy/stub/ssh" <<'STUB_SSH'
#!/bin/sh
[ "$1" != -G ] || exit 0
for last; do :; done
case $last in
    *'uname -n'*) echo stand-node ;;
    *installed-server-version-control*) echo 0.1.18 ;;
    *'echo "ядро'*) echo "ядро 6.17.0" ;;
    # Шапка — строка из программы virtax-control, строки слоёв ненастоящие: скрипт их только считает.
    *'virtax-control '*) printf 'LAYER\tIS\tWHOLE\tSEGMENTS\nодин\nдва\n' ;;
    *journalctl*) echo 'Forget([Memory(…)])' ;;
esac
STUB_SSH
cat >"$copy/stub/vx" <<'STUB_VX'
#!/usr/bin/env bash
set -eu
data=$STUB_DATA
echo "$*" >>"$STUB/log"
tick() { echo $(($(cat "$STUB/clock") + $1)) >"$STUB/clock"; }
count() { local n=$(($(cat "$STUB/n-$1" 2>/dev/null || echo 0) + 1)); echo $n >"$STUB/n-$1"; echo $n; }
# new ВИД ФАЙЛ — ответ из файла с новым id; объект считается живым.
new() {
    local id
    id=$1_$(count id)
    touch "$STUB/live/$id"
    jq --arg id "$id" --arg on "${on:-worker-1}" '.id = $id | if .on then .on = $on else . end' "$data/$2.out"
}
# list ВИД КЛЮЧ ФАЙЛ — в ответе только живые объекты этого вида.
list() {
    local ids
    ids=$(find "$STUB/live" -name "$1_*" -printf '%f\n')
    jq --arg ids "$ids" --arg key "$2" \
        '.[$key][0] as $one | {($key): [$ids | split("\n")[] | select(. != "") as $id | $one | .id = $id]}' "$data/$3.out"
}
gone() { rm "$STUB/live/$1"; }
on=''
args=("$@")
for ((i = 0; i < ${#args[@]}; i++)); do [[ ${args[i]} != --on ]] || on=${args[i + 1]}; done
case "$1 $2" in
    "cluster version") cat "$data/cluster-version.out" ;;
    "cluster pool") tick 1000; cat "$data/cluster-pool.out" ;;
    "cluster events") cat "$data/events-failover.out" ;;
    "node list") cat "$data/node-list-cluster.out" ;;
    "network create") new net network-create ;;
    "network remove") gone "$3" ;;
    "disk from-image") new dsk disk-from-image ;;
    "disk copy") new dsk disk-copy ;;
    "disk wait") cat "$data/disk-wait.out" ;;
    "disk remove") gone "$3" ;;
    "machine create")
        [[ -z ${STUB_DIE:-} ]] || { cat "$data/disk-copy-not-ready.err" >&2; exit 4; }
        new mch machine-create ;;
    "machine get") cat "$data/machine-get-running.out" ;;
    "machine stop") cat "$data/machine-stop.out" ;;
    "machine wait") cat "$data/machine-wait-stopped.out" ;;
    "machine remove") gone "$3" ;;
    "machine list") list mch machines machine-list ;;
    "machine capture")
        n=$(count capture)
        out=$(new pnt machine-capture)
        [[ $n != "${STUB_STUCK_AT:-}" ]] || jq -r .id <<<"$out" >"$STUB/stuck"
        echo "$out" ;;
    "machine exec")
        case ${*: -1} in
            *'info stats'*) echo "total_commands_processed:$(($(count info) * 1000))" ;;
            *lpop*) printf '45000000\n31000000\n' ;;
        esac ;;
    "point wait")
        [[ $3 != "$(cat "$STUB/stuck" 2>/dev/null)" ]] || exec /bin/sleep 20
        tick 200
        cat "$data/point-wait.out" ;;
    "point get") cat "$data/point-wait.out" ;;
    "point remove") tick 100; gone "$3" ;;
    "point list") list pnt points point-list ;;
    "point pin") ;;
    "port allocate") new prt port-allocate ;;
    "port release") gone "$3" ;;
    *) echo "заглушка не знает: $*" >&2; exit 2 ;;
esac
STUB_VX
chmod +x "$copy/stub/"*

# run СКРИПТ [ПЕРЕМЕННЫЕ…] — чистое окружение и пустой стенд; отчёт в $report, код в $code.
run() {
    local script=$1
    shift
    rm -rf "$copy/results" "$copy/state"
    mkdir -p "$copy/state/live"
    echo 1000000 >"$copy/state/clock"
    code=0
    env -i PATH="$copy/stub:$PATH" HOME="$copy" STUB="$copy/state" STUB_DATA="$copy/deploy/run/testdata/vx" \
        VIRTAX_API=https://stand.invalid VIRTAX_API_KEY=x LAZARUS_LAYOUT=cluster LAZARUS_CONTROL_SSH=u@c \
        LAZARUS_WORKER1_SSH=u@w1 LAZARUS_WORKER2_SSH=u@w2 "$@" bash "$copy/$script" >"$copy/state/out" 2>&1 || code=$?
    report=$(cat "$copy"/results/*.md 2>/dev/null || true)
}
has() { [[ $report == *"$1"* ]] || die "в файле результата нет '$1' (код $code): $report $(<"$copy/state/out")"; }
all_removed() {
    local left
    left=$(ls "$copy/state/live")
    [[ -z $left ]] || die "не убрано: $left"
}

small=(EXP1_MEMORY=256M EXP1_CHAIN_LIMIT=8 EXP1_GENERATIONS=2 EXP1_EPOCHS=3 EXP1_FULL_EVERY=2 EXP1_OBSERVE=2
    EXP1_CONCURRENT=2)

# Известные данные. Точка готова 200 мс, удаление 100 мс, замер 1000 мс (не в счёт), пауза слияния 1 с, период 250 мс.
# Поколение с базовой: 2×250 + окно (2×100 + 1000 + 200) + удаление старой базы 100 = 2000. Полная: 2×250 + окно
# (3×100 + 1000 + 200) = 2000. Окна 1400 + 1500 из 4000 мс — защищено 27,5 %.
run deploy/run/exp-1.sh "${small[@]}"
((code == 0)) || die "подставной прогон: код $code: $(<"$copy/state/out")"
has "Отказа нет: 8 снимков"
has "| 1 | с-базовой | 1400 | 1 |"
has "| 2 | полная | 1500 | 1 |"
has "Время под нагрузкой без замеров: 4000 мс, окна: 2900 мс. **Доля защищённого времени: 27.5%**"
has "полных компактификаций: 1."
has "| 0 | 200 | ready | 45 | 0 | 68719476736 | 2 |"
has "- 256M: нет — параметры меньше плана; доля 27.5% меньше 90%"
has "итог: успех"
all_removed

# Пятая точка подряд не становится готовой: файл называет номер, а прогон идёт дальше.
run deploy/run/exp-1.sh "${small[@]}" STUB_STUCK_AT=5 EXP1_READY_TIMEOUT=1
((code == 0)) || die "отказ на 5-м: код $code: $(<"$copy/state/out")"
has "**Отказ на 5-м Capture** (not-ready): не готова за 1 с"
has "| 4 | 0 | 200 | ready |"
has "| 5 | 0 | - | not-ready |"
[[ $report != *"| 6 | 0 | 200 |"* ]] || die "серия не остановилась на отказе: $report"
has "Следующий Capture: ready"
all_removed

# Отказ внутри окна считается отдельно: 8 + 1 снимков серии, 2 разом, база, 2 эпохи — окно первого поколения 15-е.
run deploy/run/exp-1.sh "${small[@]}" STUB_STUCK_AT=15 EXP1_READY_TIMEOUT=1
has "**Отказ**: поколение 1, ВНУТРИ окна (с-базовой)"
has "- 256M: нет — поколение 1, ВНУТРИ окна"
all_removed

# Сломанный vx: провал, а не пустой успех, и созданное до него убрано.
run deploy/run/exp-1.sh "${small[@]}" STUB_DIE=1
((code != 0)) || die "прогон без машины прошёл"
has "итог: ПРОВАЛ"
all_removed

# Обвязка, которой exp-1 не пользуется: адрес, публичный порт, машина из точки на другом воркере.
cat >"$copy/deploy/run/probe.sh" <<'PROBE'
# shellcheck shell=bash
. "$(dirname "$0")/machine.sh"
result_start probe
machine_init
net=$(net_create)
machine=$(redis_up 256M "$net" worker-1 10.140.0.50 | jq -r .id)
port_open "$machine" 6379 >/dev/null
capture "$machine" 5
machine_drop "$machine"
redis_from_point "$CAPTURE_ID" worker-2 10.140.0.60 >/dev/null
PROBE
run deploy/run/probe.sh
((code == 0)) || die "probe: код $code: $(<"$copy/state/out")"
all_removed
calls=$(<"$copy/state/log")
for want in "--net eth0=net_1:10.140.0.50" "--on worker-2" "--point pnt_" \
    "--net eth0=net_929ebb80f664859d1990:10.140.0.60" "disk copy dsk_65fb3ac3423549db9798" "--to mch_" \
    "machine list --label lazarus-run=" "point list --label lazarus-run="; do
    [[ $calls == *"$want"* ]] || die "probe: не было '$want': $calls"
done
echo "exp-1: прогон с подставным vx прошёл"

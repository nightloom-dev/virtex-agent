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
    *journalctl*)
        awk -v t="$(cat "$STUB/clock")" -v s="${STUB_JOURNAL_MS:-0}" 'BEGIN { printf "%.0f\n", t + s }' >"$STUB/clock"
        echo 'Forget([Memory(…)])' ;;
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
# Списки дисков, сетей и портов не сняты с настоящего vx: собраны по образцу машин и точек из ответов на создание.
list() {
    local ids
    ids=$(find "$STUB/live" -name "$1_*" -printf '%f\n')
    jq -n --arg ids "$ids" --arg key "$2" '{($key): [$ids | split("\n")[] | select(. != "") | {id: .}]}'
}
gone() { [[ $1 == ${STUB_KEEP:-none}_* ]] || rm "$STUB/live/$1"; }
# Ctrl-C, пока vx отвечает на создание: объект уже есть, ответ не дошёл.
interrupt() { [[ $1 != "${STUB_INT:-}" ]] || { new "$2" "$3" >/dev/null; kill -INT 0; }; }
on=''
args=("$@")
for ((i = 0; i < ${#args[@]}; i++)); do [[ ${args[i]} != --on ]] || on=${args[i + 1]}; done
case "$1 $2" in
    "network create") interrupt "$1 $2" net network-create ;;
    "disk from-image") interrupt "$1 $2" dsk disk-from-image ;;
    "disk copy") interrupt "$1 $2" dsk disk-copy ;;
esac
case "$1 $2" in
    "cluster version") cat "$data/cluster-version.out" ;;
    "cluster pool")
        tick 1000
        jq --argjson size "${STUB_POOL:-343597383680}" --argjson reserve "${STUB_RESERVE:-68719476736}" \
            '.volumes[0].size = $size | .reserve = $reserve' "$data/cluster-pool.out" ;;
    "cluster events") cat "$data/events-failover.out" ;;
    "node list") cat "$data/node-list-cluster.out" ;;
    "network create") new net network-create ;;
    "network remove") gone "$3" ;;
    "disk from-image") new dsk disk-from-image ;;
    "disk copy") new dsk disk-copy ;;
    "disk wait") cat "$data/disk-wait.out" ;;
    "disk remove") gone "$3" ;;
    "disk list") list dsk disks ;;
    "network list") list net networks ;;
    "port list") list prt ports ;;
    "machine create")
        [[ -z ${STUB_DIE:-} ]] || { cat "$data/disk-copy-not-ready.err" >&2; exit 4; }
        # диск в ответе — тот, что назвали.
        new mch machine-create | jq --arg disk "$3" '(.shape.devices[] | select(.name == "boot")).disk = $disk' ;;
    "machine get") cat "$data/machine-get-running.out" ;;
    "machine stop") cat "$data/machine-stop.out" ;;
    "machine wait") cat "$data/machine-wait-stopped.out" ;;
    "machine update") ;;
    "machine remove")
        gone "$3"
        # Failover во время уборки: машина появляется, когда прошлый список уже прочитан.
        [[ -z ${STUB_LATE:-} || -e $STUB/late ]] || { touch "$STUB/late"; new mch machine-create >/dev/null; } ;;
    "machine list") list mch machines ;;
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
    "point get")
        # pinned — поле из крейта virtax 0.1.18 (src/json.rs), с настоящего vx не снято.
        jq --argjson on "${STUB_PINNED:-[\"worker-0\"]}" '.pinned = {on: $on, workers: 1, waiting: "fetching"}' \
            "$data/point-wait.out" ;;
    "point remove") tick 100; gone "$3" ;;
    "point list") list pnt points ;;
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
    # Своя группа процессов: заглушка изображает Ctrl-C сигналом всей группе.
    setsid -w env --default-signal=INT -i PATH="$copy/stub:$PATH" HOME="$copy" STUB="$copy/state" STUB_DATA="$copy/deploy/run/testdata/vx" \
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
    EXP1_CONCURRENT=2 EXP1_MERGE_WAIT=1)

# Известные данные. Точка готова 200 мс, удаление 100 мс, выдержка 1 с, период 250 мс; замеры (1000 мс) и журнал не в
# счёт. Эпоха 2: 200 + 50 = 250; эпоха 3: 200 + удаление прошлой 100 = 300. Окно с базовой: 100 + 1000 + 200 = 1300,
# потом 100 на старую базу. Полное: 200 + 1000 + 200 = 1400. Всего 550 + 1300 + 100 + 550 + 1400 = 3900 мс, окна 2700:
# защищено 30,7 %. Чтение журнала по 1 с долю менять не должно.
run deploy/run/exp-1.sh "${small[@]}" STUB_JOURNAL_MS=1000
((code == 0)) || die "подставной прогон: код $code: $(<"$copy/state/out")"
has "Отказа нет: 8 снимков"
has "Пауза гостя до первого снимка (фон: старт Redis и нагрузки): 45 мс"
has "| 1 | с-базовой | 100 | 1000 | 200 | 1300 | 1 |"
has "| 2 | полная | 200 | 1000 | 200 | 1400 | 1 |"
has "Время под нагрузкой без замеров: 3900 мс, окна: 2700 мс. **Доля защищённого времени: 30.7%**"
has "полных компактификаций: 1."
has "| 0 | 200 | ready | 45 | 0 | 68719476736 | 2 |"
has "- 256M, выдержка 1 с: нет — параметры не по плану: EXP1_GENERATIONS EXP1_EPOCHS; доля 30.7% меньше 90%"
has "- 256M: нет"
has "**Закреплено на worker-0 за "
has "итог: успех"
has "убрано всё с меткой"
all_removed
# Диск машины убирается сразу после серии, а не в конце прогона.
calls=$(<"$copy/state/log")
[[ $calls == *"machine update mch_"*"--label lazarus.protect=off"*"machine stop mch_"*"disk remove dsk_"*"network list"* ]] ||
    die "машина и диск серии убраны не так: $calls"

# Незакрытое окно входит в долю. Отказ внутри окна: 8 + 1 снимков серии, 2 разом, база, 2 эпохи — окно 15-е.
# До него 550 мс эпох, окно 100 + 1000 + срок 1 с (по подставным часам 0) = 1100 мс из 1650.
run deploy/run/exp-1.sh "${small[@]}" STUB_STUCK_AT=15 EXP1_READY_TIMEOUT=1
has "**Отказ**: поколение 1, ВНУТРИ окна (с-базовой)"
has "| 1 | с-базовой | 100 | 1000 | не закрылось | 1100 | - |"
has "окна: 1100 мс. **Доля защищённого времени: 33.3%**"
has "- 256M, выдержка 1 с: нет — поколение 1, ВНУТРИ окна"
all_removed

# «Да» возможно и при готовности 200 мс — выдержка подбирается. Весь план — это 1200 эпох и минуты, поэтому здесь копия
# скрипта с планом в 2 поколения по 15 эпох. Поколение — 13 эпох по 300 мс и одна 250, окно с базовой — 100 + выдержка +
# 200 и ещё 100 на старую базу, полное — 200 + выдержка + 200. Всего 9100 мс и две выдержки: с нулевой окна 700 мс.
sed -e 's/EXP1_GENERATIONS >= 15/EXP1_GENERATIONS >= 2/' -e 's/EXP1_EPOCHS == 40/EXP1_EPOCHS == 15/' \
    "$copy/deploy/run/exp-1.sh" >"$copy/deploy/run/exp-1-small.sh"
run deploy/run/exp-1-small.sh EXP1_MEMORY=256M EXP1_CHAIN_LIMIT=1 EXP1_CONCURRENT=1 EXP1_OBSERVE=0 EXP1_GENERATIONS=2 \
    EXP1_EPOCHS=15 EXP1_FULL_EVERY=2 "EXP1_MERGE_WAIT=1 0" STUB_PINNED='[]' EXP1_PIN_TIMEOUT=2
has "- 256M, выдержка 1 с: нет — доля 75.6% меньше 90%"
has "- 256M, выдержка 0 с: да — 2 поколений без отказа, доля 92.3%"
has "- 256M: да (выдержки, с: 0)"
has "**Не закончено за 2 с**, waiting: fetching"
all_removed
# Редкие эпохи и поколение длиннее 40 «да» не дают: оба названы среди отличий от плана.
run deploy/run/exp-1.sh "${small[@]}" EXP1_EPOCH_MS=2000 EXP1_EPOCHS=41
has "- 256M, выдержка 1 с: нет — параметры не по плану: EXP1_GENERATIONS EXP1_EPOCHS EXP1_EPOCH_MS"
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

# Мало места в пуле: до машины дело не доходит, названы оба числа.
run deploy/run/exp-1.sh "${small[@]}" STUB_POOL=68719476736
((code != 0)) || die "прогон без места в пуле прошёл"
[[ $(<"$copy/state/out") == *"в пуле свободно 0 МиБ, а на 18 эпох нужно 1152 МиБ"* ]] || die "нет чисел о пуле: $(<"$copy/state/out")"
has "итог: ПРОВАЛ"
[[ $(<"$copy/state/log") != *"machine create"* ]] || die "машина создана без места в пуле"
all_removed

# Выданное воркеру, но не занятое — свободное место: всё роздано, а запас нулевой — прогон идёт.
run deploy/run/exp-1.sh "${small[@]}" STUB_POOL=68719476736 STUB_RESERVE=0
((code == 0)) || die "место, выданное впрок, не сочтено свободным: $(<"$copy/state/out")"
all_removed

# Сломанный vx: провал, а не пустой успех, и созданное до него убрано.
run deploy/run/exp-1.sh "${small[@]}" STUB_DIE=1
((code != 0)) || die "прогон без машины прошёл"
has "итог: ПРОВАЛ"
all_removed

# Ctrl-C, пока vx отвечает на создание: id не получен, объект находится по метке.
for stop in "network create" "disk from-image" "disk copy"; do
    run deploy/run/exp-1.sh "${small[@]}" "STUB_INT=$stop"
    ((code == 130)) || die "Ctrl-C на '$stop': код $code: $(<"$copy/state/out")"
    has "убрано всё с меткой"
    all_removed
done

# Машина, появившаяся во время уборки, уходит следующим кругом; неудаляемое — это не «убрано».
run deploy/run/exp-1.sh "${small[@]}" STUB_LATE=1
((code == 0)) || die "поздняя машина: код $code: $(<"$copy/state/out")"
all_removed
run deploy/run/exp-1.sh "${small[@]}" STUB_KEEP=net
((code != 0)) || die "неубранная сеть не заметна"
has "не всё убрано"
[[ $report != *"убрано всё с меткой"* ]] || die "сказано «убрано», а сеть осталась: $report"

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
    "port list --label lazarus-run=" "machine list --label lazarus-run=" "point list --label lazarus-run=" \
    "disk list --label lazarus-run=" "network list --label lazarus-run="; do
    [[ $calls == *"$want"* ]] || die "probe: не было '$want': $calls"
done
echo "exp-1: прогон с подставным vx прошёл"

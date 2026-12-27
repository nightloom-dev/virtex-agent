# shellcheck shell=bash
# Подставной стенд для test-exp-*.sh, это не virtax: копия deploy в своём git, вместо vx и ssh — test-vx.sh и test-ssh.sh.
# Ответы vx и строки журналов воркера — из run/testdata/vx (дословные), меняются только id.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/run/lib.sh"
need_cmd jq git timeout

copy=$(mktemp -d)
trap 'rm -rf "$copy"' EXIT
cp -r "$ROOT/deploy" "$copy/"
mkdir "$copy/stub" "$copy/state"
cp "$ROOT/deploy/test-vx.sh" "$copy/stub/vx"
cp "$ROOT/deploy/test-ssh.sh" "$copy/stub/ssh"
# Сколько точек занимают место: живые и те, что удалили не раньше STUB_DRAIN мс назад — virtax отдаёт его не сразу.
cat >"$copy/stub/held" <<'STUB_HELD'
#!/bin/sh
{
    find "$STUB/live" -name 'pnt_*'
    awk -v now="$(cat "$STUB/clock")" -v drain="${STUB_DRAIN:-0}" '$1 + drain > now' "$STUB/journal"
} | wc -l
STUB_HELD
chmod +x "$copy/stub/held"
printf '/stub/\n/state/\n' >"$copy/.gitignore"
git -C "$copy" init -q
git -C "$copy" add .gitignore deploy
git -C "$copy" -c user.name=t -c user.email=t@example.com commit -q -m t

# events_alive PID — под этим номером всё ещё vx cluster events этого стенда, а не чужой процесс: pid_max мал. Заглушки
# держат подписку тремя командами (test-vx.sh, test-exp-2.sh, test-exp-4.sh), а такие же есть у соседних случаев.
events_alive() {
    local cmd
    cmd=$(tr '\0' ' ' 2>/dev/null <"/proc/$1/cmdline") || return
    [[ $cmd == "/bin/sleep 600 " || $cmd == *"/stub/vx cluster events "* || $cmd == "tail "*"/cluster-events " ]] &&
        grep -qzxF "STUB=$copy/state" "/proc/$1/environ" 2>/dev/null
}

# run СКРИПТ [ПЕРЕМЕННЫЕ…] — чистое окружение и пустой стенд; отчёт в $report, код в $code. Следить за событиями после
# прогона некому. run_in — чем запускать, если не просто так.
run_in=()
run() {
    local script=$1
    shift
    rm -rf "$copy/results" "$copy/state"
    mkdir -p "$copy/state/live" "$copy/state/tmp"
    echo 1000000 >"$copy/state/clock"
    : >"$copy/state/journal"
    : >"$copy/state/worker-log"
    code=0
    # Своя группа процессов: заглушка изображает Ctrl-C сигналом всей группе.
    "${run_in[@]}" setsid -w env --default-signal=INT -i PATH="$copy/stub:$PATH" HOME="$copy" STUB="$copy/state" \
        TMPDIR="$copy/state/tmp" STUB_DATA="$copy/deploy/run/testdata/vx" VIRTAX_API=https://stand.invalid \
        VIRTAX_API_KEY=x \
        LAZARUS_LAYOUT=cluster LAZARUS_CONTROL_SSH=u@c LAZARUS_WORKER1_SSH=u@w1 \
        LAZARUS_WORKER2_SSH=u@w2 STUB_WHY="$why" "$@" bash "$copy/$script" >"$copy/state/out" 2>&1 || code=$?
    report=$(cat "$copy"/results/*.md 2>/dev/null || true)
    if [[ -e $copy/state/events-pid ]] && events_alive "$(<"$copy/state/events-pid")"; then
        die "vx cluster events пережил прогон"
    fi
}
# Почему точка не готова — слова virtax; late N [СРОК_С] — что говорит скрипт об N-й неготовой точке прогона.
why="has not gone through yet, and is tried again: its memory on this worker has 64 layers, as many as a region may \
have, and cannot be frozen once more"
late() { echo "не готова за ${2:-1} с: its capture as point $(sed -n "$1p" "$copy/state/stuck") $why"; }
fail() { die "$* (код $code): $report $(<"$copy/state/out")"; }
has() { [[ $report == *"$1"* ]] || fail "в файле результата нет '$1'"; }
all_removed() {
    local left
    left=$(ls "$copy/state/live")
    [[ -z $left ]] || fail "не убрано: $left"
}

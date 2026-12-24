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
printf '/stub/\n/state/\n' >"$copy/.gitignore"
git -C "$copy" init -q
git -C "$copy" add .gitignore deploy
git -C "$copy" -c user.name=t -c user.email=t@example.com commit -q -m t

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
    code=0
    # Своя группа процессов: заглушка изображает Ctrl-C сигналом всей группе.
    "${run_in[@]}" setsid -w env --default-signal=INT -i PATH="$copy/stub:$PATH" HOME="$copy" STUB="$copy/state" \
        TMPDIR="$copy/state/tmp" STUB_DATA="$copy/deploy/run/testdata/vx" VIRTAX_API=https://stand.invalid \
        VIRTAX_API_KEY=x \
        LAZARUS_LAYOUT=cluster LAZARUS_CONTROL_SSH=u@c LAZARUS_WORKER1_SSH=u@w1 \
        LAZARUS_WORKER2_SSH=u@w2 "$@" bash "$copy/$script" >"$copy/state/out" 2>&1 || code=$?
    report=$(cat "$copy"/results/*.md 2>/dev/null || true)
    if [[ -e $copy/state/events-pid ]] && kill -0 "$(<"$copy/state/events-pid")" 2>/dev/null; then
        die "vx cluster events пережил прогон"
    fi
}
fail() { die "$* (код $code): $report $(<"$copy/state/out")"; }
has() { [[ $report == *"$1"* ]] || fail "в файле результата нет '$1'"; }
all_removed() {
    local left
    left=$(ls "$copy/state/live")
    [[ -z $left ]] || fail "не убрано: $left"
}

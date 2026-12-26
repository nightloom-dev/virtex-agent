#!/usr/bin/env bash
# just film — окна для съёмки видео по docs/state/VIDEO.md: tmux со своим сокетом, команды уже набраны, Enter жмёт человек.
# Нет стенда — окна всё равно откроются, а чего не хватает, написано в нижнем. Адресов и ключей в набранном нет: только имена
# переменных. Закрыть: tmux -L lazarus-film kill-server.
set -euo pipefail
cd "$(dirname "$0")/../.."
unset TMUX
export PATH=$PWD/target/release:$PATH # lazarus и lazarus-bench, как в unit.sh
tm() { tmux -L lazarus-film -f /dev/null "$@"; }

missing=()
for program in tmux just ssh jq vx lazarus lazarus-bench; do
    command -v "$program" >/dev/null || missing+=("program $program")
done
for name in VIRTAX_API VIRTAX_API_KEY LAZARUS_CTRL LAZARUS_TOKEN LAZARUS_LAYOUT LAZARUS_FAULT_NODES \
    LAZARUS_PUBLIC_ADDRESS LAZARUS_DEMO_IMAGE LAZARUS_CONTROL_SSH LAZARUS_CONTROL_AT LAZARUS_INGRESS_AT \
    LAZARUS_WORKER1_SSH LAZARUS_WORKER1_AT LAZARUS_WORKER2_SSH LAZARUS_WORKER2_AT; do
    [[ -n ${!name:-} ]] || missing+=("variable $name")
done
[[ " ${missing[*]}" != *" program tmux"* ]] || { echo "error: tmux is not installed" >&2 && exit 1; }

shell=(env "PS1=\$ " bash --norc --noprofile)
# type ОКНО ТЕКСТ — набрать, не запуская.
type() { tm send-keys -t "$1" -l -- "$2"; }

tm kill-server 2>/dev/null || true
for _ in {1..25}; do # прежний сервер выходит не сразу, и новая сессия попадает на него
    vim=$(tm new-session -dP -F '#{pane_id}' -s film -x 200 -y 56 "${shell[@]}" 2>/dev/null) && break
    sleep 0.2
done
[[ -n $vim ]] || { echo "error: tmux did not start" >&2 && exit 1; }
tm set-option -g status off
# Стереть окно под курсором: just demo печатает публичный адрес. Окну с ssh — ещё Ctrl-L: vim, если нажат Esc, перерисует
# экран. Окну показа его слать нельзя: bash прочтёт его после показа и сотрёт итог.
tm bind-key -n F12 send-keys -R '\;' clear-history '\;' \
    if-shell -F '#{==:#{pane_current_command},ssh}' 'send-keys C-l'
tm set-option -g pane-border-status top
tm set-option -g pane-border-format ' #{@title} '
log=$(tm split-window -dP -F '#{pane_id}' -v -l 9 -t "$vim" "${shell[@]}")
wire=$(tm split-window -dP -F '#{pane_id}' -h -l 50% -t "$log" "${shell[@]}")
board=$(tm split-window -dP -F '#{pane_id}' -h -l 50% -t "$vim" "${shell[@]}")
demo=$(tm split-window -dP -F '#{pane_id}' -v -l 50% -t "$vim" "${shell[@]}")
tm set-option -p -t "$vim" @title "vim over SSH, inside the machine"
tm set-option -p -t "$demo" @title "just demo"
tm set-option -p -t "$board" @title "lazarus dashboard"
tm set-option -p -t "$log" @title "worker2: packets it holds"
tm set-option -p -t "$wire" @title "ingress: packets that came from worker2"
type "$demo" "just demo --fill 500 --wait --keep"
type "$board" "lazarus dashboard"
if ((${#missing[@]})); then
    type "$log" "# no stand yet, missing: $(printf '%s, ' "${missing[@]}")"
else
    # Сцена 4: после первого отказа машина на worker2.
    # shellcheck disable=SC2016 # на экране — имена переменных, а не адреса
    type "$log" 'ssh $LAZARUS_WORKER2_SSH sudo tail -f /var/lib/virtax/services/host/lazarus-host/log | grep --line-buffered locked'
    # С -v и -w tcpdump показывает только счётчик.
    # shellcheck disable=SC2016
    type "$wire" 'ssh $LAZARUS_CONTROL_SSH "sudo tcpdump -v -i any -w /dev/null udp port 6082 and src host $LAZARUS_WORKER2_AT"'
fi
tm select-pane -t "$vim"
[[ -t 0 ]] || exit 0
exec tmux -L lazarus-film attach

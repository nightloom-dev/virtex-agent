#!/usr/bin/env bash
# just film — окна для съёмки видео по docs/state/VIDEO.md: tmux со своим сокетом, команды уже набраны, Enter жмёт человек.
# Нет стенда — окна всё равно откроются, а чего не хватает, написано в нижнем. Адресов и ключей в набранном нет: только имена
# переменных. Закрыть: tmux -L lazarus-film kill-server.
set -euo pipefail
cd "$(dirname "$0")/../.."
unset TMUX
tm() { tmux -L lazarus-film -f /dev/null "$@"; }

missing=()
for program in tmux just ssh jq vx lazarus lazarus-bench; do
    command -v "$program" >/dev/null || missing+=("program $program")
done
for name in VIRTAX_API VIRTAX_API_KEY LAZARUS_CTRL LAZARUS_TOKEN LAZARUS_FAULT_NODES LAZARUS_PUBLIC_ADDRESS \
    LAZARUS_DEMO_IMAGE LAZARUS_WORKER1_SSH; do
    [[ -n ${!name:-} ]] || missing+=("variable $name")
done
[[ " ${missing[*]}" != *" program tmux"* ]] || { echo "error: tmux is not installed" >&2 && exit 1; }

shell=(env "PS1=\$ " bash --norc --noprofile)
# type ОКНО ТЕКСТ — набрать, не запуская.
type() { tm send-keys -t "$1" -l -- "$2"; }

tm kill-server 2>/dev/null || true
vim=$(tm new-session -dP -F '#{pane_id}' -s film -x 200 -y 56 "${shell[@]}")
tm set-option -g status off
tm bind-key -n F12 send-keys -R '\;' clear-history # стереть окно под курсором: just demo печатает публичный адрес
tm set-option -g pane-border-status top
tm set-option -g pane-border-format ' #{@title} '
log=$(tm split-window -dP -F '#{pane_id}' -v -l 9 -t "$vim" "${shell[@]}")
board=$(tm split-window -dP -F '#{pane_id}' -h -l 50% -t "$vim" "${shell[@]}")
demo=$(tm split-window -dP -F '#{pane_id}' -v -l 50% -t "$vim" "${shell[@]}")
tm set-option -p -t "$vim" @title "vim over SSH, inside the machine"
tm set-option -p -t "$demo" @title "just demo"
tm set-option -p -t "$board" @title "lazarus dashboard"
tm set-option -p -t "$log" @title "worker1: packets it holds"
type "$demo" "just demo --fill 500 --wait"
type "$board" "lazarus dashboard"
if ((${#missing[@]})); then
    type "$log" "# no stand yet, missing: $(printf '%s, ' "${missing[@]}")"
else
    # shellcheck disable=SC2016 # на экране — имя переменной, а не адрес
    type "$log" 'ssh $LAZARUS_WORKER1_SSH sudo tail -f /var/lib/virtax/services/host/lazarus-host/log'
fi
tm select-pane -t "$vim"
[[ -t 0 ]] || exit 0
exec tmux -L lazarus-film attach

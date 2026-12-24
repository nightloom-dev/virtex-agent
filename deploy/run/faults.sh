# shellcheck shell=bash
# Отказы для экспериментов, e2e, demo и chaos: перезагрузка узла, обрыв его сети, смерть процесса машины. Подключать
# сразу после machine.sh, до result_start: уборка ждёт узлов раньше, чем берётся за машины на них. Роняет только
# воркеры из LAZARUS_FAULT_NODES (ADR-0007). Функции и пределы — в deploy/run/README.md.
: "${FAULT_SILENCE_S:=3}" # после стольких секунд тишины узел считается упавшим
: "${FAULT_BACK_S:=600}"  # сколько уборка ждёт узел, который ещё не вернулся

# on_node УЗЕЛ КОМАНДА… — faults-node.sh на узле. Узел замолчал — ssh кончает с кодом 255 сразу, а не через минуты.
on_node() {
    # shellcheck disable=SC2034 # читает ssh_node
    local -a SSH_OPTIONS=(-o ServerAliveInterval=1 -o "ServerAliveCountMax=$((FAULT_SILENCE_S - 1))")
    ssh_node "$1" "sudo -n bash -s -- ${*:2}" <"$ROOT/deploy/run/faults-node.sh"
}

fault_allowed() {
    [[ " $LAZARUS_FAULT_NODES " == *" $1 "* ]] ||
        die "ронять узел '$1' нельзя: в LAZARUS_FAULT_NODES только '$LAZARUS_FAULT_NODES'"
}

# fault ВИД УЗЕЛ КОД КОМАНДА… — устроить отказ и напечатать строку faults.jsonl. КОД — чем кончается ssh, если отказ
# удался: 255 — узел замолчал, 0 — он жив, а процесс машины убит. Узел шлёт строки до самого отказа, поэтому тот — не
# дальше полусекунды от последней дошедшей, если до узла быстрее.
fault() {
    local kind=$1 node=$2 want=$3 last code=0
    last=$(on_node "$node" "${@:4}" 2>"$OWNED/fault.err" | while read -r _; do now_us; done | tail -n 1) || code=$?
    if ((code != want)) || [[ -z $last ]]; then
        ((code == 255)) || rm -f "$OWNED/fault-$node" # узел жив: ждать его возвращения незачем
        die "$node: отказ '$kind' не удался, код $code: $(<"$OWNED/fault.err")"
    fi
    printf '{"kind":"%s","node":"%s","from_us":%d,"to_us":%d}\n' "$kind" "$node" $((last - 500000)) $((last + 500000))
}

# fault_expect УЗЕЛ МЕТКА — запомнить, по чему узнать возвращение: другая загрузка или метка, которую узел пишет, вернув
# сеть.
fault_expect() {
    local state
    fault_allowed "$1"
    state=$(on_node "$1" state) || die "$1 не отвечает ещё до отказа"
    echo "${state%% *} $2" >"$OWNED/fault-$1"
}

# fault_reboot УЗЕЛ — мгновенная перезагрузка, как потеря питания.
fault_reboot() {
    fault_expect "$1" none
    fault reboot "$1" 255 reboot
}

# fault_cut УЗЕЛ СЕКУНД — отрезать узел от control, другого воркера и этой машины. Сеть вернёт он сам по таймеру, раньше
# срока — никак. Короче FAULT_SILENCE_S нельзя: ssh обрыв переживёт, и отказа будто не было.
fault_cut() {
    local mark node name
    local -a at=()
    [[ $LAZARUS_LAYOUT == cluster ]] || die "отрезать от сети можно только воркер кластера"
    if [[ ! $2 =~ ^[1-9][0-9]*$ ]] || (($2 <= FAULT_SILENCE_S)); then
        die "на сколько секунд отрезать: '$2', а нужно больше $FAULT_SILENCE_S (FAULT_SILENCE_S)"
    fi
    for node in control $(workers); do
        [[ $node != "$1" ]] || continue
        name=LAZARUS_${node^^}_AT
        need "$name"
        at+=("${!name}")
    done
    mark=$(now_us)
    fault_expect "$1" "$mark"
    # shellcheck disable=SC2016 # откуда пришёл ssh, знает узел: эта карта может быть не той, что ведёт к control
    fault cut "$1" 255 cut "$2" "$mark" "${at[@]}" '${SSH_CONNECTION%% *}'
}

# fault_vmm МАШИНА — SIGKILL её процессу virtax-vmm; узел и остальные машины живы.
fault_vmm() {
    local on node
    on=$(vx machine get "$1" --json | jq -er .on)
    node=$(worker_node "$on")
    fault_allowed "$node"
    fault vmm "$node" 0 vmm "$1"
}

# node_back УЗЕЛ СРОК_С — ждать, пока упавший узел вернётся в строй; печатает, сколько ждали.
node_back() {
    local start=$SECONDS
    [[ -s $OWNED/fault-$1 ]] || die "$1 не роняли"
    until node_returned "$1"; do
        ((SECONDS - start < $2)) || die "$1 не вернулся за $2 с"
        sleep 1
    done
    rm "$OWNED/fault-$1"
    echo "$1 вернулся за $((SECONDS - start)) с"
}

# Одного alive мало: кластер считает узел живым ещё dead_after после отказа. Зовётся в условии, где set -e не действует.
node_returned() {
    local before mark boot healed service name=worker-0
    [[ $LAZARUS_LAYOUT == single ]] || name=${1/worker/worker-}
    read -r before mark <"$OWNED/fault-$1"
    read -r boot healed service < <(on_node "$1" state 2>/dev/null) || return
    [[ $service == active ]] && [[ $boot != "$before" || $healed == "$mark" ]] || return
    vx node list --json | jq -e --arg name "$name" 'any(.members[]; .name == $name and .health == "alive")' >/dev/null
}

faults_cleanup() {
    local file failed=0
    [[ -n ${OWNED:-} ]] || return 0
    for file in "$OWNED"/fault-*; do
        [[ ! -s $file ]] || (node_back "${file##*/fault-}" "$FAULT_BACK_S") || failed=1
    done
    return "$failed"
}

# Опечатка в списке или пустой список видны сразу, а не после часа прогона.
fault_init() {
    local list node
    need LAZARUS_FAULT_NODES
    list=$(workers)
    for node in $LAZARUS_FAULT_NODES; do
        [[ " $list " == *" $node "* ]] || die "LAZARUS_FAULT_NODES: '$node' — не воркер стенда ($list)"
    done
    result_cleanup faults_cleanup
}
fault_init

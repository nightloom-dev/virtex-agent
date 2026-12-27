# shellcheck shell=bash
# Отказы для экспериментов, e2e, demo и chaos: перезагрузка узла, обрыв его сети, смерть процесса машины или
# lazarus-host, закрытый пул. Подключать сразу после machine.sh, до result_start: уборка ждёт узлов раньше, чем берётся
# за машины на них. Роняет только воркеры из LAZARUS_FAULT_NODES (ADR-0007). Функции и пределы — в deploy/run/README.md.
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
        die "node '$1' may not be brought down: LAZARUS_FAULT_NODES has only '$LAZARUS_FAULT_NODES'"
}

# fault ВИД УЗЕЛ КОД КОМАНДА… — устроить отказ и напечатать строку faults.jsonl. КОД — чем кончается ssh, если отказ
# удался: 255 — узел замолчал, 0 — он жив, а процесс на нём убит. Узел шлёт строки до самого отказа, поэтому тот — не
# дальше полусекунды от последней дошедшей, если до узла быстрее.
fault() {
    local kind=$1 node=$2 want=$3 last code=0
    last=$(on_node "$node" "${@:4}" 2>"$OWNED/fault.err" | while read -r _; do now_us; done | tail -n 1) || code=$?
    if ((code != want)) || [[ -z $last ]]; then
        ((code == 255)) || rm -f "$OWNED/fault-$node" # узел жив: ждать его возвращения незачем
        die "$node: failure '$kind' did not happen, code $code: $(<"$OWNED/fault.err")"
    fi
    printf '{"kind":"%s","node":"%s","from_us":%d,"to_us":%d}\n' "$kind" "$node" $((last - 500000)) $((last + 500000))
}

# fault_expect УЗЕЛ МЕТКА — запомнить, по чему узнать возвращение: другая загрузка или метка, которую узел пишет, вернув
# сеть.
fault_expect() {
    local state
    fault_allowed "$1"
    state=$(on_node "$1" state) || die "$1 does not answer even before the failure"
    echo "${state%% *} $2" >"$OWNED/fault-$1"
}

# fault_reboot УЗЕЛ — мгновенная перезагрузка, как потеря питания.
fault_reboot() {
    fault_expect "$1" none
    fault reboot "$1" 255 reboot
}

# fault_cut УЗЕЛ СЕКУНД [keep-ssh] — отрезать узел от control, ingress, другого воркера и этой машины. Сеть вернёт он сам по таймеру,
# раньше срока — никак. СЕКУНД — больше FAULT_SILENCE_S: не длиннее его обрыв ssh переживёт, и отказа будто не было.
# С keep-ssh до узла доходят только ssh и ARP — для показа (chaos.sh), не для измерений.
fault_cut() {
    local mark node name verb=cut want=255
    local -a at=()
    [[ ${3:-} != keep-ssh ]] || verb=cut-keep-ssh want=0 # ssh переживает такой обрыв
    [[ $LAZARUS_LAYOUT == cluster ]] || die "only a worker of a cluster can be cut off the network"
    if [[ ! $2 =~ ^[1-9][0-9]*$ ]] || (($2 <= FAULT_SILENCE_S)); then
        die "cut for '$2' seconds: it takes more than $FAULT_SILENCE_S (FAULT_SILENCE_S)"
    fi
    for node in control $(workers); do
        [[ $node != "$1" ]] || continue
        name=LAZARUS_${node^^}_AT
        need "$name"
        at+=("${!name}")
    done
    need LAZARUS_INGRESS_AT # у ingress может быть своя карта
    at+=("$LAZARUS_INGRESS_AT")
    mark=$(now_us)
    fault_expect "$1" "$mark"
    # shellcheck disable=SC2016 # откуда пришёл ssh, знает узел: эта карта может быть не той, что ведёт к control
    fault cut "$1" "$want" "$verb" "$2" "$mark" "${at[@]}" '${SSH_CONNECTION%% *}'
}

# fault_vmm МАШИНА — SIGKILL её процессу virtax-vmm; узел и остальные машины живы.
fault_vmm() {
    local on node
    on=$(vx machine get "$1" --json | jq -er .on)
    node=$(worker_node "$on")
    fault_allowed "$node"
    fault vmm "$node" 0 vmm "$1"
}

# fault_host УЗЕЛ — SIGKILL его lazarus-host. Поднимает его сам virtax, функция этого не ждёт.
fault_host() {
    fault_allowed "$1"
    fault host "$1" 0 host
}

# vmm_at УЗЕЛ МАШИНА — pid её процесса virtax-vmm на узле или «-». Узнать не вышло — ненулевой код и пустой stdout. Не
# die: в цикле ожидания каждая неудачная попытка попала бы в файл результата.
vmm_at() {
    local out
    fault_allowed "$1"
    if ! out=$(on_node "$1" vmm-at "$2") || [[ ! $out =~ ^([0-9]+|-)$ ]]; then
        echo "$1: cannot tell whether the process of machine $2 is alive" >&2
        return 1
    fi
    echo "$out"
}

# pool_each КОМАНДА… — faults-node.sh на всех воркерах сразу; когда пришла каждая строка узла — в $OWNED/pool-УЗЕЛ.
pool_each() {
    local node list failed=''
    local -A pids=()
    list=$(workers)
    for node in $list; do
        # В скобках: иначе под bash -c код конвейера, кончившего раньше соседнего, wait теряет.
        { on_node "$node" "$@" 2>"$OWNED/pool-$node.err" | while read -r _; do now_us; done; } >"$OWNED/pool-$node" &
        pids[$node]=$!
    done
    for node in $list; do
        wait "${pids[$node]}" || failed+=" $node: $(<"$OWNED/pool-$node.err")"
    done
    [[ -z $failed ]] || die "отказ 'pool' не удался:$failed"
}

# fault_pool СЕКУНД — закрыть пул обоим воркерам; откроют его их таймеры через СЕКУНД от начала вызова. Возвращается,
# когда в закрытый пул постучались оба. Печатает строку faults.jsonl.
fault_pool() {
    local start node list left shut
    start=$(now_us)
    [[ $LAZARUS_LAYOUT == cluster ]] || die "пул закрывают только в кластере: на одном сервере он локальный"
    [[ $1 =~ ^[1-9][0-9]*$ ]] || die "на сколько секунд закрыть пул: '$1'"
    need LAZARUS_NVME_PATH
    [[ $LAZARUS_NVME_PATH =~ ^([0-9.]+):([0-9]+)$ ]] || die "LAZARUS_NVME_PATH: нужен IPv4:порт"
    local address=${BASH_REMATCH[1]} port=${BASH_REMATCH[2]}
    list=$(workers)
    for node in $list; do fault_allowed "$node"; done
    pool_each pool-check "$address" "$port"
    left=$(($1 * 1000 - ($(now_us) - start) / 1000))
    ((left > 0)) || die "пул не закрыт: проверка заняла дольше $1 с"
    for node in $list; do echo $((start + $1 * 1000000)) >"$OWNED/shut-$node"; done
    pool_each pool-shut "$left" "$address" "$port"
    shut=$(for node in $list; do head -n 1 "$OWNED/pool-$node"; done | sort -n)
    printf '{"kind":"pool","node":"%s","from_us":%d,"to_us":%d}\n' "${list}" \
        $(($(head -n 1 <<<"$shut") - 500000)) $(($(tail -n 1 <<<"$shut") + 500000))
}

# pool_back УЗЕЛ — ждать, пока правила пула сняты. До срока таймера не верим и открытому пулу: команда, посланная перед
# прерыванием, могла до узла ещё не дойти.
pool_back() {
    local start=$SECONDS due
    due=$(<"$OWNED/shut-$1")
    until (($(now_us) >= due)) && [[ $(on_node "$1" pool-state 2>/dev/null) == open ]]; do
        ((SECONDS - start < FAULT_BACK_S)) || die "$1: пул всё ещё закрыт через $FAULT_BACK_S с"
        sleep 1
    done
    rm "$OWNED/shut-$1"
}

# node_back УЗЕЛ СРОК_С [КОМАНДА] — ждать, пока упавший узел вернётся в строй; печатает, сколько ждали. КОМАНДА зовётся,
# пока узла нет: так вызывающий забирает своё, не дожидаясь конца ожидания.
node_back() {
    local start=$SECONDS
    [[ -s $OWNED/fault-$1 ]] || die "$1 was not brought down"
    until node_returned "$1"; do
        ((SECONDS - start < $2)) || die "$1 did not come back in $2 s"
        "${3:-true}"
        sleep 1
    done
    rm "$OWNED/fault-$1"
    echo "$1 came back after $((SECONDS - start)) s"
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
    for file in "$OWNED"/shut-*; do
        [[ ! -s $file ]] || (pool_back "${file##*/shut-}") || failed=1
    done
    return "$failed"
}

# Опечатка в списке или пустой список видны сразу, а не после часа прогона.
fault_init() {
    local list node
    need LAZARUS_FAULT_NODES
    list=$(workers)
    for node in $LAZARUS_FAULT_NODES; do
        [[ " $list " == *" $node "* ]] || die "LAZARUS_FAULT_NODES: '$node' is not a worker of the stand ($list)"
    done
    result_cleanup faults_cleanup
}
fault_init

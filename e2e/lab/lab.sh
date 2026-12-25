#!/usr/bin/env bash
# Стенд из виртуалок на одной машине: узлы Ubuntu 26.04, частная сеть, общий пул NVMe over TCP. Дальше — обычный путь
# deploy/: переменные из .env.example печатает `lab.sh env`. Как пользоваться и чему верить — README.md рядом.
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
LAB=${LAB_DIR:-$ROOT/.lazarus-state/lab}   # диски, ключ ssh, pid; каталог в .gitignore
NET=${LAB_NET:-10.21.77}                   # первые три числа частной сети; .1 — эта машина. Не из 10.64.0.0/10: там машины virtax
BRIDGE=lzlab
IMAGE_URL=https://cloud-images.ubuntu.com/minimal/releases/resolute/release-20261215/ubuntu-26.04-minimal-cloudimg-amd64.img
IMAGE_SHA=6276f470cea9c21de7398fddc0bc4fece670cded8b054792a797e5f80586fd2b
NQN=nqn.2024-08.example:lazarus-lab
NGUID=ce523a37-6d45-4c82-8c87-26be7a23ffe0

die() { printf 'ошибка: %s\n' "$*" >&2; exit 1; }
say() { printf '%s %s\n' "$(date +%T)" "$*" >&2; }
root() { if ((EUID)); then sudo "$@"; else "$@"; fi; }

usage() {
    cat >&2 <<'X'
lab.sh up [single|cluster]   поднять узлы: один сервер или control с двумя воркерами
lab.sh env                   переменные для deploy/: eval "$(e2e/lab/lab.sh env)"
lab.sh ssh УЗЕЛ [команда]    узлы: control, worker1, worker2
lab.sh off|on УЗЕЛ           выдернуть питание, включить
lab.sh freeze|thaw УЗЕЛ      заморозить узел целиком, отпустить
lab.sh cut|heal УЗЕЛ         отрезать от сети, вернуть
lab.sh down [--wipe]         убрать узлы и сеть; --wipe — и диски
X
    exit 2
}

layout() { cat "$LAB/layout" 2>/dev/null || die "стенда нет: сначала lab.sh up"; }
nodes() { if [[ $(layout) == single ]]; then echo control; else echo control worker1 worker2; fi; }
known() {
    layout >/dev/null
    [[ " $(nodes) " == *" $1 "* ]] || die "узла '$1' на стенде нет: $(nodes)"
}

# Последнее число адреса. У control в кластере ещё два: .11 — ingress, .100 — публичный.
octet() {
    case $1 in
        control) echo 10 ;;
        worker1) echo 20 ;;
        worker2) echo 21 ;;
    esac
}
at() { echo "$NET.$(octet "$1")"; }
tap() { echo "$BRIDGE-$1"; }
mac() { printf '52:54:00:77:00:%02d' "$(octet "$1")"; }
memory() { if [[ $1 == control && $(layout) == cluster ]]; then echo "${LAB_MEM_CONTROL:-2G}"; else echo "${LAB_MEM_WORKER:-4G}"; fi; }

# DNS узлов — тот же, что у этой машины. Её локальный кеш (127.0.0.53) изнутри узла не виден, IPv6 у узлов нет.
dns() {
    local found=${LAB_DNS:-}
    [[ -n $found ]] || found=$(cat /run/systemd/resolve/resolv.conf /etc/resolv.conf 2>/dev/null |
        awk '$1 == "nameserver" && $2 !~ /^127\.|:/ {print $2; exit}') || true
    [[ -n $found ]] || die "не нашёл DNS этой машины: задай LAB_DNS"
    echo "$found"
}

accel() {
    if [[ ${LAB_ACCEL:-} == tcg ]]; then
        echo "-accel tcg,thread=multi -cpu max,la57=off" # tb-size не ограничивать: машины virtax начинают перезагружаться
        return
    fi
    [[ -r /dev/kvm && -w /dev/kvm ]] || die "нет доступа к /dev/kvm. Без него — LAB_ACCEL=tcg: эмуляция, времена и числа непригодны"
    grep -qsE '^(Y|1)' /sys/module/kvm_intel/parameters/nested /sys/module/kvm_amd/parameters/nested ||
        die "вложенная виртуализация выключена: параметр nested модуля kvm_intel или kvm_amd"
    echo "-accel kvm -cpu host"
}

# --- сеть: мост без внешнего интерфейса, наружу — через NAT этой машины -------------------------------------------------

RULES=(
    "-t filter|FORWARD|-i $BRIDGE -j ACCEPT"
    "-t filter|FORWARD|-o $BRIDGE -j ACCEPT"
    "-t nat|POSTROUTING|-s $NET.0/24 ! -d $NET.0/24 -j MASQUERADE"
)

rules() { # -I или -D
    local rule table chain match
    for rule in "${RULES[@]}"; do
        IFS='|' read -r table chain match <<<"$rule"
        # shellcheck disable=SC2086 # слова правила
        if root iptables $table -C "$chain" $match 2>/dev/null; then
            [[ $1 == -I ]] || root iptables $table -D "$chain" $match
        else
            [[ $1 == -D ]] || root iptables $table -I "$chain" $match
        fi
    done
}

network_up() {
    local node
    if ! ip link show "$BRIDGE" >/dev/null 2>&1; then
        ! ip -br addr | grep -qF "$NET." || die "сеть $NET.0/24 уже занята на этой машине: задай LAB_NET"
        root ip link add "$BRIDGE" type bridge
        root ip addr add "$NET.1/24" dev "$BRIDGE"
        root ip link set "$BRIDGE" up
    fi
    for node in $(nodes); do
        ip link show "$(tap "$node")" >/dev/null 2>&1 || root ip tuntap add dev "$(tap "$node")" mode tap user "$(id -un)"
        root ip link set "$(tap "$node")" master "$BRIDGE" up
    done
    root sysctl -qw net.ipv4.ip_forward=1
    rules -I
}

network_down() {
    local node
    rules -D
    for node in control worker1 worker2; do
        root ip link del "$(tap "$node")" 2>/dev/null || true
    done
    root ip link del "$BRIDGE" 2>/dev/null || true
}

# --- узлы ---------------------------------------------------------------------------------------------------------------

keys() {
    mkdir -p "$LAB/bin"
    [[ -f $LAB/id ]] || ssh-keygen -q -t ed25519 -N '' -C lazarus-lab -f "$LAB/id"
    cat >"$LAB/ssh_config" <<X
Host $NET.*
  User ubuntu
  IdentityFile $LAB/id
  IdentitiesOnly yes
  StrictHostKeyChecking accept-new
  UserKnownHostsFile $LAB/known_hosts
  LogLevel ERROR
  ConnectTimeout 10
X
    # Обёртки в PATH: virtax-install и deploy/ зовут ssh и scp по имени, а ~/.ssh человека не трогаем.
    local real program
    for program in ssh scp; do
        real=$(PATH=${PATH//$LAB\/bin:/} command -v "$program") || die "нет программы $program"
        printf '#!/bin/sh\nexec %s -F %q "$@"\n' "$real" "$LAB/ssh_config" >"$LAB/bin/$program"
        chmod +x "$LAB/bin/$program"
    done
}

image() {
    local file=${LAB_IMAGE:-$LAB/ubuntu.img}
    if [[ ! -f $file ]]; then
        say "качаю образ Ubuntu 26.04"
        curl -fL --retry 3 -o "$file.part" "$IMAGE_URL"
        mv "$file.part" "$file"
    fi
    echo "$IMAGE_SHA  $file" | sha256sum --quiet -c - || die "$file: не та контрольная сумма"
    echo "$file"
}

iso() { command -v xorrisofs || command -v genisoimage || command -v mkisofs || die "нет программы xorrisofs (пакет libisoburn или xorriso)"; }

make_node() {
    local node=$1 image=$2 dir=$LAB/$1 size=40G addresses dns
    [[ -f $dir/disk.qcow2 ]] && return
    dns=$(dns)
    mkdir -p "$dir"
    [[ $node == control ]] && size=${LAB_DISK:-500G}   # здесь файл пула; место занимает только записанное
    qemu-img create -q -f qcow2 -F qcow2 -b "$image" "$dir/disk.qcow2.part" "$size"
    addresses="$(at "$node")/24"
    [[ $node == control && $(layout) == cluster ]] && addresses+=", $NET.11/24, $NET.100/24"
    {
        cat <<X
#cloud-config
ssh_pwauth: false
users:
  - name: ubuntu
    shell: /bin/bash
    sudo: ALL=(ALL) NOPASSWD:ALL
    ssh_authorized_keys: ["$(cat "$LAB/id.pub")"]
package_update: true
runcmd:
  - systemctl disable --now unattended-upgrades apt-daily.timer apt-daily-upgrade.timer
X
        [[ -z ${LAB_SEED_EXTRA:-} ]] || cat "$LAB_SEED_EXTRA"   # свои ключи cloud-config: прокси, сертификаты
    } >"$dir/user-data"
    printf 'instance-id: %s\nlocal-hostname: %s\n' "$node" "$node" >"$dir/meta-data"
    cat >"$dir/network-config" <<X
version: 2
ethernets:
  lan:
    match: {macaddress: "$(mac "$node")"}
    set-name: lan0
    addresses: [$addresses]
    routes: [{to: default, via: $NET.1}]
    nameservers: {addresses: [$dns]}
X
    "$(iso)" -quiet -output "$dir/seed.iso" -volid cidata -joliet -rock "$dir"/{user-data,meta-data,network-config}
    mv "$dir/disk.qcow2.part" "$dir/disk.qcow2"
}

alive() { [[ -f $LAB/$1/pid ]] && kill -0 "$(cat "$LAB/$1/pid")" 2>/dev/null; }

power_on() {
    local node=$1 dir=$LAB/$1 mode
    alive "$node" && return
    mode=$(accel)
    # Не -daemonize: он закрывает stderr, и причина внезапной смерти QEMU пропадает.
    # shellcheck disable=SC2086 # слова ускорителя
    setsid qemu-system-x86_64 $mode -machine q35 -smp "${LAB_CPUS:-2}" -m "$(memory "$node")" -display none \
        -serial "file:$dir/console.log" \
        -drive "file=$dir/disk.qcow2,if=virtio,discard=unmap" -drive "file=$dir/seed.iso,if=virtio,format=raw,readonly=on" \
        -netdev "tap,id=lan,ifname=$(tap "$node"),script=no,downscript=no" \
        -device "virtio-net-pci,netdev=lan,mac=$(mac "$node")" -device virtio-rng-pci \
        </dev/null >"$dir/qemu.log" 2>&1 &
    echo $! >"$dir/pid"
    sleep 1
    alive "$node" || die "$node: QEMU не запустился: $(tail -n 3 "$dir/qemu.log")"
}

power_off() {
    local node=$1 pid
    if alive "$node"; then
        pid=$(cat "$LAB/$node/pid")
        kill -9 "$pid"
        # Пока процесс отдаёт память, диск и tap заняты: сразу после off не вышло бы on.
        timeout 30 tail --pid="$pid" -s 0.1 -f /dev/null || die "$node: QEMU (процесс $pid) не кончается"
    fi
    rm -f "${LAB:?}/${node:?}/pid"
}

on_node() { local node=$1; shift; "$LAB/bin/ssh" -o BatchMode=yes "ubuntu@$(at "$node")" "$@"; }

wait_node() {
    local node=$1 end=$((SECONDS + ${LAB_WAIT:-900}))
    until on_node "$node" 'cloud-init status --wait >/dev/null; sudo -n true' 2>/dev/null; do
        alive "$node" || die "$node: виртуалка не живёт, см. $LAB/$node/console.log"
        ((SECONDS < end)) || die "$node: не ответил по ssh, см. $LAB/$node/console.log"
        sleep 3
    done
    say "$node готов: $(at "$node")"
}

# Общий пул двух воркеров: файл на control, отданный ядром по NVMe over TCP. Переживает перезагрузку узла.
pool() {
    on_node control "sudo NQN=$NQN NGUID=$NGUID AT=$(at control) bash -s" <<'X'
set -euo pipefail
cat >/usr/local/sbin/lazarus-lab-pool <<SCRIPT
#!/bin/bash
set -e
modprobe nvmet; modprobe nvmet-tcp
sub=/sys/kernel/config/nvmet/subsystems/$NQN; port=/sys/kernel/config/nvmet/ports/1
[ ! -d \$sub ] || exit 0
mkdir -p /var/lib/lazarus-lab; [ -f /var/lib/lazarus-lab/pool.img ] || truncate -s 400G /var/lib/lazarus-lab/pool.img
mkdir \$sub; echo 1 >\$sub/attr_allow_any_host; mkdir \$sub/namespaces/1
echo -n $NGUID >\$sub/namespaces/1/device_nguid
echo -n /var/lib/lazarus-lab/pool.img >\$sub/namespaces/1/device_path
echo 1 >\$sub/namespaces/1/enable
mkdir \$port; echo ipv4 >\$port/addr_adrfam; echo tcp >\$port/addr_trtype
echo $AT >\$port/addr_traddr; echo 4420 >\$port/addr_trsvcid
ln -s \$sub \$port/subsystems/$NQN
SCRIPT
chmod +x /usr/local/sbin/lazarus-lab-pool
cat >/etc/systemd/system/lazarus-lab-pool.service <<UNIT
[Unit]
After=network-online.target
Wants=network-online.target
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/sbin/lazarus-lab-pool
[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable --now lazarus-lab-pool 2>/dev/null
X
    say "пул готов: $(at control):4420"
}

# --- команды ------------------------------------------------------------------------------------------------------------

cmd_up() {
    local want=${1:-cluster} image node program
    [[ $want == single || $want == cluster ]] || usage
    for program in qemu-system-x86_64 qemu-img ssh ssh-keygen ip iptables curl sha256sum; do
        command -v "$program" >/dev/null || die "нет программы $program"
    done
    iso >/dev/null
    mkdir -p "$LAB"
    [[ ! -f $LAB/layout || $(layout) == "$want" ]] || die "здесь уже стенд '$(layout)': сначала lab.sh down --wipe"
    accel >/dev/null
    dns >/dev/null
    echo "$want" >"$LAB/layout"
    keys
    image=$(image)
    network_up
    for node in $(nodes); do
        make_node "$node" "$image"
        power_on "$node"
    done
    for node in $(nodes); do wait_node "$node"; done
    [[ $want == single ]] || pool
    # shellcheck disable=SC2016 # команда для человека
    say 'дальше: eval "$(e2e/lab/lab.sh env)" && just first-day'
}

secret() { [[ ! -f $2 ]] || printf 'export %s=%s\n' "$1" "$(cat "$2")"; }

cmd_env() {
    local node var dns
    layout >/dev/null
    # shellcheck disable=SC2016 # PATH раскроет тот, кто читает вывод
    printf 'export PATH=%q:"$PATH"\n' "$LAB/bin"
    printf 'export LAZARUS_LAYOUT=%s\n' "$(layout)"
    for node in $(nodes); do
        var=LAZARUS_${node^^}
        printf 'export %s_SSH=ubuntu@%s %s_AT=%s\n' "$var" "$(at "$node")" "$var" "$(at "$node")"
    done
    dns=$(dns)
    printf 'export LAZARUS_OUTSIDE_IF=lan0 LAZARUS_DNS=%s\n' "$dns"
    if [[ $(layout) == single ]]; then
        printf 'export LAZARUS_PUBLIC_ADDRESS=%s LAZARUS_POOL_SIZE=300GiB LAZARUS_FAULT_NODES=control\n' "$(at control)"
    else
        printf 'export LAZARUS_INGRESS_AT=%s LAZARUS_INGRESS_IF=lan0 LAZARUS_PUBLIC_ADDRESS=%s\n' "$NET.11" "$NET.100"
        printf 'export LAZARUS_WORKER1_HOST_ID=%s LAZARUS_WORKER2_HOST_ID=%s\n' \
            9927973b-576a-4b2a-a9dc-46476fbd21e1 4b1f0c2e-8d7a-4e95-b3c6-1a2d9e8f7c60
        printf 'export LAZARUS_NVME_PATH=%s:4420 LAZARUS_NVME_SUBSYSTEM=%s LAZARUS_NVME_NGUID=%s\n' "$(at control)" "$NQN" "$NGUID"
        printf 'export LAZARUS_FAULT_NODES="worker1 worker2"\n'
    fi
    printf 'export VIRTAX_API=%s LAZARUS_CTRL=%s:7600\n' "$(at control)" "$(at control)"
    secret VIRTAX_API_KEY "$ROOT/.virtax-state/api-key"
    secret LAZARUS_TOKEN "$ROOT/.lazarus-state/operator-token"
}

# Удаляем поимённо только своё: LAB_DIR может указывать на каталог, где лежит что-то ещё.
wipe() {
    local node file
    for node in control worker1 worker2; do
        for file in disk.qcow2 disk.qcow2.part seed.iso user-data meta-data network-config console.log qemu.log; do
            rm -f "${LAB:?}/${node:?}/${file:?}"
        done
        rmdir "${LAB:?}/${node:?}" 2>/dev/null || true
    done
    for file in layout id id.pub ssh_config known_hosts bin/ssh bin/scp ubuntu.img ubuntu.img.part; do
        rm -f "${LAB:?}/${file:?}"
    done
    rmdir "${LAB:?}/bin" "${LAB:?}" 2>/dev/null || true
}

cmd_down() {
    local node
    for node in control worker1 worker2; do power_off "$node"; done
    network_down
    [[ ${1:-} != --wipe ]] || wipe
}

[[ $# -ge 1 ]] || usage
command=$1
shift
case $command in
    up) cmd_up "$@" ;;
    env) cmd_env ;;
    down) cmd_down "$@" ;;
    ssh)
        known "${1:-}"
        on_node "$@"
        ;;
    on | off | freeze | thaw | cut | heal)
        known "${1:-}"
        case $command in
            on) network_up && power_on "$1" ;;
            off) power_off "$1" ;;
            freeze) kill -STOP "$(cat "$LAB/$1/pid")" ;;
            thaw) kill -CONT "$(cat "$LAB/$1/pid")" ;;
            cut) root ip link set "$(tap "$1")" down ;;
            heal) root ip link set "$(tap "$1")" up ;;
        esac
        say "$1: $command"
        ;;
    *) usage ;;
esac

#!/usr/bin/env bash
# Первый день стенда: узлы из списка годятся для virtax (HACKATHON §7). Ничего на них не меняет.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/lib.sh"

list=$(nodes)
for node in $list; do
    var=LAZARUS_${node^^}_SSH
    need "$var"
done
[[ $LAZARUS_LAYOUT == single ]] || need LAZARUS_INGRESS_AT LAZARUS_INGRESS_IF LAZARUS_PUBLIC_ADDRESS
need_cmd ssh
workers_list=$(workers)

for node in $list; do
    kernel=$(ssh_node "$node" 'sudo -n true && test -d /run/systemd/system && uname -r') ||
        die "$node: нет ssh, sudo без пароля или systemd"
    if [[ " $workers_list " == *" $node "* ]]; then
        printf '6.17\n%s\n' "$kernel" | sort -V -C || die "$node: ядро $kernel старше 6.17"
        ssh_node "$node" 'test -e /dev/kvm' || die "$node: нет /dev/kvm"
        # Свежий облачный образ: без списков пакетов virtax-install откажет («apt has no lists of packages»).
        ssh_node "$node" '! command -v apt-get >/dev/null || ls /var/lib/apt/lists/*_Packages* >/dev/null 2>&1' ||
            die "$node: у apt нет списков пакетов, выполни там sudo apt-get update"
    fi
    echo "$node: годится, ядро $kernel"
done

if [[ $LAZARUS_LAYOUT == cluster ]]; then
    addresses=$(ssh_node control 'ip -o -4 addr show')
    [[ $addresses == *" $LAZARUS_INGRESS_AT/"* ]] ||
        die "control: на карте нет LAZARUS_INGRESS_AT, выполни там sudo ip addr add <адрес>/32 dev <интерфейс>"
    grep -qF " $LAZARUS_PUBLIC_ADDRESS/" <<<"$(grep -E "^[0-9]+: $LAZARUS_INGRESS_IF " <<<"$addresses")" ||
        die "control: на интерфейсе LAZARUS_INGRESS_IF нет адреса LAZARUS_PUBLIC_ADDRESS, публичные порты не заработают"
fi

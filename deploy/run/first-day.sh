#!/usr/bin/env bash
# Первый день стенда: узлы из списка годятся для virtax (HACKATHON §7). Ничего на них не меняет.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/lib.sh"

list=$(nodes)
for node in $list; do
    var=LAZARUS_${node^^}_SSH
    need "$var"
done
need_cmd ssh
workers_list=$(workers)

for node in $list; do
    kernel=$(ssh_node "$node" 'sudo -n true && test -d /run/systemd/system && uname -r') ||
        die "$node: нет ssh, sudo без пароля или systemd"
    if [[ " $workers_list " == *" $node "* ]]; then
        printf '6.17\n%s\n' "$kernel" | sort -V -C || die "$node: ядро $kernel старше 6.17"
        ssh_node "$node" 'test -e /dev/kvm' || die "$node: нет /dev/kvm"
    fi
    echo "$node: годится, ядро $kernel"
done

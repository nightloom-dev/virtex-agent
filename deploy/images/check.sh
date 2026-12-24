#!/usr/bin/env bash
# iptables из собранного образа lazarus-guest ставит и удаляет правило NFQUEUE в новом сетевом namespace этой машины.
# Это ядро Linux, не virtax. Нужны docker и unshare с правом на пользовательские namespace (или root).
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/../run/lib.sh"

need LAZARUS_GUEST_IMAGE
need_cmd docker tar unshare
unshare -Urn true || die "нет права создать сетевой namespace: запусти от root"

work=$(mktemp -d)
box=lazarus-check-$$
trap 'docker rm -f "$box" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
# Команду из образа scratch не запускаем: контейнер нужен только чтобы достать файлы.
docker create --name "$box" "$LAZARUS_GUEST_IMAGE" /lazarus-guest >/dev/null
docker export "$box" | tar -x -C "$work" iptables ip6tables

# Свой файл блокировки: /run/xtables.lock принадлежит настоящему root.
XTABLES_LOCKFILE=$work/lock unshare -Urn bash -euo pipefail -s "$work" <<'EOS'
check() { # программа, цель…
    local program=$1/$2
    shift 2
    "$program" -t mangle -A POSTROUTING "$@"
    "$program" -t mangle -C POSTROUTING "$@"
    "$program" -t mangle -D POSTROUTING "$@"
    if "$program" -t mangle -C POSTROUTING "$@" 2>/dev/null; then
        echo "${program##*/}: правило не удалилось" >&2
        exit 1
    fi
    echo "${program##*/}: правило $* поставлено и удалено"
}
check "$1" iptables -j NFQUEUE --queue-num 7
# ip6tables агент использует для отбрасывания IPv6 (A-35).
if [[ -e /proc/net/if_inet6 ]]; then
    check "$1" ip6tables ! -o lo -j DROP
else
    echo "НЕ ПРОВЕРЕНО: ip6tables — в ядре этой машины нет IPv6"
fi
EOS

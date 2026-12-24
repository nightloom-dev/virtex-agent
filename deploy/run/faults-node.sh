#!/usr/bin/env bash
# Та часть faults.sh, что исполняется на узле от root: приходит туда по stdin, на узел не ставится. Способы проверены в
# эмуляции: docs/architecture/virtax-0.1.18.md, «Отказы изнутри узла».
set -euo pipefail
shopt -s inherit_errexit

# Пустые строки, пока узел жив: последняя, что дошла, и есть момент отказа. Не дольше 10 с: если узел устоял, ssh
# вернётся с ошибкой, а не повиснет.
beat() { for _ in {1..100}; do echo; sleep 0.1; done; }

fail() { echo "$*" >&2 && exit 1; }

case $1 in
    state) # какая загрузка, метка последнего возврата сети, работает ли virtax-worker
        echo "$(</proc/sys/kernel/random/boot_id) $(cat /run/lazarus-healed 2>/dev/null || echo -)" \
            "$(systemctl is-active virtax-worker || true)"
        ;;
    reboot)
        beat &
        sleep 0.3
        echo b >/proc/sysrq-trigger
        wait
        fail "узел пережил echo b"
        ;;
    cut) # СЕКУНД МЕТКА АДРЕС… — отрезать карты, через которые узел видит эти адреса
        devices=$(for address in "${@:4}"; do ip -o route get "$address"; done |
            sed -n 's/.* dev \([^ ]*\).*/"\1"/p' | sort -u | paste -sd,)
        [[ -n $devices && $devices != *'"lo"'* ]] || fail "какие карты отрезать, не понять: ${devices:-ни одной}"
        cat >/run/lazarus-cut.nft <<RULES
table netdev lazarus-cut {
    chain in { type filter hook ingress devices = { $devices } priority -500; policy drop; }
    chain out { type filter hook egress devices = { $devices } priority -500; policy drop; }
}
RULES
        nft -c -f /run/lazarus-cut.nft
        # Возврат заводится раньше обрыва: дальше до узла не достучаться.
        systemd-run --quiet --collect --unit=lazarus-heal --on-active="$2" --timer-property=AccuracySec=100ms \
            sh -c "nft delete table netdev lazarus-cut && echo $3 >/run/lazarus-healed"
        beat &
        sleep 0.3
        nft -f /run/lazarus-cut.nft
        wait
        fail "ssh пережил обрыв сети"
        ;;
    vmm) # МАШИНА — в командной строке процесса её нет, а рядом стоит запасной: свой узнаётся по сетевой карте
        tap=$(journalctl -b -u virtax-worker -o cat | sed 's/\x1b\[[0-9;]*m//g' |
            sed -n "s/.*virtax\.machine\.id=$2[ }].* the tap carries its net tap=\([^ ]*\) .*/\1/p" | tail -n 1)
        [[ -n $tap ]] || fail "в журнале virtax-worker нет карты машины $2"
        pid=''
        for pid in $(pgrep -f 'virtax-vmm --orders'); do
            grep -qs "^iff:[[:space:]]*$tap\$" "/proc/$pid"/fdinfo/* && break
            pid=''
        done
        [[ -n $pid ]] || fail "нет процесса virtax-vmm с картой $tap"
        echo
        kill -9 "$pid"
        for _ in {1..100}; do
            kill -0 "$pid" 2>/dev/null || exit 0
            sleep 0.1
        done
        fail "процесс $pid пережил SIGKILL"
        ;;
esac

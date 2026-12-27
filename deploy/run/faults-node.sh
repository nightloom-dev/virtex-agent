#!/usr/bin/env bash
# Та часть faults.sh, что исполняется на узле от root: приходит туда по stdin, на узел не ставится. Перезагрузка, обрыв
# сети и поиск процесса машины проверены в эмуляции: docs/architecture/virtax-0.1.18.md, «Отказы изнутри узла». host,
# pool-* и сторож эксперимента 5 (watch, unwatch, moments, catching-up) — только на подделке.
set -euo pipefail
shopt -s inherit_errexit

# Пустые строки, пока узел жив: последняя, что дошла, и есть момент отказа. Не дольше 10 с: если узел устоял, ssh
# вернётся с ошибкой, а не повиснет. Отказ — через 2 с: с занятого узла первая строка идёт не сразу, а без неё не узнать,
# когда он случился.
beat() { for _ in {1..100}; do echo; sleep 0.1; done; }

fail() { echo "$*" >&2 && exit 1; }

# find_vmm МАШИНА — tap и pid процесса virtax-vmm машины; нет — pid пуст. В командной строке процесса машины нет, а рядом
# стоит запасной: свой узнаётся по сетевой карте. Журнал только этой загрузки.
find_vmm() {
    local pids
    tap=$(journalctl -b -u virtax-worker -o cat | sed 's/\x1b\[[0-9;]*m//g' |
        sed -n "s/.*virtax\.machine\.id=$1[ }].* the tap carries its net tap=\([^ ]*\) .*/\1/p" | tail -n 1)
    pid=''
    [[ -n $tap ]] || return 0
    pids=$(pgrep -f 'virtax-vmm --orders') || (($? == 1)) # 1 — ни одного; прочее — «не знаю»
    for pid in $pids; do
        grep -qs "^iff:[[:space:]]*$tap\$" "/proc/$pid"/fdinfo/* && return
    done
    pid=''
}

# slay PID… — строка о моменте отказа, SIGKILL и ждать, пока процессов не станет.
slay() {
    echo
    kill -9 "$@"
    for _ in {1..100}; do
        kill -0 "$@" 2>/dev/null || return 0
        sleep 0.1
    done
    fail "process $* survived SIGKILL"
}

case $1 in
    state) # какая загрузка, метка последнего возврата сети, работает ли virtax-worker
        echo "$(</proc/sys/kernel/random/boot_id) $(cat /run/lazarus-healed 2>/dev/null || echo -)" \
            "$(systemctl is-active virtax-worker || true)"
        ;;
    reboot)
        beat &
        sleep 2
        echo b >/proc/sysrq-trigger
        wait
        fail "the node survived echo b"
        ;;
    cut | cut-keep-ssh) # СЕКУНД МЕТКА АДРЕС… — отрезать карты, через которые узел видит эти адреса
        keep_in='' keep_out=''
        [[ $1 == cut ]] || keep_in='ether type arp accept; tcp dport 22 accept;' \
            keep_out='ether type arp accept; tcp sport 22 accept;'
        devices=$(for address in "${@:4}"; do ip -o route get "$address"; done |
            sed -n 's/.* dev \([^ ]*\).*/"\1"/p' | sort -u | paste -sd,)
        [[ -n $devices && $devices != *'"lo"'* ]] || fail "cannot tell which interfaces to cut: ${devices:-none}"
        cat >/run/lazarus-cut.nft <<RULES
table netdev lazarus-cut {
    chain in { type filter hook ingress devices = { $devices } priority -500; policy drop; $keep_in }
    chain out { type filter hook egress devices = { $devices } priority -500; policy drop; $keep_out }
}
RULES
        nft -c -f /run/lazarus-cut.nft
        # Возврат заводится раньше обрыва: дальше до узла не достучаться.
        systemd-run --quiet --collect --unit=lazarus-heal --on-active="$2" --timer-property=AccuracySec=100ms \
            sh -c "nft delete table netdev lazarus-cut && echo $3 >/run/lazarus-healed"
        if [[ $1 == cut-keep-ssh ]]; then # ssh цел: момент отказа — эта строка, и кончать надо успехом
            echo
            nft -f /run/lazarus-cut.nft
            exit 0
        fi
        beat &
        sleep 2
        nft -f /run/lazarus-cut.nft
        wait
        fail "ssh survived the network cut"
        ;;
    vmm) # МАШИНА
        find_vmm "$2"
        [[ -n $tap ]] || fail "the virtax-worker journal has no interface of machine $2"
        [[ -n $pid ]] || fail "no virtax-vmm process with interface $tap"
        slay "$pid"
        ;;
    vmm-at) # МАШИНА
        find_vmm "$2"
        echo "${pid:--}"
        ;;
    watch) # PID — сторож на самом узле: ждёт конца процесса и после обрыва сети. Без $ и % в команде для systemd
        systemctl stop lazarus-watch 2>/dev/null || true
        rm -f /run/lazarus-gone
        systemd-run --quiet --collect --unit=lazarus-watch \
            sh -c "while kill -0 $2 2>/dev/null; do sleep 0.1; done; touch /run/lazarus-gone"
        ;;
    unwatch)
        systemctl stop lazarus-watch 2>/dev/null || true
        rm -f /run/lazarus-gone
        ;;
    moments) # две строки: когда вернулась сеть и когда кончился процесс под сторожем, мкс по часам узла; «-» — не было
        for file in /run/lazarus-healed /run/lazarus-gone; do
            if [[ -e $file ]]; then stat -c %.6Y "$file" | tr -d .,; else echo -; fi
        done
        ;;
    catching-up) # СЕКУНДЫ_ЭПОХИ — сколько раз с этого времени virtax-worker сказал, что ещё не догнал кластер (A-42)
        journalctl -b -u virtax-worker -o cat --since "@$2" | grep -c "view to catch up" || (($? == 1))
        ;;
    host) # поднимет его сам virtax. Догадка: сервис виден на узле процессом с именем ровно lazarus-host
        pids=$(pgrep -x lazarus-host) || fail "нет процесса lazarus-host"
        # shellcheck disable=SC2086 # по слову на процесс
        slay $pids
        ;;
    pool-check) # АДРЕС ПОРТ — без живого соединения правило ничего не закроет. Догадка: соединение воркера с пулом видно
        # в ss его собственной сети, а его пакеты идут через хуки input и output
        live=$(ss -Htn state established dst "$2:$3")
        [[ -n $live ]] || fail "пул не там: нет TCP-соединения с $2:$3"
        ;;
    pool-shut) # МС АДРЕС ПОРТ — закрыть пул на МС миллисекунд и дождаться, пока в него постучатся
        cat >/run/lazarus-pool.nft <<RULES
table inet lazarus-pool {
    chain out { type filter hook output priority -500; ip daddr $3 tcp dport $4 counter drop; }
    chain in { type filter hook input priority -500; ip saddr $3 tcp sport $4 counter drop; }
}
RULES
        nft -c -f /run/lazarus-pool.nft
        # Возврат заводится раньше закрытия: прогон могут прервать в любой миг. На коротком остатке таймер может сработать
        # раньше, чем таблица появится, поэтому удаляет с повтором, пока не удалит, но не дольше 60 с. Без $ в команде:
        # systemd подставил бы своё.
        systemd-run --quiet --collect --unit=lazarus-pool-heal --on-active="$2ms" --timer-property=AccuracySec=100ms \
            timeout 60 sh -c 'until nft delete table inet lazarus-pool 2>/dev/null; do sleep 0.1; done'
        nft -f /run/lazarus-pool.nft
        echo
        end=$((SECONDS + $2 / 1000 + 10))
        while ((SECONDS < end)) && rules=$(nft list chain inet lazarus-pool out 2>/dev/null); do
            [[ ! $rules =~ "counter packets "[1-9] ]] || exit 0
            sleep 0.1
        done
        fail "в сторону пула никто не стучался: счётчик правила пуст"
        ;;
    pool-state)
        tables=$(nft list tables)
        if [[ $tables == *"table inet lazarus-pool"* ]]; then echo shut; else echo open; fi
        ;;
esac

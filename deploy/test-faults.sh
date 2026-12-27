#!/usr/bin/env bash
# Прогон deploy/run/faults.sh и папки прогона (run_meta, clock_follow) с подставными vx, ssh и узлами — это не virtax, и
# никто не падает. faults-node.sh исполняется как есть, но /proc и /run у каждого узла свои, а nft, ss, systemd-run и
# journalctl — заглушки. Время настоящее: проверяются и порядок, и моменты.
# shellcheck disable=SC2016 # переменные в одинарных кавычках раскрывает не этот скрипт, а заглушка или probe.sh
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"
need_cmd jq git setsid

copy=$(mktemp -d)
trap 'kill -9 "${vmm[@]}" $host 2>/dev/null; rm -rf "$copy"' EXIT
cp -r "$ROOT/deploy" "$copy/"
stub=$copy/stub
mkdir -p "$stub/node"
printf '/stub/\n/state.*/\n' >"$copy/.gitignore"

# Узел: упал — ssh молчит, а с ServerAliveInterval кончает с кодом 255. Возвращается по частям: сначала ssh, потом
# virtax-worker, потом alive в кластере. Мёртвым кластер считает его не сразу, а при FAST не замечает отказа вовсе.
cat >"$stub/ssh" <<'EOF'
#!/usr/bin/env bash
command=${*: -1} name=${*: -2:1}
[[ $1 != -G ]] || exit 0
name=${name#u@}
export NODE=$STUB/$name SSH_CONNECTION='198.51.100.7 50000 192.0.2.20 22'
echo "$name: $command" >>"$STUB/log"
[[ ! -e $STUB/held || $command != *pool-shut* ]] || /bin/sleep 2 # команда ещё в дороге
[[ ! -e $NODE/down ]] || { echo "ssh: connect to host 192.0.2.20 port 22: Connection timed out" >&2; exit 255; }
case $command in
    *'uname -n'*) echo stand-node ;;
    *installed-server-version-control*) echo 0.1.18 ;;
    *'echo "kernel'*) echo "kernel 6.17.0, CPU 8" ;;
    *control.toml*) sh -c "$(sed "s#^sudo -n ##; s#/etc/virtax/#$NODE/#" <<<"$command")" | tee -a "$STUB/from-toml" ;;
    *'bash -s'*)
        set -o pipefail
        sed "s#>/proc/sysrq-trigger#| fall#; s#/proc/#$NODE/proc/#g; s#/run/#$NODE/run/#g" |
            PATH="$(dirname "$0")/node:$PATH" bash -c "${command#sudo -n }" | {
            [[ ! -e $STUB/busy ]] || /bin/sleep 1 # с занятого узла первая строка идёт не сразу
            while IFS= read -r line; do
                [[ ! -e $NODE/down ]] || { [[ $* == *ServerAliveInterval=1* ]] || /bin/sleep 60; exit 255; }
                printf '%s\n' "$line"
            done
        } ;;
    *) echo "заглушка ssh не знает: $command" >&2; exit 2 ;;
esac
EOF
cat >"$stub/node/fall" <<'EOF'
#!/usr/bin/env bash
read -r key && [[ $key == b && ! -e $STUB/solid ]] || exit 0
date +%s%6N >"$NODE/fell"
touch "$NODE/down"
( sleep 10; [[ -e $STUB/fast ]] || echo dead >"$NODE/health"
    sleep 10; echo inactive >"$NODE/service"
    echo "boot-$RANDOM" >"$NODE/proc/sys/kernel/random/boot_id"; rm "$NODE/down"
    sleep 10; [[ ! -e $STUB/fast ]] || date +%s%6N >"$NODE/back"
    echo active >"$NODE/service"
    [[ -e $STUB/fast ]] || { sleep 10; date +%s%6N >"$NODE/back"; echo alive >"$NODE/health"; }
) </dev/null >/dev/null 2>&1 &
EOF
cat >"$stub/node/nft" <<'EOF'
#!/usr/bin/env bash
echo "nft $*" >>"$NODE/log"
case $* in
    '-c -f '*lazarus-pool.nft)
        grep -q 'chain out .* hook output .* ip daddr 192.0.2.30 tcp dport 4420 counter drop' "$3" &&
            grep -q 'chain in .* hook input .* ip saddr 192.0.2.30 tcp sport 4420 counter drop' "$3" ;;
    '-f '*lazarus-pool.nft) [[ ! -e $STUB/lagging ]] || /bin/sleep 3
        [[ ! -e $NODE/slow-shut ]] || /bin/sleep 0.8
        date +%s%6N >"$NODE/shut"; cp "$NODE/shut" "$NODE/shut.at" ;;
    'delete table inet lazarus-pool') rm "$NODE/shut" && date +%s%6N >"$NODE/opened" ;;
    'list tables') [[ ! -e $NODE/nft-broken ]] || exit 1
        [[ ! -e $NODE/shut ]] || echo 'table inet lazarus-pool' ;;
    'list chain inet lazarus-pool out')
        [[ -e $NODE/shut ]] || exit 1
        packets=17
        # knock-late: стучаться в закрытый пул начинают через 1,5 с после закрытия.
        [[ ! -e $NODE/idle ]] &&
            { [[ ! -e $STUB/knock-late ]] || (($(date +%s%6N) >= $(<"$NODE/shut.at") + 1500000)); } || packets=0
        echo "ip daddr 192.0.2.30 tcp dport 4420 counter packets $packets bytes 0 drop" ;;
    '-c -f '*) grep -q 'chain in .* ingress devices = { "eth0","eth1","eth2","eth3" } .* drop' "$3" &&
        grep -q 'chain out .* egress devices = { "eth0","eth1","eth2","eth3" } .* drop' "$3" ;;
    '-f '*) [[ ! -e $STUB/solid ]] || exit 0; date +%s%6N >"$NODE/fell"; touch "$NODE/down" ;;
    'delete table netdev lazarus-cut') rm "$NODE/down" && date +%s%6N >"$NODE/back" ;;
    *) exit 2 ;;
esac
EOF
cat >"$stub/node/systemd-run" <<'EOF'
#!/usr/bin/env bash
echo "systemd-run $*" >>"$NODE/log"
while [[ $1 == --* ]]; do
    [[ $1 != --on-active=* ]] || after=${1#*=}
    shift
done
[[ $after != *ms ]] || after=$(awk -v ms="${after%ms}" 'BEGIN { print ms / 1000 }')
(/bin/sleep "$after"; exec "$@") </dev/null >/dev/null 2>&1 &
EOF
# Узел живёт вдесятеро быстрее, кроме срока из systemd-run: его задаёт проверка.
cat >"$stub/node/sleep" <<'EOF'
#!/bin/sh
# busy: строки и отказ — по настоящим часам, иначе задержку первой строки не с чем сравнить.
[ ! -e "$STUB/busy" ] || [ "$1" = 10 ] || exec /bin/sleep "$1"
exec /bin/sleep "$(awk -v s="$1" "BEGIN { print s / 10 }")"
EOF
cat >"$stub/node/ip" <<'EOF'
#!/bin/sh
case $4 in
    192.0.2.10) echo '192.0.2.10 dev eth1 src 192.0.2.20 uid 0 \    cache ' ;;
    192.0.2.21) echo '192.0.2.21 dev eth2 src 192.0.2.20 uid 0 \    cache ' ;;
    192.0.2.11) echo '192.0.2.11 dev eth3 src 192.0.2.20 uid 0 \    cache ' ;;
    198.51.100.7) echo '198.51.100.7 via 203.0.113.1 dev eth0 src 203.0.113.20 uid 0 \    cache ' ;;
    *) exit 2 ;;
esac
EOF
printf '#!/bin/sh\ncat "$NODE/service"\n' >"$stub/node/systemctl"
printf '#!/bin/sh\ncat "$NODE/journal"\n' >"$stub/node/journalctl"
cat >"$stub/node/pgrep" <<'EOF'
#!/bin/sh
case $* in
    '-x lazarus-host') cat "$NODE/host" 2>/dev/null ;;
    '-f virtax-vmm --orders') [ ! -e "$NODE/pgrep-broken" ] || exit 3; cat "$NODE/vmm" ;;
    *) exit 2 ;;
esac
EOF
cat >"$stub/node/ss" <<'EOF'
#!/bin/sh
[ "$*" = '-Htn state established dst 192.0.2.30:4420' ] || exit 2
[ ! -e "$STUB/slow" ] || /bin/sleep 1
[ -e "$NODE/nopool" ] || echo '0 0 192.0.2.20:50000 192.0.2.30:4420'
EOF
cat >"$stub/vx" <<'EOF'
#!/usr/bin/env bash
echo "vx $*" >>"$STUB/log"
data=$(dirname "$0")/../deploy/run/testdata/vx
case "$1 $2" in
    'cluster version') cat "$data/cluster-version.out" ;;
    'node list') jq --arg health "$(<"$STUB/worker1/health")" \
        '(.members[] | select(.name == "worker-1")).health = $health' "$data/node-list-cluster.out" ;;
    'machine get') jq --arg on "${STUB_ON:-worker-1}" '.on = $on' "$data/machine-get-running.out" ;;
    *' list') # спрашивает только уборка
        [[ ! -e $STUB/worker1/down && ! -e $STUB/worker1/shut && ! -e $STUB/worker2/shut ]] || touch "$STUB/early"
        echo '{"none": []}' ;;
    *) exit 2 ;;
esac
EOF
cat >"$stub/lazarus" <<'EOF'
#!/bin/sh
echo >>"$STUB/asked"
[ "$(wc -l <"$STUB/asked")" != 2 ] || exit 1 # на второй вопрос контроллер не ответил
echo '{"units":[],"workers":[],"run":"r","now_us":1766577600000000}'
EOF
chmod +x "$stub"/* "$stub"/node/* 2>/dev/null
cat >"$copy/deploy/run/probe.sh" <<'EOF'
# shellcheck shell=bash
. "$(dirname "$0")/machine.sh"
. "$(dirname "$0")/faults.sh"
result_start probe
machine_init
eval "$PROBE"
EOF
git -C "$copy" init -q
git -C "$copy" add .gitignore deploy
git -C "$copy" -c user.name=t -c user.email=t@example.com commit -q -m t

ours=mch_d3330b59bee9a8d00cdd # машина из ответа vx machine get
vmm=()
host=''
# run КОМАНДЫ [ПЕРЕМЕННЫЕ…] — чистый стенд; вывод в $out, код в $code, отчёт в $report.
run() {
    local node tap pid probe=$1
    shift
    kill -9 "${vmm[@]}" $host 2>/dev/null || true
    rm -rf "$copy/results"
    state=$(mktemp -d "$copy/state.XXXX") # новая: таймеры прошлого прогона ещё живы и пишут в свою
    vmm=()
    for node in control worker1 worker2; do
        mkdir -p "$state/$node/proc/sys/kernel/random" "$state/$node/run"
        echo "boot-0" >"$state/$node/proc/sys/kernel/random/boot_id"
        echo active >"$state/$node/service"
        echo alive >"$state/$node/health"
    done
    printf 'node = "ctl-0"\nsecret = "ключ кластера"\n%s' "${TOML-$'dead_after = 12\n'}" >"$state/control/control.toml"
    # Процессы virtax-vmm: запасной, без карты; чужой машины; нашей.
    for tap in '' virtax-x242b32d virtax-x9bac19f; do
        (trap '' TERM; exec sleep 600) & # глухи к TERM: взять их может только SIGKILL
        disown
        pid=$! vmm+=("$!")
        mkdir -p "$state/worker1/proc/$pid/fdinfo"
        printf 'pos:\t0\n%s' "${tap:+$'iff:\t'$tap$'\n'}" >"$state/worker1/proc/$pid/fdinfo/7"
    done
    printf '%s\n' "${vmm[@]}" >"$state/worker1/vmm"
    (trap '' TERM; exec sleep 600) &
    disown
    host=$!
    echo "$host" >"$state/worker1/host"
    sed "s/mch_bc1e4732d487df57c2bb/$ours/" "$copy/deploy/run/testdata/vx/worker-taps.out" >"$state/worker1/journal"
    [[ -z ${SOLID:-} ]] || touch "$state/solid"
    [[ -z ${FAST:-} ]] || touch "$state/fast"
    [[ -z ${SLOW:-} ]] || touch "$state/slow"
    [[ -z ${HELD:-} ]] || touch "$state/held"
    [[ -z ${LAGGING:-} ]] || touch "$state/lagging"
    [[ -z ${BUSY:-} ]] || touch "$state/busy"
    [[ -z ${STAGGER:-} ]] || touch "$state/knock-late" "$state/worker2/slow-shut"
    [[ -z ${NOPOOL:-} ]] || touch "$state/$NOPOOL/nopool"
    [[ -z ${IDLE:-} ]] || touch "$state/$IDLE/idle"
    code=0
    setsid -w env --default-signal=INT -i PATH="$stub:$PATH" HOME="$copy" STUB="$state" PROBE="$probe" \
        VIRTAX_API=https://stand.invalid VIRTAX_API_KEY=x LAZARUS_LAYOUT=cluster LAZARUS_CONTROL_SSH=u@control \
        LAZARUS_WORKER1_SSH=u@worker1 LAZARUS_WORKER2_SSH=u@worker2 LAZARUS_CONTROL_AT=192.0.2.10 \
        LAZARUS_WORKER1_AT=192.0.2.20 LAZARUS_WORKER2_AT=192.0.2.21 LAZARUS_INGRESS_AT=192.0.2.11 \
        LAZARUS_NVME_PATH=192.0.2.30:4420 \
        LAZARUS_FAULT_NODES=worker1 "$@" bash "$copy/deploy/run/probe.sh" >"$state/out" 2>"$state/err" || code=$?
    out=$(<"$state/out")
    report=$(cat "$copy"/results/*.md 2>/dev/null || true)
}
fail() { die "$* (код $code): $out $(<"$state/err") $report"; }

# moment ВИД — первая строка вывода разбирается, отказ случился между её моментами, а между ними не больше секунды.
moment() {
    head -n 1 <<<"$out" | jq -e --arg kind "$1" --argjson fell "$(<"$state/worker1/fell")" '.kind == $kind and
        .node == "worker1" and .from_us <= $fell and $fell <= .to_us and .to_us - .from_us <= 1000000' >/dev/null ||
        fail "$1: момент отказа $(<"$state/worker1/fell") мимо"
}
# waited — последняя строка вывода, время, не раньше возвращения узла; перед ней — сколько ждали.
waited() {
    [[ -e $state/worker1/back && $(tail -n 1 <<<"$out") -ge $(<"$state/worker1/back") ]] ||
        fail "узел сочли вернувшимся рано"
    [[ $out == *"worker1 came back after "*" s"* ]] || fail "не сказано, сколько ждали"
}

# Пустой список, опечатка в нём, узел не из него: на узел никто не ходил.
for list in '' 'worker1 worker3'; do
    run : LAZARUS_FAULT_NODES="$list"
    [[ $code == 1 && ! -e $state/log && $(<"$state/err") == *LAZARUS_FAULT_NODES* ]] || fail "список '$list' принят"
done
for fault in 'fault_reboot worker2' 'fault_cut worker2 5' "fault_vmm $ours" 'fault_host worker2' \
    "vmm_at worker2 $ours" 'fault_pool 3'; do
    run "$fault" STUB_ON=worker-2 FAULT_BACK_S=1
    [[ $code == 1 && $(<"$state/err") == *"node 'worker2' may not be brought down"* && $(<"$state/log") != *"bash -s"* ]] ||
        fail "$fault: узел не из списка"
done

run 'fault_reboot worker1; node_back worker1 20; now_us'
((code == 0)) || fail "перезагрузка"
moment reboot
waited
FAST=1 run 'fault_reboot worker1; node_back worker1 20; now_us'
waited

run 'fault_cut worker1 4; node_back worker1 20; now_us'
((code == 0)) || fail "обрыв сети"
moment cut
waited
log=$(<"$state/worker1/log")
[[ $log == *"nft -c -f "*"systemd-run "*" --on-active=4 "*" sh -c nft delete "*$'\n'"nft -f "*$'\n'"nft delete "* ]] ||
    fail "возврат сети заведён не раньше обрыва: $log"

# С занятого узла первая строка идёт не сразу: узел шлёт строки ещё две секунды, чтобы она успела до отказа.
for fault in reboot 'cut 4'; do
    read -r kind seconds <<<"$fault"
    BUSY=1 run "fault_$kind worker1 $seconds"
    ((code == 0)) || fail "$kind занятого узла"
    moment "$kind"
done

run "fault_vmm $ours; now_us"
((code == 0)) || fail "смерть процесса машины"
if kill -0 "${vmm[2]}" 2>/dev/null; then fail "процесс машины жив"; fi
kill -0 "${vmm[0]}" "${vmm[1]}" || fail "убит чужой или запасной процесс"
head -n 1 <<<"$out" | jq -e --argjson after "$(tail -n 1 <<<"$out")" '.kind == "vmm" and .node == "worker1" and
    .from_us < $after and .to_us - .from_us <= 1000000 and $after - .to_us < 1000000' >/dev/null ||
    fail "vmm: момент мимо"

# Узел отвечает, но не падал: чужая метка прошлого обрыва и прежняя загрузка — не возвращение.
run 'fault_cut worker1 4 >/dev/null; node_back worker1 20; fault_expect worker1 none; node_back worker1 2' \
    FAULT_BACK_S=1
[[ $code == 1 && $(<"$state/err") == *"worker1 did not come back in 2 s"* ]] || fail "неупавший узел принят"
# ssh пережил бы такой обрыв: до узла не доходит.
run 'fault_cut worker1 3'
[[ $code == 1 && $(<"$state/err") == *"it takes more than 3 "* && $(<"$state/log") != *"bash -s"* ]] || fail "слишком короткий обрыв"
# Узел устоял: это провал, и ждать его возвращения уборке незачем.
for fault in 'fault_reboot worker1' 'fault_cut worker1 5'; do
    SOLID=1 run "$fault" FAULT_BACK_S=1
    [[ $code == 1 && -z $out && $(<"$state/err") == *"did not happen, code 1: "*"survived"* && $report != *"come back"* ]] ||
        fail "$fault: узел устоял, а отказ засчитан"
done

# Прогон прерван сразу после обрыва: уборка дожидается сети и только потом берётся за машины.
run 'fault_cut worker1 4; kill -TERM $$' FAULT_BACK_S=20
[[ $code == 143 && $report == *"worker1 came back after "*"removed everything labelled"* ]] || fail "прерванный прогон"
[[ -e $state/worker1/back && ! -e $state/early ]] || fail "уборка машин не дождалась сети"
run 'fault_cut worker1 4; kill -TERM $$' FAULT_BACK_S=1
[[ $report == *"worker1 did not come back in 1 s"*"cleanup faults_cleanup failed"*"removed everything labelled"* ]] ||
    fail "невернувшийся узел остановил уборку"

run 'fault_host worker1; now_us'
((code == 0)) || fail "смерть lazarus-host"
if kill -0 "$host" 2>/dev/null; then fail "lazarus-host жив"; fi
kill -0 "${vmm[@]}" || fail "вместе с lazarus-host убит чужой процесс"
head -n 1 <<<"$out" | jq -e --argjson after "$(tail -n 1 <<<"$out")" '.kind == "host" and .node == "worker1" and
    .from_us < $after and .to_us - .from_us <= 1000000 and $after - .to_us < 1000000' >/dev/null ||
    fail "host: момент мимо"
run 'rm "$STUB/worker1/host"; fault_host worker1'
[[ $code == 1 && -z $out && $(<"$state/err") == *"нет процесса lazarus-host"* ]] || fail "отказ без lazarus-host засчитан"

run "vmm_at worker1 $ours"
[[ $code == 0 && $out == "${vmm[2]}" ]] || fail "vmm_at: живой процесс не найден"
kill -0 "${vmm[2]}" || fail "vmm_at убил процесс"
# Нет карты в журнале (другая загрузка) и нет процесса с картой — «нет», а не ошибка.
for gone in ': >"$STUB/worker1/journal"' 'echo >"$STUB/worker1/vmm"'; do
    run "$gone; vmm_at worker1 $ours"
    [[ $code == 0 && $out == - ]] || fail "vmm_at после '$gone'"
done
# «Не знаю» — это не «нет»: ни строки в stdout и ни строки в файле результата.
for broken in down pgrep-broken; do
    run "touch \"\$STUB/worker1/$broken\"; if got=\$(vmm_at worker1 $ours); then echo принят; fi; echo \"[\$got]\""
    [[ $code == 0 && $out == '[]' && $report != *error:* ]] || fail "vmm_at при $broken"
done

# Пул: строка одна, на оба узла; возврат заведён раньше закрытия; открыт через СЕКУНД от начала вызова, и долгая
# проверка связи этот срок не сдвигает.
for slow in '' 1; do
    SLOW=$slow run 's=$(now_us); fault_pool 3; echo "$s"; sleep 4' LAZARUS_FAULT_NODES='worker1 worker2'
    ((code == 0)) || fail "закрытый пул"
    [[ $(wc -l <<<"$out") == 2 ]] || fail "pool: строк не одна"
    for node in worker1 worker2; do
        head -n 1 <<<"$out" | jq -e --argjson shut "$(<"$state/$node/shut.at")" '.kind == "pool" and
            .node == "worker1 worker2" and .from_us <= $shut and $shut <= .to_us and .to_us - .from_us <= 1500000' \
            >/dev/null || fail "pool: момент закрытия $node мимо"
        lasted=$(($(<"$state/$node/opened") - $(tail -n 1 <<<"$out")))
        ((lasted >= 3000000 && lasted < 3800000)) || fail "pool: $node открыт через $lasted мкс"
        log=$(<"$state/$node/log")
        [[ $log == *"nft -c -f "*"systemd-run "*" nft delete table inet lazarus-pool "*$'\n'"nft -f "* ]] ||
            fail "pool: возврат заведён не раньше закрытия: $log"
    done
done
# worker2 закрылся на 0,8 с позже, а постучались в оба ещё позже: промежуток — от закрытия первого до закрытия
# последнего, а не от стука.
STAGGER=1 run 'fault_pool 5' LAZARUS_FAULT_NODES='worker1 worker2'
((code == 0)) || fail "пул, закрытый не сразу"
for node in worker1 worker2; do
    head -n 1 <<<"$out" | jq -e --argjson shut "$(<"$state/$node/shut.at")" \
        '.from_us <= $shut and $shut <= .to_us and .to_us - .from_us <= 2200000' >/dev/null ||
        fail "pool: момент закрытия $node мимо"
done
run 'fault_pool 3' LAZARUS_LAYOUT=single LAZARUS_FAULT_NODES=control
[[ $code == 1 && $(<"$state/log") != *"bash -s"* && $(<"$state/err") == *"только в кластере"* ]] || fail "пул на одном сервере"
NOPOOL=worker2 run 'fault_pool 3' LAZARUS_FAULT_NODES='worker1 worker2'
[[ $code == 1 && -z $out && $(<"$state/err") == *"worker2: пул не там"* ]] || fail "нет соединения с пулом"
[[ ! -e $state/worker1/log && ! -e $state/worker2/log ]] || fail "без соединения пул всё равно закрывали"
# В пул никто не стучался: отказа не было, но правила стоят до таймера — уборка ждёт.
IDLE=worker2 run 'fault_pool 3' LAZARUS_FAULT_NODES='worker1 worker2' FAULT_BACK_S=20
[[ $code == 1 && -z $out && $(<"$state/err") == *"worker2: в сторону пула никто не стучался"* ]] ||
    fail "пустой счётчик принят"
[[ -e $state/worker2/opened && ! -e $state/early && $report == *"removed everything labelled"* ]] ||
    fail "пустой счётчик: уборка не дождалась пула"
# Прогон прерван с закрытым пулом: после отказа и посреди него.
for probe in 'fault_pool 4; kill -TERM $$' '(sleep 2; kill -TERM $$) & fault_pool 4'; do
    idle='' # посреди отказа: счётчик пуст, пока не прервут
    [[ $probe == fault_pool* ]] || idle=worker2
    IDLE=$idle run "$probe" LAZARUS_FAULT_NODES='worker1 worker2' FAULT_BACK_S=20
    [[ $code == 143 && $report == *"removed everything labelled"* ]] || fail "прерванный прогон с закрытым пулом"
    [[ -e $state/worker1/opened && -e $state/worker2/opened && ! -e $state/early ]] ||
        fail "уборка машин не дождалась пула"
done
# Прерван, пока команда закрытия ещё в дороге: открытому до срока пулу уборка не верит, а после срока ждёт снятия правил.
HELD=1 run '(sleep 1; kill -TERM $$) & fault_pool 4' LAZARUS_FAULT_NODES='worker1 worker2' FAULT_BACK_S=20
[[ $code == 143 && -e $state/worker1/opened && -e $state/worker2/opened && ! -e $state/early ]] ||
    fail "уборка не дождалась пула, команда закрытия которого была в дороге"
# Пул закрылся позже, чем сработал таймер возврата: таймер всё равно открывает.
LAGGING=1 run 'fault_pool 2' LAZARUS_FAULT_NODES='worker1 worker2' FAULT_BACK_S=5
for node in worker1 worker2; do
    [[ -e $state/$node/opened && ! -e $state/$node/shut ]] || fail "$node: таймер сработал раньше закрытия, пул закрыт"
done
run 'fault_pool 4; kill -TERM $$' LAZARUS_FAULT_NODES='worker1 worker2' FAULT_BACK_S=1
[[ $report == *"пул всё ещё закрыт"*"cleanup faults_cleanup failed"*"removed everything labelled"* ]] ||
    fail "неоткрытый пул остановил уборку"

# Узел молчит, когда пул уже пора открыть: молчание — не «открыт».
run 'fault_pool 4; touch "$STUB/worker1/down"; (sleep 6; rm "$STUB/worker1/down") & kill -TERM $$' LAZARUS_FAULT_NODES='worker1 worker2' FAULT_BACK_S=20
[[ $code == 143 && $report == *"removed everything labelled"* && ! -e $state/early ]] || fail "уборка не дождалась молчащего узла"
# Список таблиц не читается: это тоже не «открыт».
run 'fault_pool 4; touch "$STUB/worker1/nft-broken"; kill -TERM $$' LAZARUS_FAULT_NODES='worker1 worker2' FAULT_BACK_S=6
[[ $report == *"worker1: пул всё ещё закрыт"* ]] || fail "сбой nft list tables принят за открытый пул"

run 'run_meta "$STUB" true; clock_follow "$STUB/clock.jsonl"; sleep 4; echo "$CLOCK"'
((code == 0)) || fail "папка прогона"
if kill -0 "$out" 2>/dev/null; then fail "часы спрашивают и после прогона"; fi
jq -e '(.date | startswith("20")) and (.commit | length > 6) and .virtax == "0.1.18, build b987270b0e13a273" and
    .layout == "cluster" and .hardware == ["worker1: kernel 6.17.0, CPU 8", "worker2: kernel 6.17.0, CPU 8"] and
    .dead_after_s == 12 and .protected == true' "$state/meta.json" >/dev/null || fail "meta.json: $(<"$state/meta.json")"
[[ $(<"$state/from-toml") == 12 ]] || fail "из control.toml вышло лишнее: $(<"$state/from-toml")"
lines=$(wc -l <"$state/clock.jsonl")
((lines >= 2 && lines < $(wc -l <"$state/asked"))) || fail "clock.jsonl: строк $lines"
jq -es 'all(.now_us == 1766577600000000 and .sent_us <= .received_us and .received_us - .sent_us < 1000000)' \
    "$state/clock.jsonl" >/dev/null || fail "clock.jsonl: $(<"$state/clock.jsonl")"
TOML='' run 'run_meta "$STUB" false'
jq -e '.dead_after_s == 30 and .protected == false' "$state/meta.json" >/dev/null || fail "meta.json контрольного прогона"
echo "отказы узлов и папка прогона: проверены на подделке"

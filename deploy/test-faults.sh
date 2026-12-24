#!/usr/bin/env bash
# Прогон deploy/run/faults.sh и папки прогона (run_meta, clock_follow) с подставными vx, ssh и узлами — это не virtax, и
# никто не падает. faults-node.sh исполняется как есть, но /proc и /run у каждого узла свои, а nft, systemd-run и
# journalctl — заглушки. Время настоящее: проверяются и порядок, и моменты.
# shellcheck disable=SC2016 # переменные в одинарных кавычках раскрывает не этот скрипт, а заглушка или probe.sh
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"
need_cmd jq git setsid

copy=$(mktemp -d)
trap 'kill "${vmm[@]}" 2>/dev/null; rm -rf "$copy"' EXIT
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
[[ ! -e $NODE/down ]] || { echo "ssh: connect to host 192.0.2.20 port 22: Connection timed out" >&2; exit 255; }
case $command in
    *'uname -n'*) echo stand-node ;;
    *installed-server-version-control*) echo 0.1.18 ;;
    *'echo "ядро'*) echo "ядро 6.17.0, CPU 8" ;;
    *control.toml*) sh -c "$(sed "s#^sudo -n ##; s#/etc/virtax/#$NODE/#" <<<"$command")" | tee -a "$STUB/from-toml" ;;
    *'bash -s'*)
        set -o pipefail
        sed "s#>/proc/sysrq-trigger#| fall#; s#/proc/#$NODE/proc/#g; s#/run/#$NODE/run/#g" |
            PATH="$(dirname "$0")/node:$PATH" bash -c "${command#sudo -n }" | while IFS= read -r line; do
            [[ ! -e $NODE/down ]] || { [[ $* == *ServerAliveInterval=1* ]] || /bin/sleep 60; exit 255; }
            printf '%s\n' "$line"
        done ;;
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
    '-c -f '*) grep -q 'chain in .* ingress devices = { "eth0","eth1","eth2" } .* drop' "$3" &&
        grep -q 'chain out .* egress devices = { "eth0","eth1","eth2" } .* drop' "$3" ;;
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
(/bin/sleep "$after"; exec "$@") </dev/null >/dev/null 2>&1 &
EOF
# Узел живёт вдесятеро быстрее, кроме срока из systemd-run: его задаёт проверка.
printf '#!/bin/sh\nexec /bin/sleep "$(awk -v s="$1" "BEGIN { print s / 10 }")"\n' >"$stub/node/sleep"
cat >"$stub/node/ip" <<'EOF'
#!/bin/sh
case $4 in
    192.0.2.10) echo '192.0.2.10 dev eth1 src 192.0.2.20 uid 0 \    cache ' ;;
    192.0.2.21) echo '192.0.2.21 dev eth2 src 192.0.2.20 uid 0 \    cache ' ;;
    198.51.100.7) echo '198.51.100.7 via 203.0.113.1 dev eth0 src 203.0.113.20 uid 0 \    cache ' ;;
    *) exit 2 ;;
esac
EOF
printf '#!/bin/sh\ncat "$NODE/service"\n' >"$stub/node/systemctl"
printf '#!/bin/sh\ncat "$NODE/journal"\n' >"$stub/node/journalctl"
printf '#!/bin/sh\ncat "$NODE/vmm"\n' >"$stub/node/pgrep"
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
        [[ ! -e $STUB/worker1/down ]] || touch "$STUB/early"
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
# run КОМАНДЫ [ПЕРЕМЕННЫЕ…] — чистый стенд; вывод в $out, код в $code, отчёт в $report.
run() {
    local node tap pid probe=$1
    shift
    kill "${vmm[@]}" 2>/dev/null || true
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
        sleep 600 &
        disown
        pid=$! vmm+=("$!")
        mkdir -p "$state/worker1/proc/$pid/fdinfo"
        printf 'pos:\t0\n%s' "${tap:+$'iff:\t'$tap$'\n'}" >"$state/worker1/proc/$pid/fdinfo/7"
    done
    printf '%s\n' "${vmm[@]}" >"$state/worker1/vmm"
    sed "s/mch_bc1e4732d487df57c2bb/$ours/" "$copy/deploy/run/testdata/vx/worker-taps.out" >"$state/worker1/journal"
    [[ -z ${SOLID:-} ]] || touch "$state/solid"
    [[ -z ${FAST:-} ]] || touch "$state/fast"
    code=0
    setsid -w env --default-signal=INT -i PATH="$stub:$PATH" HOME="$copy" STUB="$state" PROBE="$probe" \
        VIRTAX_API=https://stand.invalid VIRTAX_API_KEY=x LAZARUS_LAYOUT=cluster LAZARUS_CONTROL_SSH=u@control \
        LAZARUS_WORKER1_SSH=u@worker1 LAZARUS_WORKER2_SSH=u@worker2 LAZARUS_CONTROL_AT=192.0.2.10 \
        LAZARUS_WORKER1_AT=192.0.2.20 LAZARUS_WORKER2_AT=192.0.2.21 \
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
    [[ $out == *"worker1 вернулся за "*" с"* ]] || fail "не сказано, сколько ждали"
}

# Пустой список, опечатка в нём, узел не из него: на узел никто не ходил.
for list in '' 'worker1 worker3'; do
    run : LAZARUS_FAULT_NODES="$list"
    [[ $code == 1 && ! -e $state/log && $(<"$state/err") == *LAZARUS_FAULT_NODES* ]] || fail "список '$list' принят"
done
for fault in 'fault_reboot worker2' 'fault_cut worker2 5' "fault_vmm $ours"; do
    run "$fault" STUB_ON=worker-2 FAULT_BACK_S=1
    [[ $code == 1 && $(<"$state/err") == *"ронять узел 'worker2' нельзя"* && $(<"$state/log") != *"bash -s"* ]] ||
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
[[ $code == 1 && $(<"$state/err") == *"worker1 не вернулся за 2 с"* ]] || fail "неупавший узел принят"
# ssh пережил бы такой обрыв: до узла не доходит.
run 'fault_cut worker1 3'
[[ $code == 1 && $(<"$state/err") == *"нужно больше 3 "* && $(<"$state/log") != *"bash -s"* ]] || fail "слишком короткий обрыв"
# Узел устоял: это провал, и ждать его возвращения уборке незачем.
for fault in 'fault_reboot worker1' 'fault_cut worker1 5'; do
    SOLID=1 run "$fault" FAULT_BACK_S=1
    [[ $code == 1 && -z $out && $(<"$state/err") == *"не удался, код 1: "*"пережил"* && $report != *верн* ]] ||
        fail "$fault: узел устоял, а отказ засчитан"
done

# Прогон прерван сразу после обрыва: уборка дожидается сети и только потом берётся за машины.
run 'fault_cut worker1 4; kill -TERM $$' FAULT_BACK_S=20
[[ $code == 143 && $report == *"worker1 вернулся за "*"убрано всё с меткой"* ]] || fail "прерванный прогон"
[[ -e $state/worker1/back && ! -e $state/early ]] || fail "уборка машин не дождалась сети"
run 'fault_cut worker1 4; kill -TERM $$' FAULT_BACK_S=1
[[ $report == *"worker1 не вернулся за 1 с"*"уборка faults_cleanup не удалась"*"убрано всё с меткой"* ]] ||
    fail "невернувшийся узел остановил уборку"

run 'run_meta "$STUB" true; clock_follow "$STUB/clock.jsonl"; sleep 4; echo "$CLOCK"'
((code == 0)) || fail "папка прогона"
if kill -0 "$out" 2>/dev/null; then fail "часы спрашивают и после прогона"; fi
jq -e '(.date | startswith("20")) and (.commit | length > 6) and .virtax == "0.1.18, сборка b987270b0e13a273" and
    .layout == "cluster" and .hardware == ["worker1: ядро 6.17.0, CPU 8", "worker2: ядро 6.17.0, CPU 8"] and
    .dead_after_s == 12 and .protected == true' "$state/meta.json" >/dev/null || fail "meta.json: $(<"$state/meta.json")"
[[ $(<"$state/from-toml") == 12 ]] || fail "из control.toml вышло лишнее: $(<"$state/from-toml")"
lines=$(wc -l <"$state/clock.jsonl")
((lines >= 2 && lines < $(wc -l <"$state/asked"))) || fail "clock.jsonl: строк $lines"
jq -es 'all(.now_us == 1766577600000000 and .sent_us <= .received_us and .received_us - .sent_us < 1000000)' \
    "$state/clock.jsonl" >/dev/null || fail "clock.jsonl: $(<"$state/clock.jsonl")"
TOML='' run 'run_meta "$STUB" false'
jq -e '.dead_after_s == 30 and .protected == false' "$state/meta.json" >/dev/null || fail "meta.json контрольного прогона"
echo "отказы узлов и папка прогона: проверены на подделке"

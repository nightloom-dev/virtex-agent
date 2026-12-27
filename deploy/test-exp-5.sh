#!/usr/bin/env bash
# Прогон deploy/run/exp-5.sh с подставными vx и ssh — это не virtax: сеть никто не режет, машина и tcpdump изображены, а
# моменты узла заданы числами. Настоящие здесь — сам скрипт, клиент TCP, разбор пакетов и сторож из faults-node.sh.
# shellcheck disable=SC2016 # переменные в заглушках раскрывают они сами
# shellcheck source=deploy/test-stand.sh
. "$(dirname "$0")/test-stand.sh"
need_cmd python3

mv "$copy/stub/vx" "$copy/stub/vx-base"
mv "$copy/stub/ssh" "$copy/stub/ssh-base"
cat >"$copy/stub/vx" <<'STUB_VX'
#!/usr/bin/env bash
# Поверх test-vx.sh: воркер мёртв, пока отрезан, команды в машине и пробная машина на вернувшемся воркере.
set -eu
base() { exec "$(dirname "$0")/vx-base" "$@"; }
echo "vx $*" >>"$STUB/calls"
case "$1 $2" in
    "node list")
        [[ -e $STUB/cut && ! -e $STUB/interrupted ]] || base "$@"
        base "$@" | jq '(.members[] | select(.name == "worker-1")).health = "dead"' ;;
    "machine exec") echo PONG ;;
    "machine create")
        [[ " $* " != *" --name lazarus-agent "* ]] || rm -f "$STUB/removed"
        printf '%q ' "$@" >>"$STUB/created"
        base "$@" ;;
    "machine wait")
        [[ $4 != running || -z ${STUB_STUCK:-} ]] || { echo "error: it is still stopped" >&2; exit 1; }
        base "$@" ;;
    "machine remove") rm -f "$STUB/cut"; touch "$STUB/removed"; base "$@" ;;
    "port allocate") base "$@" | jq --argjson port "$STUB_PORT" '.port = $port | .address = "127.0.0.1"' ;;
    *) base "$@" ;;
esac
STUB_VX
cat >"$copy/stub/ssh" <<'STUB_SSH'
#!/usr/bin/env bash
# Поверх test-ssh.sh: воркер, который отрезают, сторож на нём и tcpdump на control. STUB_GONE_US — через сколько после
# возврата сети кончился процесс («-» — работает), STUB_BEFORE и STUB_AFTER — пакетов машины на ingress до и после.
[[ $1 != -G ]] || exit 0
for last; do :; done
back=2000000000000000 # когда узел вернул сеть, мкс по его часам
note() { echo "$*" >>"$STUB/calls"; }
case $last in
    *'bash -s -- state'*)
        mark=$(cat "$STUB/mark" 2>/dev/null || echo -)
        # Сеть возвращается, когда машину удалили; у прерванного прогона — со второго вопроса уборки.
        if [[ -e $STUB/interrupted ]]; then
            echo >>"$STUB/asked"
            (($(wc -l <"$STUB/asked") > 1)) || mark=-
        elif [[ ! -e $STUB/removed ]]; then mark=-; fi
        note "state $mark"
        echo "boot-1 $mark active" ;;
    *'bash -s -- cut '*)
        read -ra words <<<"${last#*-- cut }"
        echo "${words[1]}" >"$STUB/mark"
        touch "$STUB/cut"
        note cut
        echo
        exit 255 ;;
    *'bash -s -- vmm-at '*)
        if [[ -e $STUB/removed && ${STUB_GONE_US:-2000000} != - ]]; then echo -; else echo 4242; fi ;;
    *'bash -s -- watch '*) note "watch ${last##* }" ;;
    *'bash -s -- unwatch'*) note unwatch ;;
    *'bash -s -- moments'*)
        echo $back
        if [[ ${STUB_GONE_US:-2000000} == - ]]; then echo -; else echo $((back + ${STUB_GONE_US:-2000000})); fi ;;
    *'bash -s -- catching-up '*) echo 3 ;;
    'command -v tcpdump'*) ;;
    *'exec tcpdump'*)
        note tcpdump
        rm -f "$STUB/wire-stop"
        echo "listening on any" >&2
        until [[ -e $STUB/wire-stop ]]; do /bin/sleep 0.05; done
        PYTHONDONTWRITEBYTECODE=1 python3 - "$STUB_E2E" "$STUB_DATA" <<'PY'
import json, os, sys

sys.path.insert(0, sys.argv[1])
from test_verdict import tcpdump, tunnel

machine = json.load(open(sys.argv[2] + "/machine-create.out"))
address = next(d["address"] for d in machine["shape"]["devices"] if d["kind"] == "net")
away = 1_900_000_000_000_000
before, after = int(os.environ.get("STUB_BEFORE", 2)), int(os.environ.get("STUB_AFTER", 0))
times = [away - 1_000_000 + n for n in range(before)] + [away + 1_000_000 + n * 500_000 for n in range(after)]
seen = [tunnel(at, source=address) for at in times] + [tunnel(away, source="192.0.2.99")]  # чужая машина
print("\n".join(seen))
sys.stderr.write(tcpdump(len(seen)))
PY
        ;;
    *'kill -INT'*) touch "$STUB/wire-stop" ;;
    *'kill -USR1'* | *'rm -f /tmp/'*) ;;
    'date +%s%6N')
        [[ -z ${STUB_INT_AT_CUT:-} ]] || { touch "$STUB/interrupted"; kill -INT 0; }
        echo 1900000000000000 ;;
    *'is-active lazarus-raft-watch'*) echo "${STUB_SERVICE:-active}" ;;
    *control.toml*) echo 12 ;;
    *) exec "$(dirname "$0")/ssh-base" "$@" ;;
esac
STUB_SSH
chmod +x "$copy/stub/vx" "$copy/stub/ssh"
printf '#!/bin/sh\nexec /bin/sleep 0.02\n' >"$copy/stub/sleep"
chmod +x "$copy/stub/sleep"

# Публичный порт: на строку подписки отвечает сообщениями, как Redis в машине.
python3 -I - "$copy/port" <<'PY' &
import os, socketserver, sys, time


class Publisher(socketserver.StreamRequestHandler):
    def handle(self):
        if not self.rfile.readline().startswith(b"SUBSCRIBE exp5"):
            return
        try:
            for _ in range(20):
                self.wfile.write(b"*3\r\n$7\r\nmessage\r\n$4\r\nexp5\r\n$4\r\ntick\r\n")
                time.sleep(0.1)
            self.rfile.read()
        except OSError:
            pass


with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Publisher) as server:
    with open(sys.argv[1] + ".tmp", "w") as f:
        f.write(str(server.server_address[1]))
    os.rename(sys.argv[1] + ".tmp", sys.argv[1])
    server.serve_forever()
PY
server=$!
trap 'kill "$server" 2>/dev/null; rm -rf "$copy"' EXIT
within_s=$((SECONDS + 10))
until [[ -s $copy/port ]]; do
    ((SECONDS < within_s)) || die "подставной публичный порт не поднялся"
    sleep 0.1
done

# exp [ПЕРЕМЕННЫЕ…] — один прогон скрипта; по умолчанию одна попытка.
exp() {
    run deploy/run/exp-5.sh STUB_PORT="$(<"$copy/port")" STUB_E2E="$ROOT/e2e" LAZARUS_FAULT_NODES=worker1 \
        LAZARUS_CONTROL_AT=192.0.2.10 LAZARUS_INGRESS_AT=192.0.2.11 LAZARUS_WORKER1_AT=192.0.2.20 \
        LAZARUS_WORKER2_AT=192.0.2.21 EXP5_RUNS=1 "$@"
}
calls() { cat "$copy/state/calls"; }

exp EXP5_RUNS=3
((code == 0)) || fail "удачный прогон не прошёл"
has "**да**, прогонов: 3"
has "завершил машину за 2.0 с, пакетов нет"
has "Служба lazarus-raft-watch на control: active."
all_removed
[[ $(grep -c '^watch 4242$' "$copy/state/calls") == 3 && $(grep -c '^unwatch$' "$copy/state/calls") == 3 ]] ||
    fail "сторож не на каждый прогон: $(calls)"
made=$(<"$copy/state/created")
[[ $made != *lazarus-guest* && $made == *tcp_rto_max_ms* && $made == *tcp_retries2* ]] ||
    fail "машина не та: с агентом или без пределов TCP: $made"
# Сначала запись и сторож, потом обрыв.
order=$(grep -nxE 'tcpdump|watch 4242|cut' "$copy/state/calls" | head -n 3 | cut -d: -f2 | paste -sd,)
[[ $order == 'tcpdump,watch 4242,cut' ]] || fail "порядок: $order"
[[ ${made%%redis-server*} == *tcp_rto_max_ms*tcp_retries2* ]] || fail "Redis запущен раньше пределов TCP: $made"
# После обрыва: дождались dead, остановили силой, удалили.
order=$(sed -n '/^cut$/,$p' "$copy/state/calls" | grep -oE '^vx (node list|machine stop .*--force|machine remove)' |
    awk '{ print $3 }' | uniq | head -n 3 | paste -sd,)
[[ $order == 'list,stop,remove' ]] || fail "порядок после обрыва: $order"

exp EXP5_RUNS=3 STUB_GONE_US=- STUB_AFTER=3
has "**нет** — прогон 1: машина работает (pid 4242 на worker1)"
has "пакетов старой машины на ingress после возврата: 3, шли 1.0 с"
has "Дальше не гоняли"
[[ $report != *"## Прогон 2"* ]] || fail "после работающей старой машины гоняли дальше"

exp STUB_AFTER=4
has "**нет** — прогон 1: процесс кончился через 2.0 с, но пакетов старой машины на ingress после возврата: 4, шли 1.5 с"

exp STUB_GONE_US=61000000
has "**нет** — прогон 1: процесс кончился только через 61.0 с, срок — 60 с"

exp STUB_GONE_US=-1000000
has "**не доказано**, прогонов с «да» 0 из 3: прогон 1: процесс машины кончился ещё до возврата сети"

exp STUB_BEFORE=0
has "**не доказано**, прогонов с «да» 0 из 3: прогон 1: пакетов машины не видно и до обрыва"

exp STUB_GONE_US=- STUB_STUCK=1 STUB_SERVICE=inactive
has "прогон 1: воркер не догнал кластер (A-42)"
has "строк «view to catch up» в журнале virtax-worker: 3"
has "**не доказано**"
has "Служба lazarus-raft-watch на control: inactive — не работает"
[[ $report != *"**нет**"* ]] || fail "не догнавший воркер назван ответом «нет»"

exp
has "**не доказано**, прогонов с «да» 1 из 3"

exp EXP5_CUT_S=191
[[ $code != 0 && $(<"$copy/state/out") == *"больше 190 с нельзя"* ]] || fail "слишком долгий обрыв принят"

exp LAZARUS_FAULT_NODES='worker1 other'
((code != 0)) || fail "чужой узел в списке принят"
[[ $(<"$copy/state/out") == *"'other' is not a worker"* && ! -e $copy/state/log && -z $report ]] ||
    fail "отказ не до первого действия"

rm -f "$copy/state/calls" "$copy/state/asked"
exp STUB_INT_AT_CUT=1
((code == 130)) || fail "прерванный прогон: не тот код"
# Уборка спросила узел, дождалась метки возврата и только потом убрала сторожа.
after=$(sed -n '/^cut$/,$p' "$copy/state/calls" | grep -E '^(state |unwatch)')
[[ $(paste -sd, <<<"$after") =~ ^state\ -,state\ [0-9]+,unwatch$ ]] || fail "узел не дождались до уборки сторожа: $after"
all_removed

[[ $(python3 "$ROOT/deploy/run/tunnel.py" filter 192.0.2.20) == 'udp port 6082 and src host 192.0.2.20' ]] ||
    die "фильтр туннеля не тот"

# Сторож и моменты из faults-node.sh как есть: вместо systemd-run — обычный фон, /run — своя папка.
node=$copy/node
mkdir -p "$node/bin" "$node/run"
sed "s#/run/lazarus-#$node/run/lazarus-#g" "$ROOT/deploy/run/faults-node.sh" >"$node/faults-node.sh"
printf '#!/bin/sh\nwhile [ "$1" != sh ]; do shift; done\n"$@" >/dev/null 2>&1 &\n' >"$node/bin/systemd-run"
printf '#!/bin/sh\n:\n' >"$node/bin/systemctl"
printf '#!/bin/sh\nprintf "%%s\\n" "a view to catch up" other "view to catch up"\n' >"$node/bin/journalctl"
chmod +x "$node"/bin/*
on_stub() { PATH="$node/bin:$PATH" bash "$node/faults-node.sh" "$@"; }
/bin/sleep 30 &
watched=$!
on_stub watch "$watched"
/bin/sleep 0.3
[[ $(on_stub moments) == $'-\n-' ]] || die "сторож записал конец живого процесса"
echo mark >"$node/run/lazarus-healed"
kill "$watched"
wait "$watched" 2>/dev/null || true
within_s=$((SECONDS + 10))
until [[ -e $node/run/lazarus-gone ]]; do
    ((SECONDS < within_s)) || die "сторож не записал конец процесса"
    /bin/sleep 0.05
done
{ read -r healed && read -r gone; } < <(on_stub moments)
((${#healed} == 16 && ${#gone} == 16 && gone >= healed)) || die "моменты не в микросекундах: $healed $gone"
[[ $(on_stub catching-up 0) == 2 ]] || die "строки журнала не посчитаны"
on_stub unwatch
[[ ! -e $node/run/lazarus-gone ]] || die "unwatch не убрал метку"

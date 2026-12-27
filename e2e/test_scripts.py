"""Скрипты приёмки на подставном стенде: vx, ssh, lazarus, нагрузку и отказы изображает этот процесс, время идёт от sleep.

Проверяется сам скрипт: порядок действий, вердикт, уборка. О virtax и о контроллере такой прогон не говорит ничего.
"""

import collections
import contextlib
import json
import os
import pathlib
import re
import select
import shutil
import socket
import socketserver
import subprocess
import tempfile
import threading
import time
import unittest
from itertools import pairwise

import clock
from test_verdict import MS, SECOND, START, Run, status, tcpdump, tunnel
from verdict import STEPS

ROOT = pathlib.Path(__file__).resolve().parent.parent
REAL = ROOT / "deploy/run/testdata/vx"  # ответы настоящего vx; здесь в них меняется только id
MACHINE = json.loads((REAL / "machine-create.out").read_text(encoding="utf-8"))
ADDRESS = next(device["address"] for device in MACHINE["shape"]["devices"] if device["kind"] == "net")
PERIOD = 250 * MS
WAIT_S = "40"  # время стенда: по секунде на попытку
EARLY = 7  # чужих пакетов tcpdump успевает посчитать до установки фильтра
OFF = "lazarus.protect=off"

KEY, TOKEN = "key-5f3a", "host-7c1d"  # ключ Control API и токен lazarus-host

# Любая команда стенда: её слова уходят сюда, обратно идут строки stdout (1), stderr (2) и код выхода (x). Скрипт для
# узла, пришедший по stdin, — последнее слово. Чужой токен контроллер не принимает; STRANGER — что он ответит вместо
# этого, welcome — примет.
STUB = r"""#!/bin/bash
if [[ ${0##*/} == lazarus && $LAZARUS_TOKEN != x && ${STRANGER:-} != welcome ]]; then
    echo "lazarus: ${STRANGER:-the controller rejected the token}" >&2
    exit 1
fi
[[ "$*" != *"bash -s"* ]] || set -- "$@" "$(cat)"
exec 3<>"/dev/tcp/127.0.0.1/$STAND"
trap 'echo stop >&3' TERM
{ echo $#; printf '%s\0' "${0##*/}" "$@"; } >&3
while IFS= read -r line <&3; do
    case $line in
        1*) printf '%s\n' "${line:1}" ;;
        2*) printf '%s\n' "${line:1}" >&2 ;;
        x*) exit "${line:1}" ;;
    esac
done
exit 99
"""
# Вместо deploy/run/faults.sh: у него свои тесты, здесь важно, когда и что сценарий роняет. LAWLESS — отказ чужому узлу
# не отклонён (mild), отклонён, когда узел уже упал (late), или не удался по другой причине (lost).
FAULTS = """
fault_reboot() {
    if [[ " $LAZARUS_FAULT_NODES " != *" $1 "* ]]; then
        case ${LAWLESS:-} in
            mild) return ;;
            late) fault boot "$1" ;;
            lost) die "$1: нет связи" ;;
        esac
        die "node '$1' may not be brought down: it is not in the list"
    fi
    fault reboot "$1"
}
fault_cut() { fault cut "$1" "$2"; }
fault_host() { fault host "$1"; }
fault_pool() { fault pool "$1"; }
fault_vmm() { fault vmm "$1"; }
vmm_at() { fault process "$1" "$2"; }
node_back() { fault back "$1"; }
run_meta() { fault meta "$2"; }
clock_follow() { :; }
"""


class Call(socketserver.StreamRequestHandler):
    def handle(self):
        count = int(self.rfile.readline())
        words = [b"".join(iter(lambda: self.rfile.read(1), b"\0")).decode() for _ in range(count + 1)]
        with contextlib.suppress(BrokenPipeError):  # нагрузку убили: отвечать уже некому
            self.say("x", self.server.stand.answer(self, words[0], words[1:]) or 0)

    def say(self, kind, text):
        self.wfile.write("".join(f"{kind}{line}\n" for line in str(text).splitlines()).encode())

    def out(self, text):
        self.say("1", text)


def listening(*ports):
    """/proc/net/tcp машины, где эти порты слушают, а на порт 22 смотрит ещё и чужое соединение."""
    rows = [f"00000000:{port:04X} 00000000:0000 0A" for port in ports] + ["0100007F:C001 0100007F:0016 01"]
    return "\n".join(f"{n:4}: {row} 00000000:00000000" for n, row in enumerate(rows))


def host(args):
    """Куда идёт ssh."""
    return args[args.index("--") + 1]


class Stand:
    """Одна машина под защитой. Журнал и пакеты пишет Run: под нагрузкой эпоха каждые PERIOD, и ещё одна, запоздалая,
    когда нагрузка кончилась."""

    GOOD = {  # чем прогон может отличаться от хорошего
        "ahead": 0,  # на столько мкс часы воркера впереди часов контроллера
        "spoil": lambda run: None,  # порча журнала и пакетов перед самым концом
        "on": {},  # часть команды → что ещё при ней случится
        "leak": False,  # наружу вышел лишний пакет: посреди отказа, а на ingress — от старой машины
        "blind": False,  # на стенде не видно того, что видно обязано быть
        "hides": "",  # часть окружения или файлов машины, которой не видно
        "broken": False,  # соединения клиентов не дожили до конца
        "refused": 0,  # столько команд нагрузки отклонил Redis
        "shut": False,  # нагрузка не подключилась
        "lossy": False,  # отчёт по папке прогона красный
        "unread": 0,  # столько ключей нагрузка не прочитала обратно
        "absent": 0,  # столько клиентов не подключилось
        "windows": False,  # контроллер умеет окна компактификации
        "pool": None,  # ответ vx cluster pool
        "slow": False,  # кластер успел счесть воркер мёртвым
        "mute": False,  # vx node list не отвечает
        "deaf": False,  # не отвечает сам воркер
        "third": {},  # каким выйдет третий failover: ключи Run.failover
        "failed": {},  # номер отказа (с 1) → окно, в котором он оставил машину FAILED без failover; None — вне окна
        "cold": False,  # после отказа машина загрузилась заново
        "immortal": False,  # вернувшийся воркер не завершает старую машину
        "open_pool": False,  # пул на деле не закрылся
        "dies": False,  # контроллер упадёт посреди failover, а не после него
        "key": None,  # где лежит ключ Control API: guest или файл воркера
        "late": 0,  # sshd в машине открывает порт на столько секунд позже Redis
        "bare": False,  # на узлах нет tcpdump
        "unwritten": "",  # команда lazarus-bench, у которой так и не появится подтверждённой записи
    }

    def __init__(self, **odd):
        assert odd.keys() <= self.GOOD.keys(), odd
        self.__dict__.update({**self.GOOD, **odd})
        self.run, self.lock = Run(), threading.RLock()
        self.live, self.count, self.labels = {}, collections.Counter(), []
        self.loaded = self.paused = False
        self.shell_at = None  # когда sshd в машине откроет порт
        self.left = 0  # сколько эпох ещё снять без нагрузки
        self.due = self.back = 0  # когда готова следующая точка; когда агент снова ответит
        self.dropped = 0  # сколько выбросила очередь
        self.wire, self.wire_stop, self.wire_at = None, threading.Event(), None
        self.clients, self.reader, self.follower = [], None, None
        self.wrong, self.script = [], None
        self.unit, self.machine, self.worker, self.down = "mch_1", "mch_1", "worker-1", set()
        self.returns = None  # когда отрезанный узел вернётся сам
        self.linked = collections.Counter()  # когда lazarus-host воркера снова подключится: позже, чем воркер оживёт
        self.faults, self.seen = [], 0  # какие были отказы; на какой эпохе скрипт последний раз смотрел на машину
        self.verdict_at = self.gone_at = None  # когда контроллер заметит отказ; с какого мига старой машины не слышно
        self.first, self.inside = [], []  # журнал прежнего запуска контроллера; что скрипт положил в машину
        self.dead = None  # машина FAILED: окно, в котором это случилось; "" — вне окна
        self.asked = 0  # сколько раз спросили состояние такой машины
        self.pool_back = self.ended = 0  # когда вернётся пул; когда вернувшийся воркер завершит старую машину

    def sleep(self, us):
        until = self.run.now + us
        if self.verdict_at is not None and self.verdict_at <= until:
            self.run.now, self.verdict_at = self.verdict_at, None
            self.move()
        while (self.loaded or self.left) and not self.paused and self.verdict_at is None and self.dead is None:
            ready = max(self.due, max(self.back, self.pool_back) + PERIOD, self.run.now)
            if ready > until:
                break
            wait = ready - self.run.now
            if self.window():
                self.run.window(self.window(), length=wait)
            else:
                self.run.epoch(period=wait)
            self.due = self.run.now + PERIOD
            self.left = 0
        self.run.now = max(self.run.now, until)
        if self.returns and self.returns <= self.run.now:
            self.restore()

    def restore(self):
        """Узел снова в сети. Не успели счесть его мёртвым — failover уже не будет."""
        for node in self.down:
            self.linked[node.replace("worker", "worker-")] = self.run.now + 3 * SECOND
        self.down.clear()
        self.returns = self.verdict_at = None
        self.ended = self.run.now + 2 * SECOND

    def load(self, on):
        self.loaded = on
        self.left = int(not on)
        self.due = self.run.now + (PERIOD if on else 6 * PERIOD)

    def closed(self):
        return sum("window_closed" in e for e in self.run.log)

    def window(self):
        """Окно открыто с последней эпохи поколения до следующей, своей базовой."""
        if self.windows and self.run.last - self.run.base == 40:
            return "FULL" if self.closed() == 11 else "GENERATION"

    def answer(self, call, name, args):
        line = " ".join(args)
        if line.startswith("machine logs"):
            return self.logs(call)
        if line == "events --follow":
            return self.follow(call)
        for part, act in self.on.items():
            if part in line:
                act(self)
        with self.lock:
            if name == "sleep":
                return self.sleep(int(float(args[0]) * SECOND))
            if name == "lazarus":
                return self.lazarus(call, args)
            if name == "vx":
                return self.vx(call, args, line)
            if name == "fault":
                return self.fault(call, *args)
            if name == "lazarus-bench" and args[0] == "report":
                pathlib.Path(args[3] + ".md").write_text("отчёт по папке прогона\n", encoding="utf-8")
                groups = {"redis/capped": {"never_connected": 0}, "redis/plain": {"never_connected": self.absent}}
                made = {"losses": {"unread": self.unread}, "connections": groups}
                pathlib.Path(args[3] + ".json").write_text(json.dumps(made), encoding="utf-8")
                return int(self.lossy)
            if name == "ssh" and "exec tcpdump" not in line:
                return self.ssh(call, args, line)
            if name == "ssh":
                self.wire, self.wire_at, self.tunnel = call, host(args), " -x " in line
                if self.tunnel != (self.wire_at == "u@control"):
                    self.wrong.append(f"tcpdump не там: {line}")
                if self.tunnel and "udp port 6082 and src host worker1.invalid" not in line:
                    self.wrong.append(f"tcpdump ловит не с отрезанного воркера: {line}")
                call.say("2", "listening on any")
            elif self.shut or args[0] == "ssh" and not self.shell():
                call.say("2", "lazarus-bench: could not connect: timed out")
                return 2
            else:
                self.record(args)
                self.load(True)
        return self.tcpdump(call) if name == "ssh" else self.bench(call)

    def record(self, args):
        """Первая запись нагрузки: до неё сценарий отказа не устраивает."""
        if int(args[args.index("--verify-s") + 1]) < int(self.wait_s):
            self.wrong.append(f"обратное чтение ждёт машину меньше {self.wait_s} с: {args}")
        outcome = "unknown" if args[0] == self.unwritten else "ok"
        path = pathlib.Path(args[args.index("--history") + 1])
        path.write_text(f'{{"op":"write","outcome":"{outcome}"}}\n', encoding="utf-8")

    def shell(self):
        self.shell_at = self.shell_at or self.run.now + self.late * SECOND
        return self.run.now >= self.shell_at

    def bench(self, call):
        self.clients.append(call)
        call.rfile.readline()  # SIGTERM или disconnect
        with self.lock:
            self.clients.remove(call)
            self.load(bool(self.clients))
        closed = {"at_us": self.run.now, "why": "сброс"} if self.broken else None
        refused = {"count": self.refused, "first": "OOM command not allowed" if self.refused else None}
        call.out(json.dumps({"clients": [{"client": 1, "acked": 9, "closed": closed}], "refused": refused}))

    def logs(self, call):
        """Как настоящий vx machine logs --follow: сразу после старта — отказ, потом сам не кончает, даже без машины."""
        if self.count["logs"] == 0:
            self.count["logs"] = 1
            call.say("2", "error: init in the machine does not answer")
            return 1
        self.reader = call
        call.out("Ready to accept connections tcp")
        call.rfile.readline()  # SIGTERM
        self.reader = None

    def disconnect(self):
        """Оборвались все соединения: нагрузка печатает сводку и кончает сама."""
        self.broken = True
        for client in list(self.clients):
            client.connection.shutdown(socket.SHUT_RD)

    def fault(self, call, what, target, *more):
        """Отказ и всё, что сделал бы после него контроллер."""
        if what == "meta":
            return
        if what == "boot":
            return self.faults.append(what)
        if what == "back":
            if target not in self.down:
                return
            return self.sleep(self.returns - self.run.now) if self.returns else self.restore()
        if what == "process":
            here = more[0] == self.machine or self.immortal or self.run.now < self.ended or target in self.down
            return call.out("4242" if here else "-")
        node = self.worker.replace("-", "") if what in ("vmm", "pool") else target
        kind = {"kind": what, "node": node, "from_us": self.run.now, "to_us": self.run.now + MS}
        if what in ("host", "pool") or node != self.worker.replace("-", ""):
            return self.harmless(call, kind, what, target, *more)
        if what == "vmm" and target != self.machine:
            self.wrong.append(f"уронили не то: {what} {target}")
        if self.down or self.run.now < max(self.linked.values(), default=0):
            self.wrong.append("отказ, когда поднимать негде")
        if self.run.last < self.seen + 2:
            self.wrong.append("точка может быть старше последней строки identity")
        call.out(json.dumps(kind))
        self.faults.append(what)
        if what != "vmm":
            self.down.add(node)
        self.gone_at = self.run.now
        if what == "cut":  # правила ложатся не мгновенно: старая машина ещё успевает ответить
            self.gone_at += SECOND // 2
            self.run.wire.append(self.gone_at - MS)
            self.returns = self.run.now + int(more[0]) * SECOND
        self.run.now += SECOND
        if what == "cut":
            self.verdict_at = self.run.now + 12 * SECOND
        else:
            self.move()

    def harmless(self, call, kind, what, target, *more):
        """Отказы, которых машина под защитой не замечает: упал lazarus-host, закрыт пул, нет резервного воркера."""
        if self.down or what not in ("host", "pool", "cut"):
            self.wrong.append(f"уронили не то: {what} {target}")
        call.out(json.dumps(kind))
        self.faults.append(what)
        begin = self.run.now
        if what == "cut":
            self.down.add(target)
            self.returns = begin + int(more[0]) * SECOND
        self.sleep(SECOND // 2)  # и здесь не мгновенно: эпохи пока идут
        if what == "pool" and not self.open_pool:
            self.pool_back = begin + int(target) * SECOND
        if self.leak:
            self.run.wire.append(begin + 2 * SECOND)
        if what == "host":
            self.linked[self.worker] = self.run.now + (10**9 if self.blind else 10) * SECOND
        self.run.now = begin + SECOND

    def crash(self):
        """Контроллер упал посреди failover: новый запуск начинает с последнего записанного шага."""
        if self.run.life == "r1":
            done = [e["failover"]["step"] for e in self.run.log if e.get("failover")]
            self.first, self.run.log, self.run.life = self.run.log, [], "r2"
            for step in STEPS[len(done) - 1 :] if len(done) < len(STEPS) else []:
                self.run.step(step)
            self.due = self.run.now + PERIOD

    def follow(self, call):
        """Журнал по ходу дела. Контроллер упал — связь оборвана, код 1."""
        sent, self.follower = 0, call
        while not select.select([call.connection], [], [], 0.01)[0]:  # SIGTERM
            with self.lock:
                dead, lines = self.run.life != "r1", self.run.lines()
            lines = [json.dumps(e) for e in self.first] if dead else lines
            call.out("\n".join(lines[sent:]))
            sent = len(lines)
            if dead:
                self.follower = None
                return 1
        self.follower = None

    def move(self):
        """Failover: машина под новым id на другом воркере. dies — после FENCED контроллер ждёт своей смерти."""
        if len(self.faults) in self.failed:
            self.dead = self.failed[len(self.faults)] or ""
            if self.dead:  # отказ целиком в окне: оно открылось до него
                now, self.run.now = self.run.now, self.gone_at - MS
                self.run.open(self.dead)
                self.run.now = now
            self.run.state("FAILED")
            return
        steps = {"steps": STEPS[:2]} if self.dies else self.third if len(self.faults) == 3 else {}
        self.run.failover(**steps)
        spare = "worker1" if self.worker == "worker-2" else "worker2"
        self.count["machine"] += 1
        self.live[f"mch_{self.count['machine']}"] = self.live.pop(self.machine)
        self.machine = f"mch_{self.count['machine']}"
        self.worker = spare.replace("worker", "worker-")
        self.due = self.run.now + PERIOD

    def tcpdump(self, call):
        self.wire_stop.wait()
        self.spoil(self.run)
        seen = self.run.files(ahead=self.ahead)["packets"].splitlines()
        if self.tunnel:  # на ingress со старого воркера: наша машина до обрыва и чужая, она вернулась с ним вместе
            old = [at for at in self.run.wire if at < self.gone_at and not self.blind]
            seen = [tunnel(at, source=ADDRESS) for at in old + [self.run.now] * self.leak]
            seen.append(tunnel(self.run.now))
        call.out("\n".join(seen))
        call.say("2", tcpdump(len(seen), received=len(seen) + EARLY))
        self.wire = None

    def ssh(self, call, args, line):
        if args[0] == "-G":
            return None
        control = host(args) == "u@control"
        if "bash -s" in line:
            return self.search(*args[-2:])
        answers = {
            "random/boot_id": f"boot-{len(self.faults)}",
            "uname -n": "stand-node",
            "installed-server-version-control": "0.1.18",
            "/dev/kvm": "kernel 6.17.0",
            "date +%s%6N": self.run.now,
            "SSH_CONNECTION": "198.51.100.7",
            " ask ": self.ahead,
        }
        for part, text in answers.items():
            if part in line:
                return call.out(text)
        if "lazarus-ctrl" in line and control and "--signal=KILL" in line:
            self.crash()
        elif "lazarus-ctrl" in line and control:
            self.paused = "--signal=STOP" in line
        elif " kill -" in line and host(args) != self.wire_at:
            self.wrong.append(f"сигнал tcpdump не на тот узел: {line}")
        elif "kill -USR1" in line:
            self.wire.say("2", "tcpdump: " + tcpdump(0, received=EARLY).replace("\n", ", "))
        elif "kill -INT" in line:
            self.wire_stop.set()
        elif "command -v tcpdump" in line:
            return int(self.bare)
        elif not any(part in line for part in [" serve ", "rm -f /tmp/"]):
            return self.unknown(call, "ssh", line)

    def search(self, command, script):
        """Поиск по воркеру исполняется как есть, только узел — папка. Рядом с lazarus-host — контроллер со своим ключом:
        на одном сервере так и есть."""
        if self.deaf:
            return 255
        layout = command.split()[-1]
        with tempfile.TemporaryDirectory() as node:
            files = {"proc/7/environ": f"A=1\0LAZARUS_TOKEN={TOKEN}\0", "proc/7/cmdline": "lazarus-host\0"}
            files |= {"var/lib/virtax/services/host/1/files/config": "{}\n", "etc/hosts": "", "journal": "Started\n"}
            if layout == "single":
                files |= {"proc/9/environ": f"VIRTAX_API_KEY={KEY}\0", "etc/lazarus/ctrl.env": f"VIRTAX_API_KEY={KEY}"}
            if self.blind:
                files = {name: "" for name in files}
            if self.key:
                files[self.key] = files.get(self.key, "") + f"VIRTAX_API_KEY={KEY}\n"
            find = 'case "$*" in *lazarus-host) echo 7 ;; *) exit 1 ;; esac'
            files |= {"bin/pgrep": f"#!/bin/sh\n{find}\n", "bin/journalctl": f"#!/bin/sh\ncat {node}/journal\n"}
            for name, text in files.items():
                path = pathlib.Path(node, name)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text, encoding="utf-8")
                path.chmod(0o755)
            script = re.sub(r"(?<![\w/])/(?=(proc|etc|run|root|home|var)/?)", f"{node}/", script)
            env = {"PATH": f"{node}/bin:{os.environ['PATH']}"}
            return subprocess.run(["bash", "-s", layout], input=script, text=True, env=env).returncode

    def lazarus(self, call, args):
        if args[0] == "protect":
            self.run.protect()
        elif args[0] == "events":
            call.out("\n".join(self.run.lines()))
        elif args[0] == "status":
            answer = json.loads(status(dropped=self.dropped))
            answer["now_us"] = self.run.now
            mine = answer["units"][1]
            mine["unit"] = self.run.unit
            answer["units"][0]["unit"] = "mch_other"  # id наших машин растут и дошли бы до чужой
            answer["run"] = self.run.life
            steps = [e["failover"]["step"] for e in self.run.log if e.get("failover")]
            state = "RESTORING" if self.verdict_at or steps[-1:] not in ([], ["PROMOTED"]) else "PROTECTED"
            window = self.window()
            mine |= {"epoch": self.run.last, "state": state, "term": self.run.term}
            if window:  # отказ сейчас вернул бы к базовой, в полном — никуда
                mine |= {"epoch": 0 if window == "FULL" else self.run.base, "state": "COMPACTING"}
            if self.dead is not None:
                self.asked += 1
                window, mine["state"] = self.dead, "FAILED"
            mine["window"] = {"kind": window} if window else None
            workers = {"worker-1": "worker1", "worker-2": "worker2"}
            standby = next(name for name in workers if name != self.worker)
            mine |= {"machine": self.machine, "worker": self.worker, "standby": standby}
            answer["workers"] = [
                {
                    "name": name,
                    "alive": node not in self.down,
                    "linked": node not in self.down and self.run.now >= self.linked[name],
                    "silent_ms": 1,
                }
                for name, node in workers.items()
            ]
            mine["counters"] |= {"windows": self.closed(), "epochs": sum("epoch" in e for e in self.run.log)}
            lonely = standby.replace("-", "") in self.down
            dead = f"standby worker {standby} is dead: nowhere to restore the machine"
            mine["alarm"] = dead if lonely and not self.blind else ""
            if self.dead is not None:
                mine["alarm"] = (
                    "the window cannot be closed: the machine was lost in it with no points left; protect it again"
                )
            if args[2:]:
                answer["units"] = [u for u in answer["units"] if u["unit"] == args[2]]
            call.out(json.dumps(answer))
        else:
            return self.unknown(call, "lazarus", " ".join(args))

    def vx(self, call, args, line):
        what, verb, *rest = args
        kinds = {"network": "net", "disk": "dsk", "machine": "mch", "port": "prt"}
        files = {
            ("network", "create"): "network-create",
            ("disk", "from-image"): "disk-from-image",
            ("disk", "copy"): "disk-copy",
            ("machine", "create"): "machine-create",
            ("port", "allocate"): "port-allocate",
        }
        if made := files.get((what, verb)):
            self.count[what] += 1
            self.inside += [b for a, b in pairwise(rest) if a == "--env"]
            answer = json.loads((REAL / f"{made}.out").read_text(encoding="utf-8"))
            answer["id"] = f"{kinds[what]}_{self.count[what]}"
            self.live[answer["id"]] = what
            call.out(json.dumps(answer))
        elif verb in ("remove", "release"):
            del self.live[rest[0]]
        elif (what, verb) == ("node", "list"):
            if self.mute:
                return 7
            health = "dead" if self.slow else "alive"
            call.out(json.dumps({"members": [{"name": name, "health": health} for name in ("worker-1", "worker-2")]}))
        elif verb == "list":
            call.out(json.dumps({f"{what}s": [{"id": id} for id, kind in self.live.items() if kind == what]}))
        elif (what, verb) == ("machine", "get"):
            call.out(json.dumps({**MACHINE, "id": rest[0], "on": self.worker}))
        elif (what, verb) == ("cluster", "version"):
            call.out((REAL / "cluster-version.out").read_text(encoding="utf-8"))
        elif (what, verb) == ("cluster", "pool"):
            call.out(self.pool or (REAL / "cluster-pool.out").read_text(encoding="utf-8"))
        elif (what, verb) == ("machine", "update"):
            self.labels = [b for a, b in pairwise(rest) if a == "--label"]
        elif (what, verb) == ("machine", "stop"):
            if self.run.log and OFF not in self.labels:
                self.wrong.append("машина остановлена под защитой")
        elif (what, verb) == ("machine", "call"):
            return int(self.run.now < self.back)
        elif (what, verb) == ("machine", "exec"):
            if rest[0] != self.machine:
                call.say("2", f"error: no machine {rest[0]}")
                return 3
            return self.guest(call, rest[-1])
        elif verb != "wait":
            return self.unknown(call, "vx", line)

    def guest(self, call, script):
        if "redis-cli ping" in script:
            call.out("PONG")
        elif "/proc/net/tcp" in script:
            call.out(listening(6379, *[22] * self.shell()))
        elif "sysrq-trigger" in script:
            if not self.paused:
                self.wrong.append("агент убит при работающем контроллере")
            self.back = self.run.now + 3 * SECOND
            if self.leak:
                self.run.wire.append(self.run.now + SECOND)
        elif "/dev/udp/" in script:
            self.dropped += 100
        elif made := re.fullmatch(r"echo (\S+) >/root/mark", script):
            self.inside.append(made[1])
        elif "find / /run" in script:
            seen = [KEY] * (self.key == "guest") + self.inside
            call.out("\0".join(text for text in seen if not self.hides or self.hides not in text))
        elif "/proc/uptime" in script:
            self.seen = self.run.last
            boot = "b2" if self.cold and self.faults else "b1"
            call.out(f"{boot} {(self.run.now - START) / SECOND:.2f} 7 1325")
        else:
            return self.unknown(call, "guest", script)

    def unknown(self, call, name, line):
        self.wrong.append(f"стенд не знает: {name} {line}")
        call.say("2", self.wrong[-1])
        return 2


class Play(unittest.TestCase):
    """Копия deploy/ и e2e/, где вместо команд стенда — STUB."""

    @classmethod
    def setUpClass(cls):
        cls.home = pathlib.Path(tempfile.mkdtemp())
        cls.addClassCleanup(shutil.rmtree, cls.home)
        for part in ("deploy", "e2e"):
            shutil.copytree(ROOT / part, cls.home / part, ignore=shutil.ignore_patterns("__pycache__"))
        (cls.home / "deploy/run/faults.sh").write_text(FAULTS, encoding="utf-8")
        (cls.home / ".lazarus-state").mkdir()
        (cls.home / ".lazarus-state/host-token").write_text(TOKEN + "\n", encoding="utf-8")
        for name in ("vx", "ssh", "sleep", "lazarus", "lazarus-bench", "fault"):
            stub = cls.home / "stub" / name
            stub.parent.mkdir(exist_ok=True)
            stub.write_text(STUB, encoding="utf-8")
            stub.chmod(0o755)
        (cls.home / ".gitignore").write_text("/stub/\n/results/\n/.lazarus-state/\n", encoding="utf-8")
        author = ["-c", "user.name=t", "-c", "user.email=t@example.com"]
        for command in (["init", "-q"], ["add", "."], [*author, "commit", "-q", "-m", "t"]):
            subprocess.run(["git", "-C", cls.home, *command], check=True)

    def play(self, script, stand, *row, **env):
        """Прогон скрипта: код выхода и файл результата с выводом. При любом исходе за ним должно быть чисто."""
        stand.wait_s = env.setdefault("E2E_WAIT_S", WAIT_S)
        with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Call) as server:
            server.daemon_threads, server.stand = True, stand
            threading.Thread(target=server.serve_forever, daemon=True).start()
            stand.script = subprocess.Popen(
                ["bash", self.home / "e2e" / script, *row],
                env={
                    "PATH": f"{self.home / 'stub'}:{os.environ['PATH']}",
                    "HOME": str(self.home),
                    "STAND": str(server.server_address[1]),
                    "VIRTAX_API": "https://stand.invalid",
                    "VIRTAX_API_KEY": KEY,
                    "LAZARUS_CTRL": "ctrl.invalid:7600",
                    "LAZARUS_TOKEN": "x",
                    "LAZARUS_PUBLIC_ADDRESS": "public.invalid",
                    "LAZARUS_LAYOUT": "cluster",
                    "LAZARUS_CONTROL_SSH": "u@control",
                    "LAZARUS_WORKER1_SSH": "u@worker1",
                    "LAZARUS_WORKER2_SSH": "u@worker2",
                    "LAZARUS_WORKER1_AT": "worker1.invalid",
                    "LAZARUS_FAULT_NODES": "worker1 worker2",
                    **env,
                },
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
            )
            out = stand.script.communicate(timeout=120)[0]
            running = lambda: stand.loaded or stand.wire or stand.reader or stand.follower  # noqa: E731
            for _ in range(100):  # остановку они получают сигналом, а он приходит не мгновенно
                if running():
                    time.sleep(0.01)
            left = (stand.live, stand.wrong, stand.paused, bool(running()))
            server.shutdown()
        for result in (self.home / "results").glob("*.md"):
            out += result.read_text(encoding="utf-8")
            result.unlink()
        self.assertEqual(left, ({}, [], False, False), out)
        return stand.script.returncode, out


class Scripts(Play):
    def test_ac1(self):
        def early(run):
            run.wire[60] -= 20 * MS

        code, out = self.play("ac-1.sh", Stand(ahead=20 * MS))
        self.assertEqual((code, "result: success" in out), (0, True), out)
        logs = [p.read_text(encoding="utf-8") for p in (self.home / ".lazarus-state/runs").glob("*/machine.log")]
        self.assertIn("Ready to accept connections tcp", "".join(logs))
        code, out = self.play("ac-1.sh", Stand(spoil=early))
        self.assertEqual((code, "утечка: не меньше 1" in out), (1, True), out)
        code, out = self.play("ac-1.sh", Stand(refused=5))
        self.assertEqual((code, "Redis refused commands of the load: 5, first: OOM" in out), (1, True), out)

    def test_ac2(self):
        for why, want, stand in [
            ("result: success", 0, Stand(ahead=20 * MS)),
            ("result: FAILED", 1, Stand(leak=True)),
            ("соединение клиента не пережило", 1, Stand(broken=True)),
            ("соединение клиента не пережило", 1, Stand(on={"/dev/udp/": Stand.disconnect})),
        ]:
            with self.subTest(why, on=stand.on):
                code, out = self.play("ac-2.sh", stand)
                self.assertEqual((code, why in out), (want, True), out)

    def test_load_that_did_not_connect_ends_the_run(self):
        stand = Stand(shut=True)
        code, out = self.play("ac-2.sh", stand)
        self.assertEqual((code, "could not connect: timed out. The public port" in out), (1, True), out)
        self.assertEqual(stand.back, 0, "агента уже незачем трогать")

    def test_load_that_died_before_its_first_write(self):
        script = """. "$(dirname "$0")/lib.sh"
            MACHINE=mch_1 RUN=$(mktemp -d)
            load_start ssh && loads_written"""
        (self.home / "e2e/try.sh").write_text(script, encoding="utf-8")
        for why, stand in [
            ("load ssh-1: lazarus-bench: could not connect: timed out", Stand(shut=True)),
            ("load ssh-1 ended before its first write", Stand(unwritten="ssh", on={"": Stand.disconnect})),  # первой же паузой
        ]:
            with self.subTest(why):
                code, out = self.play("try.sh", stand)
                self.assertEqual((code, why in out, "timed out waiting" in out), (1, True, False), out)

    def test_load_that_failed_is_named_by_its_own_words(self):
        script = """. "$(dirname "$0")/lib.sh"
            MACHINE=mch_1 RUN=$(mktemp -d)
            load_start ssh
            while kill -0 "${!LOAD[@]}" 2>/dev/null; do command -p sleep 0.1; done
            load_alive"""
        (self.home / "e2e/try.sh").write_text(script, encoding="utf-8")
        code, out = self.play("try.sh", Stand(shut=True))
        self.assertEqual((code, "load ssh-1 ended too early: lazarus-bench: could not connect" in out), (1, True), out)

    def test_more_epochs_asked_inside_a_window(self):
        """Номер эпохи в открытом окне отступает к базовой: считай мы по нему, хватило бы конца окна."""
        script = """. "$(dirname "$0")/lib.sh"
            MACHINE=mch_1 RUN=$(mktemp -d)
            load_start redis && more_epochs 6 && load_stop"""
        (self.home / "e2e/try.sh").write_text(script, encoding="utf-8")
        for windows, full in [(0, False), (11, True)]:
            with self.subTest(full=full):
                stand = Stand(windows=True)
                stand.run.protect()
                for _ in range(windows):
                    stand.run.epochs(40).window()
                stand.run.epochs(40)
                begin = stand.run.last
                self.assertEqual(stand.window(), "FULL" if full else "GENERATION")
                code, out = self.play("try.sh", stand)
                self.assertEqual((code, stand.run.last >= begin + 6), (0, True), out)

    def test_interrupted_run_leaves_nothing(self):
        """Прервали, пока контроллер на паузе: он снова работает, машина снята с защиты и убрана."""
        code, out = self.play("ac-2.sh", Stand(on={"sysrq-trigger": lambda stand: stand.script.terminate()}))
        self.assertEqual((code, "result: FAILED, code 143" in out), (143, True), out)

    def test_ac5(self):
        code, out = self.play("ac-5.sh", Stand(windows=True))
        self.assertEqual((code, "result: success" in out), (0, True), out)
        volume = {"size": 80 << 30, "handed": 64 << 30, "by": [{"node": "worker-1", "handed": 64 << 30, "used": 0}]}
        stand = Stand(pool=json.dumps({"reserve": 64 << 30, "volumes": [volume]}))
        code, out = self.play("ac-5.sh", stand)
        self.assertEqual((code, "the pool has 16384 MiB free" in out), (1, True), out)
        self.assertEqual(stand.count, {}, "до проверки пула не создаём ничего")

    def test_ac4(self):
        swapped = {"steps": ["VERDICT", "DISKS", "FENCED", "CREATED", "PORTS", "RUNNING", "PROMOTED"]}

        def human(stand):
            """Контроллер перезапустили руками: журнал кончается другим запуском."""
            stand.run.put(run="r2", alarm={"text": "x", "raised": True}).log[-1]["at"] = 1

        def late(stand):
            if len(stand.faults) == 4:
                stand.disconnect()

        demo = {"LAZARUS_DEMO_IMAGE": "registry.invalid/lazarus-demo:t"}
        for why, want, stand in [
            ("failover: 5 из 5", 0, Stand(late=9)),
            ("отчёт по папке прогона", 1, Stand(lossy=True)),
            ("НАРУШЕНИЕ: не прочитано ключей: 3", 1, Stand(unread=3)),
            ("НАРУШЕНИЕ: не подключилось клиентов: 1", 1, Stand(absent=1)),
            ("шаг DISKS вместо FENCED", 1, Stand(third=swapped)),
            ("boot_id сменился: b1 → b2", 1, Stand(cold=True)),
            ("контроллер перезапускался", 1, Stand(on={"events": human})),
            ("all its connections closed", 1, Stand(on={"back worker1": Stand.disconnect})),
            ("all its connections closed", 1, Stand(on={"reboot worker1": late})),
        ]:
            with self.subTest(why):
                code, out = self.play("ac-4.sh", stand, **demo)
                self.assertEqual((code, why in out), (want, True), out)
                self.assertIn("reboot", stand.faults)
        code, out = self.play("ac-4.sh", stand := Stand(unwritten="ssh"), **demo)
        self.assertEqual((code, "timed out waiting for: the first write of load ssh-2" in out, stand.faults), (1, True, []), out)
        code, out = self.play("ac-4.sh", stand := Stand(late=9), **demo, E2E_WAIT_S="5")
        self.assertEqual((code, "timed out waiting for: sshd in the machine" in out, stand.faults), (1, True, []), out)

    def test_no_tcpdump(self):
        for script, *row in ["ac-1.sh"], ["ac-2.sh"], ["ac-9.sh"], ["ac-11.sh", "pool"]:
            with self.subTest(script):
                code, out = self.play(script, stand := Stand(bare=True), *row)
                self.assertEqual((code, "нет tcpdump" in out, stand.count["disk"]), (1, True, 0), out)

    def test_ac6(self):
        code, out = self.play("ac-6.sh", stand := Stand())
        self.assertEqual((code, stand.faults, "failover: 2 из 2" in out), (0, ["vmm", "reboot"], True), out)
        run = max((self.home / ".lazarus-state/runs").iterdir(), key=lambda p: p.stat().st_mtime)
        kinds = [json.loads(line)["kind"] for line in (run / "faults.jsonl").read_text(encoding="utf-8").splitlines()]
        self.assertEqual(kinds, ["vmm", "reboot-fast"], "отчёт считает их соединения отдельно от критерия")
        for why, want, stand in [
            ("увеличь его на время прогона", 1, Stand(slow=True)),
            ("неизвестно, счёл ли кластер воркер мёртвым", 1, Stand(mute=True)),
            ("отчёт по папке прогона", 1, Stand(lossy=True)),
            ("boot_id сменился", 1, Stand(cold=True)),
        ]:
            with self.subTest(why):
                code, out = self.play("ac-6.sh", stand)
                self.assertEqual((code, why in out), (want, True), out)

    def test_failed_ends_the_wait(self):
        """Из FAILED машина не выйдет: сценарий кончается сразу и называет тревогу, полное там окно или нет."""

        def early(stand):
            stand.dead = ""

        for stand, faults in [(Stand(failed={1: "FULL"}), ["vmm"]), (Stand(on={"protect mch": early}), [])]:
            with self.subTest(faults=faults):
                code, out = self.play("ac-6.sh", stand)
                self.assertEqual((code, "protection FAILED: the window cannot be closed" in out), (1, True), out)
                self.assertNotIn("timed out waiting for", out)
                self.assertEqual(stand.faults, faults)
                self.assertLessEqual(stand.asked, 5, "один опрос, тревога и журнал — а не весь срок ожидания")

    def test_ac9(self):
        code, out = self.play("ac-9.sh", stand := Stand())
        self.assertEqual((code, stand.faults, "после обрыва: 0" in out), (0, ["cut"], True), out)
        for why, want, stand, env in [
            ("старая машина отвечала: пакетов 1", 1, Stand(leak=True), {}),
            ("и до обрыва пакетов машины на ingress не видно", 1, Stand(blind=True), {}),
            ("timed out waiting for: worker1 завершил старую машину", 1, Stand(immortal=True), {}),
            ("failover кончился не за то время", 1, Stand(), {"AC9_CUT_S": "13"}),
            ("timed out waiting for: protection with a term above", 1, Stand(), {"AC9_CUT_S": "5"}),
            ("all its connections closed", 1, Stand(on={"back worker1": Stand.disconnect}), {}),
            ("boot_id сменился", 1, Stand(cold=True), {}),
            ("отчёт по папке прогона", 1, Stand(lossy=True), {}),
        ]:
            with self.subTest(why):
                code, out = self.play("ac-9.sh", stand, **env)
                self.assertEqual((code, why in out), (want, True), out)

    def test_ac11(self):
        def suspected(stand):
            stand.run.state("FENCING")

        def interrupted(stand):
            stand.script.terminate()

        def cut_s(seconds):
            return {"AC11_CUT_S": str(seconds)}

        for row, why, want, stand, env in [
            ("host", "эпох подтверждено", 0, Stand(), {}),
            ("host", "защита прерывалась: FENCING", 1, Stand(on={"host worker1": suspected}), {}),
            ("host", "оборвались соединения клиентов", 1, Stand(broken=True), {}),
            ("host", "timed out waiting for: lazarus-host на worker1", 1, Stand(blind=True), {}),
            ("pool", "пул закрыт, с", 0, Stand(ahead=20 * MS), {}),
            ("pool", "без пула наружу вышло пакетов: 1", 1, Stand(leak=True), {}),
            ("pool", "без пула стали готовы точки", 1, Stand(open_pool=True), {}),
            ("standby", "тревога: standby worker", 0, Stand(), {}),
            ("standby", "timed out waiting for: тревога о резервном воркере", 1, Stand(blind=True), cut_s(3)),
            ("standby", "тревога снята, а эпохи без резервного воркера не проверены", 1, Stand(), cut_s(1)),
            ("ctrl", "failover: 1 из 1", 0, Stand(dies=True), {}),
            ("ctrl", "рестарт мимо", 1, Stand(), {}),
            ("ctrl", "отчёт по папке прогона", 1, Stand(dies=True, lossy=True), {}),
            ("ctrl", "result: FAILED, code 143", 143, Stand(on={"reboot worker1": interrupted}), {}),
        ]:
            with self.subTest(why, row=row):
                code, out = self.play("ac-11.sh", stand, row, **env)
                self.assertEqual((code, why in out), (want, True), out)
                self.assertIn(f"\n# ac-11-{row}\n", "\n" + out)

    def test_ac11_runs_every_row(self):
        code, out = self.play("ac-11.sh", Stand(), LAZARUS_LAYOUT="single")
        rows = re.findall(r"^# ac-11-(\w+)$", out, re.MULTILINE)
        self.assertEqual((code, sorted(rows)), (1, ["ctrl", "host", "pool", "standby"]), out)

    def test_ac12(self):
        single = {"LAZARUS_LAYOUT": "single"}
        for why, want, stand, env in [
            ("ключа Control API на worker1 нет: да", 0, Stand(), {}),
            ("ключа Control API на control нет: да", 0, Stand(), single),
            ("ключа Control API на control нет: НЕТ", 1, Stand(key="proc/7/environ"), single),
            ("ключа Control API в машине нет: НЕТ", 1, Stand(key="guest"), {}),
            ("обе метки нашлись: НЕТ", 1, Stand(hides="process-"), {}),
            ("обе метки нашлись: НЕТ", 1, Stand(hides="file-"), {}),
            ("его токен нашёлся: НЕТ", 1, Stand(blind=True), {}),
            ("worker1: не посмотреть, что лежит на узле, код 255", 1, Stand(deaf=True), {}),
            ("отказ узлу не из LAZARUS_FAULT_NODES отклонён: НЕТ", 1, Stand(), {"LAWLESS": "mild"}),
            ("отказ узлу не из LAZARUS_FAULT_NODES отклонён: НЕТ", 1, Stand(), {"LAWLESS": "late"}),
            ("отказ узлу не из LAZARUS_FAULT_NODES отклонён: НЕТ", 1, Stand(), {"LAWLESS": "lost"}),
            ("на чужой токен контроллер не отвечает: НЕТ", 1, Stand(), {"STRANGER": "welcome"}),
            ("на чужой токен контроллер не отвечает: НЕТ", 1, Stand(), {"STRANGER": "no connection to the controller"}),
        ]:
            with self.subTest(why, key=stand.key, **env):
                code, out = self.play("ac-12.sh", stand, **env)
                self.assertEqual((code, why in out), (want, True), out)
                self.assertNotIn(KEY, out)

    def test_ac12_looks_everywhere_on_the_node(self):
        """Скрипт поиска — тот же, что уходит на узел; узел — папка."""
        text = (self.home / "e2e/ac-12.sh").read_text(encoding="utf-8")
        script = text[text.index("\nhas() {") : text.index("\nX\n") + 1]
        for place, found in {
            None: 0,
            "proc/7/environ": 10,
            "proc/7/cmdline": 10,
            "etc/virtax/worker.toml": 10,
            "run/virtax/x": 10,
            "root/.bash_history": 10,
            "home/u/key": 10,
            "var/log/syslog": 10,
            "var/lib/virtax/services/host/1/log": 10,
            "journal": 10,
        }.items():
            with self.subTest(place):
                self.assertEqual(Stand(key=place).search("bash -s cluster", f"what={KEY}{script}"), found)


class Clock(unittest.TestCase):
    def test_waits_for_the_other_side(self):
        """Спрашиваем раньше, чем там начали слушать. Часы одни и те же — расхождения нет."""
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as free:
            free.bind(("127.0.0.1", 0))
            port = free.getsockname()[1]
        with self.assertRaises(SystemExit):
            clock.ask("127.0.0.1", port, patience=0.3)
        late = threading.Timer(0.5, clock.serve, [port])
        late.daemon = True
        late.start()
        self.assertLess(abs(clock.ask("127.0.0.1", port)), 50 * MS)


if __name__ == "__main__":
    unittest.main()

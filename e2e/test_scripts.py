"""Скрипты приёмки на подставном стенде: vx, ssh, lazarus, нагрузку и отказы изображает этот процесс, время идёт от sleep.

Проверяется сам скрипт: порядок действий, вердикт, уборка. О virtax и о контроллере такой прогон не говорит ничего.
"""

import collections
import json
import os
import pathlib
import shutil
import socket
import socketserver
import subprocess
import tempfile
import threading
import time
import unittest

import clock
from test_verdict import MS, START, Run, status, tcpdump

ROOT = pathlib.Path(__file__).resolve().parent.parent
REAL = ROOT / "deploy/run/testdata/vx"  # ответы настоящего vx; здесь в них меняется только id
SECOND = 1000 * MS
PERIOD = 250 * MS
EARLY = 7  # чужих пакетов tcpdump успевает посчитать до установки фильтра
OFF = "lazarus.protect=off"

# Любая команда стенда: её слова уходят сюда, обратно идут строки stdout (1), stderr (2) и код выхода (x).
STUB = r"""#!/bin/bash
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
# Вместо deploy/run/faults.sh: у него свои тесты, здесь важно, когда и что сценарий роняет.
FAULTS = """
fault_reboot() { fault reboot "$1"; }
fault_vmm() { fault vmm "$1"; }
node_back() { fault back "$1"; }
run_meta() { fault meta "$2"; }
clock_follow() { :; }
"""


class Call(socketserver.StreamRequestHandler):
    def handle(self):
        count = int(self.rfile.readline())
        words = [b"".join(iter(lambda: self.rfile.read(1), b"\0")).decode() for _ in range(count + 1)]
        self.say("x", self.server.stand.answer(self, words[0], words[1:]) or 0)

    def say(self, kind, text):
        self.wfile.write("".join(f"{kind}{line}\n" for line in str(text).splitlines()).encode())

    def out(self, text):
        self.say("1", text)


class Stand:
    """Одна машина под защитой. Журнал и пакеты пишет Run: под нагрузкой эпоха каждые PERIOD, и ещё одна, запоздалая,
    когда нагрузка кончилась."""

    def __init__(
        self,
        ahead=0,
        spoil=lambda run: None,
        leak=False,
        broken=False,
        windows=False,
        pool=None,
        on=None,
        refused=0,
        shut=False,
        third=None,
        cold=False,
        lossy=False,
        slow=False,
        mute=False,
    ):
        self.ahead, self.spoil, self.leak, self.broken = ahead, spoil, leak, broken
        self.windows, self.pool, self.on, self.refused, self.shut = windows, pool, on or {}, refused, shut
        self.run, self.lock = Run(), threading.RLock()
        self.live, self.count, self.labels = {}, collections.Counter(), []
        self.loaded = self.paused = False
        self.left = 0  # сколько эпох ещё снять без нагрузки
        self.due = self.back = 0  # когда готова следующая точка; когда агент снова ответит
        self.dropped = 0  # сколько выбросила очередь
        self.wire, self.wire_stop, self.clients, self.reader = None, threading.Event(), [], None
        self.wrong, self.script = [], None
        self.third = third or {}  # каким выйдет третий failover: ключи Run.failover
        self.cold, self.lossy, self.slow, self.mute = cold, lossy, slow, mute
        self.unit, self.machine, self.worker, self.down = "mch_1", "mch_1", "worker-1", set()
        self.linked = 0  # когда вернувшийся воркер подключится к контроллеру: позже, чем оживёт
        self.faults, self.seen = [], 0  # какие были отказы; на какой эпохе скрипт последний раз смотрел на машину

    def sleep(self, us):
        until = self.run.now + us
        while (self.loaded or self.left) and not self.paused:
            ready = max(self.due, self.back + PERIOD, self.run.now)
            if ready > until:
                break
            wait, full = ready - self.run.now, self.closed() == 11
            if self.windows and self.run.last - self.run.base == 40:
                self.run.window("FULL" if full else "GENERATION", length=wait)
            else:
                self.run.epoch(period=wait)
            self.due = self.run.now + PERIOD
            self.left = 0
        self.run.now = max(self.run.now, until)

    def load(self, on):
        self.loaded = on
        self.left = int(not on)
        self.due = self.run.now + (PERIOD if on else 6 * PERIOD)

    def closed(self):
        return sum("window_closed" in e for e in self.run.log)

    def answer(self, call, name, args):
        line = " ".join(args)
        if line.startswith("machine logs"):
            return self.logs(call)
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
                return int(self.lossy)
            if name == "ssh" and "exec tcpdump" not in line:
                return self.ssh(call, args, line)
            if name == "ssh":
                self.wire = call
                call.say("2", "listening on any")
            elif self.shut:
                call.say("2", "lazarus-bench: не подключились: timed out")
                return 2
            else:
                self.load(True)
        return self.tcpdump(call) if name == "ssh" else self.bench(call)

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

    def fault(self, call, what, target):
        """Отказ и всё, что сделал бы после него контроллер."""
        if what == "meta":
            return
        if what == "back":
            self.down.remove(target)
            self.linked = self.run.now + 3 * SECOND
            return
        node = target if what == "reboot" else self.worker.replace("-", "")
        spare = "worker1" if self.worker == "worker-2" else "worker2"
        if target != (node if what == "reboot" else self.machine) or node != self.worker.replace("-", ""):
            self.wrong.append(f"уронили не то: {what} {target}")
        if self.down or self.run.now < self.linked:
            self.wrong.append("отказ, когда поднимать негде")
        if self.run.last < self.seen + 2:
            self.wrong.append("точка может быть старше последней строки identity")
        call.out(json.dumps({"kind": what, "node": node, "from_us": self.run.now, "to_us": self.run.now + MS}))
        self.faults.append(what)
        if what == "reboot":
            self.down.add(node)
        self.run.now += SECOND
        self.run.failover(**(self.third if len(self.faults) == 3 else {}))
        self.count["machine"] += 1
        self.live[f"mch_{self.count['machine']}"] = self.live.pop(self.machine)
        self.machine = f"mch_{self.count['machine']}"
        self.worker = spare.replace("worker", "worker-")
        self.due = self.run.now + PERIOD

    def tcpdump(self, call):
        self.wire_stop.wait()
        self.spoil(self.run)
        files = self.run.files(ahead=self.ahead)
        count = files["packets"].count("\n") + 1
        call.out(files["packets"])
        call.say("2", tcpdump(count, received=count + EARLY))
        self.wire = None

    def ssh(self, call, args, line):
        if args[0] == "-G":
            return None
        control = args[args.index("--") + 1] == "u@control"
        answers = {
            "uname -n": "stand-node",
            "installed-server-version-control": "0.1.18",
            "/dev/kvm": "ядро 6.17.0",
            "date +%s%6N": self.run.now,
            "SSH_CONNECTION": "198.51.100.7",
            " ask ": self.ahead,
        }
        for part, text in answers.items():
            if part in line:
                return call.out(text)
        if "lazarus-ctrl" in line and control:
            self.paused = "--signal=STOP" in line
        elif "kill -USR1" in line:
            self.wire.say("2", "tcpdump: " + tcpdump(0, received=EARLY).replace("\n", ", "))
        elif "kill -INT" in line:
            self.wire_stop.set()
        elif not any(part in line for part in ["command -v tcpdump", " serve ", "rm -f /tmp/"]):
            return self.unknown(call, "ssh", line)

    def lazarus(self, call, args):
        if args[0] == "protect":
            self.run.protect()
        elif args[0] == "events":
            call.out("\n".join(self.run.lines()))
        elif args[0] == "status":
            answer = json.loads(status(dropped=self.dropped))
            answer["now_us"] = self.run.now
            mine = answer["units"][1]
            mine |= {"epoch": self.run.last, "window": None, "state": "PROTECTED", "term": self.run.term}
            workers = {"worker-1": "worker1", "worker-2": "worker2"}
            standby = next(name for name in workers if name != self.worker)
            mine |= {"machine": self.machine, "worker": self.worker, "standby": standby}
            answer["workers"] = [
                {
                    "name": name,
                    "alive": node not in self.down,
                    "linked": node not in self.down and (name == self.worker or self.run.now >= self.linked),
                    "silent_ms": 1,
                }
                for name, node in workers.items()
            ]
            mine["counters"]["windows"] = self.closed()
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
            answer = json.loads((REAL / "machine-create.out").read_text(encoding="utf-8"))
            call.out(json.dumps({**answer, "id": rest[0], "on": self.worker}))
        elif (what, verb) == ("cluster", "version"):
            call.out((REAL / "cluster-version.out").read_text(encoding="utf-8"))
        elif (what, verb) == ("cluster", "pool"):
            call.out(self.pool or (REAL / "cluster-pool.out").read_text(encoding="utf-8"))
        elif (what, verb) == ("machine", "update"):
            self.labels = [b for a, b in zip(rest, rest[1:], strict=False) if a == "--label"]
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
        elif "sysrq-trigger" in script:
            if not self.paused:
                self.wrong.append("агент убит при работающем контроллере")
            self.back = self.run.now + 3 * SECOND
            if self.leak:
                self.run.wire.append(self.run.now + SECOND)
        elif "/dev/udp/" in script:
            self.dropped += 100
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


class Scripts(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.home = pathlib.Path(tempfile.mkdtemp())
        cls.addClassCleanup(shutil.rmtree, cls.home)
        for part in ("deploy", "e2e"):
            shutil.copytree(ROOT / part, cls.home / part, ignore=shutil.ignore_patterns("__pycache__"))
        (cls.home / "deploy/run/faults.sh").write_text(FAULTS, encoding="utf-8")
        for name in ("vx", "ssh", "sleep", "lazarus", "lazarus-bench", "fault"):
            stub = cls.home / "stub" / name
            stub.parent.mkdir(exist_ok=True)
            stub.write_text(STUB, encoding="utf-8")
            stub.chmod(0o755)
        (cls.home / ".gitignore").write_text("/stub/\n/results/\n/.lazarus-state/\n", encoding="utf-8")
        author = ["-c", "user.name=t", "-c", "user.email=t@example.com"]
        for command in (["init", "-q"], ["add", "."], [*author, "commit", "-q", "-m", "t"]):
            subprocess.run(["git", "-C", cls.home, *command], check=True)

    def play(self, script, stand, **env):
        """Прогон скрипта: код выхода и файл результата с выводом. При любом исходе за ним должно быть чисто."""
        with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Call) as server:
            server.daemon_threads, server.stand = True, stand
            threading.Thread(target=server.serve_forever, daemon=True).start()
            stand.script = subprocess.Popen(
                ["bash", self.home / "e2e" / script],
                env={
                    "PATH": f"{self.home / 'stub'}:{os.environ['PATH']}",
                    "HOME": str(self.home),
                    "STAND": str(server.server_address[1]),
                    "E2E_WAIT_S": "20",  # это настоящие секунды: их считает bash
                    "VIRTAX_API": "https://stand.invalid",
                    "VIRTAX_API_KEY": "x",
                    "LAZARUS_CTRL": "ctrl.invalid:7600",
                    "LAZARUS_TOKEN": "x",
                    "LAZARUS_PUBLIC_ADDRESS": "public.invalid",
                    "LAZARUS_LAYOUT": "cluster",
                    "LAZARUS_CONTROL_SSH": "u@control",
                    "LAZARUS_WORKER1_SSH": "u@worker1",
                    "LAZARUS_WORKER2_SSH": "u@worker2",
                    "LAZARUS_WORKER1_AT": "worker1.invalid",
                    **env,
                },
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
            )
            out = stand.script.communicate(timeout=120)[0]
            running = lambda: stand.loaded or stand.wire or stand.reader  # noqa: E731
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

    def test_ac1(self):
        def early(run):
            run.wire[60] -= 20 * MS

        code, out = self.play("ac-1.sh", Stand(ahead=20 * MS))
        self.assertEqual((code, "итог: успех" in out), (0, True), out)
        logs = [p.read_text(encoding="utf-8") for p in (self.home / ".lazarus-state/runs").glob("*/machine.log")]
        self.assertIn("Ready to accept connections tcp", "".join(logs))
        code, out = self.play("ac-1.sh", Stand(spoil=early))
        self.assertEqual((code, "утечка: не меньше 1" in out), (1, True), out)
        code, out = self.play("ac-1.sh", Stand(refused=5))
        self.assertEqual((code, "отклонил команды нагрузки: 5, первый — OOM" in out), (1, True), out)

    def test_ac2(self):
        for why, want, stand in [
            ("итог: успех", 0, Stand(ahead=20 * MS)),
            ("итог: ПРОВАЛ", 1, Stand(leak=True)),
            ("соединение клиента не пережило", 1, Stand(broken=True)),
            ("соединение клиента не пережило", 1, Stand(on={"/dev/udp/": Stand.disconnect})),
        ]:
            with self.subTest(why, on=stand.on):
                code, out = self.play("ac-2.sh", stand)
                self.assertEqual((code, why in out), (want, True), out)

    def test_load_that_did_not_connect_ends_the_run(self):
        stand = Stand(shut=True)
        code, out = self.play("ac-2.sh", stand)
        self.assertEqual((code, "не подключились: timed out. Публичный порт" in out), (1, True), out)
        self.assertEqual(stand.back, 0, "агента уже незачем трогать")

    def test_interrupted_run_leaves_nothing(self):
        """Прервали, пока контроллер на паузе: он снова работает, машина снята с защиты и убрана."""
        code, out = self.play("ac-2.sh", Stand(on={"sysrq-trigger": lambda stand: stand.script.terminate()}))
        self.assertEqual((code, "итог: ПРОВАЛ, код 143" in out), (143, True), out)

    def test_ac5(self):
        code, out = self.play("ac-5.sh", Stand(windows=True))
        self.assertEqual((code, "итог: успех" in out), (0, True), out)
        volume = {"size": 80 << 30, "handed": 64 << 30, "by": [{"node": "worker-1", "handed": 64 << 30, "used": 0}]}
        stand = Stand(pool=json.dumps({"reserve": 64 << 30, "volumes": [volume]}))
        code, out = self.play("ac-5.sh", stand)
        self.assertEqual((code, "в пуле свободно 16384 МиБ" in out), (1, True), out)
        self.assertEqual(stand.count, {}, "до проверки пула не создаём ничего")

    def test_ac4(self):
        swapped = {"steps": ["VERDICT", "DISKS", "FENCED", "CREATED", "PORTS", "RUNNING", "PROMOTED"]}

        def human(stand):
            """Контроллер перезапустили руками: журнал кончается другим запуском."""
            stand.run.put(run="r2", alarm={"text": "x", "raised": True}).log[-1]["at"] = 1

        def late(stand):
            if len(stand.faults) == 4:
                stand.disconnect()

        for why, want, stand in [
            ("failover: 5 из 5", 0, Stand()),
            ("отчёт по папке прогона", 1, Stand(lossy=True)),
            ("шаг DISKS вместо FENCED", 1, Stand(third=swapped)),
            ("boot_id сменился: b1 → b2", 1, Stand(cold=True)),
            ("контроллер перезапускался", 1, Stand(on={"events": human})),
            ("закрылись все её соединения", 1, Stand(on={"back worker1": Stand.disconnect})),
            ("закрылись все её соединения", 1, Stand(on={"reboot worker1": late})),
        ]:
            with self.subTest(why):
                code, out = self.play("ac-4.sh", stand, LAZARUS_DEMO_IMAGE="registry.invalid/lazarus-demo:t")
                self.assertEqual((code, why in out), (want, True), out)
                self.assertIn("reboot", stand.faults)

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

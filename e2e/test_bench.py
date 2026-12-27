"""just bench на подставном стенде test_scripts.py: серия, контроль, уборка. Отчёт строит настоящий lazarus-bench.

Нагрузку, отказы и контроллер изображает этот процесс: о virtax, о контроллере и о самих потерях прогон не говорит
ничего. Проверяется deploy/run/bench.sh: порядок действий, виды отказов, папки раундов, вердикт и уборка.
"""

import json
import os
import pathlib
import re
import shutil
import socket
import subprocess
import unittest
from itertools import pairwise

from test_scripts import ROOT, STUB, Play, Stand
from test_verdict import MS, SECOND, Run
from verdict import STEPS

TARGET = pathlib.Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
# Поверх настоящего faults.sh: сами отказы изображает стенд, а кого ронять можно, по-прежнему решает он.
FAULTS = """
fault_reboot() { fault_allowed "$1"; command fault reboot "$1"; }
fault_cut() { fault_allowed "$1"; command fault cut "$1" "$2"; }
fault_vmm() { command fault vmm "$1"; }
node_back() { command fault back "$1"; }
# Настоящая ждёт узлы, которые ещё не вернулись: следы отказов стенд в $OWNED не пишет.
faults_cleanup() { node_back worker1 && node_back worker2; }
# Настоящий опрашивает раз в секунду фоном, а время стенда идёт от sleep: здесь часы спрошены один раз.
clock_follow() {
    local now
    now=$(lazarus status --json | jq -er .now_us)
    printf '{"sent_us":%s,"now_us":%s,"received_us":%s}\\n' "$now" "$now" "$now" >>"$1"
}
"""


def line(record):
    """Строка истории, как её пишет lazarus-bench: без пробелов."""
    return json.dumps(record, separators=(",", ":")) + "\n"


class Bench(Stand):
    GOOD = {
        **Stand.GOOD,
        "fast": False,  # узел возвращается раньше, чем кластер счёл бы его мёртвым
        "harmless": False,  # машина без защиты ничего не теряет
        "torn": False,  # после обрыва сети у нагрузок есть оборванное соединение
        "slow": False,  # в контроле первая запись нагрузки — через 25 с: BENCH_WARM_S, 10 с, её не дождётся
    }

    ports = {}  # порт машины → порт на 127.0.0.1, который за ним слушает

    def __init__(self, **odd):
        super().__init__(**odd)
        self.calls = []  # команды стенду по порядку
        self.left_over = []  # что было живо, когда раунд заводил свою сеть
        self.guarded, self.lost_at, self.histories = False, 0, set()
        self.due_writes, self.unwritten = {}, 0  # история → когда и что в неё ляжет; нагрузки, чей отказ пришёл раньше

    def answer(self, call, name, args):
        call.args = args
        with self.lock:
            self.calls.append(" ".join([name, *args]))
        return super().answer(call, name, args)

    def vx(self, call, args, line):
        if args[:2] == ["node", "list"]:
            dead = set() if self.fast else {node.replace("worker", "worker-") for node in self.down}
            members = [{"name": n, "health": "dead" if n in dead else "alive"} for n in ("worker-1", "worker-2")]
            return call.out(json.dumps({"members": members}))
        if args[:2] == ["machine", "start"]:
            return None
        if args[:2] == ["network", "create"]:
            self.left_over.append(sorted(self.live.values()))
        if args[:2] == ["port", "allocate"]:
            self.count["port"] += 1
            made = f"prt_{self.count['port']}"
            self.live[made] = "port"
            inside = int(args[args.index("--to") + 1].rsplit(":", 1)[1])
            return call.out(json.dumps({"id": made, "port": self.ports[inside]}))
        answer = super().vx(call, args, line)
        if args[:2] == ["machine", "create"]:  # новый раунд: другая машина, и у неё свой журнал
            self.machine, now = f"mch_{self.count['machine']}", self.run.now
            self.run = Run(unit=self.machine)
            self.run.now, self.worker, self.seen, self.labels, self.guarded = now, "worker-1", 0, [], False
            self.dead = None
        return answer

    def lazarus(self, call, args):
        if args[0] == "protect":
            self.guarded = True
        return super().lazarus(call, args)

    def ssh(self, call, args, line):
        if "control.toml" in line:
            return call.out("12")
        return super().ssh(call, args, line)

    def record(self, args):
        super().record(args)
        pathlib.Path(args[args.index("--history") + 1]).unlink()  # свою историю пишет bench()

    def sleep(self, us):
        super().sleep(us)
        self.write_due()

    def write_due(self):
        for path in [path for path, (at, _) in self.due_writes.items() if at <= self.run.now]:
            path.write_text(self.due_writes.pop(path)[1], encoding="utf-8")

    def fault(self, call, what, target, *more):
        if what != "back":
            self.unwritten += len(self.due_writes)
        if what == "cut" and self.torn:
            for path in self.histories:
                with path.open("a", encoding="utf-8") as f:
                    record = {"client": 1, "conn": 1, "op": "closed", "value": "сброс", "key": ""}
                    f.write(line({**record, "call_us": self.run.now, "outcome": "ok"}))
        if self.guarded or what == "back":
            return super().fault(call, what, target, *more)
        node = "worker1" if what == "vmm" else target
        call.out(json.dumps({"kind": what, "node": node, "from_us": self.run.now, "to_us": self.run.now + MS}))
        self.faults.append(what)
        if what != "vmm":
            self.down.add(node)
        if what == "cut":
            self.returns = self.run.now + int(more[0]) * SECOND
        elif not self.harmless:
            self.lost_at = self.run.now
        self.run.now += SECOND

    def bench(self, call):
        """Одна запись до отказов и одно чтение её после: без защиты отказ, стирающий память, запись теряет."""
        path = pathlib.Path(call.args[call.args.index("--history") + 1])
        with self.lock:
            start, lost, self.run.now = self.run.now, self.lost_at, self.run.now + MS
            start += 25 * SECOND if self.slow and not self.guarded else 0
            self.clients.append(call)
            self.histories.add(path)
        head = {"client": 1, "conn": 1}
        write = {**head, "op": "write", "value": path.stem, "key": path.stem, "call_us": start}
        write |= {"return_us": start + MS, "outcome": "ok"}
        with self.lock:
            self.due_writes[path] = start, line(write)
            self.write_due()
        call.rfile.readline()  # SIGTERM или SIGKILL
        with self.lock:
            self.due_writes.pop(path, None)
            self.clients.remove(call)
            self.histories.discard(path)
            self.load(bool(self.clients))
            end = self.run.now = self.run.now + MS
        value = None if self.lost_at > max(start, lost) else path.stem
        read = {"client": 2, "conn": 2, "op": "read", "value": value, "key": path.stem, "call_us": end - MS}
        read |= {"return_us": end, "outcome": "ok"}
        unread = int(self.dead is not None)  # машины нет: читать не из чего
        if not unread:
            with path.open("a", encoding="utf-8") as f:
                f.write(line(read))
        client = {"client": 1, "group": "plain", "acked": 1, "closed": None, "longest_us": MS}
        summary = {"clients": [client], "acked": 1, "seconds": (end - start) / SECOND, "rps": 1.0, "unread": unread}
        call.out(json.dumps({**summary, "refused": {"count": 0, "first": None}}))


class BenchRun(Play):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        subprocess.run(["cargo", "build", "-q", "-p", "lazarus-bench"], cwd=ROOT, check=True)
        real = TARGET / "debug/lazarus-bench"
        stub = cls.home / "stub/lazarus-bench"
        stub.write_text(STUB.replace("\n", f'\n[[ $1 != report ]] || exec {real} "$@"\n', 1), encoding="utf-8")
        faults = (ROOT / "deploy/run/faults.sh").read_text(encoding="utf-8")
        (cls.home / "deploy/run/faults.sh").write_text(faults + FAULTS, encoding="utf-8")
        subprocess.run(["git", "-C", cls.home, "add", "."], check=True)
        author = ["-c", "user.name=t", "-c", "user.email=t@example.com"]
        subprocess.run(["git", "-C", cls.home, *author, "commit", "-q", "-m", "bench"], check=True)
        cls.listeners = {inside: socket.create_server(("127.0.0.1", 0), backlog=128) for inside in (6379, 5432, 22)}
        for listener in cls.listeners.values():
            cls.addClassCleanup(listener.close)
            listener.setblocking(False)
        Bench.ports = {inside: listener.getsockname()[1] for inside, listener in cls.listeners.items()}

    def setUp(self):
        for part in ("results", ".lazarus-state/runs"):
            shutil.rmtree(self.home / part, ignore_errors=True)

    def connected(self):
        """Порты машины, к которым кто-то подключался с прошлого вызова."""
        found = set()
        for inside, listener in self.listeners.items():
            while True:
                try:
                    listener.accept()[0].close()
                except BlockingIOError:
                    break
                found.add(inside)
        return found

    def bench(self, stand, failures=6, per_machine=3, **env):
        row = ["--failures", str(failures), "--per-machine", str(per_machine)]
        demo = {"LAZARUS_DEMO_IMAGE": "registry.invalid/lazarus-demo:t", "LAZARUS_PUBLIC_AT": "127.0.0.1"}
        return self.play("../deploy/run/bench.sh", stand, *row, **demo, **env)

    def reports(self):
        """Отчёты в results/ по хвосту имени: bench и bench-control."""
        found = (self.home / "results").glob("*.json")
        return {p.stem.split("Z-", 1)[1]: json.loads(p.read_text(encoding="utf-8")) for p in found}

    def folders(self):
        """Папка раунда → виды её отказов, число нагрузок, закончен ли."""
        out = {}
        for path in sorted((self.home / ".lazarus-state/runs").glob("*/*")):
            faults = path / "faults.jsonl"
            lines = faults.read_text(encoding="utf-8").splitlines() if faults.exists() else []
            kinds = [json.loads(line)["kind"] for line in lines]
            out[path.name] = (kinds, len(list(path.glob("history-*.jsonl"))), (path / "done").exists())
        return out

    def test_series_and_control(self):
        self.connected()
        code, out = self.bench(stand := Bench(), per_machine=4)
        self.assertEqual((code, "result: success" in out), (0, True), out)
        # Виды идут по кругу через раунды. После vmm нагрузки заведены заново; в контроле — на каждый отказ свои.
        three = ["reboot", "vmm", "cut"]
        rounds = {
            "control": (three, 9, True),
            "series-001": ([*three, "reboot"], 6, True),
            "series-002": (["vmm", "cut"], 6, True),
        }
        self.assertEqual(self.folders(), rounds)
        self.assertEqual(stand.left_over, [[], [], []], "машина и диски раунда убраны вместе с ним")
        calls = stand.calls
        nets = [i for i, call in enumerate(calls) if call.startswith("vx network create")]
        for before, after in pairwise(nets):
            gone = max(i for i in range(before, after) if calls[i].startswith("vx network remove"))
            self.assertIn("vx cluster pool --json", calls[gone:after], "место в пуле — перед каждым раундом")
        agent = ["lazarus-guest" in call for call in calls if call.startswith("vx machine create")]
        self.assertEqual(agent, [True, True, False], "в контроле машина без агента")
        waits = [(i > nets[-1], re.findall(r"--verify-s (\d+)", c)) for i, c in enumerate(calls) if "--history" in c]
        self.assertEqual({len(wait) for _, wait in waits}, {1})
        series, control = ({int(wait[0]) for late, wait in waits if late is it} for it in (False, True))
        self.assertLess(max(series), min(control), "контроль ждёт ещё и возвращения узла")
        started = [call for call in calls[nets[-1] :] if call.startswith("vx machine start ")]
        self.assertEqual(len(started), 1, "после vmm машину без агента поднимаем сами")
        self.assertEqual(self.connected(), {6379, 5432, 22}, "до нагрузки контроль дождался портов снаружи")
        reports = self.reports()
        self.assertEqual(sorted(reports), ["bench", "bench-control"])
        self.assertEqual(reports["bench"]["header"]["protected"], True)
        self.assertEqual(reports["bench-control"]["header"]["protected"], False)
        self.assertEqual(reports["bench"]["header"]["dead_after_s"], ["12"])
        self.assertEqual(stand.count["network"], 3, "на раунд — своя машина в своей сети")
        files = sorted((self.home / "results").glob("*.json"), key=lambda p: len(p.name))
        judged = subprocess.run(
            ["python3", "-B", self.home / "e2e/series.py", "AC-7", *files, "--failures", "6", "--each", "2"],
            stdout=subprocess.PIPE,
            text=True,
        )
        self.assertEqual(judged.returncode, 0, judged.stdout)

    def test_fast_reboot_and_torn_connections(self):
        code, out = self.bench(Bench(fast=True, torn=True), failures=3)
        self.assertEqual(code, 0, out)
        # Заново: после быстрой перезагрузки и после vmm; после обрыва в конце раунда — ничего.
        self.assertEqual(self.folders()["series-001"], (["reboot-fast", "vmm", "cut"], 9, True), out)
        shutil.rmtree(self.home / ".lazarus-state/runs")
        code, out = self.bench(Bench(torn=True), failures=4, per_machine=4)
        self.assertEqual(code, 0, out)
        # Порванная обрывом заведена заново перед следующим отказом.
        self.assertEqual(self.folders()["series-001"], (["reboot", "vmm", "cut", "reboot"], 9, True), out)

    def test_control_waits_for_the_first_write(self):
        code, out = self.bench(stand := Bench(slow=True), failures=3)
        self.assertEqual((code, stand.unwritten), (0, 0), out)

    def test_control_that_loses_nothing(self):
        code, out = self.bench(Bench(harmless=True), failures=3)
        self.assertEqual((code, "lost nothing" in out), (1, True), out)

    def test_machine_that_did_not_come_back(self):
        code, out = self.bench(Bench(third={"steps": STEPS[:2]}))
        self.assertEqual((code, "round series-001 failed" in out), (1, True), out)
        folders = self.folders()
        self.assertEqual([name for name, row in folders.items() if row[2]], ["control", "series-002", "series-003"])
        self.assertIn("series-001", folders, "папка проваленного раунда остаётся")
        self.assertEqual(len(self.reports()["bench"]["faults"]), 6)

    def test_machine_lost_in_the_full_window(self):
        code, out = self.bench(stand := Bench(failed={2: "FULL"}))
        self.assertEqual((code, "result: success" in out), (0, True), out)
        self.assertIn("machines lost in a full compaction window: 1\n", out)
        self.assertIn("machine lost in a full compaction window (SPEC §4.4): the window cannot be closed", out)
        # Отказ, отнявший машину, в счёт не идёт: его вид повторяет следующая, и отказов добирают до шести.
        rounds = {name: (row[0], row[2]) for name, row in self.folders().items() if name != "control"}
        expected = {
            "series-001": (["reboot", "vmm"], True),
            "series-002": (["vmm", "cut", "reboot"], True),
            "series-003": (["vmm", "cut"], True),
        }
        self.assertEqual(rounds, expected)
        report = self.reports()["bench"]
        self.assertEqual((report["lost_machines"], report["losses"]["unread"]), (1, 0), out)
        fault = next(i for i, call in enumerate(stand.calls) if call.startswith("fault vmm"))
        journal = stand.calls.index("lazarus events", fault)
        self.assertLessEqual(stand.calls[fault:journal].count("sleep 1"), 2, "FAILED ждать нечего")

    def test_failed_outside_the_full_window_fails_the_round(self):
        for window in (None, "GENERATION"):
            with self.subTest(window=window):
                shutil.rmtree(self.home / ".lazarus-state/runs", ignore_errors=True)
                code, out = self.bench(Bench(failed={2: window}), failures=3)
                self.assertEqual((code, "round series-001 failed" in out), (1, True), out)
                self.assertIn("protection FAILED: the window cannot be closed", out)
                self.assertNotIn("timed out waiting for", out)
                self.assertFalse(self.folders()["series-001"][2], out)
                self.assertIn("machines lost in a full compaction window: 0\n", out)

    def test_machines_lost_before_any_failover_stop_the_series(self):
        code, out = self.bench(Bench(failed=dict.fromkeys((1, 2, 3), "FULL")))
        self.assertEqual((code, "lost the machine before the first failover — stopping" in out), (1, True), out)
        self.assertEqual([row[2] for row in self.folders().values()], [True, True, True], out)

    def test_three_failed_rounds_stop_the_series(self):
        code, out = self.bench(stand := Bench(shut=True))
        self.assertEqual((code, "three rounds in a row failed" in out), (1, True), out)
        self.assertEqual(list(self.folders()), ["series-001", "series-002", "series-003"])
        self.assertEqual((self.reports(), stand.count["network"]), ({}, 3), out)

    def test_interrupted(self):
        def second(stand):
            if "reboot" in stand.faults:
                stand.script.terminate()

        code, out = self.bench(Bench(on={"reboot worker": second}))
        self.assertEqual((code, "result: FAILED, code 143" in out), (143, True), out)
        self.assertEqual([row[2] for row in self.folders().values()], [True, False], out)
        reports = self.reports()
        self.assertEqual((list(reports), len(reports["bench"]["faults"])), (["bench"], 3), out)

    def test_refused_before_anything_is_created(self):
        volume = {"size": 80 << 30, "handed": 64 << 30, "by": [{"node": "worker-1", "handed": 64 << 30, "used": 0}]}
        low = json.dumps({"reserve": 64 << 30, "volumes": [volume]})
        for why, stand, env in [
            ("node 'worker2' may not be brought down", Bench(), {"LAZARUS_FAULT_NODES": "worker1"}),
            ("the pool has 16384 MiB free", Bench(pool=low), {}),
        ]:
            with self.subTest(why):
                code, out = self.bench(stand, **env)
                self.assertEqual((code, why in out, dict(stand.count)), (1, True, {}), out)


if __name__ == "__main__":
    unittest.main()

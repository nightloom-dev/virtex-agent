"""just demo и just chaos без стенда: сценарии — на подставном стенде e2e (vx, ssh, lazarus, нагрузки и отказы изображает
этот процесс), --fill — на настоящем redis-server, правила обрыва — настоящим nft в сетевых namespace (*на ядре Linux*).

О virtax такой прогон не говорит ничего. Нужны jq, redis-server, redis-cli, nft, ip и root; без них тест падает.
"""

import json
import os
import pathlib
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "e2e"))
import test_scripts as e2e  # noqa: E402

WHOLE = {"losses": {"outside": 0, "in_window": 0, "unread": 0}, "connections": {}, "violations": []}
CLOSED = {"redis/plain": {"total": 2, "never_connected": 0, "lost": 0, "closed": {"reboot": 1}}}
KEPT = {"redis/plain": {"total": 2, "never_connected": 0, "lost": 0, "closed": {}}}


class DemoStand(e2e.Stand):
    """Стенд e2e и то, что сверх него спрашивают demo и chaos."""

    def __init__(self, port=1, losses=None, connections=None, units=None, real_clock=False, opens=False, **odd):
        super().__init__(**odd)
        self.opens, self.open_until = opens, 0  # полное окно открывается, пока показ готовится к отказу
        self.port, self.units, self.real_clock = port, units, real_clock
        self.losses = {**WHOLE["losses"], **(losses or {})}
        self.connections = KEPT if connections is None else connections
        self.history, self.filled, self.cuts, self.protects, self.pauses = None, 0, [], 0, 2

    def record(self, args):
        super().record(args)
        if args[0] == "redis":
            self.history = pathlib.Path(args[args.index("--history") + 1])

    def move(self):
        if not self.protects:  # без защиты поднимать машину некому
            return
        super().move()
        if self.history and self.dead is None:
            with self.history.open("a", encoding="utf-8") as history:
                history.write(f'{{"client":1,"op":"write","return_us":{self.run.now},"outcome":"ok"}}\n')

    def window(self):
        return "FULL" if self.run.now < self.open_until else super().window()

    def fault(self, call, what, target, *more):
        if self.window():
            self.wrong.append("отказ в открытом окне")
        if what == "cut":
            self.cuts.append(more)
        if self.real_clock and what == "reboot":  # chaos сравнивает отметку отказа со своими часами
            self.faults.append(what)
            self.verdict_at = self.run.now + 3 * e2e.SECOND
            self.down.add(target)
            to_us = int(time.time() * 1e6) - 3_500_000
            return call.out(json.dumps({"kind": what, "node": target, "from_us": to_us - 1, "to_us": to_us}))
        return super().fault(call, what, target, *more)

    def ssh(self, call, args, line):
        if "control.toml" in line:
            return call.out("12")
        return super().ssh(call, args, line)

    def guest(self, call, script):
        # Без защиты машина вернулась пустой, клиенты мертвы: после отказа пишет только читатель итоговой сверки.
        if not self.protects and self.faults and self.history:
            with self.history.open("a", encoding="utf-8") as history:
                history.write(f'{{"client":5,"op":"read","return_us":{self.run.now},"outcome":"ok"}}\n')
        if "redis-cli eval" in script:
            self.filled += 1
            return call.out("1")
        if "--scan" in script:
            if self.pauses:  # слова настоящего vx: машина стоит на паузе ради снимка, команда не начиналась
                self.pauses -= 1
                call.say("2", "error: the machine cannot do this in the phase it is in\n  phase: paused\n")
                return 125
            return call.out("1600")
        return super().guest(call, script)

    def lazarus(self, call, args):
        self.protects += args[0] == "protect"
        if args[0] != "status" or self.units is None:
            return super().lazarus(call, args)
        call.out(json.dumps({"units": self.units, "workers": [], "now_us": self.run.now}))

    def vx(self, call, args, line):
        if line.startswith("port allocate"):
            self.count["port"] += 1
            self.live[f"prt_{self.count['port']}"] = "port"
            return call.out(json.dumps({"id": f"prt_{self.count['port']}", "port": self.port}))
        return super().vx(call, args, line)

    def answer(self, call, name, args):
        if self.opens and (name, args) == ("sleep", ["5"]):
            self.opens, self.open_until = False, self.run.now + 20 * e2e.SECOND
        if name == "lazarus-bench" and args[0] == "report":
            report = {**WHOLE, "losses": self.losses, "connections": self.connections}
            pathlib.Path(args[3] + ".json").write_text(json.dumps(report), encoding="utf-8")
            return int(self.lossy)
        return super().answer(call, name, args)


class Show(e2e.Play):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        with (cls.home / "deploy/run/faults.sh").open("a", encoding="utf-8") as faults:
            faults.write('fault_cut() { fault cut "$1" "$2" ${3:+"$3"}; }\n')
            faults.write('fault_allowed() { [[ " $LAZARUS_FAULT_NODES " == *" $1 "* ]] || die "node $1 may not be brought down"; }\n')
        cls.listener = socket.create_server(("127.0.0.1", 0), backlog=64)  # порт машины, видный «снаружи»
        cls.addClassCleanup(cls.listener.close)

    def stand(self, **odd):
        return DemoStand(port=self.listener.getsockname()[1], **odd)

    def show(self, script, stand, *row, **env):
        env = {"LAZARUS_DEMO_IMAGE": "registry.invalid/lazarus-demo:t", "LAZARUS_PUBLIC_AT": "127.0.0.1", **env}
        return self.play(f"../deploy/run/{script}", stand, *row, **env)


class Demo(Show):
    def test_reaches_the_verdict(self):
        code, out = self.show("demo.sh", stand := self.stand())
        self.assertEqual((code, stand.faults), (0, ["reboot"]), out)
        for want in ("nothing lost, no connection broken", "First answer to a client: ", "ssh -t -i ", "vim",
                     "worker       worker-1", "worker-2", "Redis PID", "phase PROTECTED", "lost: 0",
                     "2 of 2 survived"):  # fmt: skip
            self.assertIn(want, out)
        self.assertNotIn("still there", out)
        self.assertEqual(list((self.home / "results").glob("*")), [], "показ не измерение")

    def test_cut_waits_for_enter_and_fills(self):
        read, write = os.pipe()
        os.write(write, b"\n")
        os.close(write)
        keep = os.dup(0)
        os.dup2(read, 0)
        try:
            code, out = self.show("demo.sh", stand := self.stand(), "--cut", "--wait", "--fill", "100")
        finally:
            os.dup2(keep, 0)
            os.close(keep)
            os.close(read)
        self.assertEqual((code, stand.faults, stand.filled), (0, ["cut"], 2), out)
        self.assertEqual(stand.cuts, [("72",)], "dead_after 12 и ещё 60")
        self.assertIn("Press Enter to kill worker1", out)
        self.assertIn("100 MiB, still there: 100 MiB", out)

    def test_waits_out_a_compaction_window(self):
        code, out = self.show("demo.sh", stand := self.stand(opens=True))
        self.assertEqual((code, stand.faults, "A compaction window is open" in out), (0, ["reboot"], True), out)

    def test_losses_and_broken_connections_fail(self):
        for want, odd in [
            ("lost: 2 (1 of them inside", {"losses": {"outside": 1, "in_window": 1}, "lossy": True}),
            ("1 of 2 survived, 1 broken", {"connections": CLOSED}),
            ("not read back: 3", {"losses": {"unread": 3}}),
        ]:
            with self.subTest(want):
                code, out = self.show("demo.sh", self.stand(**odd))
                self.assertEqual((code, want in out, "DEMO FAILED" in out), (1, True, True), out)

    def test_unprotected_shows_losses_without_failing(self):
        stand = self.stand(losses={"outside": 40}, connections=CLOSED, lossy=True, cold=True)
        code, out = self.show("demo.sh", stand, "--unprotected")
        self.assertEqual((code, stand.faults, stand.protects), (0, ["reboot"], 0), out)
        for want in ("lost: 40", "1 broken", "b1", "b2", "what an unprotected machine loses",
                     "No client got an answer"):  # fmt: skip
            self.assertIn(want, out)

    def test_failed_step_cleans_up(self):
        """play сам проверяет, что за прогоном чисто."""

        def refuse(stand):
            stand.shut = True

        for want, odd in [
            ("could not connect", {"on": {"protect": refuse}}),
            ("the machine was lost in a full compaction window", {"failed": {1: "FULL"}}),
            ("protection FAILED", {"failed": {1: None}}),
        ]:
            with self.subTest(want):
                code, out = self.show("demo.sh", self.stand(**odd))
                self.assertNotEqual(code, 0, out)
                self.assertIn(want, out)
                self.assertIn("The demo did not finish", out)
                self.assertNotIn("Live connections", out)

    def test_closed_screen_leaves_no_load(self):
        """Как just demo | head: читатель ушёл посреди прогона. play проверяет, что за прогоном чисто."""
        play = (self.home / "deploy/run/demo.sh").read_text(encoding="utf-8")
        script = self.home / "deploy/run/demo-head.sh"
        script.write_text('exec > >(head -n 8)\n' + play, encoding="utf-8")
        code, out = self.show("demo-head.sh", self.stand())
        self.assertEqual(code, 141, out)
        self.assertNotIn("failed with code", out)

    def test_keep(self):
        stand = self.stand()
        with self.assertRaises(AssertionError):  # play требует чистоты, а здесь машина остаётся
            self.show("demo.sh", stand, "--keep")
        self.assertEqual((stand.wrong, "machine" in stand.live.values()), ([], True))
        keys = list((self.home / ".lazarus-state/demo").glob("key-*"))
        self.assertEqual(len(keys), 1)
        log = max((self.home / ".lazarus-state/demo").glob("*.md"), key=lambda p: p.stat().st_mtime)
        self.assertIn("result: success", log.read_text(encoding="utf-8"))

    def test_wrong_arguments_and_nodes(self):
        for want, row, env in [
            ("usage", ["--fast"], {}),
            ("--fill MIB", ["--fill", "0"], {}),
            ("may not be brought down", [], {"LAZARUS_FAULT_NODES": "worker1"}),
        ]:
            with self.subTest(want):
                code, out = self.show("demo.sh", stand := self.stand(), *row, **env)
                self.assertEqual((code, want in out, dict(stand.count)), (1, True, {}), out)


class Chaos(Show):
    def protected(self, **odd):
        stand = self.stand(**odd)
        stand.protects = 1
        stand.run.protect()
        stand.live["mch_1"] = "machine"  # чужая для chaos машина: под защитой до него и после
        stand.seen = -10  # identity chaos не зовёт
        return stand

    def chaos(self, stand, *row, **env):
        """play требует пустого стенда, а chaos машину обязан оставить."""
        with self.assertRaises(AssertionError) as caught:
            self.show("chaos.sh", stand, *row, **env)
        self.assertEqual((stand.wrong, stand.count["disk"]), ([], 0))
        self.assertIn("mch_", " ".join(stand.live))
        return str(caught.exception)

    def test_one_failure_and_the_new_term(self):
        unit = {"unit": "mch_1", "machine": "mch_1", "name": "a", "state": "PROTECTED", "worker": "worker-1"}
        for kind, row in [("reboot", []), ("cut", ["--keep-ssh"]), ("vmm", [])]:
            with self.subTest(kind):
                stand = self.protected(real_clock=True)
                out = self.chaos(stand, kind, unit["unit"], *row)
                self.assertEqual(stand.faults, [kind], out)
                self.assertIn("Protected again ", out)
                self.assertIn("term 2", out)
                if kind == "reboot":
                    self.assertRegex(out, r"Protected again 4\.\d s after the failure: worker worker-2")
                if kind == "cut":
                    self.assertEqual(stand.cuts, [("72", "keep-ssh")])
                    # Окно снимают: имя переменной, а не адрес узла.
                    self.assertIn("  ssh $LAZARUS_WORKER1_SSH 'sudo tail -f /var/lib/virtax/services/host/lazarus-host/log'", out)

    def test_lost_machine(self):
        out = self.chaos(self.protected(failed={1: "FULL"}), "reboot", "mch_1")
        self.assertIn("the machine was lost in a full compaction window", out)
        self.assertIn("lazarus protect", out)

    def test_refuses_before_doing_anything(self):
        for want, stand, row, env in [
            ("no protected machine", self.protected(units=[]), ["reboot"], {}),
            ("several protected machines", self.protected(), ["reboot"], {}),
            ("may not be brought down", self.protected(), ["reboot", "mch_1"], {"LAZARUS_FAULT_NODES": "worker2"}),
            ("usage", self.protected(), ["pool"], {}),
            ("cut only", self.protected(), ["reboot", "--keep-ssh"], {}),
        ]:
            with self.subTest(want):
                out = self.chaos(stand, *row, **env)
                self.assertIn(want, out)
                self.assertEqual(stand.faults, [], out)


class Faults(unittest.TestCase):
    def test_keep_ssh_reaches_the_node_script(self):
        script = """. deploy/run/unit.sh; . deploy/run/faults.sh
            fault_expect() { :; }; fault() { echo "$1 $3 $4"; }; OWNED=$(mktemp -d)
            fault_cut worker1 60; fault_cut worker1 60 keep-ssh; rm -rf "$OWNED" """
        env = {"PATH": os.environ["PATH"], "LAZARUS_LAYOUT": "cluster", "LAZARUS_FAULT_NODES": "worker1"}
        env |= {f"LAZARUS_{n}_AT": f"{n}.invalid" for n in ("CONTROL", "WORKER2", "INGRESS")}
        done = subprocess.run(["bash", "-c", script], cwd=ROOT, env=env, capture_output=True, text=True, check=True)
        self.assertEqual(done.stdout.split("\n")[:2], ["cut 255 cut", "cut 0 cut-keep-ssh"])

    def test_control_round_reaps_ended_loads_while_it_waits(self):
        """Нагрузка кончает во время долгого ожидания: к следующей пробе она уже разобрана. Всё вокруг — подделки."""
        script = """. deploy/run/unit.sh; . deploy/run/faults.sh
            eval "$(sed -n '/^revived() {/,/^}/p; /^control_round() {/,/^}/p' deploy/run/bench.sh)"
            OWNED=$(mktemp -d) RUN=$OWNED BENCH_SPARE=1 CUT_S=1 BENCH_WARM_S=0 PLACE=worker-1
            sleep() { :; }; pool_has() { :; }; run_meta() { :; }; machine_start() { TARGET=a PG_AT=b SHELL_AT=c MACHINE=mch_1; }; worker_node() { echo worker1; }
            answers() { :; }; loads_written() { :; }; fault_vmm() { :; }; vx() { :; }
            fault_reboot() { echo down >"$OWNED/fault-$1"; }
            loads_up() {
                rm -f "$RUN/end"
                echo '{"refused":{}}' >"$RUN/load-redis-1.json"
                while [[ ! -e $RUN/end ]]; do command sleep 0.02; done &
                LOAD[$!]=redis-1
            }
            # probe ИМЯ — в ожидании $WAIT первая проба кончает нагрузку, вторая говорит, сколько ещё не разобрано.
            probe() {
                [[ $1 == "$WAIT" ]] || return 0
                if [[ ! -e $RUN/end ]]; then
                    touch "$RUN/end"
                    while kill -0 "${!LOAD[@]}" 2>/dev/null; do command sleep 0.02; done
                    return 1
                fi
                echo "left ${#LOAD[@]}"
            }
            node_returned() { probe node; }; redis_answers() { probe machine; }; listens() { probe sshd; }
            control_round
            rm -rf "$OWNED" """
        env = {"PATH": os.environ["PATH"], "LAZARUS_LAYOUT": "cluster", "LAZARUS_FAULT_NODES": "worker1"}
        env |= {"E2E_WAIT_S": "10"}
        for wait, kind in [("node", "reboot"), ("machine", "vmm"), ("sshd", "vmm")]:
            with self.subTest(wait):
                run = script.replace("    control_round\n", f"    KINDS=({kind}) WAIT={wait}; control_round\n")
                done = subprocess.run(["bash", "-c", run], cwd=ROOT, env=env, capture_output=True, text=True, timeout=60)
                self.assertEqual(done.returncode, 0, done.stderr)
                self.assertIn("left 0", done.stdout)

    def test_fill_puts_the_named_volume(self):
        with tempfile.TemporaryDirectory() as home:
            sock = f"{home}/redis.sock"
            server = subprocess.Popen(
                ["redis-server", "--port", "0", "--unixsocket", sock, "--save", "", "--dir", home],
                stdout=subprocess.DEVNULL,
            )
            try:
                cli = ["redis-cli", "-s", sock]
                for _ in range(100):
                    if subprocess.run([*cli, "ping"], capture_output=True).returncode == 0:
                        break
                    time.sleep(0.05)

                def used():
                    info = subprocess.run([*cli, "info", "memory"], capture_output=True, text=True, check=True).stdout
                    return next(int(w.split(":")[1]) for w in info.split() if w.startswith("used_memory:"))

                before = used()
                script = f""". deploy/run/unit.sh
                    redis-cli() {{ command redis-cli -s {sock} "$@"; }}
                    guest() {{ eval "$2"; }}
                    MACHINE=mch_1 fill_redis 150"""
                subprocess.run(["bash", "-c", script], cwd=ROOT, check=True)
                self.assertAlmostEqual((used() - before) / 2**20, 150, delta=15)
            finally:
                server.kill()
                server.wait()

    def test_cut_rules_in_network_namespaces(self):
        """Узел и сосед — два namespace. faults-node.sh настоящий, вместо systemd-run — пустышка: сеть не вернётся."""
        node, peer = f"lzn{os.getpid()}", f"lzp{os.getpid()}"

        def ip(*words):
            subprocess.run(["ip", *words], check=True, capture_output=True, text=True)

        def inside(space, *words, **kw):
            return subprocess.run(["ip", "netns", "exec", space, *words], capture_output=True, text=True, **kw)

        def reaches(port):
            probe = f"import socket; socket.create_connection(('10.99.0.1', {port}), 1)"
            inside(peer, "ip", "neigh", "flush", "all")  # без ARP соединения тоже нет
            return inside(peer, sys.executable, "-c", probe).returncode == 0

        stubs = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, stubs)
        (stubs / "systemd-run").write_text("#!/bin/sh\n", encoding="utf-8")
        (stubs / "systemd-run").chmod(0o755)
        servers = []
        for verb, kept in [("cut", False), ("cut-keep-ssh", True)]:
            with self.subTest(verb):
                try:
                    ip("netns", "add", node)
                    ip("netns", "add", peer)
                    ip("link", "add", "eth0", "netns", node, "type", "veth", "peer", "name", "eth0", "netns", peer)
                    for space, address in [(node, "10.99.0.1/24"), (peer, "10.99.0.2/24")]:
                        ip("-n", space, "addr", "add", address, "dev", "eth0")
                        ip("-n", space, "link", "set", "eth0", "up")
                    for port in (22, 80):
                        listen = f"import socket, time; s = socket.create_server(('', {port})); time.sleep(60)"
                        servers.append(subprocess.Popen(["ip", "netns", "exec", node, sys.executable, "-c", listen]))
                    for _ in range(50):
                        if reaches(22) and reaches(80):
                            break
                        time.sleep(0.1)
                    self.assertEqual((reaches(22), reaches(80)), (True, True))
                    env = {**os.environ, "PATH": f"{stubs}:{os.environ['PATH']}"}
                    script = (ROOT / "deploy/run/faults-node.sh").read_text(encoding="utf-8")
                    done = inside(node, "bash", "-s", "--", verb, "60", "1", "10.99.0.2", input=script, env=env,
                                  timeout=60)  # fmt: skip
                    if kept:
                        self.assertEqual(done.returncode, 0, done.stderr)
                    ping = inside(peer, "ping", "-c1", "-W1", "10.99.0.1").returncode == 0
                    self.assertEqual((reaches(22), reaches(80), ping), (kept, False, False), done.stderr)
                finally:
                    for server in servers:
                        server.kill()
                        server.wait()
                    servers.clear()
                    for space in (node, peer):
                        subprocess.run(["ip", "netns", "del", space], capture_output=True)


if __name__ == "__main__":
    unittest.main()

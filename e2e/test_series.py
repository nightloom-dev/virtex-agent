"""Вердикты серии отказов на целых и сломанных отчётах: каждое нарушенное «Тогда» обязано покраснеть.

Отчёты в testdata/ написал настоящий `lazarus-bench report` по папкам прогонов, придуманным руками: два раунда по три
отказа и контрольный прогон. Правда о них известна заранее; это не результаты.
"""

import json
import pathlib
import shutil
import subprocess
import tempfile
import unittest

import series as s
from verdict import Broken

HERE = pathlib.Path(__file__).parent
DATA = HERE / "testdata"


def report(name="series-bench"):
    return json.loads((DATA / f"{name}.json").read_text(encoding="utf-8"))


class Judged(unittest.TestCase):
    def setUp(self):
        self.series, self.control = report(), report("series-bench-control")

    def red(self, r, *why):
        """Нарушения — ровно эти, по порядку; без аргументов — ни одного."""
        self.assertEqual(len(r.bad), len(why), r.bad)
        for got, text in zip(r.bad, why, strict=True):
            self.assertIn(text, got)

    def rows(self, stage=None, clients=None, fault=None):
        wanted = {"stage": stage, "clients": clients, "fault": fault}
        return [r for r in self.series["rto"] if all(v is None or r[k] == v for k, v in wanted.items())]


class Ac7(Judged):
    def judge(self, failures=6, each=2):
        return s.losses(self.series, self.control, failures, each)

    def test_whole(self):
        r = self.judge()
        self.red(r)
        for line in (
            "отказов с failover: 6",
            "— разрыв сети: 2",
            "без Lazarus: отказов 3, потеряно подтверждённых записей 10",
        ):
            self.assertIn(line, r.lines)

    def test_too_few_failures(self):
        self.red(self.judge(failures=7), "отказов 6, а нужно не меньше 7")
        self.series["faults"][1]["kind"] = "reboot"
        self.red(self.judge(), "kill -9 virtax-vmm: отказов 1, а нужно не меньше 2")

    def test_fast_reboot_is_a_reboot(self):
        self.series["faults"][0]["kind"] = "reboot-fast"
        self.red(self.judge())

    def test_failure_nobody_noticed_does_not_count(self):
        self.series["faults"][1]["failover"] = None
        self.red(self.judge(), "отказов 5", "отказов без failover: 1", "kill -9 virtax-vmm: отказов 1")

    def test_machine_lost_in_a_full_window_is_named_and_not_counted(self):
        before = self.series["faults"]
        for began in ({"failover": None}, {}):  # failover мог и начаться, но машину не вернул
            self.series["faults"] = before + [before[1] | began | {"lost": True}]
            self.series["lost_machines"] = 1
            r = self.judge()
            self.red(r)
            for line in ("отказов с failover: 6", "машин потеряно в полном окне, отдельно: 1"):
                self.assertIn(line, r.lines)
            self.red(self.judge(failures=7), "отказов 6, а нужно не меньше 7")
        del self.series["lost_machines"]
        with self.assertRaises(KeyError):
            self.judge()

    def test_losses(self):
        self.series["losses"]["in_window"] = 3
        self.series["spontaneous"] = [{"folder": 1, "term": 5}]
        self.series["unfinished"] = 2
        r = self.judge()
        self.red(r)
        for line in ("потеряно внутри окон, отдельно: 3", "failover без отказа: 1", "failover не дошёл до PROMOTED: 2"):
            self.assertIn(line, r.lines)
        self.series["losses"]["outside"] = 1
        self.red(self.judge(), "потеряно вне окон: 1")

    def test_violations_that_lose_nothing(self):
        torn = {"folder": 1, "load": "redis-1", "kind": "SplitBrain", "in_window": True}
        self.series["violations"] = [torn]
        self.red(self.judge())
        self.series["violations"] = [torn, {**torn, "kind": "StaleRead", "in_window": False}]
        self.red(self.judge(), "нарушений линеаризуемости: 1, первое — StaleRead")

    def test_unread_keys_hide_losses(self):
        self.series["losses"]["unread"] = 4
        self.red(self.judge(), "не прочитано ключей: 4")

    def test_control_must_lose(self):
        self.control["losses"]["outside"] = 0
        self.red(self.judge(), "контрольный прогон ничего не потерял")

    def test_control_must_be_the_same_stand(self):
        for key in ("commit", "virtax", "hardware", "dead_after_s", "layout"):
            for there, named in ((["другое"], "другое"), ([], "не названо")):
                with self.subTest(key, there=there):
                    self.control = report("series-bench-control")
                    self.control["header"][key] = there
                    self.red(self.judge(), f"с другого стенда, {key}: {named}")

    def test_kernel_updated_in_the_middle_of_the_series(self):
        self.series["header"]["hardware"].append("worker1: kernel 6.17.1, virtualization none")
        self.red(self.judge())

    def test_reports_mixed_up(self):
        for series, control in ((self.control, self.control), (self.series, self.series)):
            with self.assertRaises(Broken):
                s.losses(series, control, 6, 2)

    def test_one_series_is_one_commit(self):
        for report in (self.series, self.control):
            report["header"]["commit"] = ["0123abc", "4567def"]
        self.red(self.judge(), "в одной серии разные commit: 0123abc, 4567def")
        for report in (self.series, self.control):
            report["header"]["commit"] = ["0123abc (есть незакоммиченные правки)"]
        self.red(self.judge(), "прогон на незакоммиченном коде")
        self.series["header"]["commit"] = []
        self.red(self.judge(), "в отчёте не названо: коммит", "контрольный прогон с другого стенда, commit")


class Ac8(Judged):
    def judge(self):
        return s.links(self.series)

    def closed(self, name, **why):
        self.series["connections"][name]["closed"] = why

    def test_whole(self):
        r = self.judge()
        self.red(r)
        self.assertIn("redis/plain: застали смерть воркера 2 из 2, оборвалось 0; отдельно 2", r.lines)

    def test_broken_connection(self):
        self.closed("ssh/plain", reboot=1, vmm=1)
        self.red(self.judge(), "ssh/plain: оборвалось reboot — 1")
        self.closed("ssh/plain", **{"no fault": 2})
        self.red(self.judge(), "ssh/plain: оборвалось no fault — 2")

    def test_other_failures_are_apart(self):
        self.closed("redis/capped", **{"vmm": 1, "reboot-fast": 1})
        self.red(self.judge())

    def test_no_keepalive_is_only_counted(self):
        self.closed("redis/no-keepalive", cut=2)
        r = self.judge()
        self.red(r)
        self.assertIn("redis/no-keepalive: застали смерть воркера 2 из 2, оборвалось 2; отдельно 0", r.lines)

    def test_every_kind_of_client_must_have_seen_a_death(self):
        self.series["connections"]["pg/plain"]["judged"] = 0
        del self.series["connections"]["ssh/plain"]
        self.red(self.judge(), "pg: ни одно соединение", "ssh: ни одно соединение")

    def test_never_connected_is_named(self):
        self.series["connections"]["redis/plain"]["never_connected"] = 1
        r = self.judge()
        self.red(r)
        self.assertIn("redis/plain, не подключились: 1", r.lines)

    def test_control_is_not_judged(self):
        self.assertRaises(Broken, s.links, self.control)


class Ac10(Judged):
    def judge(self):
        return s.recovery(self.series)

    def where(self, *kinds):
        self.series["header"]["hardware"] = [f"worker{n}: CPU 8, virtualization {k}" for n, k in enumerate(kinds, 1)]

    def test_whole(self):
        r = self.judge()
        self.red(r)
        self.assertIn("предел p95, с: 8", r.lines)
        self.assertIn("reboot, redis/capped: p50 / p95 / p99 = 7.11 / 7.12 / 7.12 с, замеров 2", r.lines)

    def test_limit(self):
        (row,) = self.rows("total", "redis/capped", "cut")
        row["p95_us"] = 8_000_000
        self.red(self.judge())
        row["p95_us"] = 8_000_001
        self.red(self.judge(), "cut, redis/capped: p95 8.00 с, а предел 8")

    def test_cloud_gets_five_seconds(self):
        self.where("google", "google")
        self.assertIn("предел p95, с: 10", self.judge().lines)

    def test_no_goal_for_other_hardware(self):
        for kinds in (("kvm", "kvm"), ("none", "google"), ()):
            with self.subTest(kinds):
                self.where(*kinds)
                self.assertRaises(Broken, self.judge)

    def test_clients_without_the_cap_are_only_shown(self):
        (row,) = self.rows("total", "redis/plain", "reboot")
        row["p95_us"] = 60_000_000
        self.red(self.judge())

    def test_missing_rows(self):
        self.series["rto"] = [r for r in self.series["rto"] if (r["fault"], r["stage"]) != ("cut", "disks")]
        self.red(self.judge(), "cut: нет этапа «disks»")
        self.series["rto"] = [r for r in self.series["rto"] if r["clients"] != "redis/capped"]
        self.red(
            self.judge(), "reboot: нет клиентов с пределом", "cut: нет этапа «disks»", "cut: нет клиентов с пределом"
        )

    def test_failures_left_out_of_the_percentile(self):
        miss = {"folder": 1, "kind": "vmm", "from_us": 1, "reason": "did not reach PROMOTED"}
        self.series["excluded"] = [miss]
        self.red(self.judge())
        self.series["excluded"] = [{**miss, "kind": "cut"}]
        self.red(self.judge(), "cut не вошёл в p95: did not reach PROMOTED")

    def test_client_left_without_an_answer(self):
        self.series["unanswered"] = {"redis/capped": {"vmm": 2, "reboot-fast": 1}, "redis/plain": {"reboot": 1}}
        self.red(self.judge())
        self.series["unanswered"]["pg/capped"] = {"reboot": 1}
        self.red(self.judge(), "reboot, pg/capped: без ответа осталось 1")

    def test_no_dead_worker_no_verdict(self):
        for fault in self.series["faults"]:
            fault["kind"] = "vmm"
        self.red(self.judge(), "в серии нет ни одной смерти воркера")

    def test_two_deadlines(self):
        self.series["header"]["dead_after_s"] = ["5", "12"]
        self.assertRaises(Broken, self.judge)


class Scripts(unittest.TestCase):
    """ac-7.sh, ac-8.sh и ac-10.sh в копии репо; вместо just bench — заглушка, она кладёт готовые отчёты."""

    def setUp(self):
        self.root = pathlib.Path(self.enterContext(tempfile.TemporaryDirectory()))
        shutil.copytree(HERE.parent / "deploy/run", self.root / "deploy/run")
        shutil.copytree(HERE, self.root / "e2e", ignore=shutil.ignore_patterns("__pycache__"))
        self.results = self.root / "results"
        self.results.mkdir()

    def bench(self, body):
        stub = self.root / "deploy/run/bench.sh"
        stub.write_text(f'#!/bin/sh\ncd "{self.root}"\necho "$*" >asked\n{body}\n', encoding="utf-8")
        stub.chmod(0o755)

    def run_ac(self, n, *args, **env):
        done = subprocess.run(
            [f"{self.root}/e2e/ac-{n}.sh", *args],
            env={"PATH": "/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/bin", "PYTHONDONTWRITEBYTECODE": "1", **env},
            capture_output=True,
            text=True,
        )
        return done.returncode, done.stdout + done.stderr

    LEAVE = """for tail in "" -control; do
        cp e2e/testdata/series-bench$tail.json results/2026-12-28T120000Z-bench$tail.json
        echo таблицы >results/2026-12-28T120000Z-bench$tail.md
    done"""
    PLAN = {"AC7_FAILURES": "6", "AC7_EACH": "2"}

    def written(self):
        return (self.results / "2026-12-28T120000Z-bench.md").read_text(encoding="utf-8")

    def test_one_series_three_verdicts(self):
        self.bench(self.LEAVE)
        code, out = self.run_ac(7, **self.PLAN)
        self.assertEqual(code, 0, out)
        self.assertEqual((self.root / "asked").read_text(encoding="utf-8"), "--failures 6\n")
        for n in (8, 10):
            code, out = self.run_ac(n)
            self.assertEqual(code, 0, out)
        text = self.written()
        self.assertTrue(text.startswith("таблицы\n"))
        self.assertEqual(
            [line for line in text.splitlines() if line.startswith("#")], ["## AC-7", "## AC-8", "## AC-10"]
        )
        self.assertIn("отказов с failover: 6", text)

    def test_default_plan_is_the_real_one(self):
        self.bench(self.LEAVE)
        code, out = self.run_ac(7)
        self.assertEqual(code, 1)
        self.assertIn("отказов 6, а нужно не меньше 50", out)
        self.assertIn("отказов 2, а нужно не меньше 10", out)
        self.assertIn("НАРУШЕНИЕ", self.written())

    def test_failed_round_is_not_success(self):
        self.bench(f"{self.LEAVE}\nexit 1")
        code, out = self.run_ac(7, **self.PLAN)
        self.assertEqual(code, 1)
        self.assertIn("отказов с failover: 6", out)

    def test_old_report_is_not_judged_as_new(self):
        self.bench(self.LEAVE)
        self.run_ac(7, **self.PLAN)
        self.bench("exit 1")
        code, out = self.run_ac(7, **self.PLAN)
        self.assertEqual(code, 1)
        self.assertIn("bench.sh не оставил отчёта", out)

    def test_named_report(self):
        spoiled = report()
        spoiled["connections"]["ssh/plain"]["closed"] = {"cut": 1}
        (self.results / "2026-12-27T090000Z-bench.json").write_text(json.dumps(spoiled), encoding="utf-8")
        self.bench(self.LEAVE)
        self.run_ac(7, **self.PLAN)
        self.assertEqual(self.run_ac(8)[0], 0, "без аргумента — последняя серия")
        code, out = self.run_ac(8, f"{self.results}/2026-12-27T090000Z-bench.json")
        self.assertEqual(code, 1)
        self.assertIn("ssh/plain: оборвалось cut — 1", out)

    def test_no_series_yet(self):
        for n in (8, 10):
            code, out = self.run_ac(n)
            self.assertEqual(code, 1)
            self.assertIn("сначала just bench", out)

    def test_not_a_report(self):
        path = self.results / "2026-12-28T120000Z-bench.json"
        for text in ("", "{}", "[]"):
            path.write_text(text, encoding="utf-8")
            code, out = self.run_ac(10)
            self.assertEqual(code, 1, out)
            self.assertIn("вывода нет", out)
            self.assertNotIn("Traceback", out)

    def test_no_control_run(self):
        self.bench(f"{self.LEAVE}\nrm results/*-control.json")
        code, out = self.run_ac(7, **self.PLAN)
        self.assertEqual(code, 1)
        self.assertIn("вывода нет: 2026-12-28T120000Z-bench-control.json: No such file or directory", out)
        self.assertNotIn(str(self.root), self.written(), "results/ публичен")


if __name__ == "__main__":
    unittest.main()

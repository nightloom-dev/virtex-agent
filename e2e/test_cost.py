"""AC-13 и AC-14: вердикты по отчётам lazarus-bench soak и curve и сами скрипты на подставном стенде.

Числа в отчётах придуманы. В скриптах отчёт строит этот файл — по папке прогона, как описано в docs/modules/bench.md:
так видно, что скрипт положил в неё всё нужное.
"""

import json
import pathlib
import time
import unittest

import series as s
import test_scripts as stands
from test_verdict import SECOND, Run
from verdict import STEPS, Broken

HEADER = {
    "date": ["2026-12-28T120000Z"],
    "commit": ["0123abc"],
    "virtax": ["0.1.18"],
    "hardware": ["worker1: CPU 8, virtualization none"],
    "dead_after_s": ["5"],
    "layout": ["cluster"],
    "protected": True,
}
SEGMENT = 64 << 20  # байт: столько в пуле занимает эпоха
WINDOWS = [20, 50, 100, 250]
LOST = {"folder": 1, "load": "redis-1", "kind": "LostWrite", "in_window": False}


def soak_report(**odd):
    return {
        "header": HEADER,
        "seconds": 3600.0,
        "epochs": 10000,
        "captures_refused": 0,
        "points_failed": 0,
        "failovers": 0,
        "windows": {"count": 250, "us": 100 * SECOND},
        "chain_max": 40,
        "protected_share": 0.95,
        "pool": {"first": 10 * SEGMENT, "last": 50 * SEGMENT, "growth": 40 * SEGMENT},
        "pauses_ms": {"n": 10000, "p50": 5.0, "p95": 8.0, "p99": 9.0, "max": 20.0},
        "loads": [{"name": "redis-1", "rps": 100.0, "p50_us": 40000, "p95_us": 60000, "p99_us": 80000}],
        "violations": [],
        "unread": 0,
        "notes": [],
        **odd,
    }


def moved(*breaks, planned=True):
    """Журнал с двумя переездами, по 0,6 с от приговора до выпуска; breaks — что испортить в событиях второго."""
    run = Run().protect().epochs(80).failover().epochs(80).failover()
    steps = [e["failover"] for e in run.log if "failover" in e]
    for step in steps:
        step["planned"] = planned
    for spoil in breaks:
        spoil(run.log, steps[len(STEPS) :])
    return run.log


def curve_report():
    bare = {"protected": False, "window_ms": None, "memory_mib": 512, "seconds": 30.0, "rps": 10000.0, "p50_us": 1000}
    bare |= {"p99_us": 3000, "epochs": 0, "epochs_per_s": 0.0, "pool_mib_s": 0.0, "epoch_mib": None}
    points = [bare]
    for window in WINDOWS:
        points.append({**bare, "protected": True, "window_ms": window, "rps": 400.0, "p50_us": 80000, "p99_us": 200000})
        points[-1] |= {"epochs": 300, "epochs_per_s": 10.0, "pool_mib_s": 25.0, "epoch_mib": 2.5}
    return {"header": HEADER, "points": points, "violations": [], "unread": 0, "notes": []}


class Judged(unittest.TestCase):
    def red(self, r, *why):
        """Нарушения — ровно эти, по порядку; без аргументов — ни одного."""
        self.assertEqual(len(r.bad), len(why), r.bad)
        for got, text in zip(r.bad, why, strict=True):
            self.assertIn(text, got)


class Ac13(Judged):
    def test_whole(self):
        r = s.soak(soak_report(points_failed=2, failovers=1), 60)
        self.red(r)
        for line in (
            "под нагрузкой, мин: 60.0",
            "отказов Capture: 0",
            "PointFailed: 2",
            "failover: 1",
            "точек в поколении, самое большее: 40",
            "паузы машины, мс: p50 / p95 / p99 / самая долгая = 5.0 / 8.0 / 9.0 / 20.0, всего 10000",
            "доля защищённого времени: 0.950",
            "прирост занятого в пуле, МиБ: 2560",
        ):
            self.assertIn(line, r.lines)

    def test_every_broken_promise(self):
        for odd, why in [
            ({"seconds": 3599.0}, "нагрузка шла 60.0 мин, а нужно 60"),
            ({"epochs": 0}, "ни одной эпохи"),
            ({"captures_refused": 1}, "отказов Capture: 1"),
            ({"protected_share": 0.899}, "доля защищённого времени 0.899, а нужно 0.9"),
            ({"pool": {"growth": 40 * SEGMENT + 1}}, "занятое в пуле выросло на 2560 МиБ, а поколение — 2560"),
            ({"pauses_ms": None}, "пауз машины в отчёте нет"),
            ({"violations": [LOST]}, "нарушений вне окон: 1, первое — LostWrite"),
            ({"unread": 3}, "не прочитано ключей: 3"),
        ]:
            with self.subTest(why):
                self.red(s.soak(soak_report(**odd), 60), why)

    def test_edges_are_kept(self):
        edge = soak_report(protected_share=0.9, violations=[{**LOST, "in_window": True}])
        self.red(s.soak(edge, 60))

    def test_run_without_protection(self):
        self.assertRaises(Broken, s.soak, soak_report(header={**HEADER, "protected": False}), 60)

    def test_planned_moves(self):
        """Переезд раз в 80 эпох: в пуле остаются они и ещё поколение, а число переездов и их паузы — в отчёте."""
        growth = {"pool": {"growth": 120 * SEGMENT}}
        r = s.soak(soak_report(**growth), 60, 80, moved())
        self.red(r)
        self.assertIn("плановых переездов: 2", r.lines)
        self.assertIn("паузы переезда, с: 0.6 0.6; самая долгая 0.6", r.lines)
        self.red(s.soak(soak_report(**growth), 60), "выросло на 7680 МиБ, а поколение — 2560")
        growth["pool"]["growth"] += 1
        self.red(s.soak(soak_report(**growth), 60, 80, moved()), "а 80 эпох до переезда и поколение — 7680")

    def test_moves_that_did_not_work(self):
        def unfinished(log, steps):
            log[:] = [e for e in log if e.get("failover") is not steps[-1]]

        def resumed(_, steps):
            """Новый запуск контроллера доводит переезд уже без пометки: он всё равно плановый."""
            for step in steps[2:]:
                step["planned"] = False

        never = "плановый переезд включён, а машина ни разу не переехала"
        self.red(s.soak(soak_report(), 60, 80, moved(planned=False)), never)
        self.red(s.soak(soak_report(), 60, 80, moved(unfinished)), "переезд, term 3: нет шагов: PROMOTED")
        r = s.soak(soak_report(), 60, 80, moved(resumed))
        self.red(r)
        self.assertIn("плановых переездов: 2", r.lines)


class Ac14(Judged):
    def test_whole(self):
        r = s.curve(curve_report())
        self.red(r)
        self.assertIn("без защиты: RPS 10000, p50 / p99 = 1.0 / 3.0 мс", r.lines)
        both = "в пул 25.0 МиБ/с, а вся память каждую эпоху — 5120.0 МиБ/с"
        self.assertIn(f"окно 250 мс: RPS 400, p50 / p99 = 80.0 / 200.0 мс, {both}", r.lines)

    def test_missing_point(self):
        for n, name in enumerate(["без защиты", *(f"окно {w} мс" for w in WINDOWS)]):
            with self.subTest(name):
                report = curve_report()
                gone = report["points"].pop(n)
                self.red(s.curve(report), f"{name}: точек 0, а нужна одна")
                report["points"] += [gone, gone]
                self.red(s.curve(report), f"{name}: точек 2, а нужна одна")

    def test_missing_number(self):
        for key, what in {"rps": "RPS", "p50_us": "p50", "p99_us": "p99", "epochs": "эпох"}.items():
            with self.subTest(what):
                report = curve_report()
                report["points"][2][key] = None
                self.red(s.curve(report), f"окно 50 мс: нет {what}")
        report = curve_report()
        report["points"][1]["pool_mib_s"] = None
        self.red(s.curve(report), "окно 20 мс: нет трафика в пул")
        report = curve_report()
        report["points"][0] |= {"epochs": None, "pool_mib_s": None}
        self.red(s.curve(report))

    def test_load_that_lost_a_write(self):
        self.red(s.curve({**curve_report(), "violations": [LOST]}), "нарушений вне окон: 1")
        self.red(s.curve({**curve_report(), "unread": 1}), "не прочитано ключей: 1")


# В конец deploy/run/machine.sh копии. Часы — стенда. Описание прогона и выборку часов контроллера проверяют тесты deploy.
OVER = """
now_us() { fault now; }
run_meta() { printf '{"layout":"cluster","protected":%s}' "$2" >"$1/meta.json"; }
clock_follow() { echo '{}' >"$1"; }
clock_stop() { :; }
gaps_start() { fault gaps "$1" "$2"; }
"""
CTRL = """#!/bin/bash
[[ -n ${LAZARUS_CTRL_BIN:-} ]] && fault ctrl "${LAZARUS_WINDOW_MS:-}"
"""


class Stand(stands.Stand):
    """Тот же стенд, где ещё растёт пул, у контроллера есть окно коалесцинга, а lazarus-bench умеет soak и curve."""

    GOOD = {
        **stands.Stand.GOOD,
        "windows": True,
        "grows": 0,  # столько сегментов за каждое окно в пул не вернулось
        "size": 2000,  # сегментов в пуле
        "refuses": 0,  # отказов Capture под нагрузкой
        "heavy": 1,  # во сколько раз окна дольше обычного
        "gapless": False,  # пауз машина не отдала
        "silent": (),  # на какие по счёту вопросы под нагрузкой контроллер не ответит
        "hushed": 0,  # на сколько вопросов он не ответит после неё
        "stuck": False,  # контроллер не берёт окно из окружения
        "unlinked": False,  # второй воркер к контроллеру не вернулся
        "unseen": False,  # соединений воркера с пулом не видно
        "jumps": False,  # посреди нагрузки был failover
        "vague": False,  # lazarus-bench не разобрал папку
        "slow": 0,  # столько секунд клиенты только подключаются
        "relocates": "",  # LAZARUS_RELOCATE_EPOCHS контроллера
        "rooted": False,  # машина пишет на диск, и переезда нет
    }

    def __init__(self, **odd):
        super().__init__(**odd)
        self.width = ""  # что лежит в ctrl.env
        self.asked = 0  # сколько раз контроллер уже спросили под этой нагрузкой
        self.since = self.took = 0  # начало нагрузки, мкс; сколько она шла, с
        self.windows_set, self.gaps, self.order = [], None, []
        self.unsaid = None  # с чем зовут нагрузку, у которой ещё нет ни одной записи
        self.moves = self.kept = 0  # сколько было плановых переездов и сколько окон до последнего из них

    def sleep(self, us):
        # Опросы раз в секунду часов стенда не двигают: сколько их, зависит от того, как скоро поднялась заглушка нагрузки.
        if us == SECOND and not (self.slow and self.loaded):
            return time.sleep(0.02)
        if self.run.log:  # без защиты эпох нет
            super().sleep(us)
        else:
            self.run.now += us
        if self.loaded and self.relocates and not self.rooted and self.epochs() > int(self.relocates) * (self.moves + 1):
            self.relocate()
        if self.unsaid and self.run.now >= self.since + self.slow * SECOND:
            args, self.unsaid = self.unsaid, None
            super().record(args)

    def relocate(self):
        """Плановый переезд: машина под новым id на том же воркере и на коротком диске, место в пуле вернулось."""
        self.moves, self.kept = self.moves + 1, self.closed()
        self.run.failover()
        for e in self.run.log[-len(STEPS) :]:
            e["failover"]["planned"] = True
        self.count["machine"] += 1
        old, self.machine = self.machine, f"mch_{self.count['machine']}"
        self.live[self.machine] = self.live.pop(old)

    def record(self, args):
        if not self.slow:
            return super().record(args)
        self.unsaid = args

    def load(self, on):
        super().load(on)
        if on:
            self.since, self.asked = self.run.now, 0
        else:
            self.took = (self.run.now - self.since) / SECOND

    def epochs(self):
        return sum("epoch" in e for e in self.run.log)

    def counters(self):
        opened = [e["time_us"] for e in self.run.log if "window_opened" in e]
        closed = [e["time_us"] for e in self.run.log if "window_closed" in e]
        spent = sum(closed) - sum(opened[: len(closed)])
        refused = self.refuses * (self.epochs() > 1)
        failed = {"captures_refused": refused, "points_failed": 0, "failovers": self.run.term - 1 - self.moves}
        return {"epochs": self.epochs(), "windows": len(closed), "window_us": self.heavy * spent, **failed}

    def used(self):
        """Занято в пуле: по сегменту на каждую эпоху поколения и то, чего не вернули окна."""
        return SEGMENT * (self.run.last - self.run.base + 1 + self.grows * (self.closed() - self.kept))

    def fault(self, call, what, *args):
        if what == "now":
            call.out(self.run.now)
        elif what == "gaps":
            if self.run.log:
                self.wrong.append("сторож пауз запущен после защиты")
            self.gaps = args
        elif what == "ctrl":
            self.windows_set.append(args[0])
            if self.run.log and self.machine in self.live:
                self.wrong.append("контроллер перезапущен при защищённой машине")
            self.width = "" if self.stuck else args[0]
            self.run.log, self.run.life = [], f"r{len(self.windows_set) + 1}"
        else:
            return super().fault(call, what, *args)

    def ssh(self, call, args, line):
        if "/etc/lazarus/ctrl.env" in line and stands.host(args) == "u@control":
            call.out(self.relocates if "LAZARUS_RELOCATE_EPOCHS" in line else self.width)
        elif "ss -tinH dst pool.invalid:4420" in line and stands.host(args) == "u@worker1":
            half = self.epochs() * 3 << 20  # по 6 МиБ за эпоху в двух соединениях
            sent = f"ESTAB 0 0 a b\n\t cubic bytes_acked:{half} segs_out:9"
            call.out("" if self.unseen else f"{sent}\n{sent}")
        else:
            return super().ssh(call, args, line)

    def lazarus(self, call, args):
        if args[0] == "protect":
            self.order.append(f"protect {args[1]}")
            return super().lazarus(call, args)
        self.asked += self.loaded
        if self.loaded and self.asked in self.silent:
            return 1
        if self.took and self.hushed:
            self.hushed -= 1
            return 1
        if self.loaded and self.jumps:
            self.run.term = 2
        if args[0] == "events":
            after = int(args[args.index("--after") + 1]) if "--after" in args else 0
            if after and args[args.index("--run") + 1] != self.run.life:
                after = 0
            return call.out("\n".join(self.run.lines()[after:]))
        mine = {"unit": self.unit, "machine": self.machine, "worker": self.worker, "standby": "worker-2"}
        mine |= {"state": "PROTECTED", "term": self.run.term, "epoch": self.run.last, "counters": self.counters()}
        mine["chain"] = self.run.last - self.run.base
        workers = [{"name": f"worker-{n}", "alive": True, "linked": n == 1 or not self.unlinked} for n in (1, 2)]
        units = [mine] if self.run.log else []
        call.out(json.dumps({"run": self.run.life, "now_us": self.run.now, "units": units, "workers": workers}))

    def vx(self, call, args, line):
        if line.startswith("cluster pool"):
            place = {"handed": self.used(), "used": self.used()}
            volume = {"size": self.size * SEGMENT, **place, "by": [{"node": "worker-1", **place}]}
            return call.out(json.dumps({"reserve": 0, "volumes": [volume]}))
        if line.startswith("machine get"):
            shape = {"devices": [{"kind": "block", "name": "boot", "disk": self.boot}]}
            return call.out(json.dumps({**stands.MACHINE, "id": args[2], "on": self.worker, "shape": shape}))
        code = super().vx(call, args, line)
        if line.startswith("machine create"):
            now, life = self.run.now, self.run.life
            self.unit = self.machine = f"mch_{self.count['machine']}"
            self.run, self.boot, self.labels = Run(self.unit), args[2], []
            self.run.now, self.run.life = now, life
            self.order.append(f"{'agent' if 'lazarus-guest' in line else 'bare'} {self.machine}")
        elif args[1] in ("remove", "release") and args[0] in ("machine", "disk"):
            self.order.append(f"gone {args[2]}")
        return code

    def guest(self, call, script):
        if script != "cat /tmp/gaps":
            return super().guest(call, script)
        if self.gapless or not self.gaps:
            return 1
        call.out("\n".join(["7.5"] * self.epochs()))

    def answer(self, call, name, args):
        if name == "lazarus-bench" and args[0] in ("soak", "curve"):
            with self.lock:
                return self.report(call, *args)
        return super().answer(call, name, args)

    def report(self, call, what, *args):
        """lazarus-bench soak и curve: по файлам папок, а от стенда — только то, что узнают из истории клиентов."""
        if self.vague:
            call.say("2", "сменился запуск контроллера")
            return 2
        *folders, _, out = args
        points = sorted((self.point(pathlib.Path(name)) for name in folders), key=lambda p: p["window_ms"] or 0)
        made = {"points": points} if what == "curve" else points[0]
        made = {"header": HEADER, "violations": [LOST] * self.lossy, "unread": 0, **made}
        for kind, text in {"json": json.dumps(made), "md": f"отчёт {what}\n", "svg": "<svg/>"}.items():
            pathlib.Path(f"{out}.{kind}").write_text(text, encoding="utf-8")
        return int(self.lossy)

    def point(self, path):
        def rows(name):
            return [json.loads(line) for line in (path / name).read_text(encoding="utf-8").splitlines()]

        made = json.loads((path / "meta.json").read_text(encoding="utf-8"))
        made |= {"seconds": self.took, "rps": 9000.0, "p50_us": 2000, "p99_us": 9000, "epochs": 0, "pool_mib_s": 0.0}
        samples = rows("samples.jsonl")
        if rows("faults.jsonl"):
            self.wrong.append(f"{path.name}: отказы, которых не было")
        if not made["protected"]:
            return made
        begin, end = (sample["status"]["units"][0]["counters"] for sample in (samples[0], samples[-1]))
        events = rows("events.jsonl")
        if [e["at"] for e in events] != list(range(1, len(events) + 1)):
            self.wrong.append(f"{path.name}: журнал с дырами или повторами")
        if sum("epoch" in e for e in events) != end["epochs"] or not rows("clock.jsonl"):
            self.wrong.append(f"{path.name}: журнал или часы не до конца")
        made |= {key: end[key] - begin[key] for key in ("epochs", "captures_refused", "points_failed", "failovers")}
        made["windows"] = {"count": end["windows"] - begin["windows"], "us": end["window_us"] - begin["window_us"]}
        made["protected_share"] = 1 - made["windows"]["us"] / SECOND / self.took
        made["chain_max"] = max(sample["status"]["units"][0]["chain"] for sample in samples)
        used, quarter = [sample["pool_used"] for sample in samples], max(len(samples) // 4, 1)
        first, last = min(used[:quarter]), min(used[-quarter:])
        made["pool"] = {"first": first, "last": last, "growth": last - first}
        gaps = (path / "gaps.txt").read_text(encoding="utf-8").split() if (path / "gaps.txt").exists() else []
        made["pauses_ms"] = {"n": len(gaps), **dict.fromkeys(("p50", "p95", "p99", "max"), 7.5)} if gaps else None
        sent = [(sample["at_us"], sample["pool_sent"]) for sample in samples if sample["pool_sent"] is not None]
        made["epochs_per_s"] = made["epochs"] / self.took
        made["pool_mib_s"] = None
        if len(sent) > 1:
            made["pool_mib_s"] = (sent[-1][1] - sent[0][1]) / (1 << 20) / ((sent[-1][0] - sent[0][0]) / SECOND)
        return made


class Scripts(stands.Play):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        with (cls.home / "deploy/run/machine.sh").open("a", encoding="utf-8") as machine:
            machine.write(OVER)
        (cls.home / "deploy/ctrl-unit.sh").write_text(CTRL, encoding="utf-8")

    def play(self, script, stand, **env):
        """Ещё и виды файлов, которые остались в results/ рядом с .md."""
        known = {"LAZARUS_NVME_PATH": "pool.invalid:4420", "LAZARUS_CTRL_BIN": "x", "LAZARUS_CONTROL_AT": "c.invalid"}
        known |= {"LAZARUS_DEMO_IMAGE": "registry.invalid/lazarus-demo:t", "AC13_MINUTES": "2"}
        code, out = super().play(script, stand, **{**known, **env})
        beside = sorted((self.home / "results").iterdir()) if (self.home / "results").exists() else []
        for file in beside:
            file.unlink()
        return code, out, [file.suffix for file in beside]

    def red(self, script, why, beside=(".json", ".svg"), **odd):
        """Прогон обязан провалиться и назвать причину."""
        env = {name: odd.pop(name) for name in list(odd) if name.isupper()}
        stand = Stand(**odd)
        code, out, files = self.play(script, stand, **env)
        self.assertNotEqual(code, 0, out)
        self.assertIn(why, out)
        self.assertEqual(files, list(beside), out)
        return stand, out

    def test_ac13(self):
        stand = Stand()
        code, out, beside = self.play("ac-13.sh", stand)
        self.assertEqual(code, 0, out)
        self.assertEqual(beside, [".json", ".svg"])
        self.assertIn("отчёт soak\n\n![chart](", out)
        self.assertIn("## AC-13", out)
        self.assertEqual(stand.gaps, ("mch_1", "1"))
        self.assertAlmostEqual(stand.took, 120, delta=1)

    def test_ac13_slow_clients(self):
        """Срок идёт с первой записи: пока клиенты подключаются, нагрузки ещё нет."""
        code, out, _ = self.play("ac-13.sh", stand := Stand(slow=90), E2E_WAIT_S="120")
        self.assertEqual(code, 0, out)
        self.assertAlmostEqual(stand.took, 90 + 120, delta=2)

    def test_ac13_red(self):
        for why, odd in {
            "отказов Capture: 3": {"refuses": 3},
            "доля защищённого времени 0.7": {"heavy": 10},
            "занятое в пуле выросло на": {"grows": 10},
            "пауз машины в отчёте нет": {"gapless": True},
            "нарушений вне окон: 1": {"lossy": True},
        }.items():
            with self.subTest(why):
                self.red("ac-13.sh", f"НАРУШЕНИЕ: {why}", **odd)

    def test_ac13_moves(self):
        """Каждое окно оставляет в пуле всё поколение, и место возвращает только плановый переезд."""
        stand = Stand(grows=40, relocates="80")
        code, out, _ = self.play("ac-13.sh", stand)
        self.assertEqual(code, 0, out)
        self.assertGreater(stand.moves, 2)
        self.assertIn(f"плановых переездов: {stand.moves}", out)
        self.red("ac-13.sh", "НАРУШЕНИЕ: занятое в пуле выросло на", grows=40)
        self.red("ac-13.sh", "а машина ни разу не переехала", relocates="80", rooted=True)
        self.red("ac-13.sh", "в ctrl.env не число: LAZARUS_RELOCATE_EPOCHS='x'", beside=(), relocates="x")

    def test_ac13_silent_controller(self):
        """Контроллер не отвечал три выборки под нагрузкой и две после: журнал в папке целый — это проверяет стенд."""
        code, out, _ = self.play("ac-13.sh", Stand(silent=range(9, 12), hushed=2))
        self.assertEqual(code, 0, out)

    def test_ac13_full_pool(self):
        """В пуле осталось меньше 320 эпох: нагрузку кончаем сами, и час не засчитан."""
        stand, out = self.red("ac-13.sh", "НАРУШЕНИЕ: нагрузка шла 0.", size=350)
        self.assertIn("ошибка: the pool has", out)
        self.assertAlmostEqual(stand.took, 10, delta=1)  # на первой же выборке, где места мало

    def test_ac13_dead_load(self):
        """Соединения закрылись посреди часа — отчёт по тому, что успели; нагрузка не подключилась — отчёта нет."""
        cut = {"ss -tinH": lambda stand: stand.epochs() > 100 and stand.disconnect()}
        _, out = self.red("ac-13.sh", "НАРУШЕНИЕ: нагрузка шла 0.", on=cut)
        self.assertIn("ошибка: load redis-1 ended too early", out)
        self.red("ac-13.sh", "load redis-1: lazarus-bench: не подключились", beside=(), shut=True)

    def test_no_report(self):
        for script in ("ac-13.sh", "ac-14.sh"):
            with self.subTest(script):
                self.red(script, "ошибка: отчёта нет: сменился запуск контроллера", beside=(), vague=True)

    def test_ac14(self):
        stand = Stand()
        code, out, beside = self.play("ac-14.sh", stand)
        self.assertEqual(code, 0, out)
        self.assertEqual(beside, [".json", ".svg"])
        self.assertIn("окно 250 мс: RPS 9000", out)
        self.assertEqual(stand.windows_set, ["20", "50", "100", "250", ""])  # последнее — настройка оператора
        # Каждой точке — своя машина, и прежней к этому времени нет вместе с диском. Первая — без агента и без защиты.
        order = ["bare mch_1", "gone mch_1", "gone dsk_2"]
        for n in range(2, 6):
            order += [f"agent mch_{n}", f"protect mch_{n}", f"gone mch_{n}", f"gone dsk_{n + 1}"]
        self.assertEqual(stand.order, [*order, "gone dsk_1"])

    def test_ac14_red(self):
        """Настройку оператора возвращаем при любом исходе, но только если успели её поменять."""
        for why, windows, odd in [
            ("контроллер не взял окно 50 мс", ["20", "50", ""], {"stuck": True}),
            ("timed out waiting for: контроллер и оба воркера", ["20", ""], {"unlinked": True, "E2E_WAIT_S": "1"}),
            ("20: посреди точки был failover", ["20", ""], {"jumps": True}),
            ("bare: соединения обрывались", [], {"broken": True}),
            ("environment variables not set: LAZARUS_NVME_PATH", [], {"LAZARUS_NVME_PATH": ""}),
        ]:
            with self.subTest(why):
                stand, _ = self.red("ac-14.sh", why, beside=(), **odd)
                self.assertEqual(stand.windows_set, windows)
        self.red("ac-14.sh", "НАРУШЕНИЕ: окно 20 мс: нет трафика в пул", unseen=True)


if __name__ == "__main__":
    unittest.main()

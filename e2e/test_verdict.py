"""Вердикты на целых и сломанных прогонах: каждая поломка обязана покраснеть. Данные придуманы, это не результаты."""

import json
import unittest

import verdict as v

TCPDUMP = "2 packets captured\n2 packets received by filter\n0 packets dropped by kernel\n"
MS = 1000


class Run:
    """Прогон на бумаге: журнал контроллера и пакеты снаружи."""

    def __init__(self):
        self.now, self.log, self.wire = 1_800_000_000_000_000, [], []
        self.term, self.last = 1, 0

    def put(self, run="r1", **what):
        self.log.append({"at": len(self.log) + 1, "time_us": self.now, "run": run, "unit": "mch_1", **what})
        return self

    def protect(self):
        return self.put(state={"from": "ARMING", "to": "PROTECTED", "why": ""})

    def epoch(self, packets=3, base=False, period=250 * MS):
        """Точка готова → сверка 1 мс → выпуск 2 мс → событие."""
        self.now += period
        self.wire += [self.now + 1 * MS + n * 100 for n in range(packets)]
        self.now += 3 * MS
        self.last += 1
        times = {"seal_us": 500, "capture_us": 9000, "ready_us": 90000, "confirm_us": 1 * MS, "release_us": 2 * MS}
        body = {"term": self.term, "epoch": self.last, "packets": packets, **times, "chain": 0, "base": base}
        return self.put(epoch=body)

    def epochs(self, count):
        for _ in range(count):
            self.epoch()
        return self

    def open(self, kind="GENERATION"):
        return self.put(window_opened={"kind": kind, "reason": "EPOCHS", "base_epoch": self.last})

    def window(self, kind="GENERATION", length=500 * MS):
        self.open(kind)
        self.epoch(base=True, period=length)
        return self.put(window_closed={"kind": kind, "base_epoch": self.last})

    def failover(self, steps=v.STEPS, back=0):
        """Поднялись из точки, которая на back эпох старше последней выпущенной."""
        self.term, self.last = self.term + 1, self.last - back
        for step in steps:
            self.now += 100 * MS
            self.put(failover={"step": step, "term": self.term, "epoch": self.last, "machine": "mch_2"})
        return self

    def events(self, **kw):
        return v.events([json.dumps(e) for e in self.log], **kw)


def unit(refused=0, dropped=0):
    return {"counters": {"captures_refused": refused, "packets_dropped": dropped}}


class Reading(unittest.TestCase):
    def test_incomplete_journal_gives_no_verdict(self):
        gap = Run().protect().epochs(3)
        del gap.log[2]
        missed = Run().protect().put(missed={"first": 7})
        two = Run().protect()
        two.log.append({**two.log[0], "run": "r2"})
        for name, run in {"дыра": gap, "вытеснено": missed, "два запуска": two, "пусто": Run()}.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                run.events()
        self.assertEqual(len(two.events(runs=2)), 2)

    def test_tcpdump_output(self):
        tail = "IP 192.0.2.7.6379 > 192.0.2.1.40000: Flags [P.], length 5"
        line = f"1800000000.000123 virtax-x0a1b2c In  {tail}"
        shared = f"1800000000.000123 virtax-net0 In  {tail}"
        self.assertEqual(v.packets([line, shared, ""], TCPDUMP), [1_800_000_000_000_123])
        for name, lines, log in [
            ("потерял пакеты", [line], TCPDUMP.replace("0 packets dropped", "3 packets dropped")),
            ("прерван", [line], ""),
            ("не разобрать", ["tcpdump: verbose output suppressed"], TCPDUMP),
        ]:
            with self.subTest(name), self.assertRaises(v.Broken):
                v.packets(lines, log)


class Ac1(unittest.TestCase):
    def judge(self, change=lambda run: None, count=45, idle_epoch=None):
        run = Run().protect().epochs(count)
        begin = run.now
        if idle_epoch is not None:
            run.epoch(base=idle_epoch, period=5_000 * MS)
        run.now += 10_000 * MS
        idle = (begin, run.now)
        run.epoch()
        change(run)
        return v.ac1(run.events(), sorted(run.wire), idle).bad

    def test_whole_run_is_green(self):
        self.assertEqual(self.judge(), [])
        self.assertEqual(self.judge(idle_epoch=True), [], "новая базовая точка в простое разрешена")

    def test_every_break_is_red(self):
        def early(run):
            run.wire[60] -= 20 * MS

        def extra(run):
            run.wire.append(run.wire[30] + 50 * MS)

        def after(run):
            run.wire.append(run.now + MS)

        def lost(run):
            del run.wire[-5:]

        for name, change in {
            "пакет раньше готовности точки": early,
            "пакет мимо очереди": extra,
            "лишний пакет после последней эпохи": after,
            "часть пакетов не видна": lost,
            "не тот интерфейс": lambda run: run.wire.clear(),
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(change))
        self.assertTrue(self.judge(count=38), "39 эпох подряд, а нужно 40")
        self.assertEqual(self.judge(count=39), [], "ровно 40")
        self.assertTrue(self.judge(idle_epoch=False), "Capture при пустой очереди")

    def test_window_breaks_the_row(self):
        run = Run().protect().epochs(30).window().epochs(30)
        self.assertEqual(v.longest_generation(run.events()), 31)

    def test_leak_is_counted_once(self):
        run = Run().epochs(10)
        run.wire.append(run.wire[9] - 100 * MS)
        self.assertEqual(v.early(v.epochs(run.events()), sorted(run.wire)), (1, 4))


class Ac2(unittest.TestCase):
    def judge(self, leak=False, later=5, dropped=9, same=True, gone=True):
        run = Run().protect().epochs(5)
        begin = run.now
        run.now += 2_000 * MS
        if leak:
            run.wire.append(begin + 1_000 * MS)
        end = run.now if gone else begin
        run.epochs(later)
        return v.ac2(run.events(), sorted(run.wire), unit(), unit(dropped=dropped), (begin, end), same).bad

    def test_whole_and_broken(self):
        self.assertEqual(self.judge(), [])
        for name, kw in {
            "пакет без агента": {"leak": True},
            "после перезапуска тишина": {"later": 0},
            "переполнения не видно": {"dropped": 0},
            "соединение оборвано": {"same": False},
            "агента не убивали": {"gone": False},
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(**kw))


class Ac5(unittest.TestCase):
    def judge(self, generations=16, length=500 * MS, full=12, refused=0, tail=False):
        run = Run().protect()
        for n in range(1, generations + 1):
            run.epochs(40).window("FULL" if n == full else "GENERATION", length)
        if tail:
            run.open()
        return v.ac5(run.events(), unit(refused=refused)).bad

    def test_whole_and_broken(self):
        self.assertEqual(self.judge(), [])
        for name, kw in {
            "мало поколений": {"generations": 14},
            "без полной компактификации": {"full": 0},
            "Capture отклонён": {"refused": 1},
            "окна длинные": {"length": 1_500 * MS},
            "окно не закрылось": {"tail": True},
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(**kw))

    def test_windows_come_in_pairs(self):
        closed = Run().protect().put(window_closed={"kind": "FULL", "base_epoch": 1})
        for run in (Run().protect().open().open(), closed):
            with self.assertRaises(v.Broken):
                v.windows(run.events())

    def test_share_counts_the_open_window(self):
        run = Run().protect()
        run.now += 900 * MS
        run.open()
        run.now += 100 * MS
        run.put(alarm={"text": "x", "raised": True})
        self.assertAlmostEqual(v.protected_share(run.events(), v.windows(run.events())), 0.9)


class Chain(unittest.TestCase):
    def judge(self, count=5, **last):
        run = Run().protect()
        for n in range(5):
            run.epochs(6).failover(**(last if n == 4 else {}))
        return v.chain(run.events(), count).bad

    def test_whole_and_broken(self):
        self.assertEqual(self.judge(), [])
        swapped = [v.STEPS[0], v.STEPS[3], *v.STEPS[1:3], *v.STEPS[4:]]
        late = ["VERDICT", "FENCED", "DISKS", "CREATED", "RUNNING", "PORTS", "PROMOTED"]
        for name, kw in {
            "отказ без failover": {"count": 6},
            "не доведён до конца": {"steps": v.STEPS[:-1]},
            "старую машину не удалили": {"steps": [s for s in v.STEPS if s != "FENCED"]},
            "новая машина раньше удаления старой": {"steps": swapped},
            "машина запущена раньше, чем переведены порты": {"steps": late},
            "выпущенная эпоха потеряна": {"back": 1},
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(**kw))

    def test_term_must_grow_and_point_must_not_change(self):
        same = Run().protect().epochs(2)
        same.term = 0
        moved = Run().protect().epochs(2).failover()
        moved.log[-1]["failover"]["epoch"] += 1
        for run in (same.failover(), moved):
            self.assertTrue(v.chain(run.events(), 1).bad)

    def test_loss_in_a_window_is_shown_not_judged(self):
        run = Run().protect().epochs(6).open().failover(back=3)
        r = v.chain(run.events(), 1)
        self.assertEqual(r.bad, [])
        self.assertIn("term 2, в окне потеряно эпох: 3", r.lines)

    def test_next_failover_does_not_inherit_the_loss(self):
        run = Run().protect().epochs(6).open().failover(back=3).epochs(2).failover()
        self.assertEqual([f.lost for f in v.failovers(run.events())], [3, 0])


if __name__ == "__main__":
    unittest.main()

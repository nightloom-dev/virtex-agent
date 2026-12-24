"""Вердикты на целых и сломанных прогонах: каждая поломка обязана покраснеть. Данные придуманы, это не результаты."""

import contextlib
import io
import json
import pathlib
import tempfile
import unittest

import verdict as v

MS = 1000
START = 1_800_000_000_000_000


class Run:
    """Прогон на бумаге: журнал контроллера и пакеты снаружи."""

    def __init__(self, unit="mch_1"):
        self.unit, self.now, self.log, self.wire = unit, START, [], []
        self.term, self.last, self.base = 1, 0, 0

    def put(self, run="r1", **what):
        self.log.append({"at": len(self.log) + 1, "time_us": self.now, "run": run, "unit": self.unit, **what})
        return self

    def state(self, to, before="PROTECTED"):
        return self.put(state={"from": before, "to": to, "why": ""})

    def protect(self):
        """Базовая точка: сначала PROTECTED, потом выпуск её эпохи."""
        return self.state("ARMING", "UNSPECIFIED").state("PROTECTED", "ARMING").epoch(base=True)

    def epoch(self, packets=3, base=False, period=250 * MS):
        """Точка готова → сверка 1 мс → выпуск 2 мс → событие."""
        self.now += period
        self.wire += [self.now + 1 * MS + n * 100 for n in range(packets)]
        self.now += 3 * MS
        self.last += 1
        if base:
            self.base = self.last
        times = {"seal_us": 500, "capture_us": 9000, "ready_us": 90000, "confirm_us": 1 * MS, "release_us": 2 * MS}
        body = {"term": self.term, "epoch": self.last, "packets": packets, **times, "chain": 0, "base": base}
        return self.put(epoch=body)

    def epochs(self, count):
        for _ in range(count):
            self.epoch()
        return self

    def failed_point(self):
        return self.put(point_failed={"epoch": self.last + 1, "point": "pnt_1", "why": "не готова за срок"})

    def open(self, kind="GENERATION"):
        base = 0 if kind == "FULL" else self.base
        return self.put(window_opened={"kind": kind, "reason": "EPOCHS", "base_epoch": base})

    def close(self, kind="GENERATION"):
        return self.put(window_closed={"kind": kind, "base_epoch": self.last})

    def window(self, kind="GENERATION", length=500 * MS, packets=3):
        self.state("COMPACTING").open(kind).epoch(packets, base=True, period=length)
        return self.close(kind).state("PROTECTED", "COMPACTING")

    def failover(self, steps=v.STEPS, back=0):
        """Поднялись из точки, которая на back эпох старше последней выпущенной."""
        self.term, self.last = self.term + 1, self.last - back
        self.base = self.last
        for step in steps:
            self.step(step)
        return self

    def step(self, step, **kw):
        self.now += 100 * MS
        return self.put(failover={"step": step, "term": self.term, "epoch": self.last, "machine": "mch_2"}, **kw)

    def lines(self):
        return [json.dumps(e) for e in self.log]

    def events(self, **kw):
        return v.events(self.lines(), **kw)


def together(*runs):
    """Журнал одного запуска контроллера: машины по очереди."""
    out, shift = Run(), 0
    for run in runs:
        out.log += [{**e, "at": len(out.log) + e["at"], "time_us": e["time_us"] + shift} for e in run.log]
        shift += run.now - START
    return out


def unit(refused=0, dropped=0, failed=0):
    return {
        "unit": "mch_1",
        "counters": {"captures_refused": refused, "packets_dropped": dropped, "points_failed": failed},
    }


def tcpdump(captured, received=None, dropped=0):
    received = captured if received is None else received
    return f"{captured} packets captured\n{received} packets received by filter\n{dropped} packets dropped by kernel\n"


class Reading(unittest.TestCase):
    def test_incomplete_journal_gives_no_verdict(self):
        gap = Run().protect().epochs(3)
        del gap.log[2]
        missed = Run().protect().put(missed={"first": 7})
        two = Run().protect()
        two.log.append({**two.log[0], "run": "r2"})
        alarm = Run(unit="").put(alarm={"text": "пул кончается", "raised": True})
        for name, run in {
            "дыра": gap,
            "вытеснено": missed,
            "два запуска": two,
            "пусто": Run(),
            "без машин": alarm,
        }.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                run.events()
        with self.assertRaises(v.Broken):
            v.events([*Run().protect().lines(), "оборвано {"])
        self.assertEqual(len(two.events(runs=2)), 4)

    def test_journal_of_two_machines_needs_a_name(self):
        both = together(Run().protect().epochs(8), Run("mch_9").protect().epochs(2))
        both.log.append({**both.log[-1], "at": len(both.log) + 1, "unit": "", "epoch": None, "alarm": {"text": "x"}})
        with self.assertRaises(v.Broken):
            both.events()
        with self.assertRaises(v.Broken):
            both.events(unit="mch_5")
        self.assertEqual(len(v.epochs(both.events(unit="mch_9"))), 3)
        self.assertTrue(both.events(unit="mch_9")[-1]["alarm"], "тревога без машины видна всем")

    def test_status_is_of_the_same_run_and_machine(self):
        log = Run().protect().events()
        self.assertEqual(v.protection({"run": "r1", "units": [unit()]}, log), unit())
        other = {**unit(), "unit": "mch_9"}
        self.assertEqual(v.protection({"run": "r1", "units": [other, unit()]}, log, "mch_1"), unit())
        for name, answer in {
            "другой запуск": {"run": "r2", "units": [unit()]},
            "две машины": {"run": "r1", "units": [unit(), other]},
            "ни одной": {"run": "r1", "units": []},
        }.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                v.protection(answer, log)

    def test_tcpdump_output(self):
        tail = "IP 192.0.2.7.6379 > 192.0.2.1.40000: Flags [P.], length 5"
        line = f"1800000000.000123 virtax-x0a1b2c In  {tail}"
        broadcast = f"1800000000.000200 virtax-x0a1b2c B   {tail}"
        other = [f"1800000000.000123 virtax-net0 In  {tail}", f"1800000000.000124 virtax-x0a1b2c Out {tail}"]
        got = v.packets([line, *other, broadcast, ""], tcpdump(4))
        self.assertEqual(got, [1_800_000_000_000_123, 1_800_000_000_000_200])
        early = "tcpdump: " + tcpdump(0, received=5).replace("\n", ", ")
        self.assertEqual(len(v.packets([line], early + tcpdump(1, received=6))), 1, "чужие пакеты до фильтра вычтены")
        for name, lines, log in [
            ("после промежуточного итога напечатал не всё", [line], early + tcpdump(1, received=7)),
            ("потерял после промежуточного итога", [line], early + tcpdump(1, received=6, dropped=1)),
            ("потерял пакеты", [line], tcpdump(1, dropped=3)),
            ("напечатал не всё, что увидел", [line], tcpdump(1, received=38)),
            ("файл обрезан", [line], tcpdump(2)),
            ("прерван", [line], ""),
            ("не разобрать", ["1800000000.000123 virtax-x0a1b2c B   ARP, Request who-has 192.0.2.1"], tcpdump(1)),
        ]:
            with self.subTest(name), self.assertRaises(v.Broken):
                v.packets(lines, log)


class Ac1(unittest.TestCase):
    def judge(self, change=lambda run: None, count=45, in_idle=lambda run: None, idle=None, before=lambda run: None):
        run = Run().protect()
        before(run)
        run.epochs(count)
        begin = run.now
        in_idle(run)
        run.now += 10_000 * MS
        whole = (begin, run.now)
        run.epoch()
        change(run)
        return v.ac1(run.events(), sorted(run.wire), idle(whole) if idle else whole).bad

    def test_whole_run_is_green(self):
        self.assertEqual(self.judge(), [])
        rebase = self.judge(in_idle=lambda run: run.window(length=5_000 * MS, packets=0))
        self.assertEqual(rebase, [], "новая базовая точка в простое разрешена, и с пустой очередью")
        self.assertEqual(self.judge(before=Run.failed_point), [], "проваленная точка до череды ей не мешает")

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
            "снимок при пустой очереди под нагрузкой": lambda run: run.epoch(packets=0),
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(change))
        self.assertIn("не тот интерфейс", self.judge(lambda run: run.wire.clear())[0])
        self.assertTrue(self.judge(count=37), "39 эпох подряд, а нужно 40")
        self.assertEqual(self.judge(count=38), [], "ровно 40: базовая, 38 и одна после простоя")
        for name, in_idle in {
            "Capture в простое": lambda run: run.epoch(period=5_000 * MS),
            "Capture в простое, точка провалилась": Run.failed_point,
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(in_idle=in_idle))

    def test_idle_must_lie_inside_the_journal(self):
        for name, idle in {
            "пустой отрезок": lambda whole: (whole[0], whole[0]),
            "до журнала": lambda whole: (1, whole[1]),
            "после журнала": lambda whole: (whole[0], whole[1] + 60_000 * MS),
            "миллисекунды вместо микросекунд": lambda whole: (whole[0] // 1000, whole[1] // 1000),
        }.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                self.judge(idle=idle)
        silent = Run().state("PROTECTED", "ARMING")
        with self.assertRaises(v.Broken):
            v.covered(silent.events(), (START - 2, START - 1), "журнал без эпох")

    def test_what_breaks_the_row(self):
        for name, change, want in [
            ("окно", Run.window, 31),
            ("проваленная точка", Run.failed_point, 31),
            ("новый term", Run.failover, 31),
            ("пустая эпоха забрала номер", lambda run: setattr(run, "last", run.last + 1), 61),
        ]:
            run = Run().protect().epochs(30)
            change(run)
            with self.subTest(name):
                self.assertEqual(v.longest_generation(run.epochs(30).events()), want)

    def test_leak_is_counted_once(self):
        run = Run().epochs(10)
        run.wire.append(run.wire[9] - 100 * MS)
        self.assertEqual(v.early(v.epochs(run.events()), sorted(run.wire)), (1, 4))
        run.wire.append(run.wire[20] - 100 * MS)
        self.assertEqual(v.early(v.epochs(run.events()), sorted(run.wire)), (2, 4), "названа первая эпоха с утечкой")
        late = Run().epochs(3)
        late.wire.append(late.now + MS)
        self.assertEqual(v.early(v.epochs(late.events()), late.wire), (1, "после последней"))


class Ac2(unittest.TestCase):
    def judge(self, leak=False, later=5, dropped=1, same=True, gone=None):
        run = Run().protect().epochs(5)
        begin = run.now
        run.now += 2_000 * MS
        if leak:
            run.wire.append(begin + 1_000 * MS)
        end = run.now
        run.epoch(packets=3 if later else 0).epochs(later)
        whole = (begin, end)
        gone = gone(whole) if gone else whole
        return v.ac2(run.events(), sorted(run.wire), unit(), unit(dropped=dropped), gone, same).bad

    def test_whole_and_broken(self):
        self.assertEqual(self.judge(), [])
        for name, kw in {
            "пакет без агента": {"leak": True},
            "после перезапуска ничего не выпущено": {"later": 0},
            "переполнения не видно": {"dropped": 0},
            "соединение оборвано": {"same": False},
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(**kw))
        for name, gone in {
            "агента не убивали": lambda whole: (whole[0], whole[0]),
            "агент не вернулся": lambda whole: (whole[0], whole[1] + 60_000 * MS),
            "миллисекунды вместо микросекунд": lambda whole: (whole[0] // 1000, whole[1] // 1000),
        }.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                self.judge(gone=gone)


class Ac5(unittest.TestCase):
    def judge(self, generations=15, epochs=40, length=500 * MS, full=12, end=lambda run: None, middle=None, **counters):
        run = Run().protect()
        for n in range(1, generations + 1):
            run.epochs(epochs).window("FULL" if n == full else "GENERATION", length)
            if n == 8 and middle:
                middle(run)
        end(run)
        self.report = v.ac5(run.events(), unit(**counters))
        return self.report.bad

    def test_whole_and_broken(self):
        self.assertEqual(self.judge(), [])
        self.assertIn("из них с полной компактификацией: 1", self.report.lines)
        for name, kw in {
            "мало поколений": {"generations": 14},
            "без полной компактификации": {"full": 0},
            "Capture отклонён": {"refused": 1},
            "точки не становились готовыми, знает счётчик": {"failed": 12},
            "точка не стала готовой, видно в журнале": {"middle": Run.failed_point},
            "окна длинные": {"length": 15_000 * MS},
            "окно не закрылось": {"end": Run.open},
            "до предела слоёв не дошли": {"epochs": 2, "length": 10 * MS},
            "посреди серии failover": {"middle": Run.failover},
            "посреди серии новая постановка под защиту": {"middle": lambda run: run.state("ARMING")},
            "в конце защита пропала": {"end": lambda run: run.state("FAILED")},
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(**kw))

    def test_windows_come_in_pairs(self):
        for name, run in {
            "открыто дважды": Run().protect().open().open(),
            "закрыто без открытия": Run().protect().close(),
            "закрыто дважды": Run().protect().window().close(),
            "закрыт другой вид": Run().protect().open("FULL").epoch(base=True).close(),
            "без новой базовой точки": Run().protect().open().epoch().close(),
        }.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                v.windows(run.events())

    def test_failover_closes_the_window_too(self):
        run = Run().protect().open().failover(steps=v.STEPS[:-1])
        with self.assertRaises(v.Broken):
            v.windows(Run().protect().open().failover(steps=v.STEPS[:-1]).close().events())
        self.assertEqual(len(v.windows(run.step("PROMOTED").close().events())), 1)

    def test_share_counts_the_open_window(self):
        run = Run().state("PROTECTED", "ARMING")
        run.now += 900 * MS
        run.open()
        run.now += 100 * MS
        run.put(alarm={"text": "x", "raised": True})
        self.assertAlmostEqual(v.protected_share(run.events(), v.windows(run.events())), 0.9)

    def test_no_protection_no_share(self):
        for name, run in {
            "ни разу не PROTECTED": Run().epochs(3),
            "после PROTECTED пусто": Run().state("PROTECTED", "ARMING"),
        }.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                v.protected_share(run.events(), [])


class Chain(unittest.TestCase):
    def judge(self, count=5, end=lambda run: None, **last):
        run = Run().protect()
        for n in range(5):
            run.epochs(6).failover(**(last if n == 4 else {}))
        end(run)
        return v.chain(run.events(), count).bad

    def test_whole_and_broken(self):
        self.assertEqual(self.judge(), [])
        swapped = [v.STEPS[0], v.STEPS[3], *v.STEPS[1:3], *v.STEPS[4:]]
        late = ["VERDICT", "FENCED", "DISKS", "CREATED", "RUNNING", "PORTS", "PROMOTED"]
        twice = ["VERDICT", "FENCED", "DISKS", "CREATED", "CREATED", "PORTS", "RUNNING", "PROMOTED"]
        for name, kw in {
            "отказ без failover": {"count": 6},
            "не доведён до конца": {"steps": v.STEPS[:-1]},
            "старую машину не удалили": {"steps": [s for s in v.STEPS if s != "FENCED"]},
            "новая машина раньше удаления старой": {"steps": swapped},
            "машина запущена раньше, чем переведены порты": {"steps": late},
            "две машины вместо одной": {"steps": twice},
            "выпущенная эпоха потеряна": {"back": 1},
            "машина потеряна насовсем": {"end": lambda run: run.state("FAILED")},
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(**kw))

    def test_restarted_controller_may_repeat_a_step(self):
        run = Run().protect().epochs(2).failover(steps=v.STEPS[:4])
        for at, step in enumerate(v.STEPS[3:], 1):
            run.step(step, run="r2")
            run.log[-1]["at"] = at
        self.assertEqual(v.chain(run.events(runs=2), 1).bad, [])

    def test_old_generation_is_silent_after_the_verdict(self):
        def old_epoch(at, epoch):
            """Старый term выпускает эпоху сразу после шага at."""
            run = Run().protect().epochs(5)
            run.term, last = 2, run.last
            for step in v.STEPS:
                run.step(step)
                if step == at:
                    run.term, run.last = 1, epoch - 1
                    run.epoch()
                    run.term, run.last = 2, last
            return v.chain(run.epochs(2).events(), 1).bad

        self.assertEqual(old_epoch("VERDICT", 6), [], "выпуск самой E_last мог дойти чуть позже приговора")
        self.assertTrue(old_epoch("VERDICT", 7), "выпущена и потеряна эпоха новее точки")
        self.assertTrue(old_epoch("PROMOTED", 6), "две машины отвечают одновременно")
        self.assertTrue(old_epoch("PROMOTED", 7))

    def test_term_must_grow_and_point_must_not_change(self):
        same = Run().protect().epochs(2)
        same.term = 0
        moved = Run().protect().epochs(2).failover()
        moved.log[-1]["failover"]["epoch"] += 1
        for run in (same.failover(), moved):
            self.assertTrue(v.chain(run.events(), 1).bad)
        skipped = Run().protect().failover(steps=["VERDICT", "DISKS", "PROMOTED"])
        self.assertEqual(
            v.chain(skipped.events(), 1).bad, ["term 2: шаг DISKS вместо FENCED"], "названа первая причина"
        )

    def test_loss_in_a_window_is_shown_and_ends_at_the_base_point(self):
        run = Run().protect().epochs(3).window().epochs(6).open()
        self.assertEqual((run.base, run.last), (5, 11))
        r = v.chain(run.failover(back=6).events(), 1)
        self.assertEqual(r.bad, [])
        self.assertIn("term 2, в окне потеряно эпох: 6", r.lines)
        deeper = Run().protect().epochs(3).window().epochs(6).open().failover(back=7)
        self.assertTrue(v.chain(deeper.events(), 1).bad, "откат глубже обещанной базовой точки")

    def test_next_failover_does_not_inherit_the_loss(self):
        run = Run().protect().epochs(6).open().failover(back=3).close().epochs(2).failover()
        self.assertEqual([(f.lost, f.in_window) for f in v.failovers(run.events())], [(3, True), (0, False)])


class Files(unittest.TestCase):
    """Те же вердикты через командную строку: файлы, ключи, код выхода."""

    def call(self, *argv, **files):
        with tempfile.TemporaryDirectory() as home:
            for name, body in files.items():
                pathlib.Path(home, name).write_text(body, encoding="utf-8")
            argv = [str(pathlib.Path(home, a)) if a in files else a for a in argv]
            with contextlib.redirect_stdout(io.StringIO()) as out:
                return v.main(argv), out.getvalue()

    def test_code_and_text(self):
        run = Run().protect()
        for _ in range(5):
            run.epochs(6).failover()
        journal = "\n".join(run.lines())
        code, out = self.call("chain", "log", "--count", "5", log=journal)
        self.assertEqual((code, "failover: 5 из 5" in out), (0, True))
        code, out = self.call("chain", "log", "--count", "6", log=journal)
        self.assertEqual((code, "НАРУШЕНИЕ" in out), (1, True))
        code, out = self.call("chain", "log", "--count", "5", "--unit", "mch_9", log=journal)
        self.assertEqual((code, "вывода нет" in out), (1, True))
        again = "\n".join([journal, *Run().put(run="r2", alarm={"text": "x", "raised": True}).lines()])
        self.assertEqual(self.call("chain", "log", "--count", "5", log=again)[0], 1, "контроллер перезапускался")
        self.assertEqual(self.call("chain", "log", "--count", "5", "--runs", "2", log=again)[0], 0)

    def test_status_file(self):
        run = Run().protect()
        for n in range(1, 17):
            run.epochs(40).window("FULL" if n == 12 else "GENERATION")
        journal, answer = "\n".join(run.lines()), json.dumps({"run": "r1", "units": [unit()]})
        self.assertEqual(self.call("ac5", "log", "status", log=journal, status=answer)[0], 0)
        self.assertEqual(self.call("ac5", "log", "status", log=journal, status=answer.replace("r1", "r2"))[0], 1)

    def test_filter(self):
        want = "ip and src host 192.0.2.7 and not (dst host 192.0.2.99 and tcp dst port 7601)\n"
        self.assertEqual(self.call("filter", "192.0.2.7", "192.0.2.99"), (0, want))


if __name__ == "__main__":
    unittest.main()

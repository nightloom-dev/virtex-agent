"""Вердикты на целых и сломанных прогонах: каждая поломка обязана покраснеть. Данные придуманы, это не результаты."""

import contextlib
import io
import json
import pathlib
import socket
import struct
import tempfile
import unittest
import unittest.mock

import verdict as v
from tunnel import tunnel_filter  # deploy/run, путь к нему добавил verdict

MS = 1000
SECOND = 1000 * MS
START = 1_800_000_000_000_000
WINDOW_END = ["window_closed", "state", "epoch"]  # порядок контракта


class Run:
    """Прогон на бумаге: журнал контроллера и пакеты снаружи."""

    def __init__(self, unit="mch_1"):
        self.unit, self.now, self.log, self.wire = unit, START, [], []
        self.term, self.last, self.base = 1, 0, 0
        self.release = 2 * MS
        self.life = "r1"  # запуск контроллера

    def put(self, run=None, **what):
        head = {"at": len(self.log) + 1, "time_us": self.now, "run": run or self.life, "unit": self.unit}
        self.log.append({**head, **what})
        return self

    def state(self, to, before="PROTECTED"):
        return self.put(state={"from": before, "to": to, "why": ""})

    def protect(self):
        """Базовая точка подтверждена — PROTECTED, и только потом выпуск её эпохи."""
        done = lambda: self.state("PROTECTED", "ARMING")  # noqa: E731
        return self.state("ARMING", "UNSPECIFIED").epoch(base=True, confirmed=done)

    def epoch(self, packets=3, base=False, period=250 * MS, confirmed=None):
        """Точка готова → сверка 1 мс → выпуск, последний пакет за 1 мс до его конца → событие.

        confirmed — что записано между сверкой и выпуском.
        """
        self.now += period + 1 * MS
        self.last += 1
        if base:
            self.base = self.last
        if confirmed:
            confirmed()
        self.wire += [self.now + n * (self.release - MS) // max(packets - 1, 1) for n in range(packets)]
        self.now += self.release
        times = {"seal_us": 500, "capture_us": 9000, "ready_us": 90000, "confirm_us": 1 * MS}
        times["release_us"] = self.release
        body = {"term": self.term, "epoch": self.last, "packets": packets, **times, "chain": 0, "base": base}
        return self.put(epoch=body)

    def epochs(self, count):
        for _ in range(count):
            self.epoch()
        return self

    def failed_point(self):
        return self.put(point_failed={"epoch": self.last + 1, "point": "pnt_1", "why": "not ready in time"})

    def open(self, kind="GENERATION"):
        base = 0 if kind == "FULL" else self.base
        return self.put(window_opened={"kind": kind, "reason": "EPOCHS", "base_epoch": base})

    def close(self, kind="GENERATION", base=None):
        return self.put(window_closed={"kind": kind, "base_epoch": self.last if base is None else base})

    def window(self, kind="GENERATION", length=500 * MS, packets=3):
        """Порядок контракта: базовая точка подтверждена — окно закрыто, выпуск и EpochDone — после."""
        done = lambda: self.close(kind).state("PROTECTED", "COMPACTING")  # noqa: E731
        return self.state("COMPACTING").open(kind).epoch(packets, base=True, period=length, confirmed=done)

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

    def files(self, ahead=0):
        """Журнал и пакеты, как их пишут `lazarus events` и tcpdump воркера, и его stderr; ahead — его часы впереди."""
        tail = "IP 192.0.2.7.6379 > 192.0.2.1.40000: Flags [P.], length 5"
        times = [at + ahead for at in sorted(self.wire)]
        seen = [f"{at // 10**6}.{at % 10**6:06d} virtax-x0a1b2c In  {tail}" for at in times]
        return {"log": "\n".join(self.lines()), "packets": "\n".join(seen), "err": tcpdump(len(seen))}

    def events(self, **kw):
        return v.events(self.lines(), **kw)


def together(*runs):
    """Журнал одного запуска контроллера: машины по очереди."""
    out, shift = Run(), 0
    for run in runs:
        out.log += [{**e, "at": len(out.log) + e["at"], "time_us": e["time_us"] + shift} for e in run.log]
        shift += run.now - START
    return out


def quiet(change=lambda run: None, count=45, in_idle=lambda run: None, before=lambda run: None):
    """Прогон AC-1: нагрузка, 10 секунд простоя, ещё эпоха. И границы простоя."""
    run = Run().protect()
    before(run)
    run.epochs(count)
    begin = run.now
    in_idle(run)
    run.now += 10_000 * MS
    end = run.now
    run.epoch()
    change(run)
    return run, (begin, end)


def killed(leak=False, later=5):
    """Прогон AC-2: агента нет две секунды. И границы этого времени."""
    run = Run().protect().epochs(5)
    begin = run.now
    run.now += 2_000 * MS
    if leak:
        run.wire.append(begin + 1_000 * MS)
    end = run.now
    return run.epoch(packets=3 if later else 0).epochs(later), (begin, end)


def generations(count=15, epochs=40, length=500 * MS, full=12, middle=lambda run: None, end=lambda run: None):
    """Прогон AC-5: поколения подряд, полная компактификация — в окне номер full."""
    run = Run().protect()
    for n in range(1, count + 1):
        run.epochs(epochs).window("FULL" if n == full else "GENERATION", length)
        if n == 8:
            middle(run)
    end(run)
    return run


def unit(refused=0, dropped=0, failed=0):
    return {
        "unit": "mch_1",
        "counters": {"captures_refused": refused, "packets_dropped": dropped, "points_failed": failed},
    }


def status(**counters):
    """`lazarus status --json`: рядом с нашей машиной — чужая."""
    return json.dumps({"run": "r1", "units": [{**unit(), "unit": "mch_9"}, unit(**counters)]})


def tcpdump(captured, received=None, dropped=0):
    received = captured if received is None else received
    return f"{captured} packets captured\n{received} packets received by filter\n{dropped} packets dropped by kernel\n"


def ipv4(source, body, proto=6):
    addresses = socket.inet_aton(source) + socket.inet_aton("198.51.100.7")
    return struct.pack(">BBHHHBBH", 0x45, 0, 20 + len(body), 1, 0x4000, 64, proto, 0) + addresses + body


def tunnel(at, inner=None, kind=0x6558, options=b"", cut=None, source="192.0.2.7"):
    """Пакет туннеля virtax, как его печатает `tcpdump -tt -x -i any`: UDP 6082, в нём Geneve, в нём ответ машины."""
    if inner is None:
        inner = b"\2\0\0\0\0\1\2\0\0\0\0\2\x08\0" + ipv4(source, b"\x18\xeb+OK\r\n")
    geneve = struct.pack(">BBHI", len(options) // 4, 0, kind, 5 << 8) + options + inner
    data = ipv4("192.0.2.20", struct.pack(">HHHH", 51000, 6082, 8 + len(geneve), 0) + geneve, proto=17)[:cut]
    head = f"{at // 10**6}.{at % 10**6:06d} eth0  In  IP 192.0.2.20.51000 > 192.0.2.10.6082: UDP, length {len(geneve)}"
    rows = [data[n : n + 16] for n in range(0, len(data), 16)]
    return "\n".join([head, *(f"\t0x{16 * n:04x}:  {row.hex(' ', -2)}" for n, row in enumerate(rows))])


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
        with self.assertRaisesRegex(v.Broken, "не JSON"):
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


class Tunnel(unittest.TestCase):
    """Чьи пакеты пришли на ingress с воркера: туннель у всех машин воркера один."""

    def test_only_our_machine_counts(self):
        ethernet = b"\2\0\0\0\0\1\2\0\0\0\0\2"
        printed = [
            tunnel(START),
            tunnel(START + 1, options=b"\1\2\3\1abcd"),
            tunnel(START + 2, inner=ipv4("192.0.2.7", b"\0" * 8), kind=0x0800),
            tunnel(START + 3, source="192.0.2.8"),
            tunnel(START + 4, inner=ethernet + b"\x08\x06" + ipv4("192.0.2.7", b"")),  # не IPv4
        ]
        seen = v.tunnelled("\n".join(printed).splitlines(), tcpdump(5), "192.0.2.7")
        self.assertEqual(seen, [START, START + 1, START + 2])

    def test_record_from_real_virtax(self):
        """Кусок записи с virtax 0.1.18 (testdata/README.md): туннель устроен так же, как пакеты, собранные здесь руками."""
        record = pathlib.Path(__file__).parent / "testdata"
        lines, log = (record / "tunnel.txt").read_text().splitlines(), (record / "tunnel.log").read_text()
        ours = [1798155965_175293, 1798155972_222372, 1798155983_322526]
        for machine, seen in [("192.0.2.7", ours), ("192.0.2.8", [])]:
            self.assertEqual(v.tunnelled(lines, log, machine), seen)

    def test_what_was_not_seen_whole_is_no_verdict(self):
        lines = tunnel(START).splitlines()
        for name, given, log in [
            ("потерял пакеты", lines, tcpdump(1, dropped=1)),
            ("напечатал не всё", lines, tcpdump(1, received=2)),
            ("обрезан внутри Geneve", tunnel(START, cut=32).splitlines(), tcpdump(1)),
            ("обрезан внутри пакета машины", tunnel(START, cut=60).splitlines(), tcpdump(1)),
            ("без -x", lines[:1], tcpdump(1)),
            ("начало потеряно", lines[1:], tcpdump(1)),
            ("не разобрать", ["1800000000.000123 eth0  In  IP6 ::1 > ::2: ICMP6"], tcpdump(1)),
        ]:
            with self.subTest(name), self.assertRaises(v.Broken):
                v.tunnelled(given, log, "192.0.2.7")


class Ac1(unittest.TestCase):
    def judge(self, *change, idle=lambda whole: whole, **kw):
        run, whole = quiet(*change, **kw)
        self.report = v.ac1(run.events(), sorted(run.wire), idle(whole))
        return self.report.bad

    def test_whole_run_is_green(self):
        self.assertEqual(self.judge(), [])
        self.assertIn("пакетов раньше PointReady: 0", self.report.lines)
        rebase = self.judge(in_idle=lambda run: run.window(length=5_000 * MS, packets=0))
        self.assertEqual(rebase, [], "новая базовая точка в простое разрешена, и с пустой очередью")
        self.assertEqual(self.judge(before=Run.failed_point), [], "проваленная точка до череды ей не мешает")

        def between(run):
            run.wire[60] -= 500

        self.assertEqual(self.judge(between), [], "после PointReady, но до конца сверки — не утечка")
        slow = self.judge(before=lambda run: vars(run).update(release=100 * MS))
        self.assertEqual(slow, [], "полную очередь агент выпускает долго, часы тут ни при чём")

    def test_every_break_is_red(self):
        def early(run):
            run.wire[60] -= 1_100  # за 0,1 мс до готовности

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
        self.assertEqual(self.judge(early), ["утечка: не меньше 1 пакетов, впервые на эпохе 21"])
        self.assertIn("пакетов раньше PointReady: не меньше 1", self.report.lines)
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
            "до журнала": lambda whole: (1, whole[1]),
            "после журнала": lambda whole: (whole[0], whole[1] + 60_000 * MS),
            "миллисекунды вместо микросекунд": lambda whole: (whole[0] // 1000, whole[1] // 1000),
        }.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                self.judge(idle=idle)
        silent = Run().state("PROTECTED", "ARMING")
        with self.assertRaises(v.Broken):
            v.covered(silent.events(), (START - 2, START - 1), "журнал без эпох")

    def test_idle_is_longer_than_a_usual_gap(self):
        """Эпохи — раз в 253 мс: отрезок в пару эпох без снимков есть и под нагрузкой."""
        for length in (0, 2_400 * MS):
            short = self.judge(idle=lambda whole, length=length: (whole[0], whole[0] + length))
            self.assertEqual(short, ["простой короче 10 обычных промежутков между эпохами"])
        self.assertEqual(self.judge(idle=lambda whole: (whole[0], whole[0] + 2_600 * MS)), [])

    def test_late_epochs_mean_a_wrong_clock(self):
        """Редкой эпохе можно задержаться на воркере, всем — на ошибку часов; каждая десятая — это уже сами часы."""

        def slow(count, by=8 * MS):
            def change(run):
                for n in range(count):
                    run.wire[3 * n + 2] += by

            return change

        for few in (slow(4), slow(40, by=4 * MS)):
            self.assertEqual(self.judge(few), [])
        with self.assertRaises(v.Broken):
            self.judge(slow(5))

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
    def judge(self, dropped=1, same=True, gone=lambda whole: whole, **kw):
        run, whole = killed(**kw)
        return v.ac2(run.events(), sorted(run.wire), unit(), unit(dropped=dropped), gone(whole), same).bad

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
            "агент не вернулся": lambda whole: (whole[0], whole[1] + 60_000 * MS),
            "миллисекунды вместо микросекунд": lambda whole: (whole[0] // 1000, whole[1] // 1000),
        }.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                self.judge(gone=gone)
        for length in (0, 490 * MS):
            short = self.judge(gone=lambda whole, length=length: (whole[0], whole[0] + length))
            self.assertEqual(short, ["агент ответил сразу: его не убивали"])
        self.assertEqual(self.judge(gone=lambda whole: (whole[0], whole[0] + 510 * MS)), [])


class Ac5(unittest.TestCase):
    def judge(self, refused=0, failed=0, **kw):
        self.report = v.ac5(generations(**kw).events(), unit(refused=refused, failed=failed))
        return self.report.bad

    def test_whole_and_broken(self):
        self.assertEqual(self.judge(), [])
        self.assertIn("из них с полной компактификацией: 1", self.report.lines)
        self.assertEqual(self.judge(length=1_100 * MS), [], "под защитой 90,2% времени")
        for name, kw in {
            "мало поколений": {"count": 14},
            "без полной компактификации": {"full": 0},
            "Capture отклонён": {"refused": 1},
            "точки не становились готовыми, знает счётчик": {"failed": 12},
            "точка не стала готовой, видно в журнале": {"middle": Run.failed_point},
            "окна длинные: под защитой 89,4% времени": {"length": 1_200 * MS},
            "до предела слоёв не дошли": {"epochs": 2, "length": 10 * MS},
            "посреди серии failover": {"middle": Run.failover},
            "посреди серии новая постановка под защиту": {"middle": lambda run: run.state("ARMING")},
            "в конце защита пропала": {"end": lambda run: run.state("FAILED")},
            "в конце защиту сняли": {"end": lambda run: run.state("UNSPECIFIED")},
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(**kw))
        with self.assertRaises(v.Broken):
            self.judge(end=Run.open)

    def test_windows_come_in_pairs(self):
        ordinary = Run().protect().open()
        ordinary.epoch(confirmed=ordinary.close)
        for name, run in {
            "закрыто точкой, которая базовой не стала": ordinary,
            "открыто дважды": Run().protect().open().open().epoch(base=True).close(),
            "закрыто без открытия": Run().protect().close(),
            "закрыто дважды": Run().protect().window().close(),
            "закрыт другой вид": Run().protect().open("FULL").epoch(base=True).close(),
            "последнее не закрыто": Run().protect().window().open(),
            "без новой базовой точки": Run().protect().open().close(base=2),
            "закрыто старой базовой точкой": Run().protect().epochs(3).open().epoch(base=True).close(base=1),
            "закрыто раньше, чем новая базовая точка готова": Run().protect().open().close(base=2).epoch(base=True),
            "в окне выпущена обычная эпоха": Run().protect().open().epoch().epoch(base=True).close(),
            "без новой базовой точки, а защиту сняли потом": Run()
            .protect()
            .open()
            .close(base=2)
            .state("PROTECTED", "COMPACTING")
            .state("UNSPECIFIED"),
        }.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                v.windows(run.events())

    def test_new_base_point_closes_the_window(self):
        """Выпуск базовой эпохи виден после конца окна, как в контракте, до него или не виден вовсе."""
        late = Run().protect().epochs(3).window()
        self.assertEqual([next(iter(e.keys() - {"at", "time_us", "run", "unit"})) for e in late.log[-3:]], WINDOW_END)
        soon = Run().protect().epochs(3).open().epoch(base=True).close()
        for run in (late, soon):
            self.assertEqual(len(v.windows(run.events())), 1)
        never = Run().protect().epochs(3).open()
        never.last += 1
        never.close()
        with self.assertRaises(v.Broken):
            v.windows(never.events())
        # Отказ между подтверждением и выпуском: машину подняли из этой самой точки.
        self.assertEqual(v.chain(never.failover().events(), 1).bad, [])

    def test_failover_closes_the_window_too(self):
        run = Run().protect().open().failover(steps=v.STEPS[:-1])
        with self.assertRaises(v.Broken):
            v.windows(Run().protect().open().failover(steps=v.STEPS[:-1]).close().events())
        self.assertEqual(len(v.windows(run.step("PROMOTED").close().events())), 1)
        before = Run().protect().epochs(2).failover().open().close()
        with self.assertRaises(v.Broken):
            v.windows(before.events())

    def test_end_of_protection_closes_the_window_too(self):
        run = Run().protect().epochs(3).open().close(base=0).put(alarm={"text": "", "raised": False})
        with self.assertRaises(v.Broken):
            v.windows(run.events())
        self.assertEqual(len(v.windows(run.state("UNSPECIFIED", "COMPACTING").events())), 1)

    def test_window_that_becomes_full_ends_and_a_full_one_begins(self):
        """Гарантия не вернулась: оба окна без неё, и потерянную машину журнал называет по второму."""
        run = Run().protect().epochs(3).open()
        base = run.base
        run.close(base=base).open("FULL").epoch(base=True).close("FULL")
        self.assertEqual([w.kind for w in v.windows(run.events())], ["GENERATION", "FULL"])
        for name, broken in {
            "полное открыто не сразу": Run().protect().open().close(base=1).state("PROTECTED").open("FULL"),
            "открыто снова поколения": Run().protect().open().close(base=1).open(),
            "закрыто не прежней базовой точкой": Run().protect().epochs(3).open().close(base=2).open("FULL"),
            "полное, ставшее полным": Run().protect().open("FULL").close("FULL", base=0).open("FULL"),
        }.items():
            broken.epoch(base=True).close(broken.log[-2]["window_opened"]["kind"])
            with self.subTest(name), self.assertRaises(v.Broken):
                v.windows(broken.events())

    def test_share_is_the_time_outside_windows(self):
        run = Run().state("PROTECTED", "ARMING")
        run.now += 900 * MS
        run.window(length=99 * MS)
        self.assertAlmostEqual(v.protected_share(run.events(), v.windows(run.events())), 902 / 1002)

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
            "защиту сняли": {"end": lambda run: run.state("UNSPECIFIED")},
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(**kw))
        with self.assertRaises(v.Broken):
            v.chain(Run().protect().epochs(3).events(), 0)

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
        r = v.chain(run.failover(back=6).close().events(), 1)
        self.assertEqual(r.bad, [])
        self.assertIn("term 2, в окне потеряно эпох: 6", r.lines)
        deeper = Run().protect().epochs(3).window().epochs(6).open().failover(back=7).close()
        self.assertTrue(v.chain(deeper.events(), 1).bad, "откат глубже обещанной базовой точки")

    def test_failover_in_a_window_is_always_named(self):
        """И без потерь: отказы в окнах считаем отдельно (ADR-0005)."""
        r = v.chain(Run().protect().open().failover().close().epochs(2).failover().events(), 2)
        self.assertEqual((r.bad, "из них в окне: 1" in r.lines), ([], True))

    def test_only_a_closed_window_excuses_the_loss(self):
        """Потеря четырёх выпущенных эпох вторым отказом не прощается, как бы ни было записано окно до него."""

        def second(run):
            run.epoch(base=True).state("PROTECTED", "ARMING").epochs(10).failover(back=4)
            return v.chain(run.events(), len(v.failovers(run.events()))).bad

        self.assertTrue(second(Run().protect().epochs(6).open().failover(back=3).close()))
        for name, run in {
            "окно не закрыто после failover": Run().protect().epochs(6).open().failover(back=3),
            "обычное окно не закрыто": Run().protect().epochs(6).open(),
            "открыто дважды": Run().protect().epochs(6).open().open(),
        }.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                second(run)

    def test_window_lasts_until_it_is_closed(self):
        def seen(run):
            return [(f.lost, f.in_window) for f in v.failovers(run.events())]

        run = Run().protect().epochs(6).open().failover(back=3).close().epochs(2).failover()
        self.assertEqual(seen(run), [(3, True), (0, False)])
        run = Run().protect().epochs(6).open().failover(back=3).failover().close()
        self.assertEqual(seen(run), [(3, True), (0, True)], "PROMOTED окна не закрывает, его закрывает WindowClosed")


def lives(count=5, at=None, **spoiled):
    """Строки identity: до первого отказа и после каждого, воркеры чередуются. Строка at испорчена."""
    rows = [
        {
            "machine": f"mch_{n}",
            "worker": f"worker-{n % 2 + 1}",
            "address": "192.0.2.7",
            "boot_id": "b1",
            "uptime": 40.5 + 90 * n,
            "pid": "7",
            "started": "1325",
        }
        for n in range(count + 1)
    ]
    if at is not None:
        rows[at] |= spoiled
    return rows


def cut_off():
    """Прогон AC-9: воркера нет в сети две минуты, failover — в это время. И границы этого времени."""
    run = Run().protect().epochs(5)
    begin = run.now + 100 * MS
    run.failover().epochs(5)
    run.now = begin + 120_000 * MS
    return run.epochs(5), (begin, begin + 120_000 * MS)


class Ac9(unittest.TestCase):
    def judge(self, *more, away=lambda begin, end: (begin, end), run=None):
        """more — секунды от обрыва, когда на ingress видели старую машину; до обрыва видели всё, что она выпустила."""
        whole, (begin, end) = cut_off()
        seen = [at for at in whole.wire if at < begin] if run is None else run
        return v.ac9(whole.events(), seen + [begin + int(s * 1e6) for s in more], away(begin, end))

    def test_whole_and_broken(self):
        r = self.judge()
        self.assertEqual((r.bad, "после обрыва: 0" in r.lines), ([], True))
        for name, at in {"сразу после обрыва": 0.001, "посреди failover": 0.5, "когда воркер вернулся": 121}.items():
            with self.subTest(name):
                self.assertTrue(self.judge(at).bad)

    def test_silence_that_proves_nothing(self):
        for name, kw in {
            "и до обрыва пусто": {"run": []},
            "вернулся раньше, чем кончился failover": {"away": lambda begin, end: (begin, begin + 200 * MS)},
            "отрезан после failover": {"away": lambda begin, end: (end - 1000 * MS, end)},
        }.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                self.judge(**kw)
        with self.assertRaises(v.Broken):
            v.ac9(Run().protect().epochs(5).events(), [START], (START, START + 1))


def no_pool(leak=None, ready=None, after=5, tail=0):
    """Прогон AC-11 без пула: 20 секунд ни точек, ни вывода. tail — на сколько выпуск перед ними затянулся, ready —
    сколько пакетов у эпохи, чья точка стала готова и без пула."""
    run = Run().protect().epochs(5)
    begin, end = run.now - tail, run.now + 20_000 * MS
    if ready is not None:
        run.epoch(packets=ready)
    if leak is not None:
        run.wire.append(begin + leak)
    run.now = end
    return run.epochs(after), (begin, end)


class Ac11(unittest.TestCase):
    def judge(self, **kw):
        run, shut = no_pool(**kw)
        return " ".join(v.no_pool(run.events(), sorted(run.wire), shut).bad)

    def test_no_pool(self):
        self.assertEqual(self.judge(), "")
        self.assertEqual(self.judge(tail=2 * MS + 1), "", "начатый до закрытия выпуск вправе кончиться")
        self.assertIn("без пула наружу вышло пакетов: 1", self.judge(leak=5_000 * MS))
        self.assertIn("утечка: не меньше 1", self.judge(leak=-100 * MS), "и до закрытия пула вывод не течёт")
        self.assertIn("без пула стали готовы точки эпох [7]", self.judge(ready=0))
        with self.assertRaises(v.Broken):
            self.judge(after=0)

    def test_pool_that_was_shut_before_the_first_epoch_proves_nothing(self):
        run, (_, end) = no_pool()
        with self.assertRaises(v.Broken):
            v.no_pool(run.events(), sorted(run.wire), (START, end))

    def test_point_that_was_ready_before_the_pool_came_back_is_not_a_recovery(self):
        run, (begin, end) = no_pool(after=1)
        with self.assertRaises(v.Broken):
            v.no_pool(run.events(), sorted(run.wire), (begin, end + 252 * MS))

    def test_protection_goes_on(self):
        def left(run):
            r = v.Report()
            v.unmoved(run.events(), r)
            return r.bad

        self.assertEqual(left(Run().protect().epochs(3).state("SUSPECT").state("PROTECTED").window().epochs(2)), [])
        for name, run in {
            "машину сочли погибшей": Run().protect().state("FENCING"),
            "защита началась заново": Run().protect().state("ARMING"),
            "защиту сняли": Run().protect().state("UNSPECIFIED"),
            "был failover": Run().protect().epochs(2).step("VERDICT"),
        }.items():
            with self.subTest(name):
                self.assertTrue(left(run))
        with self.assertRaises(v.Broken):
            left(Run().state("ARMING", "UNSPECIFIED"))

    def test_controller_died_in_the_middle(self):
        def left(steps):
            """Столько шагов успел первый запуск, а второй начал с последнего из них."""
            run = Run().protect().epochs(3).failover(steps=v.STEPS[:steps])
            first, run.log, run.life = run.log, [], "r2"
            for step in v.STEPS[max(steps - 1, 0) :] if steps < len(v.STEPS) else []:
                run.step(step)
            run.log = first + run.log
            log, r = run.events(runs=2), v.Report()
            v.midway(log, r)
            return v.chain(log, 1).bad, r.bad

        for steps in (1, 3, 6):
            self.assertEqual(left(steps), ([], []), steps)
        whole, late = left(len(v.STEPS))
        self.assertEqual((whole, bool(late)), ([], True), "контроллер упал уже после failover")


class Same(unittest.TestCase):
    def judge(self, rows, count=5, moved=True):
        r = v.Report()
        v.same(rows, count, moved, r)
        return r.bad

    def test_whole_and_broken(self):
        self.assertEqual(self.judge(lives()), [])
        for name, broken in {
            "машина загрузилась заново": {"boot_id": "b2"},
            "Redis перезапустился": {"started": "9000"},
            "другой процесс": {"pid": "8"},
            "другой адрес": {"address": "192.0.2.8"},
            "uptime отступил": {"uptime": 40.5},
            "машину не заменили": {"machine": "mch_2"},
            "воркер прежний": {"worker": "worker-1"},
        }.items():
            with self.subTest(name):
                self.assertTrue(self.judge(lives(at=3, **broken)))

    def test_same_worker_is_fine_when_only_the_machine_died(self):
        rows = [{**row, "worker": "worker-0"} for row in lives(count=1)]
        self.assertEqual(self.judge(rows, count=1, moved=False), [])

    def test_no_data_is_no_verdict(self):
        nobody = [{**row, "pid": ""} for row in lives()]
        for name, rows in {"пусто": [], "мало": lives(4), "лишняя": lives(6), "Redis не найден": nobody}.items():
            with self.subTest(name), self.assertRaises(v.Broken):
                self.judge(rows)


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
        for rows, extra, want in [
            (lives(), ["--moved"], 0),
            (lives(at=2, worker="worker-2"), ["--moved"], 1),
            (lives(at=2, worker="worker-2"), [], 0),
            (lives(at=5, boot_id="b2"), [], 1),
            ([], [], 1),
        ]:
            with self.subTest(rows=len(rows), extra=extra):
                same = "\n".join(json.dumps(row) for row in rows)
                argv = ["chain", "log", "--count", "5", "--same", "same", *extra]
                code, out = self.call(*argv, log=journal, same=same)
                self.assertEqual(code, want, out)

    def test_ac5(self):
        journal, answer = "\n".join(generations().lines()), status()
        self.assertEqual(self.call("ac5", "log", "status", "--unit", "mch_1", log=journal, status=answer)[0], 0)
        self.assertEqual(self.call("ac5", "log", "status", log=journal, status=answer)[0], 1, "машин в состоянии две")
        again = "\n".join([journal, *Run().put(run="r2", alarm={"text": "x", "raised": True}).lines()])
        code, out = self.call("ac5", "log", "status", "--unit", "mch_1", log=again, status=answer)
        self.assertEqual((code, "контроллер перезапускался" in out), (1, True))
        code, out = self.call("ac5", "log", "status", log=journal, status=answer.replace("r1", "r2"))
        self.assertEqual((code, "разных запусков" in out), (1, True))

    def test_ac1(self):
        run, idle = quiet()
        for why, begin, want in [("пакетов снаружи: 141", idle[0], 0), ("в простое сняты", idle[0] - 9_000 * MS, 1)]:
            code, out = self.call("ac1", "log", "packets", "err", "--idle", f"{begin},{idle[1]}", **run.files())
            self.assertEqual((code, why in out), (want, True), out)

    def test_ac2(self):
        run, (begin, end) = killed()
        files = {**run.files(), "before": status(), "after": status(dropped=1)}
        unit, same = ["--unit", "mch_1"], ["--same-connection"]
        first = ["ac2", "log", "packets", "err"]
        for why, want, argv in [
            ("потеряно переполненной очередью: 1", 0, ["before", "after", "--gone", f"{begin},{end}", *unit, *same]),
            ("соединение клиента не пережило", 1, ["before", "after", "--gone", f"{begin},{end}", *unit]),
            ("переполнения в Status.dropped", 1, ["after", "before", "--gone", f"{begin},{end}", *unit, *same]),
            ("его не убивали", 1, ["before", "after", "--gone", f"{begin},{begin + 30 * MS}", *unit, *same]),
        ]:
            with self.subTest(why):
                code, out = self.call(*first, *argv, **files)
                self.assertEqual((code, why in out), (want, True), out)

    def test_worker_clock(self):
        """Часы воркера отстают — выпущенное кажется утечкой, спешат — утечка прячется. Без поправки красны оба."""
        run, (begin, end) = quiet()
        ac1 = ["ac1", "log", "packets", "err", "--idle", f"{begin},{end}"]
        gone, (begin, end) = killed()
        ac2 = ["ac2", "log", "packets", "err", "before", "after", "--gone", f"{begin},{end}", "--unit", "mch_1"]
        both = {"before": status(), "after": status(dropped=1)}
        for clock, why in [(-20 * MS, "утечка"), (20 * MS, "часы воркера впереди")]:
            for argv, given in [
                (ac1, run.files(ahead=clock)),
                ([*ac2, "--same-connection"], {**gone.files(ahead=clock), **both}),
            ]:
                for ahead, want in [((), 1), (("--ahead", f"{clock}"), 0), (("--ahead", f"{-clock}"), 1)]:
                    with self.subTest(what=argv[0], clock=clock, ahead=ahead):
                        code, out = self.call(*argv, *ahead, **given)
                        self.assertEqual((code, why in out), (want, bool(want)), out)

    def test_ac9(self):
        run, (begin, end) = cut_off()
        seen = "\n".join(map(tunnel, (at for at in run.wire if at < begin)))
        count = seen.count("UDP")
        argv = ["ac9", "log", "packets", "err", "--away", f"{begin},{end}", "--machine"]
        given = {"log": "\n".join(run.lines()), "packets": seen, "err": tcpdump(count)}
        for machine, more, want, why in [
            ("192.0.2.7", [], 0, "после обрыва: 0"),
            ("192.0.2.7", [tunnel(begin + SECOND)], 1, "старая машина отвечала: пакетов 1, первый через 1.000 с"),
            ("192.0.2.7", [tunnel(begin + SECOND, source="192.0.2.8")], 0, "после обрыва: 0"),
            ("192.0.2.8", [], 1, "вывода нет"),
        ]:
            with self.subTest(why, machine=machine, more=len(more)):
                files = {**given, "packets": "\n".join([seen, *more]), "err": tcpdump(count + len(more))}
                code, out = self.call(*argv, machine, **files)
                self.assertEqual((code, why in out), (want, True), out)

    def test_ac11(self):
        run, (begin, end) = no_pool()
        pool = ["pool", "log", "packets", "err", "--shut", f"{begin},{end}"]
        self.assertEqual(self.call(*pool, **run.files()), (0, unittest.mock.ANY))
        self.assertEqual(self.call(*pool, "--ahead", f"{30 * MS}", **run.files(ahead=30 * MS))[0], 0)
        run.state("FENCING")
        self.assertEqual(self.call(*pool, **run.files())[0], 1, "без пула защита не прерывается")
        self.assertEqual(self.call("stay", "log", log="\n".join(run.lines()))[0], 1)
        whole = Run().protect().epochs(4)
        code, out = self.call("stay", "log", log="\n".join(whole.lines()))
        self.assertEqual((code, "эпох подтверждено: 5" in out), (0, True), out)
        one = "\n".join(Run().protect().epochs(2).failover().lines())
        self.assertEqual(self.call("chain", "log", "--count", "1", log=one)[0], 0)
        code, out = self.call("chain", "log", "--count", "1", "--midway", log=one)
        self.assertEqual((code, "рестарт мимо" in out), (1, True), out)

    def test_filter(self):
        """Кроме Door кластера мимо очереди идёт адрес по умолчанию: его агент зовёт, пока не получил конфиг."""
        for door, doors in [
            ("192.0.2.99", "dst host 10.64.255.201 or dst host 192.0.2.99"),
            ("10.64.255.201", "dst host 10.64.255.201"),
        ]:
            want = f"ip and src host 192.0.2.7 and not (({doors}) and tcp dst port 7601)\n"
            self.assertEqual(self.call("filter", "192.0.2.7", door), (0, want))

    def test_tunnel_filter(self):
        """AC-9 и эксперимент 5: на ingress ловится всё с этого воркера и ничего, кроме туннеля."""
        self.assertEqual(tunnel_filter("192.0.2.20"), "udp port 6082 and src host 192.0.2.20")


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""Вердикты сценариев приёмки: чистые функции от файлов прогона.

Вход — то, что собрал скрипт сценария: журнал контроллера (`lazarus events`, строка JSON на событие), состояние
(`lazarus status --json`) и пакеты машины снаружи (`tcpdump -n -tt`, его stderr — отдельным файлом). Выход — числа из
ACCEPTANCE.md, код 0 только при выполненном «Тогда». Нет данных — это провал, а не «нарушений нет».
Проверка самих вердиктов на целых и сломанных прогонах — e2e/test_verdict.py.
"""

import argparse
import json
import re
import sys
from dataclasses import dataclass

STEPS = ["VERDICT", "FENCED", "DISKS", "CREATED", "PORTS", "RUNNING", "PROMOTED"]  # порядок — ADR-0017


class Broken(Exception):
    """По таким данным вывод сделать нельзя."""


# --- чтение -----------------------------------------------------------------------------------------------------------


def events(lines, runs=1):
    """События по порядку. Дыра в номерах, Missed и лишний запуск контроллера — отказ: журнал неполон."""
    out, last, seen = [], 0, []
    for n, line in enumerate(lines, 1):
        if not line.strip():
            continue
        try:
            e = json.loads(line)
        except ValueError:
            raise Broken(f"строка {n} журнала — не JSON") from None
        if e["run"] not in seen:
            seen.append(e["run"])
            last = 0
        if e["at"] != last + 1:
            raise Broken(f"в журнале нет событий между {last} и {e['at']}")
        last = e["at"]
        if e.get("missed"):
            raise Broken(f"контроллер уже вытеснил события до {e['missed']['first']}")
        out.append(e)
    if not out:
        raise Broken("журнал пуст")
    if len(seen) > runs:
        raise Broken(f"контроллер перезапускался: запусков в журнале {len(seen)}")
    return out


def packets(lines, log):
    """Времена пакетов, которые машина отдала воркеру, в микросекундах.

    Вход — `tcpdump -n -tt -i any "src host <машина>"` на воркере. virtax 0.1.18 показывает такой пакет дважды: на
    tap-интерфейсе машины (`virtax-x…`, In) и дальше на общем; считаем только первый. log — stderr tcpdump: потерянный
    им пакет мог быть утечкой.
    """
    dropped = re.search(r"(\d+) packets? dropped by kernel", log)
    if not dropped:
        raise Broken("tcpdump не напечатал итог: он был прерван или не запустился")
    if int(dropped[1]):
        raise Broken(f"tcpdump потерял {dropped[1]} пакетов")
    out = []
    for n, line in enumerate(lines, 1):
        if not line.strip():
            continue
        packet = re.match(r"(\d+)\.(\d{6}) (\S+)\s+(In|Out|B|M|P)\s+IP ", line)
        if not packet:
            raise Broken(f"строка {n} tcpdump не разобрана: {line.strip()[:80]}")
        if packet[3].startswith("virtax-x") and packet[4] == "In":
            out.append(int(packet[1]) * 1_000_000 + int(packet[2]))
    return sorted(out)


# --- расчёт -----------------------------------------------------------------------------------------------------------


@dataclass
class Epoch:
    term: int
    epoch: int
    packets: int
    ready_at: int  # точка готова, контроллер это увидел
    done_at: int
    base: bool


@dataclass
class Window:
    kind: str
    opened: int
    base_epoch: int
    closed: int | None = None


def epochs(log):
    return [
        Epoch(
            d["term"],
            d["epoch"],
            d["packets"],
            e["time_us"] - d["release_us"] - d["confirm_us"],
            e["time_us"],
            d["base"],
        )
        for e in log
        if (d := e.get("epoch"))
    ]


def windows(log):
    out = []
    for e in log:
        if o := e.get("window_opened"):
            if out and out[-1].closed is None:
                raise Broken(f"окно открыто дважды, событие {e['at']}")
            out.append(Window(o["kind"], e["time_us"], o["base_epoch"]))
        elif e.get("window_closed"):
            if not out or out[-1].closed is not None:
                raise Broken(f"закрыто окно, которого не открывали, событие {e['at']}")
            out[-1].closed = e["time_us"]
    return out


def early(done, wire):
    """Сколько пакетов вышло раньше, чем их эпоха подтверждена, и на какой эпохе это видно впервые.

    Агент выпускает пакеты по порядку, поэтому к готовности точки эпохи E снаружи не может быть больше пакетов, чем
    в эпохах до E; после последней эпохи — не больше, чем во всех.
    """
    allowed, seen, worst, first = 0, 0, 0, None
    for e in done:
        while seen < len(wire) and wire[seen] < e.ready_at:
            seen += 1
        if seen - allowed > worst:
            worst, first = seen - allowed, first or e.epoch
        allowed += e.packets
    if len(wire) - allowed > worst:
        worst, first = len(wire) - allowed, first or "после последней"
    return worst, first


def longest_generation(log):
    """Самая длинная череда эпох без пропусков и окон."""
    best, row, last = 0, 0, None
    for e in log:
        if e.get("window_opened"):
            row, last = 0, None
        elif d := e.get("epoch"):
            row = row + 1 if last == (d["term"], d["epoch"] - 1) else 1
            last = (d["term"], d["epoch"])
            best = max(best, row)
    return best


def protected_share(log, wins):
    """Доля времени под защитой между первым PROTECTED и концом журнала."""
    begin = next((e["time_us"] for e in log if (e.get("state") or {}).get("to") == "PROTECTED"), None)
    if begin is None:
        raise Broken("машина ни разу не была под защитой")
    end = log[-1]["time_us"]
    if end <= begin:
        raise Broken("после выхода под защиту событий нет")
    opened = sum((w.closed or end) - w.opened for w in wins)
    return 1 - opened / (end - begin)


@dataclass
class Failover:
    term: int
    epoch: int
    at: dict  # шаг → время
    lost: int  # выпущенных эпох новее E_last
    in_window: bool
    why: str | None  # что не так в самой цепочке


def failovers(log):
    """Каждый failover: шаги по порядку, без пропусков, и всё выпущенное есть в точке, из которой подняли машину."""
    out, by_term, top, released, window = [], {}, 0, [], False
    for e in log:
        if e.get("window_opened"):
            window = True
        elif e.get("window_closed"):
            window = False
        elif d := e.get("epoch"):
            released.append(d["epoch"])
            top = max(top, d["term"])
        elif s := e.get("failover"):
            f = by_term.get(s["term"])
            if f is None:
                f = Failover(s["term"], s["epoch"], {}, 0, window, None)
                f.lost = sum(1 for r in released if r > s["epoch"])
                if s["term"] <= top:
                    f.why = f"term {s['term']} не вырос: был {top}"
                by_term[s["term"]] = f
                out.append(f)
                top = max(top, s["term"])
            want = STEPS[len(f.at)] if len(f.at) < len(STEPS) else "конец"
            if s["step"] != want and s["step"] not in f.at:
                f.why = f.why or f"шаг {s['step']} вместо {want}"
            if s["epoch"] != f.epoch:
                f.why = f.why or f"E_last сменилась: {f.epoch} → {s['epoch']}"
            f.at.setdefault(s["step"], e["time_us"])
            if s["step"] == "PROMOTED":
                released = [r for r in released if r <= f.epoch]
                window = False
    for f in out:
        missing = [s for s in STEPS if s not in f.at]
        if missing:
            f.why = f.why or f"нет шагов: {', '.join(missing)}"
    return out


# --- сценарии ---------------------------------------------------------------------------------------------------------


class Report:
    """Строки «имя: число» и причины провала."""

    def __init__(self):
        self.lines, self.bad = [], []

    def say(self, name, value):
        self.lines.append(f"{name}: {value}")

    def need(self, ok, why):
        if not ok:
            self.bad.append(why)


def held(log, wire, report):
    """Общее для AC-1 и AC-2: снаружи ровно то, что выпущено, и не раньше готовности точки."""
    done = epochs(log)
    released = sum(e.packets for e in done)
    leaked, first = early(done, wire)
    report.say("эпох подтверждено", len(done))
    report.say("пакетов выпущено", released)
    report.say("пакетов снаружи", len(wire))
    report.say("пакетов раньше PointReady", leaked)
    report.need(wire, "снаружи не видно ни одного пакета: не тот интерфейс или фильтр")
    report.need(not leaked, f"утечка: {leaked} пакетов, впервые на эпохе {first}")
    # Недосчитались пакетов — значит, смотрели не туда, и ноль утечек ничего не доказывает.
    report.need(len(wire) >= released, f"снаружи меньше, чем выпущено: {len(wire)} из {released}")
    return done


def ac1(log, wire, idle):
    r = Report()
    done = held(log, wire, r)
    row = longest_generation(log)
    r.say("эпох подряд без окна", row)
    r.need(row >= 40, f"подряд только {row} эпох, нужно 40")
    begin, end = idle
    extra = [e.epoch for e in done if begin <= e.ready_at <= end and not e.base]
    r.say("простой, с", round((end - begin) / 1e6, 1))
    r.say("эпох в простое", len(extra))
    r.need(end > begin, "простоя не было")
    r.need(not extra, f"в простое сняты эпохи {extra[:5]}")
    return r


def ac2(log, wire, before, after, gone, same_connection):
    r = Report()
    held(log, wire, r)
    begin, end = gone
    dropped = after["counters"]["packets_dropped"] - before["counters"]["packets_dropped"]
    later = sum(e.packets for e in epochs(log) if e.ready_at > end)
    r.say("агента не было, с", round((end - begin) / 1e6, 1))
    r.say("пакетов выпущено после перезапуска", later)
    r.say("потеряно переполненной очередью", dropped)
    r.need(end > begin, "агент не перезапускался")
    r.need(later > 0, "после перезапуска агента ничего не выпущено")
    r.need(same_connection, "соединение клиента не пережило перезапуск агента")
    r.need(dropped > 0, "переполнения в Status.dropped не видно")
    return r


def ac5(log, unit):
    r = Report()
    wins, refused = windows(log), unit["counters"]["captures_refused"]
    share = protected_share(log, wins)
    closed = sorted((w.closed - w.opened) / 1e6 for w in wins if w.closed is not None)
    r.say("поколений подряд", len(closed))
    r.say("из них с полной компактификацией", sum(w.kind == "FULL" for w in wins if w.closed is not None))
    r.say("отклонённых Capture", refused)
    r.say("доля защищённого времени, %", round(100 * share, 1))
    if closed:
        r.say("окно, с: середина и худшее", f"{closed[len(closed) // 2]:.2f} и {closed[-1]:.2f}")
    r.need(len(closed) >= 15, f"поколений только {len(closed)}, нужно 15")
    r.need(any(w.kind == "FULL" and w.closed for w in wins), "полной компактификации не было")
    r.need(refused == 0, f"отклонённых Capture: {refused}")
    r.need(share >= 0.9, f"под защитой {100 * share:.1f}% времени, нужно 90%")
    r.need(all(w.closed for w in wins), "у последнего окна нет конца")
    return r


def chain(log, count):
    """Цепочка failover для AC-4, AC-6, AC-9: столько отказов, сколько устроили, каждый доведён до конца."""
    r = Report()
    done = failovers(log)
    r.say("failover", f"{sum(not f.why for f in done)} из {count}")
    for f in done:
        r.need(not f.why, f"term {f.term}: {f.why}")
        whole = f.at.get("PROMOTED", 0) - f.at.get("VERDICT", 0)
        if not f.why:
            r.say(f"term {f.term}, с от приговора до выпуска", round(whole / 1e6, 2))
        if f.lost and f.in_window:
            r.say(f"term {f.term}, в окне потеряно эпох", f.lost)
        r.need(not f.lost or f.in_window, f"term {f.term}: выпущено {f.lost} эпох новее точки {f.epoch}")
    r.need(len(done) == count, f"failover {len(done)}, а отказов {count}")
    return r


# --- запуск -----------------------------------------------------------------------------------------------------------


def span(text):
    begin, end = text.split(",")
    return int(begin), int(end)


def main(argv):
    p = argparse.ArgumentParser(description="Вердикт сценария приёмки по файлам прогона")
    sub = p.add_subparsers(dest="what", required=True)
    for name in ("ac1", "ac2"):
        s = sub.add_parser(name)
        s.add_argument("events")
        s.add_argument("packets")
        s.add_argument("log", help="stderr tcpdump")
    sub.choices["ac1"].add_argument("--idle", type=span, required=True, help="простой: начало,конец в микросекундах")
    a2 = sub.choices["ac2"]
    a2.add_argument("before", help="lazarus status --json до отказов")
    a2.add_argument("after", help="то же после")
    a2.add_argument("--gone", type=span, required=True, help="агента не было: начало,конец в микросекундах")
    a2.add_argument("--same-connection", action="store_true", help="клиент дочитал ответы в том же соединении")
    a5 = sub.add_parser("ac5")
    a5.add_argument("events")
    a5.add_argument("status")
    c = sub.add_parser("chain")
    c.add_argument("events")
    c.add_argument("--count", type=int, required=True, help="сколько отказов устроили")
    c.add_argument("--runs", type=int, default=1, help="сколько запусков контроллера допустимо")
    a = p.parse_args(argv)

    def text(path):
        with open(path, encoding="utf-8") as f:
            return f.read()

    def unit(path):
        units = json.loads(text(path))["units"]
        if len(units) != 1:
            raise Broken(f"в состоянии {len(units)} единиц защиты, нужна одна")
        return units[0]

    try:
        log = events(text(a.events).splitlines(), getattr(a, "runs", 1))
        if a.what == "ac1":
            r = ac1(log, packets(text(a.packets).splitlines(), text(a.log)), a.idle)
        elif a.what == "ac2":
            wire = packets(text(a.packets).splitlines(), text(a.log))
            r = ac2(log, wire, unit(a.before), unit(a.after), a.gone, a.same_connection)
        elif a.what == "ac5":
            r = ac5(log, unit(a.status))
        else:
            r = chain(log, a.count)
    except Broken as why:
        print(f"вывода нет: {why}")
        return 1
    print("\n".join(r.lines))
    for why in r.bad:
        print(f"НАРУШЕНИЕ: {why}")
    return 1 if r.bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

#!/usr/bin/env python3
"""Вердикты сценариев приёмки: чистые функции от файлов прогона.

Вход — то, что собрал скрипт сценария: журнал контроллера с первого события (`lazarus events`, строка JSON на событие),
состояние (`lazarus status --json`) и пакеты машины снаружи (tcpdump, его stderr — отдельным файлом). Выход — числа из
ACCEPTANCE.md, код 0 только при выполненном «Тогда». Нет данных — это провал, а не «нарушений нет».
Проверка самих вердиктов на целых и сломанных прогонах — e2e/test_verdict.py.
"""

import argparse
import json
import re
import sys
from dataclasses import dataclass, field
from itertools import accumulate, pairwise
from statistics import median

STEPS = ["VERDICT", "FENCED", "DISKS", "CREATED", "PORTS", "RUNNING", "PROMOTED"]  # порядок — ADR-0017
LAYERS = 64  # предел virtax 0.1.18: столько эпох подряд без компактификации прожить нельзя
AGENT_BACK = 500_000  # мкс: init поднимает упавший сервис через секунду, раньше агент вернуться не мог
DOOR = "10.64.255.201"  # адрес lazarus-host, пока агенту не сказали другой (ADR-0013)
TUNNEL = 6082  # порт UDP, через который virtax 0.1.18 носит пакеты машин между узлами
QUIET = 10  # во столько раз простой длиннее обычного промежутка между эпохами: короткий найдётся и под нагрузкой
CLOCK = 5_000  # мкс: на столько может ошибиться --ahead, ведь часы расходятся и за время прогона


class Broken(Exception):
    """По таким данным вывод сделать нельзя."""


# --- чтение -----------------------------------------------------------------------------------------------------------


def events(lines, runs=1, unit=None):
    """События одной машины по порядку. Дыра в номерах, Missed и лишний запуск контроллера — отказ: журнал неполон."""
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
    if len(seen) > runs:
        raise Broken(f"контроллер перезапускался: запусков в журнале {len(seen)}")
    units = sorted({e["unit"] for e in out if e["unit"]})
    if unit is None and len(units) > 1:
        raise Broken(f"в журнале несколько машин ({', '.join(units)}): нужен --unit")
    if not units or unit not in (None, *units):
        raise Broken(f"в журнале нет событий машины {unit or ''}".rstrip())
    return [e for e in out if e["unit"] in ("", unit or units[0])]


def protection(answer, log, unit=None):
    """Единица защиты из `lazarus status --json`, от того же запуска контроллера, что и журнал."""
    if answer["run"] not in {e["run"] for e in log}:
        raise Broken("состояние и журнал — от разных запусков контроллера")
    units = [u for u in answer["units"] if unit in (None, u["unit"])]
    if len(units) != 1:
        raise Broken(f"в состоянии подходящих машин {len(units)}, нужна одна")
    return units[0]


def wire_filter(machine, door):
    """Что ловить на воркере: всё, что машина отдаёт по IPv4, кроме вызовов Door — они идут мимо очереди (ADR-0013).

    Пока init не прислал агенту конфиг, тот зовёт Door по адресу по умолчанию, каким бы ни был адрес в кластере.
    """
    doors = " or ".join(f"dst host {at}" for at in sorted({door, DOOR}))
    return f"ip and src host {machine} and not (({doors}) and tcp dst port 7601)"


def tunnel_filter(worker):
    """Что ловить на ingress: всё, что пришло туннелем virtax с этого воркера — Geneve, UDP 6082."""
    return f"udp port {TUNNEL} and src host {worker}"


def complete(printed, log):
    """tcpdump напечатал всё, что увидел, иначе ноль пакетов ничего не доказывает. log — его stderr: пакет, который он
    потерял или не напечатал, мог быть утечкой. Без `-s 128` в его буфере всего несколько мест, без `-B 32768` он не
    успевает за переполненной очередью: она выпускается разом. Пока фильтр не встал, ядро насчитывает и чужие пакеты:
    через пару секунд после запуска, пока машина молчит, послать tcpdump SIGUSR1 — он допишет в log промежуточный итог,
    эти пакеты вычитаются."""
    kinds = ("captured", "received by filter", "dropped by kernel")
    taken, seen, lost = ([int(n) for n in re.findall(rf"(\d+) packets? {kind}", log)] for kind in kinds)
    if not lost:
        raise Broken("tcpdump не напечатал итог: он был прерван или не запустился")
    if lost[-1]:
        raise Broken(f"tcpdump потерял пакетов: {lost[-1]}; запускать с -s 128 -B 32768")
    foreign = seen[0] - taken[0] if len(seen) > 1 else 0
    if not printed == taken[-1] == seen[-1] - foreign:
        raise Broken(
            f"tcpdump напечатал пакетов {printed}, взял {taken[-1]}, увидел {seen[-1]}, до фильтра {foreign}:"
            " нужны --immediate-mode и SIGUSR1 после запуска"
        )


def packets(lines, log, ahead=0):
    """Времена пакетов, которые машина отдала воркеру, в микросекундах по часам журнала.

    Вход — `tcpdump --immediate-mode -s 128 -B 32768 -n -tt -i any "$(verdict.py filter <машина> <door>)"` на воркере.
    virtax 0.1.18 показывает такой пакет дважды, на tap машины (`virtax-x…`) и на общем интерфейсе; считаем первый.
    ahead — на сколько часы воркера впереди часов контроллера: на одном сервере часы одни, в кластере разницу меряет
    скрипт.
    """
    lines = [line for line in lines if line.strip()]
    complete(len(lines), log)
    out = []
    for line in lines:
        packet = re.match(r"(\d+)\.(\d{6}) (\S+)\s+(In|Out|B|M|P)\s+IP ", line)
        if not packet:
            raise Broken(f"строка tcpdump не разобрана: {line.strip()[:80]}")
        if packet[3].startswith("virtax-x") and packet[4] != "Out":
            out.append(int(packet[1]) * 1_000_000 + int(packet[2]) - ahead)
    return sorted(out)


def tunnelled(lines, log, machine):
    """Времена пакетов машины, дошедших до ingress с одного воркера, в микросекундах по часам ingress.

    Вход — `tcpdump --immediate-mode -s 256 -B 32768 -n -tt -x -i any "$(verdict.py tunnel <воркер>)"`: чья машина,
    видно только внутри туннеля. Внутри Geneve (RFC 8926) — кадр Ethernet или сразу IP.
    """
    found = []
    for line in lines:
        if packet := re.match(r"(\d+)\.(\d{6}) \S+\s+(?:In|Out|B|M|P)\s+IP ", line):
            found.append((int(packet[1]) * 1_000_000 + int(packet[2]), []))
        elif data := re.match(r"\s+0x[0-9a-f]+:\s+([0-9a-f ]+)$", line):
            if not found:
                raise Broken("вывод tcpdump начинается не с пакета")
            found[-1][1].append(data[1].replace(" ", ""))
        elif line.strip():
            raise Broken(f"строка tcpdump не разобрана: {line.strip()[:80]}")
    complete(len(found), log)
    return sorted(at for at, data in found if inner_source(bytes.fromhex("".join(data))) == machine)


def inner_source(packet):
    """Адрес отправителя внутри туннеля; None — внутри не IPv4."""
    geneve = packet[(packet[0] & 15) * 4 + 8 :] if packet else b""
    if len(geneve) < 8:
        raise Broken("пакет туннеля обрезан или напечатан без байтов: нужны -x -s 256")
    inner, kind = geneve[8 + (geneve[0] & 63) * 4 :], geneve[2:4]
    if kind == b"\x65\x58":
        inner, kind = inner[14:], inner[12:14]
    if kind != b"\x08\x00":
        return None
    if len(inner) < 20:
        raise Broken("пакет туннеля обрезан: нужен -s 256")
    return ".".join(str(byte) for byte in inner[12:16])


# --- расчёт -----------------------------------------------------------------------------------------------------------


@dataclass
class Epoch:
    epoch: int
    packets: int
    ready_at: int  # точка готова, контроллер это увидел
    done_at: int  # агент ответил на Release
    base: bool


@dataclass
class Window:
    kind: str
    opened: int
    closed: int


def epochs(log):
    return [
        Epoch(d["epoch"], d["packets"], e["time_us"] - d["release_us"] - d["confirm_us"], e["time_us"], d["base"])
        for e in log
        if (d := e.get("epoch"))
    ]


def windows(log):
    """Окна без гарантии, у каждого есть конец, и обычных эпох внутри нет: в окне вывод не выпускают (ADR-0005).

    Закрыть окно вправе базовая точка, готовая внутри него, точка, из которой после открытия подняли машину, или конец
    защиты: из такого окна машина уходит в UNSPECIFIED.
    WindowClosed пишется при подтверждении базовой точки, а EpochDone — после выпуска, поэтому место EpochDone в журнале
    неважно; при отказе между ними его не будет вовсе, но тогда из этой точки и поднимут машину.
    """
    bases = [(e.epoch, e.ready_at) for e in epochs(log) if e.base]
    raised = [(s["epoch"], e["time_us"]) for e in log if (s := e.get("failover")) and s["step"] == "PROMOTED"]
    out, begin = [], None
    for n, e in enumerate(log):
        if e.get("window_opened"):
            if begin:
                raise Broken(f"окно открыто дважды, событие {e['at']}")
            begin = e
        elif c := e.get("window_closed"):
            if not begin:
                raise Broken(f"закрыто окно, которого не открывали, событие {e['at']}")
            kind, opened, closed = begin["window_opened"]["kind"], begin["time_us"], e["time_us"]
            if c["kind"] != kind:
                raise Broken(f"открыто окно {kind}, а закрыто {c['kind']}, событие {e['at']}")
            fresh = [b for b, ready in bases if opened <= ready <= closed] + [b for b, at in raised if at > opened]
            after = next((s["to"] for later in log[n + 1 :] if (s := later.get("state"))), None)
            if c["base_epoch"] not in fresh and after != "UNSPECIFIED":
                raise Broken(f"окно закрыто, а новой базовой точки в нём не было, событие {e['at']}")
            out.append(Window(kind, opened, closed))
            begin = None
        elif begin and (d := e.get("epoch")) and not d["base"]:
            raise Broken(f"в окне выпущена эпоха {d['epoch']}, событие {e['at']}")
    if begin:
        raise Broken(f"у последнего окна нет конца, событие {begin['at']}")
    return out


def covered(log, span, what):
    """Отрезок обязан лежать внутри журнала между эпохами, иначе «событий в нём нет» ничего не значит."""
    begin, end = span
    done = [e["time_us"] for e in log if e.get("epoch")]
    if not done or not done[0] <= begin or not end <= done[-1]:
        raise Broken(f"{what}: журнал его не накрывает, нужны эпохи и до начала, и после конца (время — микросекунды)")


def early(done, wire):
    """Сколько пакетов, не меньше, вышло раньше, чем их эпоха подтверждена, и на какой эпохе это видно впервые.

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


def late(done, wire):
    """Доля эпох, чей последний пакет вышел заметно позже, чем агент ответил на Release.

    Ядро отдаёт пакеты раньше ответа агента, поэтому на верных часах таких эпох нет. Есть — часы воркера впереди, и на
    столько же раньше срока мог выйти пакет, которого early() не заметит.
    """
    counted = zip(done, accumulate(e.packets for e in done), strict=True)
    behind = [wire[upto - 1] > e.done_at + CLOCK for e, upto in counted if e.packets]
    return sum(behind) / max(len(behind), 1)


def longest_generation(log):
    """Самая длинная череда подтверждённых эпох. Рвут её окно, новый term и проваленная точка, а пропуск номера — нет:
    эпоха с пустой очередью номер забирает, но снимка в ней не было."""
    best, row, term = 0, 0, None
    for e in log:
        if e.get("window_opened") or e.get("point_failed"):
            row = 0
        elif d := e.get("epoch"):
            row = row + 1 if d["term"] == term else 1
            term = d["term"]
            best = max(best, row)
    return best


UNPROTECTED = ("FAILED", "UNSPECIFIED")  # второе — защиту сняли меткой (ADR-0021)


def states(log):
    """Переходы состояния: время и новое состояние."""
    return [(e["time_us"], e["state"]["to"]) for e in log if e.get("state")]


def protected_share(log, wins):
    """Доля времени под защитой между первым PROTECTED и концом журнала."""
    begin = next((at for at, to in states(log) if to == "PROTECTED"), None)
    if begin is None:
        raise Broken("машина ни разу не была под защитой")
    end = log[-1]["time_us"]
    if end <= begin:
        raise Broken("после выхода под защиту событий нет")
    return 1 - sum(w.closed - w.opened for w in wins) / (end - begin)


@dataclass
class Failover:
    term: int
    epoch: int  # E_last: из её точки подняли машину
    in_window: bool
    lost: int  # выпущенных до приговора эпох новее E_last
    at: dict = field(default_factory=dict)  # шаг → время
    why: str | None = None  # что не так

    def blame(self, why):
        self.why = self.why or why


def failovers(log):
    """Каждый failover: шаги по порядку и без повторов, всё выпущенное есть в точке, из которой подняли машину, а старое
    поколение после приговора нового не выпускает (ADR-0006)."""
    out, top, released, window, seen = [], 0, [], None, set()
    for e in log:
        if o := e.get("window_opened"):
            window = o["base_epoch"]
        elif e.get("window_closed"):
            window = None
        elif d := e.get("epoch"):
            f = out[-1] if out else None
            if f is None or d["term"] >= f.term:
                released.append(d["epoch"])
                top = max(top, d["term"])
            elif d["epoch"] > f.epoch or "PROMOTED" in f.at:
                f.blame(f"старый term {d['term']} выпустил эпоху {d['epoch']} после приговора")
        elif s := e.get("failover"):
            if not out or s["term"] != out[-1].term:
                lost = sum(1 for r in released if r > s["epoch"])
                out.append(Failover(s["term"], s["epoch"], window is not None, lost))
                if s["term"] <= top:
                    out[-1].blame(f"term {s['term']} не вырос: был {top}")
                if window is not None and s["epoch"] < window:
                    out[-1].blame(f"поднята из эпохи {s['epoch']}, а окно обещало базовую точку {window}")
                top, released = max(top, s["term"]), [r for r in released if r <= s["epoch"]]
            f = out[-1]
            want = STEPS[len(f.at)] if len(f.at) < len(STEPS) else "конец"
            # Перезапущенный контроллер вправе повторить шаг, один и тот же запуск — нет.
            if (e["run"], s["term"], s["step"]) in seen:
                f.blame(f"шаг {s['step']} дважды")
            elif s["step"] != want and s["step"] not in f.at:
                f.blame(f"шаг {s['step']} вместо {want}")
            seen.add((e["run"], s["term"], s["step"]))
            if s["epoch"] != f.epoch:
                f.blame(f"E_last сменилась: {f.epoch} → {s['epoch']}")
            f.at.setdefault(s["step"], e["time_us"])
    for f in out:
        missing = [s for s in STEPS if s not in f.at]
        if missing:
            f.blame(f"нет шагов: {', '.join(missing)}")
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

    def show(self):
        """Напечатать всё; код выхода."""
        print("\n".join(self.lines))
        for why in self.bad:
            print(f"НАРУШЕНИЕ: {why}")
        return 1 if self.bad else 0


def held(log, wire, report):
    """Общее для AC-1 и AC-2: снаружи ровно то, что выпущено, и не раньше готовности точки."""
    done = epochs(log)
    released = sum(e.packets for e in done)
    leaked, first = early(done, wire)
    report.say("эпох подтверждено", len(done))
    report.say("пакетов выпущено", released)
    report.say("пакетов снаружи", len(wire))
    report.say("пакетов раньше PointReady", leaked and f"не меньше {leaked}")
    report.need(wire, "снаружи не видно ни одного пакета: не тот интерфейс или фильтр")
    report.need(not leaked, f"утечка: не меньше {leaked} пакетов, впервые на эпохе {first}")
    # Недосчитались пакетов — значит, смотрели не туда, и ноль утечек ничего не доказывает.
    report.need(len(wire) >= released, f"снаружи меньше, чем выпущено: {len(wire)} из {released}")
    if len(wire) >= released and late(done, wire) > 0.1:
        raise Broken("пакеты вышли позже, чем агент ответил на Release: часы воркера впереди, нужен верный --ahead")
    return done


def ac1(log, wire, idle):
    """idle — простой: начало, когда соединения закрыты и последняя эпоха выпущена, и конец, до новой нагрузки.

    Открытое соединение с keepalive — не простой: на каждую пробу ядро гостя отвечает ACK, и он законно снимает эпоху.
    """
    r = Report()
    covered(log, idle, "простой")
    done = held(log, wire, r)
    row = longest_generation(log)
    r.say("эпох подряд без окна", row)
    r.need(row >= 40, f"подряд только {row} эпох, нужно 40")
    begin, end = idle
    # Новая базовая точка в простое законна: её снимает окно компактификации.
    extra = [e.epoch for e in done if begin <= e.ready_at <= end and not e.base]
    extra += [e["point_failed"]["epoch"] for e in log if e.get("point_failed") and begin <= e["time_us"] <= end]
    empty = [e.epoch for e in done if not e.packets and not e.base]
    usual = median(b.ready_at - a.ready_at for a, b in zip(done, done[1:], strict=False))
    r.say("простой, с", round((end - begin) / 1e6, 1))
    r.need(end - begin >= QUIET * usual, f"простой короче {QUIET} обычных промежутков между эпохами")
    r.say("снимков в простое", len(extra))
    r.need(not extra, f"в простое сняты эпохи {extra[:5]}")
    r.need(not empty, f"Capture при пустой очереди: эпохи {empty[:5]}")
    return r


def ac2(log, wire, before, after, gone, same_connection):
    """gone — агента нет: начало, сразу после kill -9, и конец, когда он снова ответил.

    Убивать его, пока контроллер стоит на SIGSTOP. Застанет смерть Release на середине — пакеты уже ушли, ответа и
    EpochDone о них не будет, и вердикт законно выпущенное примет за утечку (так и вышло в эмуляции).
    """
    r = Report()
    covered(log, gone, "время без агента")
    held(log, wire, r)
    begin, end = gone
    dropped = after["counters"]["packets_dropped"] - before["counters"]["packets_dropped"]
    later = sum(e.packets for e in epochs(log) if e.ready_at > end)
    r.say("агента не было, с", round((end - begin) / 1e6, 1))
    r.need(end - begin >= AGENT_BACK, "агент ответил сразу: его не убивали")
    r.say("пакетов выпущено после перезапуска", later)
    r.say("потеряно переполненной очередью", dropped)
    r.need(later > 0, "после перезапуска агента ничего не выпущено")
    r.need(same_connection, "соединение клиента не пережило перезапуск агента")
    r.need(dropped > 0, "переполнения в Status.dropped не видно")
    return r


def ac5(log, unit):
    r = Report()
    wins, refused = windows(log), unit["counters"]["captures_refused"]
    share = protected_share(log, wins)
    closed = sorted((w.closed - w.opened) / 1e6 for w in wins)
    # На 0.1.18 предел слоёв отказа не даёт: точка просто не становится готовой за срок (A-36).
    failed = max(unit["counters"]["points_failed"], sum(1 for e in log if e.get("point_failed")))
    begin = next(at for at, to in states(log) if to == "PROTECTED")
    lost = [to for at, to in states(log) if at > begin and to in ("ARMING", "FENCING", "RESTORING", *UNPROTECTED)]
    lost += [f"failover, term {f.term}" for f in failovers(log)]
    r.say("эпох", len(epochs(log)))
    r.say("поколений подряд", len(closed))
    r.say("из них с полной компактификацией", sum(w.kind == "FULL" for w in wins))
    r.say("отклонённых Capture", refused)
    r.say("точек, не ставших готовыми", failed)
    r.say("доля защищённого времени, %", round(100 * share, 1))
    if closed:
        r.say("окно, с: середина и худшее", f"{closed[len(closed) // 2]:.2f} и {closed[-1]:.2f}")
    r.need(len(epochs(log)) > LAYERS, f"эпох только {len(epochs(log))}: до предела в {LAYERS} слоя прогон не дошёл")
    r.need(len(closed) >= 15, f"поколений только {len(closed)}, нужно 15")
    r.need(any(w.kind == "FULL" for w in wins), "полной компактификации не было")
    r.need(refused == 0, f"отклонённых Capture: {refused}")
    r.need(failed == 0, f"точек, не ставших готовыми: {failed}")
    r.need(not lost, f"серия прервана: {', '.join(lost)}")
    r.need(share >= 0.9, f"под защитой {100 * share:.1f}% времени, нужно 90%")
    return r


def same(rows, count, moved, r):
    """Одна и та же машина до первого отказа и после каждого: загрузка, процесс Redis и адрес прежние, uptime не шёл
    назад. А вот machine — каждый раз новая, и moved — ещё и на другом воркере (AC-4)."""
    if len(rows) != count + 1:
        raise Broken(f"о машине строк {len(rows)}, а нужно {count + 1}: до первого отказа и после каждого")
    for key in ("boot_id", "pid", "started", "address"):
        if not all(row[key] for row in rows):
            raise Broken(f"в строках о машине пусто поле {key}")
        seen = list(dict.fromkeys(row[key] for row in rows))
        r.need(len(seen) == 1, f"{key} сменился: {' → '.join(seen)}")
    for n, (a, b) in enumerate(pairwise(rows), 1):
        r.need(b["uptime"] > a["uptime"], f"отказ {n}: uptime отступил с {a['uptime']} до {b['uptime']} с")
        r.need(b["machine"] != a["machine"], f"отказ {n}: машина прежняя, {b['machine']}")
        r.need(not moved or b["worker"] != a["worker"], f"отказ {n}: машина осталась на {b['worker']}")
    r.say("uptime до первого отказа и после последнего, с", f"{rows[0]['uptime']} → {rows[-1]['uptime']}")


def chain(log, count):
    """Цепочка failover для AC-4, AC-6, AC-9: столько отказов, сколько устроили, каждый доведён до конца."""
    if count < 1:
        raise Broken("отказов не устраивали")
    r = Report()
    windows(log)  # окно без конца извиняло бы потери до конца журнала
    done = failovers(log)
    r.say("failover", f"{sum(not f.why for f in done)} из {count}")
    r.say("из них в окне", sum(f.in_window for f in done))
    for f in done:
        r.need(not f.why, f"term {f.term}: {f.why}")
        if not f.why:
            r.say(f"term {f.term}, с от приговора до выпуска", round((f.at["PROMOTED"] - f.at["VERDICT"]) / 1e6, 2))
        if f.lost and f.in_window:
            r.say(f"term {f.term}, в окне потеряно эпох", f.lost)
        r.need(not f.lost or f.in_window, f"term {f.term}: выпущено {f.lost} эпох новее точки {f.epoch}")
    r.need(len(done) == count, f"failover {len(done)}, а отказов {count}")
    lost = [to for _, to in states(log) if to in UNPROTECTED]
    r.need(not lost, f"машина осталась без защиты: {', '.join(lost)}")
    return r


def midway(log, r):
    """Контроллер упал посреди failover: приговор вынес один запуск, вывод выпустил другой."""
    runs = {}
    for e in log:
        if s := e.get("failover"):
            runs.setdefault(s["step"], e["run"])  # после рестарта шаг вправе повториться
    if {"VERDICT", "PROMOTED"} <= runs.keys():  # чего нет, уже назвал chain
        r.need(runs["VERDICT"] != runs["PROMOTED"], "failover от начала до конца провёл один запуск: рестарт мимо")


def ac9(log, seen, away):
    """seen — пакеты машины, дошедшие до ingress со старого воркера; прогон длиннее, чем воркера не было. away — когда
    его не было точно: первый миг после обрыва и последний до возвращения сети."""
    r = Report()
    begin, end = away
    before, after = [at for at in seen if at <= begin], [at for at in seen if at > begin]
    if not before:
        raise Broken(
            "и до обрыва пакетов машины на ingress не видно: смотрели не туда, ноль после него ничего не значит"
        )
    done = [f.at["PROMOTED"] for f in failovers(log) if "PROMOTED" in f.at]
    if not done or not begin <= done[-1] <= end:
        raise Broken("failover кончился не за то время, что воркера не было: возвращался он не к новой машине")
    r.say("воркера не было, с", round((end - begin) / 1e6, 1))
    r.say("пакетов машины со старого воркера до обрыва", len(before))
    r.say("после обрыва", len(after))
    if after:
        r.need(False, f"старая машина отвечала: пакетов {len(after)}, первый через {(after[0] - begin) / 1e6:.3f} с")
    return r


def no_pool(log, wire, shut):
    """Пул закрыт на обоих воркерах весь отрезок shut: точек нет, наружу ничего, потом эпохи идут дальше сами."""
    r = Report()
    covered(log, shut, "время без пула")
    done = held(log, wire, r)
    begin, end = shut
    ready = [e.epoch for e in done if begin <= e.ready_at <= end]
    last = max((e for e in done if e.ready_at < begin), key=lambda e: e.ready_at)
    out = [at for at in wire if max(begin, last.done_at) < at <= end]  # начатый выпуск вправе кончиться
    later = [e.ready_at for e in done if e.ready_at > end]
    if not later:
        raise Broken("после возвращения пула не готова ни одна точка")
    r.say("пул закрыт, с", round((end - begin) / 1e6, 1))
    r.say("без новых точек, с", round((min(later) - last.ready_at) / 1e6, 1))
    r.need(not ready, f"без пула стали готовы точки эпох {ready[:5]}: его не закрывали")
    r.need(not out, f"без пула наружу вышло пакетов: {len(out)}")
    return r


def unmoved(log, r):
    """Отказ, от которого защита не прерывается: ни failover, ни другого состояния после первого PROTECTED."""
    begin = next((at for at, to in states(log) if to == "PROTECTED"), None)
    if begin is None:
        raise Broken("машина ни разу не была под защитой")
    left = sorted({to for at, to in states(log) if at > begin and to not in ("PROTECTED", "COMPACTING", "SUSPECT")})
    r.need(not left, f"защита прерывалась: {', '.join(left)}")
    r.need(not failovers(log), "был failover, а машина цела")


# --- запуск -----------------------------------------------------------------------------------------------------------


def span(text):
    begin, end = text.split(",")
    return int(begin), int(end)


def main(argv):
    p = argparse.ArgumentParser(description="Вердикт сценария приёмки по файлам прогона")
    sub = p.add_subparsers(dest="what", required=True)
    f = sub.add_parser("filter", help="фильтр tcpdump для ac1 и ac2")
    f.add_argument("machine", help="адрес машины")
    f.add_argument("door", help="адрес host-сервиса lazarus-host")
    sub.add_parser("tunnel", help="фильтр tcpdump для ac9").add_argument("worker", help="адрес воркера")
    for name in ("ac1", "ac2", "ac5", "ac9", "pool", "stay", "chain"):
        s = sub.add_parser(name)
        s.add_argument("events")
        s.add_argument("--unit", help="id защищённой машины, если в журнале их несколько")
    for name in ("ac1", "ac2", "ac9", "pool"):
        sub.choices[name].add_argument("packets")
        sub.choices[name].add_argument("log", help="stderr tcpdump")
    for name in ("ac1", "ac2", "pool"):
        sub.choices[name].add_argument("--ahead", type=int, default=0, help="часы воркера впереди контроллера, мкс")
    sub.choices["ac1"].add_argument("--idle", type=span, required=True, help="простой: начало,конец; часы журнала, мкс")
    a2 = sub.choices["ac2"]
    a2.add_argument("before", help="lazarus status --json до отказов")
    a2.add_argument("after", help="то же после")
    a2.add_argument("--gone", type=span, required=True, help="агента не было: начало,конец; часы журнала, мкс")
    a2.add_argument("--same-connection", action="store_true", help="клиент дочитал ответы в том же соединении")
    sub.choices["ac5"].add_argument("status")
    sub.choices["ac9"].add_argument("--machine", required=True, help="адрес машины")
    sub.choices["ac9"].add_argument("--away", type=span, required=True, help="воркера нет в сети: начало,конец; мкс")
    sub.choices["pool"].add_argument("--shut", type=span, required=True, help="пул закрыт: начало,конец; мкс")
    c = sub.choices["chain"]
    c.add_argument("--count", type=int, required=True, help="сколько отказов устроили")
    c.add_argument("--runs", type=int, default=1, help="сколько запусков контроллера допустимо")
    c.add_argument("--same", metavar="ФАЙЛ", help="строки identity: до первого отказа и после каждого")
    c.add_argument("--moved", action="store_true", help="каждый отказ обязан сменить воркер")
    c.add_argument("--midway", action="store_true", help="контроллер перезапускали между VERDICT и PROMOTED")
    a = p.parse_args(argv)
    if a.what in ("filter", "tunnel"):
        print(wire_filter(a.machine, a.door) if a.what == "filter" else tunnel_filter(a.worker))
        return 0

    def text(path):
        with open(path, encoding="utf-8") as f:
            return f.read()

    def unit(path):
        return protection(json.loads(text(path)), log, a.unit)

    try:
        log = events(text(a.events).splitlines(), getattr(a, "runs", 1), a.unit)
        if a.what == "ac1":
            r = ac1(log, packets(text(a.packets).splitlines(), text(a.log), a.ahead), a.idle)
        elif a.what == "ac2":
            wire = packets(text(a.packets).splitlines(), text(a.log), a.ahead)
            r = ac2(log, wire, unit(a.before), unit(a.after), a.gone, a.same_connection)
        elif a.what == "ac5":
            r = ac5(log, unit(a.status))
        elif a.what == "ac9":
            r = ac9(log, tunnelled(text(a.packets).splitlines(), text(a.log), a.machine), a.away)
        elif a.what == "pool":
            r = no_pool(log, packets(text(a.packets).splitlines(), text(a.log), a.ahead), a.shut)
            unmoved(log, r)
        elif a.what == "stay":
            r = Report()
            r.say("эпох подтверждено", len(epochs(log)))
            unmoved(log, r)
        else:
            r = chain(log, a.count)
            if a.midway:
                midway(log, r)
            if a.same:
                same([json.loads(line) for line in text(a.same).splitlines()], a.count, a.moved, r)
    except Broken as why:
        print(f"вывода нет: {why}")
        return 1
    return r.show()


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

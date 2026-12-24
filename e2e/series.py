#!/usr/bin/env python3
"""Вердикты серии отказов: AC-7, AC-8 и AC-10 судят один и тот же отчёт `lazarus-bench report`.

Вход — results/<время>-bench.json и контрольный прогон рядом (…-bench-control.json), их оставляет `just bench`. Выход —
числа из ACCEPTANCE.md, код 0 только при выполненном «Тогда». Чего в отчёте нет, то не доказано: это провал.
Проверка самих вердиктов на целых и сломанных отчётах — e2e/test_series.py.
"""

import argparse
import json
import os
import sys

from verdict import Broken, Report

APART = ("reboot-fast", "vmm")  # после них соединения рвутся законно, критерий их не считает (A-25)
DEATH = ("reboot", "cut")  # воркер умер или пропал и раньше dead_after не вернулся
KINDS = {"перезагрузка воркера": ("reboot", "reboot-fast"), "kill -9 virtax-vmm": ("vmm",), "разрыв сети": ("cut",)}
LOADS = ("redis", "pg", "ssh")
STAGES = ("обнаружение", "fencing", "диски", "старт", "выпуск", "первый ответ после PROMOTED", "всего")
SLACK = {"none": 3, "google": 5}  # с сверх dead_after: железо и GCP, как их называет systemd-detect-virt


def head(report, r):
    """Железо и dead_after — рядом с числами. Серия с разного кода или железа — не одна серия."""
    header = report["header"]
    for name, key in (
        ("коммит", "commit"),
        ("virtax", "virtax"),
        ("железо", "hardware"),
        ("dead_after, с", "dead_after_s"),
    ):
        r.say(name, "; ".join(header[key]))
        r.need(header[key], f"в отчёте не названо: {name}")
    for key in ("commit", "virtax", "dead_after_s"):
        r.need(len(header[key]) < 2, f"в одной серии разные {key}: {', '.join(header[key])}")
    r.need(not any("(" in c for c in header["commit"]), "прогон на незакоммиченном коде")
    return header


def protected(report):
    if not report["header"]["protected"]:
        raise Broken("это отчёт контрольного прогона, а не серии под защитой")


def losses(series, control, failures, each):
    """AC-7: столько отказов каждого вида, ни одной потери вне окон, а без Lazarus та же нагрузка записи теряет."""
    r = Report()
    protected(series)
    if control["header"]["protected"]:
        raise Broken("контрольный прогон шёл под защитой")
    header = head(series, r)
    for key in ("commit", "virtax", "hardware", "dead_after_s", "layout"):
        there = control["header"][key]
        same = there and set(there) <= set(header[key])
        r.need(same, f"контрольный прогон с другого стенда, {key}: {'; '.join(there) or 'не названо'}")

    # Отказ, после которого failover не было, ничего не проверил.
    real = [f["kind"] for f in series["faults"] if f["failover"] is not None]
    idle = len(series["faults"]) - len(real)
    r.say("отказов с failover", len(real))
    r.need(len(real) >= failures, f"отказов {len(real)}, а нужно не меньше {failures}")
    r.need(not idle, f"отказов без failover: {idle}")
    r.say("failover без отказа", len(series["spontaneous"]))
    r.say("failover не дошёл до PROMOTED", series["unfinished"])
    for name, kinds in KINDS.items():
        count = sum(kind in kinds for kind in real)
        r.say(f"— {name}", count)
        r.need(count >= each, f"{name}: отказов {count}, а нужно не меньше {each}")

    lost = series["losses"]
    r.say("потеряно подтверждённых записей вне окон", f"{lost['outside']}, из них неясных {lost['unclear']}")
    r.say("потеряно внутри окон, отдельно", lost["in_window"])
    r.need(not lost["outside"], f"потеряно вне окон: {lost['outside']}")
    broken = [v for v in series["violations"] if not v["in_window"]]
    r.say("нарушений линеаризуемости вне окон", len(broken))
    r.need(not broken, f"нарушений линеаризуемости: {len(broken)}, первое — {broken and broken[0]['kind']}")
    r.need(not lost["unread"], f"не прочитано ключей: {lost['unread']} — потери в них не видны")

    gone = control["losses"]["outside"]
    r.say("без Lazarus", f"отказов {len(control['faults'])}, потеряно подтверждённых записей {gone}")
    r.need(gone, "контрольный прогон ничего не потерял: что потеря вообще ловится, не показано")
    return r


def links(series):
    """AC-8: ни одно соединение с keepalive не оборвалось, если воркер умер и не вернулся раньше dead_after."""
    r = Report()
    protected(series)
    head(series, r)
    seen = dict.fromkeys(LOADS, 0)
    for name, row in series["connections"].items():
        load, group = name.split("/")
        cut = {kind: n for kind, n in row["closed"].items() if n and kind not in APART}
        apart = sum(row["closed"].values()) - sum(cut.values())
        r.say(
            name,
            f"застали смерть воркера {row['judged']} из {row['total']}, оборвалось {sum(cut.values())}; отдельно {apart}",
        )
        if row["never_connected"]:
            r.say(f"{name}, не подключились", row["never_connected"])
        if group == "no-keepalive":
            continue
        seen[load] = seen.get(load, 0) + row["judged"]
        r.need(not cut, f"{name}: оборвалось {', '.join(f'{kind} — {n}' for kind, n in cut.items())}")
    for load, count in seen.items():
        r.need(count, f"{load}: ни одно соединение с keepalive не застало смерть воркера")
    return r


def recovery(series):
    """AC-10: разбивка по этапам и p95 от отказа до ответа у клиентов, которые сами ограничивают паузу повторов.

    Остальных держит удваивающийся таймер их собственного ядра (ADR-0018): их числа рядом, но критерий не про них.
    """
    r = Report()
    protected(series)
    header = head(series, r)
    if len(header["dead_after_s"]) != 1:
        raise Broken("dead_after в серии не один")
    where = {line.rsplit("виртуализация ", 1)[-1] for line in header["hardware"]}
    if len(where) != 1 or not where <= set(SLACK):
        raise Broken(f"цель задана для железа и GCP, а здесь: {', '.join(sorted(where)) or 'неизвестно что'}")
    limit = int(header["dead_after_s"][0]) + SLACK[where.pop()]
    r.say("предел p95, с", limit)
    met = [kind for kind in DEATH if any(f["kind"] == kind and f["failover"] is not None for f in series["faults"])]
    r.need(met, "в серии нет ни одной смерти воркера")
    for kind in met:
        rows = [row for row in series["rto"] if row["fault"] == kind]
        for stage in STAGES:  # сами числа по этапам — в таблице отчёта, под которой встанет вердикт
            r.need(any(row["stage"] == stage for row in rows), f"{kind}: нет этапа «{stage}»")
        whole = [row for row in rows if row["stage"] == "всего"]
        for row in whole:
            numbers = " / ".join(f"{row[p] / 1e6:.2f}" for p in ("p50_us", "p95_us", "p99_us"))
            r.say(f"{kind}, {row['clients']}", f"p50 / p95 / p99 = {numbers} с, замеров {row['n']}")
        capped = [row for row in whole if row["clients"].endswith("/capped")]
        r.need(capped, f"{kind}: нет клиентов с пределом паузы (ADR-0018)")
        for row in capped:
            r.need(
                row["p95_us"] <= limit * 1e6,
                f"{kind}, {row['clients']}: p95 {row['p95_us'] / 1e6:.2f} с, а предел {limit}",
            )
    # Кто ответа не дождался, в p95 не попал: такой p95 лучше правды.
    for who, silent in series["unanswered"].items():
        for kind, n in silent.items():
            r.need(kind not in DEATH or not who.endswith("/capped"), f"{kind}, {who}: без ответа осталось {n}")
    for miss in series["excluded"]:
        r.need(miss["kind"] not in DEATH, f"{miss['kind']} не вошёл в p95: {miss['reason']}")
    return r


def main(argv):
    p = argparse.ArgumentParser(description="Вердикты AC-7, AC-8 и AC-10 по отчёту серии. Код 1 — «Тогда» не выполнено")
    sub = p.add_subparsers(dest="what", required=True)
    for name in ("AC-7", "AC-8", "AC-10"):
        sub.add_parser(name).add_argument("series", help="отчёт серии, JSON")
    a7 = sub.choices["AC-7"]
    a7.add_argument("control", help="отчёт контрольного прогона, JSON")
    a7.add_argument("--failures", type=int, default=50, help="сколько отказов нужно")
    a7.add_argument("--each", type=int, default=10, help="сколько из них каждого вида")
    a = p.parse_args(argv)

    def read(path):
        with open(path, encoding="utf-8") as f:
            return json.load(f)

    try:
        if a.what == "AC-7":
            r = losses(read(a.series), read(a.control), a.failures, a.each)
        else:
            r = {"AC-8": links, "AC-10": recovery}[a.what](read(a.series))
    except OSError as why:  # вердикт ложится в публичный results/: путь на машине оператора туда не пишем
        print(f"вывода нет: {os.path.basename(why.filename)}: {why.strerror}")
        return 1
    except (Broken, ValueError, KeyError, TypeError) as why:
        print(f"вывода нет: {why if isinstance(why, Broken) else repr(why)}")
        return 1
    return r.show()


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

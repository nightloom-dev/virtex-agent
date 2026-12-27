#!/usr/bin/env python3
"""Вердикты по отчётам lazarus-bench: AC-7, AC-8 и AC-10 — серия отказов (report), AC-13 — soak, AC-14 — curve.

Вход серии — results/<время>-bench.json и контрольный прогон рядом (…-bench-control.json), их оставляет `just bench`.
Отчёты soak и curve строят ac-13.sh и ac-14.sh. Выход — числа из ACCEPTANCE.md, код 0 только при выполненном «Тогда».
Чего в отчёте нет, то не доказано: это провал.
Проверка самих вердиктов на целых и сломанных отчётах — e2e/test_series.py.
"""

import argparse
import json
import os
import sys

from verdict import Broken, Report, failovers

APART = ("reboot-fast", "vmm")  # после них соединения рвутся законно, критерий их не считает (A-25)
DEATH = ("reboot", "cut")  # воркер умер или пропал и раньше dead_after не вернулся
KINDS = {"перезагрузка воркера": ("reboot", "reboot-fast"), "kill -9 virtax-vmm": ("vmm",), "разрыв сети": ("cut",)}
LOADS = ("redis", "pg", "ssh")
STAGES = ("обнаружение", "fencing", "диски", "старт", "выпуск", "первый ответ после PROMOTED", "всего")
SLACK = {"none": 3, "google": 5}  # с сверх dead_after: железо и GCP, как их называет systemd-detect-virt
SHARE = 0.9  # времени под гарантией
LAYER = 64 << 20  # байт: столько virtax числит в пуле за слоем диска, то есть за эпохой (A-37)
GENERATION = 40  # эпох: внутри поколения занятое в пуле законно ходит вверх и вниз (ADR-0005)
WINDOWS = (20, 50, 100, 250)  # мс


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
    """AC-7: столько отказов каждого вида, ни одной потери вне окон, а без Lazarus та же нагрузка записи теряет.

    «Вне окон» здесь и в отчёте lazarus-bench — это и отказ внутри окна, если пропала запись старше его базовой точки:
    откат к ней такую запись обязан сохранить."""
    r = Report()
    protected(series)
    if control["header"]["protected"]:
        raise Broken("контрольный прогон шёл под защитой")
    header = head(series, r)
    for key in ("commit", "virtax", "hardware", "dead_after_s", "layout"):
        there = control["header"][key]
        same = there and set(there) <= set(header[key])
        r.need(same, f"контрольный прогон с другого стенда, {key}: {'; '.join(there) or 'не названо'}")

    # Отказ, после которого failover не было, ничего не проверил. Попавший в полное окно теряет машину: он в нужное
    # число тоже не входит, но серию не портит (SPEC §4.4, A-48).
    real = [f["kind"] for f in series["faults"] if f["failover"] is not None and not f["lost"]]
    idle = sum(f["failover"] is None and not f["lost"] for f in series["faults"])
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
    r.say("машин потеряно в полном окне, отдельно", series["lost_machines"])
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
        met = f"застали смерть воркера {row['judged']} из {row['total']}"
        r.say(name, f"{met}, оборвалось {sum(cut.values())}; отдельно {apart}")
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
    where = {line.rsplit("virtualization ", 1)[-1] for line in header["hardware"]}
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


def intact(report, r):
    """Общее для AC-13 и AC-14: сама нагрузка ничего не потеряла и всё перечитала."""
    broken = [v for v in report["violations"] if not v["in_window"]]
    r.need(not broken, f"нарушений вне окон: {len(broken)}, первое — {broken and broken[0]['kind']}")
    r.need(not report["unread"], f"не прочитано ключей: {report['unread']} — потери в них не видны")


def moves(log, r):
    """Плановые переезды (ADR-0023) по журналу контроллера: каждый доведён до конца, и пауза каждого — числом."""
    planned = {s["term"] for e in log if (s := e.get("failover")) and s.get("planned")}
    done = [f for f in failovers(log) if f.term in planned]
    r.say("плановых переездов", len(done))
    r.need(done, "плановый переезд включён, а машина ни разу не переехала")
    for f in done:
        r.need(not f.why, f"переезд, term {f.term}: {f.why}")
    took = [(f.at["PROMOTED"] - f.at["VERDICT"]) / 1e6 for f in done if not f.why]
    if took:
        r.say("паузы переезда, с", f"{' '.join(f'{t:.1f}' for t in took)}; самая долгая {max(took):.1f}")


def soak(report, minutes, relocate=0, log=()):
    """AC-13: столько минут под нагрузкой без отказа Capture, и почти всё это время — под гарантией. Включён плановый
    переезд — ещё и его последствия: relocate — раз в столько эпох, log — журнал контроллера."""
    r = Report()
    protected(report)
    head(report, r)
    took = report["seconds"] / 60
    r.say("под нагрузкой, мин", f"{took:.1f}")
    r.need(took >= minutes, f"нагрузка шла {took:.1f} мин, а нужно {minutes}")
    r.say("эпох подтверждено", report["epochs"])
    r.need(report["epochs"], "ни одной эпохи")
    refused = report["captures_refused"]
    r.say("отказов Capture", refused)
    r.need(not refused, f"отказов Capture: {refused}")
    r.say("PointFailed", report["points_failed"])
    r.say("failover", report["failovers"])
    r.say("точек в поколении, самое большее", report["chain_max"])
    pauses = report["pauses_ms"] or {"n": 0}
    r.need(pauses["n"], "пауз машины в отчёте нет")
    if pauses["n"]:
        numbers = " / ".join(f"{pauses[k]:.1f}" for k in ("p50", "p95", "p99", "max"))
        r.say("паузы машины, мс", f"p50 / p95 / p99 / самая долгая = {numbers}, всего {pauses['n']}")
    share = report["protected_share"]
    r.say("окон без гарантии", f"{report['windows']['count']}, вместе {report['windows']['us'] / 1e6:.1f} с")
    r.say("доля защищённого времени", f"{share:.3f}")
    r.need(share >= SHARE, f"доля защищённого времени {share:.3f}, а нужно {SHARE}")
    growth = report["pool"]["growth"]
    r.say("прирост занятого в пуле, МиБ", growth >> 20)
    most = (relocate + GENERATION) * LAYER
    what = f"{relocate} эпох до переезда и поколение" if relocate else "поколение"
    r.need(growth <= most, f"занятое в пуле выросло на {growth >> 20} МиБ, а {what} — {most >> 20}; A-37")
    if relocate:
        moves(log, r)
    intact(report, r)
    return r


def curve(report):
    """AC-14: у каждой точки — RPS, задержки и трафик в пул. Порогов нет: важно, что числа есть и нагрузка одна."""
    r = Report()
    head(report, r)
    for window in (None, *WINDOWS):
        name = "без защиты" if window is None else f"окно {window} мс"
        found = [p for p in report["points"] if (p["window_ms"] if p["protected"] else None) == window]
        r.need(len(found) == 1, f"{name}: точек {len(found)}, а нужна одна")
        for p in found:
            need = {"rps": "RPS", "p50_us": "p50", "p99_us": "p99"}
            if window is not None:
                need |= {"epochs": "эпох", "pool_mib_s": "трафика в пул"}
            for key, what in need.items():
                r.need(p[key], f"{name}: нет {what}")
            if all(p[key] for key in need):
                line = f"RPS {p['rps']:.0f}, p50 / p99 = {p['p50_us'] / 1e3:.1f} / {p['p99_us'] / 1e3:.1f} мс"
                if window is not None:
                    whole = p["memory_mib"] * p["epochs_per_s"]
                    line += f", в пул {p['pool_mib_s']:.1f} МиБ/с, а вся память каждую эпоху — {whole:.1f} МиБ/с"
                r.say(name, line)
    intact(report, r)
    return r


def main(argv):
    p = argparse.ArgumentParser(description="Вердикты по отчётам lazarus-bench. Код 1 — «Тогда» не выполнено")
    sub = p.add_subparsers(dest="what", required=True)
    for name in ("AC-7", "AC-8", "AC-10", "AC-13", "AC-14"):
        sub.add_parser(name).add_argument("report", help="отчёт, JSON")
    a7 = sub.choices["AC-7"]
    a7.add_argument("control", help="отчёт контрольного прогона, JSON")
    a7.add_argument("--failures", type=int, default=50, help="сколько отказов нужно")
    a7.add_argument("--each", type=int, default=10, help="сколько из них каждого вида")
    a13 = sub.choices["AC-13"]
    a13.add_argument("--minutes", type=float, default=60, help="сколько должна идти нагрузка")
    a13.add_argument("--relocate", type=int, default=0, help="LAZARUS_RELOCATE_EPOCHS контроллера, 0 — выключен")
    a13.add_argument("--events", help="журнал контроллера, строки JSON; нужен, если переезд включён")
    a13.add_argument("--unit", help="чьи события в нём судить")
    a = p.parse_args(argv)

    def read(path):
        with open(path, encoding="utf-8") as f:
            return json.load(f)

    try:
        if a.what == "AC-7":
            r = losses(read(a.report), read(a.control), a.failures, a.each)
        elif a.what == "AC-13":
            log = []
            if a.relocate:
                with open(a.events, encoding="utf-8") as f:
                    log = [e for line in f if (e := json.loads(line))["unit"] == a.unit]
            r = soak(read(a.report), a.minutes, a.relocate, log)
        else:
            r = {"AC-8": links, "AC-10": recovery, "AC-14": curve}[a.what](read(a.report))
    except OSError as why:  # вердикт ложится в публичный results/: путь на машине оператора туда не пишем
        print(f"вывода нет: {os.path.basename(why.filename)}: {why.strerror}")
        return 1
    except (Broken, ValueError, KeyError, TypeError) as why:
        print(f"вывода нет: {why if isinstance(why, Broken) else repr(why)}")
        return 1
    return r.show()


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

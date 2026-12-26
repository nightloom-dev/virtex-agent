#!/usr/bin/env python3
"""Пакеты машины внутри туннеля virtax: фильтр tcpdump на ingress и разбор его вывода.

    tunnel.py filter <адрес воркера>                — что ловить на ingress (machine.sh, ingress_start)
    tunnel.py seen <адрес машины> <пакеты> <stderr> — времена пакетов машины, мкс по часам ingress, по одному в строке

Этим же пользуется e2e/verdict.py. Код 1 — по таким данным вывод сделать нельзя.
"""

import re
import sys

TUNNEL = 6082  # порт UDP, через который virtax 0.1.18 носит пакеты машин между узлами


class Broken(Exception):
    """По таким данным вывод сделать нельзя."""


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


def main(argv):
    try:
        if argv[:1] == ["filter"] and len(argv) == 2:
            print(tunnel_filter(argv[1]))
        elif argv[:1] == ["seen"] and len(argv) == 4:
            with open(argv[2], encoding="utf-8") as wire, open(argv[3], encoding="utf-8") as log:
                for at in tunnelled(wire.read().splitlines(), log.read(), argv[1]):
                    print(at)
        else:
            print("tunnel.py filter <воркер> | seen <машина> <пакеты> <stderr tcpdump>", file=sys.stderr)
            return 2
    except Broken as why:
        print(f"вывода нет: {why}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

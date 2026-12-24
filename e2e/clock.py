"""Расхождение часов двух узлов: вопрос по UDP, в ответе — время того узла.

clock.py serve ПОРТ — отвечать, пока не остановят. clock.py ask АДРЕС ПОРТ — на сколько мкс часы АДРЕСА впереди наших:
из 300 обменов берётся самый быстрый, ошибка не больше половины его длительности. Ждёт до 30 с: python на том узле
запускается через ssh и начинает слушать не сразу. Скрипты шлют файл узлу через ssh.
"""

import socket
import sys
import time


def serve(port):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("", port))
    while True:
        question, who = s.recvfrom(32)
        s.sendto(b"%s %d" % (question, time.time_ns() // 1000), who)


def ask(host, port, count=300, patience=30):
    best = None
    end = time.monotonic() + patience
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.connect((host, port))
        s.settimeout(1)
        while count and time.monotonic() < end:
            sent = time.time_ns() // 1000
            try:
                s.send(b"%d" % sent)
                question, theirs = map(int, s.recv(64).split())
            except OSError:  # тот узел ещё не слушает или пакет пропал
                time.sleep(0.2)
                continue
            back = time.time_ns() // 1000
            if question != sent:  # опоздавший ответ на прошлый вопрос
                continue
            now = (back - sent, theirs - (sent + back) // 2)
            best = min(best, now) if best else now
            count -= 1
    if best is None:
        sys.exit(f"{host}:{port} не отвечает")
    return best[1]


if __name__ == "__main__":
    if sys.argv[1] == "serve":
        serve(int(sys.argv[2]))
    print(ask(sys.argv[2], int(sys.argv[3])))

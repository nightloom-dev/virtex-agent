#!/usr/bin/env python3
"""parallel.py [СКОЛЬКО_РАЗОМ] — все тесты e2e/test_*.py: прогоны сценариев по одному на процесс, остальные — классами.

Прогон на подставном стенде почти всё время ждёт своих процессов, папка и порт у каждого свои, поэтому они идут разом.
Код 1 — тест упал или прогнали не столько тестов, сколько нашли."""

import concurrent.futures
import os
import pathlib
import re
import subprocess
import sys
import unittest

HERE = pathlib.Path(__file__).resolve().parent


def flat(suite):
    for test in suite:
        if isinstance(test, unittest.TestSuite):
            yield from flat(test)
        else:
            yield test


def jobs(tests):
    """Имя для unittest → сколько в нём тестов. Сценарий — потомок Play; модуль, который не загрузился, — тоже тест."""
    found = {}
    for test in tests:
        lone = any(base.__name__ == "Play" for base in type(test).__mro__)
        name = test.id() if lone else test.id().rsplit(".", 1)[0]
        if isinstance(test, unittest.loader._FailedTest):
            name = test.id().rsplit(".", 1)[1]
        found[name] = found.get(name, 0) + 1
    return found


def run(name):
    done = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "-q", name],
        cwd=HERE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    ran = re.findall(r"^Ran (\d+) tests? in ", done.stdout, re.MULTILINE)
    return name, done.returncode, int(ran[-1]) if ran else 0, done.stdout


def main():
    sys.path.insert(0, str(HERE))
    found = jobs(flat(unittest.defaultTestLoader.discover(str(HERE), "test_*.py")))
    many = int(sys.argv[1]) if len(sys.argv) > 1 else os.cpu_count() or 1
    total, failed = 0, []
    with concurrent.futures.ThreadPoolExecutor(many) as pool:
        for name, code, ran, out in pool.map(run, found):
            total += ran
            if code or ran != found[name]:
                failed.append(name)
                print(f"== {name}: код {code}, прогнано {ran} из {found[name]}\n{out}", flush=True)
    print(f"прогнано {total} из {sum(found.values())}" + (f", упали: {' '.join(failed)}" if failed else ""))
    return int(bool(failed) or not found)


if __name__ == "__main__":
    sys.exit(main())

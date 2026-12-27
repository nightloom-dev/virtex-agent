"""Файл результата серии just bench — на английском (A-47): сценарии подставного стенда e2e/test_bench.py, и в
<время>-bench.md и -bench-control.md ищется русская буква.

Из проверки вынуто только то, что за контроллер говорит стенд. Нужны jq, cargo, git; без них тест падает.
"""

import pathlib
import re
import sys
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "e2e"))
import test_bench  # noqa: E402

# Это пишет не обвязка, а стенд за контроллер.
STAND_SAYS = (
    "окно нечем закрыть: машина потеряна в окне без точек, нужен новый Protect",
    "нет резервного воркера",
)


class English(test_bench.BenchRun):
    def written(self, stand, *more, **env):
        """Прогон серии: код и файл серии; русских букв нет ни в нём, ни в файле контроля."""
        files, unlink = {}, pathlib.Path.unlink

        def keep(path, *args, **kwargs):
            if path.parent == self.home / "results":
                files[path.name.split("Z-", 1)[1]] = path.read_text(encoding="utf-8")
            unlink(path, *args, **kwargs)

        with mock.patch.object(pathlib.Path, "unlink", keep):
            code, out = self.bench(stand, *more, **env)
        for name, text in files.items():
            for said in STAND_SAYS:
                text = text.replace(said, "")
            russian = [line for line in text.splitlines() if re.search("[а-яё]", line, re.IGNORECASE)]
            self.assertEqual(russian, [], f"{name}:\n{out}")
        return code, files["bench.md"]

    def check(self, code, parts, stand, *more, **env):
        got, series = self.written(stand, *more, **env)
        self.assertEqual(got, code, series)
        for part in parts:
            self.assertIn(part, series)

    def test_success_and_lost_machine(self):
        header = ["- date: ", "- commit: ", "- hardware worker1: ", "- command: ", "Run label: ", "raw files: "]
        lost = ["machine lost in a full compaction window", "removed everything labelled", "result: success"]
        self.check(0, [*header, "failures: 6, per machine: 3", *lost], test_bench.Bench(failed={2: "FULL"}))

    def test_uncommitted_and_harmless_control(self):
        extra = self.home / "uncommitted"
        extra.write_text("x", encoding="utf-8")
        self.addCleanup(extra.unlink)
        parts = ["(uncommitted changes)", "the verifier has proved nothing", "result: FAILED, code 1"]
        self.check(1, parts, test_bench.Bench(harmless=True), failures=3)

    def test_failed_round(self):
        parts = ["error: protection FAILED: ", "round series-001 interrupted, code 1", "round series-001 failed"]
        self.check(1, parts, test_bench.Bench(failed={2: None}), failures=3)

    def test_stopped_series(self):
        parts = ["three rounds in a row", "no finished rounds, no report", "error: load "]
        self.check(1, parts, test_bench.Bench(shut=True))

    def test_interrupted(self):
        def second(stand):
            if "reboot" in stand.faults:
                stand.script.terminate()

        parts = ["round series-002 interrupted, code 143", "result: FAILED, code 143"]
        self.check(143, parts, test_bench.Bench(on={"reboot worker": second}))


for name in dir(test_bench.BenchRun):  # сценарии самого test_bench.py здесь не повторяем
    if name.startswith("test_") and name not in vars(English):
        setattr(English, name, None)

if __name__ == "__main__":
    unittest.main(defaultTest="English")

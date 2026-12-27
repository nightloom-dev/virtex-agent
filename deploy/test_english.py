"""Файл результата серии just bench — на английском (A-47): сценарии подставного стенда e2e/test_bench.py, и в
<время>-bench.md и -bench-control.md ищется русская буква.

Из проверки вынуто то, что пишут не lib.sh, bench.sh и их обвязка: отчёт и stdout lazarus-bench и то, что за контроллер и
нагрузки говорит стенд. Нужны jq, cargo, git; без них тест падает.
"""

import pathlib
import re
import sys
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "e2e"))
import test_bench  # noqa: E402

# Это пишет не обвязка, а стенд за контроллер и за stderr нагрузки lazarus-bench.
STAND_SAYS = (
    "окно нечем закрыть: машина потеряна в окне без точек, нужен новый Protect",
    "нет резервного воркера",
    "lazarus-bench: не подключились: timed out",
)


class English(test_bench.BenchRun):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        # Всё, что напечатал и написал lazarus-bench report, откладываем: из файла результата это вынимаем.
        cls.reported = cls.home / "stub/reported"
        real = test_bench.TARGET / "debug/lazarus-bench"
        keep = f"""
if [[ $1 == report ]]; then
    code=0
    {real} "$@" >'{cls.reported}.out' || code=$?
    cat '{cls.reported}.out'
    cat '{cls.reported}.out' >>'{cls.reported}'
    [[ ! -s ${{!#}}.md ]] || {{ printf '\\0'; cat "${{!#}}.md"; printf '\\0'; }} >>'{cls.reported}'
    exit "$code"
fi
"""
        stub = cls.home / "stub/lazarus-bench"
        stub.write_text(test_bench.STUB.replace("\n", keep, 1), encoding="utf-8")

    def written(self, stand, *more, **env):
        """Прогон серии: код и файлы результата без того, что в них вставил lazarus-bench."""
        files, unlink = {}, pathlib.Path.unlink

        def keep(path, *args, **kwargs):
            if path.parent == self.home / "results":
                files[path.name.split("Z-", 1)[1]] = path.read_text(encoding="utf-8")
            unlink(path, *args, **kwargs)

        self.reported.unlink(missing_ok=True)
        with mock.patch.object(pathlib.Path, "unlink", keep):
            code, out = self.bench(stand, *more, **env)
        reported = self.reported.read_text(encoding="utf-8") if self.reported.exists() else ""
        series = files["bench.md"]
        for part in filter(str.strip, reported.split("\0")):
            series = series.replace(part, "")
        for said in STAND_SAYS:
            series = series.replace(said, "")
        # Файл контроля целиком строит lazarus-bench: своего в нём только замены вместо адресов.
        control = files.get("bench-control.md", "")
        self.assertEqual(re.findall("<[а-яё]+>", control, re.IGNORECASE), [], control)
        self.assertEqual([line for line in series.splitlines() if re.search("[а-яё]", line, re.IGNORECASE)], [], out)
        return code, series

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

#!/usr/bin/env python3
"""PreToolUse guard: workers must not write protected paths; nobody but a human edits SPEC.md and sources/
(scripts/verify repeats it: protected-paths). A worker writes only inside its own worktree (of `.longhaul/` — only
`.longhaul/tmp/`). Bash: workers and reviewers run nothing in the background (it outlives them and nobody reads it);
nobody removes Docker resources that are not this project's (on your own VPS there may be others)."""
import json
import os
import re
import sys
from pathlib import Path

ROOT = Path(os.environ.get("CLAUDE_PROJECT_DIR") or Path(__file__).resolve().parents[2])
sys.path.insert(0, str(ROOT / "scripts"))
from lhlib import HUMAN_ONLY, config, is_template, under, worker_may_not_write  # noqa: E402

data = json.load(sys.stdin)
inp = data.get("tool_input") or {}
role = data.get("agent_type") or ""
cwd = Path(data.get("cwd") or ROOT)


def deny(msg):
    print(f"Longhaul: {msg}", file=sys.stderr)
    sys.exit(2)


def repo_of(path):
    return next((d for d in [path, *path.parents] if (d / ".git").exists()), None)


if data.get("tool_name") == "Bash":
    cmd = inp.get("command") or ""
    if role in ("worker", "reviewer") and inp.get("run_in_background"):
        deny("воркеру и ревьюеру фоновые команды запрещены: запусти в этом вызове и дождись (timeout до 10 мин).")
    docker = r"(?:^|[;&|(\n]|\bsudo|\bxargs)\s*docker\s+"  # a command, not the word in a text
    if re.search(docker + r"(system|volume|image|container|network|builder)\s+prune\b", cmd) or (
            re.search(docker + r"(container\s+|image\s+|volume\s+|network\s+)?(rm|rmi|kill|stop)\b", cmd)
            and not any(n and n.lower() in cmd.lower() for n in (config()["name"], ROOT.name))):
        deny(f"удалять и останавливать можно только Docker-ресурсы этого проекта (`docker compose …` из его папки или имя с "
             f"`{config()['name'] or ROOT.name}`).")
    sys.exit(0)

target = inp.get("file_path") or inp.get("notebook_path")
if not target or is_template():  # nothing to protect yet
    sys.exit(0)
p = (cwd / target).resolve()
repo = repo_of(p.parent) or ROOT
try:
    rel = p.relative_to(repo.resolve()).as_posix()
except ValueError:
    sys.exit(0)
own = repo_of(cwd.resolve()) if role == "worker" else None
if own and own.resolve() != repo.resolve():
    deny(f"{p} — вне твоей рабочей папки {own}. Воркер читает и пишет только в своей worktree.")
if under(rel, HUMAN_ONLY):
    deny(f"{rel} меняет только человек. Зафиксируй дыру в docs/spec/ASSUMPTIONS.md.")
scratch = own and rel.startswith(".longhaul/tmp/")  # the worker's own temporary files, gitignored
if role in ("worker", "reviewer") and worker_may_not_write(rel) and not scratch:
    deny(f"{rel} — защищённый путь, воркеру только чтение. Нужна правка — задача decision для лида.")
sys.exit(0)

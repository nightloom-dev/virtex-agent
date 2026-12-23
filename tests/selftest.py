#!/usr/bin/env python3
"""Longhaul Solo self-test on the real bd and git: origin is a bare repo in a temp folder, the GitHub API is a fake `gh`.

  python3 tests/selftest.py [state] [flow] [crash] [pack] [ts] [rust]     default: all parts, in parallel processes

state — the copy of the task database in git; flow — worker → review → land; crash — a dead machine, a dead process, an
unreachable origin, people and sessions getting in the way; pack — init, context packs, guard, setup; ts, rust — a
project of each profile: verify green on it and red on each pre-broken example (npm / cargo needed).
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path

HOME = Path(__file__).resolve().parent.parent
PARTS = ["state", "flow", "crash", "pack", "ts", "rust"]
WORK = Path(tempfile.mkdtemp(prefix="longhaul-solo-"))
REAL = Path.home()
ENV = {k: v for k, v in os.environ.items() if not k.startswith(("BEADS_", "BD_", "LONGHAUL_", "CLAUDE_", "GIT_"))}
ENV.update(HOME=str(WORK / "home"), npm_config_cache=str(REAL / ".npm"), CARGO_HOME=os.environ.get("CARGO_HOME", str(REAL / ".cargo")),
           RUSTUP_HOME=os.environ.get("RUSTUP_HOME", str(REAL / ".rustup")), PATH=f"{WORK / 'bin'}:{REAL / '.local/bin'}:{os.environ['PATH']}",
           GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid")
FAILS = []
P = WORK / "proj"
ORIGIN = WORK / "owner" / "demo.git"


def sh(cmd, cwd=None, inp=None, env=None, timeout=900):
    r = subprocess.run(cmd, cwd=cwd or P, env=dict(ENV, **(env or {})), shell=isinstance(cmd, str), input=inp, text=True,
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout)
    return r.returncode, r.stdout


def ok(cmd, **kw):
    rc, out = sh(cmd, **kw)
    assert rc == 0, f"{cmd}\n{out}"
    return out.strip()


def check(name, cond, detail: object = ""):
    print(("  ok   " if cond else "  FAIL ") + name, flush=True)
    if not cond:
        FAILS.append(name)
        print("       " + str(detail)[-1800:].replace("\n", "\n       "), flush=True)


def write(rel, text, root=None):
    f = (root or P) / rel
    f.parent.mkdir(parents=True, exist_ok=True)
    f.write_text(text)


def append(rel, text, root=None):
    f = (root or P) / rel
    f.write_text(f.read_text() + text)


def template(dest):
    """A copy of the template as GitHub makes it: one commit, no history."""
    files = subprocess.run(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"], cwd=HOME,
                           capture_output=True, text=True, check=True).stdout.split("\0")
    for rel in filter(None, files):
        if (HOME / rel).is_file():
            (dest / rel).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(HOME / rel, dest / rel)
    ok("git init -q -b main && git add -A && git commit -qm template", cwd=dest)


def project(profile="ts", install=False):
    (WORK / "home").mkdir(exist_ok=True)
    template(P)
    ok(["git", "init", "-q", "--bare", "-b", "main", str(ORIGIN)], cwd=WORK)
    ok(["git", "remote", "add", "origin", str(ORIGIN)])
    ok("git push -q -u origin main && git checkout -q -b claude/session")  # as a cloud session opens the repo
    write("tz.md", "Сделай {{PROJECT}}.\n", WORK)
    out = ok(["scripts/init", "--name", "demo", "--profile", profile, "--spec", str(WORK / "tz.md"),
              *([] if install else ["--no-install"])])
    if not install:  # the flow does not need a stack: one step that is red only for a+b together
        write(".longhaul/verify.toml", '[[step]]\nname = "test"\nrun = "eval \\"$DURING_VERIFY\\"; ! { test -f src/a.txt && test -f src/b.txt; }"\n')
        write("MODULES", "api src/modules/api/\nweb src/modules/web/\n")
        write(".longhaul/config.toml", (P / ".longhaul/config.toml").read_text().replace('merge = "pr"', 'merge = "push"'))
        ok("git add -A && git commit -qm setup")
    ok("git push -q origin HEAD:main && git fetch -q origin && git checkout -q -B main origin/main")
    return out


def new(title, *args):
    return ok(["bd", "create", title, "--silent", *args]).splitlines()[-1]


def task(tid, cwd=None):
    d = json.loads(ok(["bd", "show", tid, "--json"], cwd=cwd))
    return d[0] if isinstance(d, list) else d


def fake_git(name, body):
    """PATH with a `git` that runs `body` instead ("$REAL" — the real one)."""
    write("git", f"#!/bin/sh\nREAL={shutil.which('git')}\n{body}\n", WORK / name)
    (WORK / name / "git").chmod(0o755)
    return {"PATH": f"{WORK / name}:{ENV['PATH']}"}


def export(cwd=None):
    ok(["bd", "export", "--all", "-o", str(WORK / "e.jsonl")], cwd=cwd)
    return (WORK / "e.jsonl").read_text()


def clone(name):
    ok(["git", "clone", "-q", "--single-branch", str(ORIGIN), str(WORK / name)], cwd=WORK)  # as narrow as a cloud clone may be
    return WORK / name


# ---------- state ----------

def state_cases():
    project()
    count = lambda: ok("git rev-list --count claude/longhaul-state", cwd=ORIGIN)  # noqa: E731
    check("init: дерево чистое, ТЗ слово в слово, шаблонного не осталось", not ok("git status --porcelain")
          and "Сделай {{PROJECT}}." in (P / "docs/spec/SPEC.md").read_text() and not (P / "profiles").exists()
          and not (P / "scripts/init").exists() and "{{" not in (P / "CLAUDE.md").read_text(), ok("git status --porcelain"))
    epic = new("M0: каркас", "-t", "epic")
    t1 = new("первая", "-t", "task", "--parent", epic, "-l", "module:api", "-d", "строка\nещё «ёлочки» \u0085 \u2028 конец")
    t2 = new("вторая", "-t", "task", "--deps", f"blocked-by:{t1}")
    new("M0: демо", "-t", "gate")
    ok(["bd", "comment", t1, "комментарий"])
    ok(["bd", "update", t1, "--status", "review", "--set-metadata", "branch=api/x"])
    ok("scripts/hydrate state --set", inp="где мы сейчас")
    rc, out = sh("scripts/state push")
    check("push: копия в ветке origin", rc == 0 and count() == "1", out)
    n, (rc, out) = count(), sh("scripts/state push")
    check("push без изменений — ни одного нового коммита", rc == 0 and count() == n and "свежая" in out, out)

    b = clone("b")
    rc, out = sh("scripts/state restore", cwd=b)
    check("новая машина: база восстановлена байт в байт, дерево чистое", rc == 0 and export(b) == export()
          and not ok("git status --porcelain", cwd=b), out)
    check("  …STATE тоже", "где мы сейчас" in ok("scripts/hydrate state", cwd=b))

    ok(["bd", "comment", t1, "из A"])
    ok(["bd", "comment", t1, "из B"], cwd=b)
    ok(["bd", "update", t2, "--title", "вторая из B"], cwd=b)
    t3, t4 = new("только в A", "-t", "task"), ok(["bd", "create", "только в B", "-t", "task", "--silent"], cwd=b)
    runs = [subprocess.Popen(["scripts/state", "push"], cwd=d, env=ENV, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            for d in (P, b)]
    outs = [r.communicate(timeout=120)[0] for r in runs]
    ok("scripts/state restore")
    ok("scripts/state push")
    ok("scripts/state restore", cwd=b)
    text = export()
    check("две сессии пушат одновременно: ничего не потеряно, базы сходятся",
          all(r.returncode == 0 for r in runs) and all(s in text for s in (t3, t4, "вторая из B", "из A", "из B")) and text == export(b), outs)

    shutil.rmtree(b / ".beads")
    rc, out = sh("scripts/state restore", cwd=b)
    check("пропала .beads: восстановлена, а не заменена пустой", rc == 0 and export(b) == text, out)
    (b / ".beads" / "longhaul-state").unlink()
    rc, out = sh("scripts/state restore", cwd=b)
    check("недовосстановленная база отложена в сторону, новая — из копии", rc == 0 and export(b) == text
          and len(list(b.glob(".beads.*.old"))) == 1 and not ok("git status --porcelain", cwd=b), out)

    shutil.rmtree(b / ".beads")
    away = ORIGIN.rename(ORIGIN.with_suffix(".away"))
    rc, out = sh("scripts/state restore", cwd=b)
    check("origin не отвечает: пустую базу не создаём, ошибка видна", rc == 1 and not (b / ".beads").exists()
          and "origin не отвечает" in out, out)
    new("без связи", "-t", "task")
    rc, out = sh("scripts/state push --hook")
    st = sh("scripts/hydrate status")[1]
    check("хук Stop без связи: exit 0, сообщение человеку, строка в status", rc == 0 and "systemMessage" in json.loads(out)
          and "Копия задач не сохранена" in st, out + st)
    away.rename(ORIGIN)
    rc, out = sh("scripts/state push --hook")
    check("  …связь вернулась: копия ушла, предупреждение снято", rc == 0 and not out.strip()
          and "Копия задач не сохранена" not in sh("scripts/hydrate status")[1], out)

    env = fake_git("slow", 'case " $* " in *" ls-remote "*) sleep 30;; esac\nexec "$REAL" "$@"')
    text = (P / "scripts/state").read_text()
    write("scripts/state", text.replace("HOOK_LIMIT = 170", "HOOK_LIMIT = 2"))
    rc, out = sh("scripts/state push --hook", env=env)
    write("scripts/state", text)
    check("origin висит: хук сдаётся сам до таймаута и говорит об этом", rc == 0 and "не успел" in out
          and "Копия задач не сохранена" in sh("scripts/hydrate status")[1], out)

    x, y = new("держит", "-t", "task"), new("ждёт", "-t", "task")
    ok(["bd", "dep", "add", y, x])
    env = fake_git("die", '"$REAL" "$@"; rc=$?\ncase " $* " in *" push "*) kill -9 $PPID;; esac\nexit $rc')
    rc, out = sh("scripts/state push", env=env)
    ok(["bd", "dep", "remove", y, x])
    ok("scripts/state push")
    check("push дошёл, а процесс убит: своя же копия не возвращает снятую связь", rc != 0
          and not [d for d in task(y).get("dependencies") or [] if d["id"] == x], out)
    ok("scripts/state restore", cwd=b)
    dup = [ok(["bd", "create", "моя", "-t", "task", "--parent", epic, "--silent"])]
    time.sleep(1.1)  # created_at has seconds
    dup.append(ok(["bd", "create", "чужая", "-t", "task", "--parent", epic, "--silent"], cwd=b))
    ok("scripts/state push", cwd=b)
    rc, out = sh("scripts/state push")
    check("один id у разных задач двух сессий: отказ, обе целы", dup[0] == dup[1] and rc == 1 and "bd rename" in out
          and task(dup[0])["title"] == "моя", out)
    ok(["bd", "rename", dup[0], "demo-mine"])
    ok("scripts/state push")
    check("  …после bd rename в копии обе", {"моя", "чужая"} <= set(re.findall(r'"title":"([^"]+)"', export())), export())

    (P / "profiles").mkdir()
    ok("git update-ref -d refs/heads/claude/longhaul-state", cwd=ORIGIN)
    ok("scripts/state push")
    check("ветку с копией удалили, а в проекте своя папка profiles/: копия создана заново", count() == "1")
    (P / "profiles").rmdir()

    good = ok("git rev-parse claude/longhaul-state", cwd=ORIGIN)
    blob = ok("git hash-object -w --stdin", inp='{"id": "demo-1", "broken', cwd=ORIGIN)
    tree = ok("git mktree", inp=f"100644 blob {blob}\tissues.jsonl\n", cwd=ORIGIN)
    bad = ok(["git", "commit-tree", tree, "-p", good, "-m", "x"], cwd=ORIGIN)
    ok(["git", "update-ref", "refs/heads/claude/longhaul-state", bad], cwd=ORIGIN)
    c = clone("c")
    rc, out = sh("scripts/state restore", cwd=c)
    rc2, out2 = sh("scripts/state push", cwd=c)
    check("битая копия: восстановление падает и не затирает её", rc == 1 and rc2 == 1
          and ok("git rev-parse claude/longhaul-state", cwd=ORIGIN) == bad, out + out2)


# ---------- flow ----------

def worker(tid, name, files, msg=None, root=None):
    """What Claude Code and the worker agent do: an isolated worktree, the pack, edits, a commit, verify, a push."""
    root = root or P
    wt = root / ".claude" / "worktrees" / name
    ok(["git", "worktree", "add", "-q", "-b", f"worktree-{name}", str(wt), "origin/main"], cwd=root)
    pack = ok(["scripts/hydrate", "worker", tid], cwd=wt)
    for rel, text in files.items():
        write(rel, text, wt)
    ok(["git", "add", "-A"], cwd=wt)
    ok(["git", "commit", "-qm", msg or f"{tid}: работа"], cwd=wt)
    ok("git push -q -u origin HEAD", cwd=wt)
    return wt, pack


def approve(tid, root=None):
    wt = Path(ok(["scripts/hydrate", "worktree", tid], cwd=root))
    out = ok(["scripts/hydrate", "review", tid], cwd=wt)
    ok(["scripts/hydrate", "verdict", tid, "approve", ok("git rev-parse HEAD", cwd=wt)], cwd=wt, inp="")
    return out


def on_main(rel, text, msg="чужое"):
    """A commit on origin/main past the project checkout."""
    d = WORK / "side"
    if not d.is_dir():
        clone("side")
    ok("git pull -q --ff-only", cwd=d)
    write(rel, text, d)
    ok(["git", "add", "-A"], cwd=d)
    ok(["git", "commit", "-qm", msg], cwd=d)
    ok("git push -q origin main", cwd=d)


def log():
    return ok("git log --format=%s main", cwd=ORIGIN).splitlines()


def aged(tid, hours):
    """Rewrite updated_at: only an import can."""
    line = next(x for x in export().split("\n") if f'"id":"{tid}"' in x)
    old = (datetime.now(timezone.utc) - timedelta(hours=hours)).strftime("%Y-%m-%dT%H:%M:%SZ")
    write("aged.jsonl", re.sub(r'"updated_at":"[^"]+"', f'"updated_at":"{old}"', line) + "\n", WORK)
    ok(["bd", "import", str(WORK / "aged.jsonl"), "--allow-stale"])


FAKE_GH = r'''#!/usr/bin/env python3
"""GitHub REST for the test: PRs in $GH_STATE, squash merges in the bare origin. $GH_MODE: '', deny, flaky, lost."""
import json, os, re, subprocess, sys
origin, state, mode = os.environ["GH_ORIGIN"], os.environ["GH_STATE"], os.environ.get("GH_MODE", "")
db = json.load(open(state)) if os.path.exists(state) else {"prs": [], "calls": 0}
a = sys.argv[1:]
assert a[0] == "api", "только gh api: GraphQL в облаке закрыт"
method = a[a.index("-X") + 1] if "-X" in a else "GET"
path = next(x for x in a if x.startswith("repos/"))
body = json.load(sys.stdin) if "--input" in a else {}
git = lambda *c: subprocess.run(["git", "-C", origin, *c], check=True, capture_output=True, text=True).stdout.strip()
def out(x, rc=0, err=""):
    json.dump(db, open(state, "w"))
    print(json.dumps(x)); print(err, file=sys.stderr); sys.exit(rc)
assert path.startswith("repos/owner/demo"), path
if method == "GET" and "pulls?" in path:
    head = re.search(r"head=owner:([^&]+)", path)[1]
    out([p for p in db["prs"] if p["head"] == head and not p["merged"]])
if method == "POST" and path.endswith("/pulls"):
    pr = dict(body, number=len(db["prs"]) + 1, merged=False, html_url=f"https://github.com/owner/demo/pull/{len(db['prs']) + 1}")
    db["prs"].append(pr); out(pr)
pr = db["prs"][int(re.search(r"/pulls/(\d+)", path)[1]) - 1]
if method == "GET":
    out(pr)
db["calls"] += 1
if mode == "deny":
    out({"message": "Resource not accessible by integration"}, 1, "gh: Resource not accessible (HTTP 403)")
if mode == "flaky" and db["calls"] % 2:
    out({"message": "Base branch was modified"}, 1, "gh: Base branch was modified (HTTP 405)")
if os.environ.get("GH_DURING"):
    subprocess.run(os.environ["GH_DURING"], shell=True, check=True)
assert git("rev-parse", pr["head"]) == body["sha"], "HEAD не тот"
c = git("commit-tree", body["sha"] + "^{tree}", "-p", "main", "-m", body["commit_title"])
git("update-ref", "refs/heads/main", c)
pr["merged"] = True
out({"merged": True, "sha": c}, *((1, "gh: connection reset") if mode == "lost" else ()))
'''


def flow_cases():
    project()
    api = lambda title: new(title, "-t", "task", "-l", "module:api")  # noqa: E731
    t = api("добавить сложение")
    ok(["bd", "update", t, "-s", "in_progress", "--if-status", "open"])
    rc, out = sh(["bd", "update", t, "-s", "in_progress", "--if-status", "open"])
    check("вторая попытка взять ту же задачу → exit 13", rc == 13, out)
    wt, pack = worker(t, "w1", {"src/modules/api/add.ts": "export const add = 1;\n"})
    check("воркер: worktree на ветке api/<id> от main, ветка записана в задачу, пакет с карточкой",
          ok("git rev-parse --abbrev-ref HEAD", cwd=wt) == f"api/{t}" and task(t)["metadata"]["branch"] == f"api/{t}"
          and "добавить сложение" in pack and "src/modules/api/" in pack and "Самопроверка" in pack, pack[:1500])
    rc, out = sh(["scripts/land", t])
    check("land без ревью — отказ", rc == 1 and "ревью не на этот коммит" in out, out)
    rc, out = sh(["scripts/hydrate", "review", t])
    check("review не в той ветке — отказ, статус не тронут", rc == 2 and task(t)["status"] == "in_progress", out)
    out = approve(t)
    check("review: протокол, дифф, рабочая папка", "add = 1" in out and "Чек-лист" in out and f"cd {wt}" in out, out[:1500])
    write("src/modules/api/dirty.ts", "x", wt)
    rc, out = sh(["scripts/land", t])
    check("land с незакоммиченным — отказ", rc == 1 and "незакоммиченное" in out, out)
    (wt / "src/modules/api/dirty.ts").unlink()
    rc, out = sh(["scripts/land", t], cwd=wt)  # from the very worktree it removes
    heads = ok("git for-each-ref --format='%(refname:short)' refs/heads", cwd=ORIGIN)
    check("land: один squash-коммит на main, задача закрыта, worktree и ветки убраны, main подтянут",
          rc == 0 and log()[0] == f"{t}: добавить сложение" and task(t)["status"] == "closed" and not wt.exists()
          and f"api/{t}" not in heads and (P / "src/modules/api/add.ts").is_file(), out + heads)
    copy = ok("git show claude/longhaul-state:issues.jsonl", cwd=ORIGIN)
    check("  …копия задач уже с закрытой задачей", any(f'"id":"{t}"' in x and '"status":"closed"' in x for x in copy.split("\n")))

    t = api("отстала от main")
    worker(t, "w2", {"src/modules/api/two.ts": "2\n"})
    approve(t)
    on_main("README.md", "другое\n")
    rc, out = sh(["scripts/land", t])
    check("main ушёл вперёд: rebase, verify на результате, approve перенесён", rc == 0 and "rebase:" in out
          and log()[:2] == [f"{t}: отстала от main", "чужое"], out)

    t = api("ломается вместе с main")
    wt, _ = worker(t, "w3", {"src/a.txt": "a\n"})
    approve(t)
    on_main("src/b.txt", "b\n")
    before = log()
    rc, out = sh(["scripts/land", t])
    check("после rebase verify красный: main не тронут, задача — воркеру", rc == 1 and "verify красный" in out and log() == before
          and task(t)["status"] == "in_progress" and task(t)["metadata"]["review"] == "verify-red", out)

    t = api("конфликт")
    wt, _ = worker(t, "w4", {"src/shared.txt": "воркер\n"})
    approve(t)
    on_main("src/shared.txt", "main\n")
    rc, out = sh(["scripts/land", t])
    check("конфликт с main: rebase отменён, задача — воркеру", rc == 1 and "конфликтует" in out and task(t)["status"] == "in_progress"
          and not ok("git status --porcelain", cwd=wt) and ok("git rev-parse --abbrev-ref HEAD", cwd=wt) == f"api/{t}", out)

    base = [f"строка {i}\n" for i in range(9)]
    on_main("src/list.txt", "".join(base))
    ok("git fetch -q origin")
    t = api("соседние строки")
    worker(t, "w5", {"src/list.txt": "".join(base[:4] + ["воркер\n"] + base[5:])})
    approve(t)
    on_main("src/list.txt", "".join(base[:1] + ["main\n"] + base[2:]))
    rc, out = sh(["scripts/land", t])
    check("rebase прошёл, но патч изменился: снова ревью", rc == 1 and "нужно ревью" in out and task(t)["status"] == "review", out)
    out = approve(t)
    rc, land = sh(["scripts/land", t])
    check("  …ревьюер видит только отличие от одобренного, потом сажается", "Патч уже одобрен" in out and rc == 0, out[-3000:] + land)

    t = api("с возвратом")
    wt, _ = worker(t, "w6", {"src/modules/api/x.ts": "плохо\n"})
    ok(["scripts/hydrate", "review", t], cwd=wt)
    head = ok("git rev-parse HEAD", cwd=wt)
    rc, out = sh(["scripts/hydrate", "verdict", t, "reject", head], cwd=wt, inp="")
    check("reject без замечаний — отказ", rc == 2, out)
    notes = "- тесты: x.ts:1 — нет теста\n- хвост: вынести разбор даты в общий модуль\n"
    out = ok(["scripts/hydrate", "verdict", t, "reject", head[:10]], cwd=wt, inp=notes)
    tails = json.loads(ok("bd list --label review-tail --json"))
    check("reject: задача в работе, замечания в bd, хвост — отдельной задачей", task(t)["status"] == "in_progress" and len(tails) == 1
          and tails[0]["labels"] and "нет теста" in ok(["bd", "comments", t]), out)
    wt2, pack = worker(t, "w7", {"src/modules/api/x.ts": "хорошо\n"})
    check("новый воркер на той же ветке: старая worktree снята, прошлые коммиты на месте", not wt.exists()
          and "коммит(ов) прошлых раундов" in pack and ok("git rev-list --count origin/main..HEAD", cwd=wt2) == "2", pack[:800])
    out = ok(["scripts/hydrate", "review", t], cwd=wt2)
    check("повторное ревью — только изменения после reject", "Повторное ревью" in out and "-плохо" in out and "+хорошо" in out, out[-2500:])
    out = ok(["scripts/hydrate", "verdict", t, "reject", ok("git rev-parse HEAD", cwd=wt2)], cwd=wt2, inp=notes)
    check("второй reject — к лиду, хвост не задвоен", "второй reject" in out
          and len(json.loads(ok("bd list --label review-tail --json"))) == 1, out)
    write("src/modules/api/wip.ts", "x", wt2)
    ok(["git", "worktree", "add", "-q", "-b", "worktree-w8", str(P / ".claude/worktrees/w8"), "origin/main"])
    rc, out = sh(["scripts/hydrate", "worker", t], cwd=P / ".claude/worktrees/w8")
    check("в старой worktree незакоммиченное — новый воркер её не сносит", rc == 2 and (wt2 / "src/modules/api/wip.ts").is_file(), out)

    lead = new("правка лида", "-t", "chore", "-l", "lead")
    ok(f"git fetch -q origin main && git checkout -q -b lead/{lead} origin/main")
    write("src/skeleton.ts", "строка\n" * 30)
    ok(["git", "add", "-A"])
    ok(["git", "commit", "-qm", f"{lead}: скелет"])
    rc, out = sh(["scripts/land", lead])
    rc2, out2 = sh(["scripts/land", lead, "--no-review", "скелет M0"])
    check("код лида: 30 строк без ревью — отказ; с причиной — на main, checkout снова на main", rc == 1 and "30 строк" in out
          and rc2 == 0 and ok("git rev-parse --abbrev-ref HEAD") == "main" and "скелет M0" in ok(["bd", "comments", lead])
          and (P / "src/skeleton.ts").is_file(), out + out2)

    # the GitHub way
    (WORK / "bin").mkdir(exist_ok=True)
    write("gh", FAKE_GH, WORK / "bin")
    (WORK / "bin/gh").chmod(0o755)
    gh = dict(GH_ORIGIN=str(ORIGIN), GH_STATE=str(WORK / "gh.json"))
    write(".longhaul/config.toml", (P / ".longhaul/config.toml").read_text().replace('merge = "push"', 'merge = "pr"'))
    ok("git commit -qam 'merge = pr' && git push -q origin main")
    t = api("через PR")
    worker(t, "w9", {"src/modules/api/pr.ts": "1\n"})
    approve(t)
    before = log()
    rc, out = sh(["scripts/land", t], env=dict(gh, GH_MODE="deny"))
    check("GitHub не даёт мержить: main не тронут, задача одобрена, причина названа", rc == 1 and "HTTP 403" in out
          and task(t)["status"] == "approved" and log() == before, out)
    rc, out = sh(["scripts/land", t], env=dict(gh, GH_MODE="flaky"))
    prs = json.loads((WORK / "gh.json").read_text())["prs"]
    check("повтор: тот же PR, 405 сразу после push пережит, squash, задача закрыта", rc == 0 and len(prs) == 1
          and log()[0] == f"{t}: через PR (#1)" and task(t)["status"] == "closed" and task(t)["metadata"]["pr"].endswith("/pull/1"), out)
    t = api("ответ потерян")
    worker(t, "w10", {"src/modules/api/lost.ts": "1\n"})
    approve(t)
    rc, out = sh(["scripts/land", t], env=dict(gh, GH_MODE="lost"))
    check("мерж прошёл, ответ потерян: задача закрыта, второй мерж не делается", rc == 0 and task(t)["status"] == "closed"
          and sum(t in x for x in log()) == 1, out)

    hold = new("решение", "-t", "decision")
    t = api("ждёт решения")
    worker(t, "w11", {"src/modules/api/hold.ts": "1\n"})
    approve(t)
    ok(["bd", "dep", "add", t, hold])
    before = log()
    rc, out = sh(["scripts/land", t], env=gh)
    check("открытый блокер: main не тронут", rc == 1 and hold in out and log() == before, out)
    ok(["bd", "close", hold, "--reason", "да"])
    wt = P / ".claude/worktrees/w11"
    rc, out = sh(["scripts/land", t], env=dict(gh, GH_DURING=f"cd {wt} && echo 2 > late.ts && git add -A && git commit -qm late"))
    check("коммит в worktree во время мержа: ветка и worktree оставлены", rc == 0 and task(t)["status"] == "closed"
          and (wt / "late.ts").is_file() and ok("git rev-parse --abbrev-ref HEAD", cwd=wt) == f"api/{t}", out)


# ---------- crash ----------

def crash_cases():
    project()
    api = lambda title: new(title, "-t", "task", "-l", "module:api")  # noqa: E731
    gh = {}

    # what dies with the machine
    done, cut, human = api("смержена, но не закрыта"), api("посадка прервана"), api("смержил человек")
    for n, x in enumerate((done, cut, human)):
        worker(x, f"s{n}", {f"src/modules/api/s{n}.ts": "1\n"})
        approve(x)
    on_main("src/modules/api/s0.ts", "1\n", f"{done}: смержена")
    on_main("src/modules/api/s2.ts", "1\n", f"{human}: смержил человек (#9)")
    ok(["bd", "update", done, "--status", "merging"])
    ok(["bd", "update", cut, "--status", "merging"])
    out = ok("scripts/hydrate sync")
    check("сверка: смерженное закрыто, прерванная посадка → approved", [task(x)["status"] for x in (done, cut, human)]
          == ["closed", "approved", "closed"], out)

    pushed, lost, alive = api("воркер запушил и умер"), api("ничего не запушено"), api("воркер жив")
    worker(pushed, "d1", {"src/modules/api/p.ts": "1\n"})
    worker(alive, "d2", {"src/modules/api/al.ts": "1\n"})
    ok(["bd", "update", lost, "--set-metadata", f"branch=api/{lost}"])
    for x in (pushed, lost, alive):
        ok(["bd", "update", x, "-s", "in_progress"])
        aged(x, 3)
    ok(["git", "worktree", "remove", "--force", str(P / ".claude/worktrees/d1")])
    ok(["git", "branch", "-qD", f"api/{pushed}"])
    out = ok("scripts/hydrate sync")
    check("задачи погибших воркеров — в очередь: с веткой origin или с нуля; у живой worktree — не тронута",
          [task(x)["status"] for x in (pushed, lost, alive)] == ["open", "open", "in_progress"]
          and task(pushed)["metadata"]["branch"] == f"api/{pushed}" and "branch" not in (task(lost).get("metadata") or {}), out)
    ok("scripts/state push")
    m = clone("m")  # a rebuilt VM: the clone knows only main
    ok("scripts/state restore", cwd=m)
    rc, out = sh(["scripts/land", cut], cwd=m)
    check("новая машина: одобренная задача сажается с ветки origin", rc == 0 and task(cut, m)["status"] == "closed", out)
    wt, pack = worker(pushed, "n1", {"src/modules/api/p2.ts": "2\n"}, root=m)
    check("новая машина: воркер продолжает запушенную ветку", "коммит(ов) прошлых раундов" in pack
          and ok("git rev-list --count origin/main..HEAD", cwd=wt) == "2", pack[:800])

    interference(api)
    ok("scripts/state restore")
    left = ok("git for-each-ref --format='%(refname:short)' refs/heads").split()
    dry = ok("scripts/hydrate gc --dry-run")
    ok("scripts/hydrate gc")
    now = ok("git for-each-ref --format='%(refname:short)' refs/heads").split()
    check("gc: убраны посаженное и пустые ветки; несмерженная работа и её worktree — на месте", f"api/{done}" in left
          and f"api/{done}" not in now and "worktree-s0" not in now and f"api/{alive}" in now
          and (P / ".claude/worktrees/d2").is_dir() and "main" in now, dry + str(now))


def interference(api):
    """People, other sessions and the network between the approve and the merge."""
    t = api("main ушёл во время verify")
    worker(t, "i1", {"src/modules/api/i1.ts": "1\n"})
    approve(t)
    clone("human")
    move = f"cd {WORK / 'human'} && echo правка >> docs/spec/SPEC.md && git commit -qam ТЗ && git push -q origin main && cd {P} && git fetch -q origin"
    rc, out = sh(["scripts/land", t], env={"DURING_VERIFY": f"({move})"})
    rc2, out2 = sh(["scripts/land", t])
    check("main ушёл вперёд во время verify: отказ, со второго раза сажается, правка человека цела", rc == 1 and "вперёд" in out
          and rc2 == 0 and "правка" in ok("git show main:docs/spec/SPEC.md", cwd=ORIGIN), out + out2)

    t = api("посажена, land убит до закрытия")
    worker(t, "i2", {"src/modules/api/i2.ts": "1\n"})
    approve(t)
    on_main("src/modules/api/i2.ts", "1\n", f"{t}: посажена")
    before = log()
    rc, out = sh(["scripts/land", t])
    check("повторный land уже посаженной задачи: закрыта, без второго мержа", rc == 0 and task(t)["status"] == "closed"
          and log() == before, out)

    merged, rebased, again = api("merge commit"), api("rebase and merge"), api("второй раунд")
    for n, x in enumerate((merged, rebased, again)):
        wt, _ = worker(x, f"m{n}", {f"src/modules/api/m{n}.ts": "1\n"})
        write(f"src/modules/api/m{n}b.ts", "2\n", wt)
        ok(["git", "add", "-A"], cwd=wt)
        ok(["git", "commit", "-qm", f"{x}: ещё"], cwd=wt)
        ok("git push -q origin HEAD", cwd=wt)
        approve(x)
    on_main("docs/note.md", "x\n", f"{again}: первый раунд")  # landed long ago, then reopened
    side = WORK / "side"
    ok(f"git fetch -q origin '+refs/heads/*:refs/remotes/origin/*' && git merge -q --no-ff -m 'Merge pull request #7' origin/api/{merged}"
       f" && git cherry-pick origin/main..origin/api/{rebased} && git push -q origin main", cwd=side)
    ok(["git", "worktree", "remove", "--force", str(P / ".claude/worktrees/m2")])
    ok(["git", "branch", "-qD", f"api/{again}"])
    out = ok("scripts/hydrate sync")
    check("человек смержил PR кнопкой merge или rebase: закрыты; второй раунд с веткой на origin — нет",
          [task(x)["status"] for x in (merged, rebased, again)] == ["closed", "closed", "approved"], out)

    t = api("чужие коммиты в ветке")
    worker(t, "i3", {"src/modules/api/i3.ts": "1\n"})
    approve(t)
    h = WORK / "human"
    ok(f"git fetch -q origin api/{t} && git checkout -q FETCH_HEAD && echo 2 >> src/modules/api/i3.ts && git commit -qam human"
       f" && git push -q origin HEAD:refs/heads/api/{t}", cwd=h)
    theirs = ok("git rev-parse HEAD", cwd=h)
    ok("git fetch -q origin")
    rc, out = sh(["scripts/land", t])
    check("человек дописал коммит в ветку PR: land его не затирает", rc == 1 and "чужие коммиты" in out
          and ok(f"git rev-parse api/{t}", cwd=ORIGIN) == theirs, out)

    t = api("только отступ")
    wt, _ = worker(t, "i4", {"src/modules/api/i4.py": "if x:\n    a()\n    drop()\n"})
    approve(t)
    write("src/modules/api/i4.py", "if x:\n    a()\ndrop()\n", wt)
    ok("git commit -qa --amend --no-edit", cwd=wt)
    rc, out = sh(["scripts/land", t])
    check("после approve изменился только отступ: нужно ревью", rc == 1 and "ревью не на этот коммит" in out, out)

    far, held = api("ветка только на origin"), api("прошлый воркер убит")
    for n, x in enumerate((far, held)):
        worker(x, f"f{n}", {f"src/modules/api/f{n}.ts": "1\n"})
        approve(x)
        aged(x, 3)
    ok(["git", "worktree", "remove", "--force", str(P / ".claude/worktrees/f0")])
    ok(["git", "branch", "-qD", f"api/{far}"])
    ok(["git", "worktree", "lock", str(P / ".claude/worktrees/f1")])
    ok(["git", "worktree", "add", "-q", "-b", "worktree-f2", str(P / ".claude/worktrees/f2"), "origin/main"])
    away = ORIGIN.rename(ORIGIN.with_suffix(".away"))
    out = ok("scripts/hydrate sync")
    rc, out2 = sh(["scripts/hydrate", "worker", far], cwd=P / ".claude/worktrees/f2")
    away.rename(ORIGIN)
    check("origin не отвечает: approve цел, воркер не начинает ветку заново", task(far)["status"] == "approved" and "отложена" in out
          and task(far)["metadata"]["review"] == "approved" and rc == 2 and "origin не отвечает" in out2, out + out2)
    pack = ok(["scripts/hydrate", "worker", held], cwd=P / ".claude/worktrees/f2")
    check("заблокированная worktree погибшего агента не мешает новому", "ты уже на ней" in pack, pack[:600])

    s = WORK / "shallow"
    ok(["git", "clone", "-q", "--depth", "1", f"file://{ORIGIN}", str(s)], cwd=WORK)
    ok("scripts/state push")
    ok("scripts/state restore", cwd=s)
    wt = Path(ok(["scripts/hydrate", "worktree", far], cwd=s))
    out = ok(["scripts/hydrate", "review", far], cwd=wt)
    check("мелкий клон: ревьюер видит настоящий дифф", "f0.ts" in out and "(отличий нет)" not in out, out[-1500:])

    on_main("docs/note.md", "y\n")
    runs = [subprocess.Popen(["python3", "-c", "import lhlib, sys; sys.exit(not lhlib.fetch('main'))"], cwd=P / "scripts", env=ENV) for _ in range(6)]
    check("несколько агентов скачивают main одновременно: никто не падает", not any(r.wait(60) for r in runs))


# ---------- pack ----------

def pack_cases():
    raw = WORK / "raw"
    raw.mkdir()
    template(raw)
    (WORK / "home").mkdir(exist_ok=True)
    envf = WORK / "claude.env"
    out = ok([str(raw / ".claude/hooks/session-start.sh")], cwd=raw, env={"CLAUDE_PROJECT_DIR": str(raw), "CLAUDE_ENV_FILE": str(envf)})
    rc, push = sh(["scripts/state", "push", "--hook"], cwd=raw)
    check("в самом шаблоне: хук подсказывает scripts/init, копия задач молчит", "scripts/init --name" in out and rc == 0
          and not push and not (raw / ".beads").exists() and ".local/bin" in envf.read_text(), out + push)
    rc, out = sh(["scripts/init", "--name", "demo", "--profile", "go"], cwd=raw)
    check("init с неверным профилем ничего не меняет", rc != 0 and not ok("git status --porcelain", cwd=raw), out)
    write("tz.md", "ТЗ", raw)
    rc, out = sh(["scripts/init", "--name", "demo", "--spec", "tz.md", "--no-install"], cwd=raw)
    check("ТЗ внутри папки шаблона: отказ, файл цел", rc != 0 and "tz.md" in out and (raw / "tz.md").is_file(), out)
    (raw / "tz.md").unlink()
    write(".git/hooks/pre-commit", "#!/bin/sh\nexit 1\n", raw)
    (raw / ".git/hooks/pre-commit").chmod(0o755)
    rc, out = sh(["scripts/init", "--name", "demo", "--no-install"], cwd=raw)
    check("init упал на последнем шаге: папка снова чистый шаблон", rc != 0 and (raw / "scripts/init").is_file()
          and (raw / "profiles").is_dir() and not (raw / ".beads").exists() and not ok("git status --porcelain", cwd=raw), out)

    project()
    out = ok([str(P / ".claude/hooks/session-start.sh")], env={"CLAUDE_PROJECT_DIR": str(P), "CLAUDE_ENV_FILE": str(envf)})
    check("SessionStart: пакет лида, env для bd", "Ты — лид" in out and "M0: Архитектура" in out and "BEADS_ACTOR=lead" in envf.read_text()
          and len(out) < 10000, out[:1500])
    for i in range(3, 60):
        write(f"docs/architecture/adr/{i:04d}-x.md", f"# ADR-{i:04d}: Решение номер {i} про что-то длинное\n\n- Статус: accepted\n")
    for i in range(12):
        x = new(f"Задача {i} с очень длинным названием " + "слово " * 25, "-t", "task", "-l", "module:api")
        ok(["bd", "update", x, "-s", "in_progress"])
    ok("scripts/hydrate state --set", inp="строка состояния\n" * 200)
    out = ok("scripts/hydrate lead")
    check(f"пакет лида в бюджете ({len(out)} ≤ 9300), полный — в файле", len(out) <= 9300 and "обрезано" in out
          and len((P / ".longhaul/tmp/pack-lead.md").read_text()) > len(out), out[-600:])
    rc, out = sh("scripts/hydrate state --set", inp="x" * 5000)
    rc2, _ = sh("scripts/hydrate state --set", inp="")
    check("state --set: больше лимита и пустой — отказ, старый цел", rc == 1 and rc2 == 1 and "строка состояния" in ok("scripts/hydrate state"), out)
    q, d, g = new("Какой домен?", "-t", "task", "-l", "human"), new("Выбор БД", "-t", "decision"), new("M0: демо", "-t", "gate")
    out = ok("scripts/hydrate status")
    ready = out.split("Готово воркерам")[-1]
    check("status: вопрос и гейт — человеку, decision — лиду, в очереди воркеров их нет", all(x in out for x in (q, d, g))
          and not any(x in ready for x in (q, d, g)), out)
    ok("scripts/hydrate --snapshot")
    check("снимок перед компактом — в пакете лида, git его не видит", "в работе:" in (P / ".longhaul/tmp/snapshot.md").read_text()
          and "snapshot" not in ok("git status --porcelain"))
    shutil.move(P / ".beads", WORK / "beads")
    out = sh("scripts/hydrate lead")[1]
    check("базы нет: пакет говорит об этом, а не «задач нет» и не «начни с фазы 0»", "База задач недоступна" in out
          and "Фаза 0" not in out, out[:2500])
    shutil.move(WORK / "beads", P / ".beads")

    write("docs/spec/BIG.md", "# Док\n\n## §4.13 Атрибуция\nлого CoinGecko\n\n## §4.14 Другое\nне нужно\n")
    x = new("с чтением", "-t", "task", "-l", "module:api", "-d", "Сделать.\nread: docs/spec/BIG.md#4.13, CLAUDE.md:1-1, nope.md")
    out = ok(["scripts/hydrate", "worker", x])
    check("read: вставлены ровно нужные куски; в основном checkout ветка не меняется", "лого CoinGecko" in out and "не нужно" not in out
          and "(нет файла)" in out and "основной checkout" in out and ok("git rev-parse --abbrev-ref HEAD") == "main", out[:3000])
    write("docs/spec/N.md", "# ТЗ 2026\nобложка\n\n## 4.10 Экспорт\nвыгрузка\n\n## 4.1 Вход\nпароль\n```sh\n# комментарий\nлогин\n```\nпосле кода\n\n"
          "## 2 Роли\nадмин\n")
    x = new("точные разделы", "-t", "task", "-l", "module:api", "-d", "read: `docs/spec/N.md#4.1`, `docs/spec/N.md#2`")
    out = ok(["scripts/hydrate", "worker", x]).split("## Что прочитать")[1].split("## Модуль")[0]
    check("read: 4.1 — не 4.10, 2 — не 2026, `#` в блоке кода — не заголовок", all(s in out for s in ("пароль", "после кода", "админ"))
          and not any(s in out for s in ("выгрузка", "обложка", "не найден")), out)
    write("docs/spec/LONG.md", "# Л\n\n" + "## 1 Длинный\n" + "строка требований\n" * 1500)
    x = new("длинный пакет", "-t", "task", "-l", "module:api", "-d", "read: docs/spec/LONG.md, docs/spec/LONG.md#1, docs/spec/LONG.md:1-400")
    out = ok(["scripts/hydrate", "worker", x])
    f = Path(re.search(r"Read `([^`]+)` с строки (\d+)", out)[1])
    check("пакет больше вывода Bash: начало с протоколом и где дочитать", len(out.encode()) < 25000 and "# Роль: воркер" in out
          and "Самопроверка до отчёта" in f.read_text() and "Самопроверка до отчёта" not in out, out[-600:])
    rc, out = sh(["scripts/hydrate", "worker", q])
    check("задача без модуля воркеру не выдаётся", rc == 2, out)
    write("docs/spec/ACCEPTANCE.md", "### AC-1: a\n### AC-2: b\n<!-- AC-9 -->\n")
    ok("git add -A && git commit -qm docs && git push -q origin main")
    new("M1: вход", "-t", "epic", "-d", "AC-1")
    rc, out = sh("scripts/hydrate coverage")
    check("coverage: AC-1 в эпике, AC-2 нигде", rc == 1 and "- AC-2" in out and "- AC-1" not in out and "AC-9" not in out, out)
    verify_cases()

    guard_cases()
    env = dict(PATH=f"{WORK / 'fake'}:/usr/bin:/bin")
    write("curl", "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -o ] && echo junk > \"$2\"; shift; done\n", WORK / "fake")
    (WORK / "fake/curl").chmod(0o755)
    if not shutil.which("bd", path=env["PATH"]):
        rc, out = sh("scripts/setup", env=env)
        check("setup: подменённый архив не ставится", rc == 0 and "bd не установлен" in out and not (WORK / "home/.local/bin/bd").exists(), out)


def verify_cases():
    for rel in ("src/modules/web/util.ts", "docs/architecture/contracts/Заказы.md", "docs/spec/sources/ТЗ.md"):
        write(rel, "строка\n" * 20)
    write(".longhaul/verify.toml", (P / ".longhaul/verify.toml").read_text() + '\n[[step]]\nname = "dup"\nrun = "eval \\"$DUP\\""\nreport = ".longhaul/tmp/r.json"\nformat = "jscpd"\n')
    ok("git add -A && git commit -qm base && git push -q origin main")
    case("воркер перенёс чужой файл к себе", W, lambda: ok("mkdir -p src/modules/api && git mv src/modules/web/util.ts src/modules/api/ && git commit -qm x"),
         "modules", "modules")
    case("воркер правит контракт с кириллицей в имени", W, lambda: append("docs/architecture/contracts/Заказы.md", "x\n"),
         "protected-paths", "protected-paths")
    case("лид удаляет исходник ТЗ с кириллицей в имени", "lead/demo-abc2", lambda: ok("git rm -q docs/spec/sources/ТЗ.md"),
         "protected-paths", "protected-paths")
    write(".longhaul/tmp/r.json", '{"duplicates": []}')  # the report of an earlier run
    rc, out = sh("scripts/verify --only dup", env={"DUP": "exit 1"})
    rc2, out2 = sh("scripts/verify --only dup", env={"DUP": "echo '{}' > .longhaul/tmp/r.json"})
    check("инструмент не отработал — красный, а не «находок нет»", rc == 1 and "отчёта нет" in out and rc2 == 0, out + out2)
    ok("git checkout -q --orphan lost && git commit -qm lost")
    rc, out = sh("scripts/verify --only modules")
    check("нет общей базы с main — красный", rc == 1 and "нет общей базы" in out, out)
    ok("git checkout -q -f main && git branch -qD lost")


def guard_cases():
    wt = P / ".claude" / "worktrees" / "g"
    ok(["git", "worktree", "add", "-q", "-b", "api/demo-abc1", str(wt), "main"])

    def hook(role, cwd, tool, **inp):
        return sh(["python3", str(P / ".claude/hooks/guard.py")], env={"CLAUDE_PROJECT_DIR": str(P)},
                  inp=json.dumps({"tool_name": tool, "agent_type": role, "cwd": str(cwd), "tool_input": inp}))[0]
    bad = []
    for role, cwd, path, want in [
            ("worker", wt, "src/modules/api/x.ts", 0), ("worker", wt, str(P / "src/modules/api/x.ts"), 2),
            ("worker", wt, "docs/spec/SPEC.md", 2), ("worker", wt, "scripts/verify", 2), ("worker", wt, "src/new/deep/x.ts", 0),
            ("worker", wt, ".longhaul/tmp/n.md", 0), ("worker", wt, ".longhaul/tmp/../config.toml", 2), ("worker", wt, "MODULES", 2),
            (None, P, "docs/spec/SPEC.md", 2), (None, P, "docs/spec/sources/x.md", 2), (None, P, "docs/spec/ACCEPTANCE.md", 0),
            (None, P, "/tmp/x.md", 0)]:
        if hook(role, cwd, "Write", file_path=path) != want:
            bad.append((role, path, want))
    for role, cmd, bg, want in [("worker", "npm run dev", True, 2), (None, "scripts/land x", True, 0), ("worker", "npm test", False, 0),
                                (None, "docker system prune -af", False, 2), (None, "docker rm -f other-pg", False, 2),
                                (None, "cd x && docker container rm -f other-pg", False, 2),
                                (None, 'bd comment x "после docker stop всё ок"', False, 0),
                                (None, "docker rm -f demo-pg", False, 0), (None, "docker compose down", False, 0)]:
        if hook(role, wt if role else P, "Bash", command=cmd, run_in_background=bg) != want:
            bad.append((role, cmd, want))
    check("guard: воркер — только своя worktree и незащищённые пути; ТЗ — только человек; чужой Docker — нет", not bad, bad)


# ---------- profiles ----------

def case(name, branch, mutate, red, only):
    ok(["git", "checkout", "-q", "-b", branch])
    mutate()
    rc, out = sh(f"scripts/verify --only {only}")
    check(f"{name} → " + ("красный: " + red if red else "зелёный"), rc != 0 and f"✗ {red}" in out if red else rc == 0, out)
    ok(f"git checkout -q -f main && git clean -qfd && git branch -qD {branch}")


W = "api/demo-abc1"


def baseline():
    rc, out = sh("scripts/verify && git add -A && git commit -qm baseline && git push -q origin main && scripts/verify")
    check("свежий проект с двумя модулями — полный verify зелёный", rc == 0, out)
    rc, out = sh("scripts/verify")
    check("  …повтор на том же коммите — из кэша", rc == 0 and "кэш" in out, out)


def ts_cases():
    project("ts", install=True)
    write("MODULES", "api src/modules/api/ tests/api/\nweb src/modules/web/ tests/web/\n")
    write("src/modules/api/index.ts", "import type { ModuleName } from '../../contracts/index';\n\n"
          "export const name: ModuleName = 'api';\nexport const add = (a: number, b: number): number => a + b;\n")
    write("src/modules/web/index.ts", "export const title = 'web';\n")
    imp = "import { expect, test } from 'vitest';\nimport { add, name } from '../../src/modules/api/index';\n\n"
    write("tests/api/api.test.ts", imp + "test('add', () => expect(add(1, 2)).toBe(3));\ntest('name', () => expect(name).toBe('api'));\n")
    baseline()
    idx, one = "src/modules/api/index.ts", "import { expect, test } from 'vitest';\nimport { add } from '../../src/modules/api/index';\n" \
        "test('add', () => expect(add(1, 2)).toBe(3));\n"
    case("честная правка воркера", W, lambda: append(idx, "export const two = 2;\n"), "", "build,lint,arch,modules,protected-paths,diff-size")
    case("импорт чужого модуля в обход контрактов", W, lambda: append(idx, "export { title } from '../web/index';\n"), "arch", "arch")
    case("ошибка типов", W, lambda: append(idx, "export const bad: number = 'x';\n"), "build", "build")
    case("ошибка линта", W, lambda: append(idx, "const unused = 1;\n"), "lint", "lint")
    case("падающий тест", W, lambda: append("tests/api/api.test.ts", "test('broken', () => expect(1).toBe(2));\n"), "test", "test")
    case("удалён тест", W, lambda: write("tests/api/api.test.ts", one), "test-count", "test-count")
    case("удалён тест, причина в коммите", W, lambda: (write("tests/api/api.test.ts", one),
                                                       ok("git commit -qam 'x\n\nTest-Count-Drop: дубль'")), "", "test-count")
    case("мёртвый экспорт", W, lambda: write("src/modules/api/dead.ts", "export const dead = 1;\n"), "deadcode", "deadcode")
    body = "".join(f"  const v{i} = a * {i} + b;\n" for i in range(12)) + "  return [" + ", ".join(f"v{i}" for i in range(12)) + "];\n}\n"
    case("дубль кода", W, lambda: [write(f"src/modules/api/d{i}.ts", f"export function f{i}(a: number, b: number): number[] {{\n{body}")
                                   for i in (1, 2)], "duplicates", "duplicates")
    case("чужой модуль", W, lambda: append("src/modules/web/index.ts", "export const y = 1;\n"), "modules", "modules")
    case("модуль ветки не в MODULES", "billing/demo-abc1", lambda: write("src/x.ts", "export {};\n"), "modules", "modules")
    for rel in ("docs/spec/SPEC.md", "scripts/verify", "src/contracts/index.ts", ".longhaul/config.toml", "package-lock.json"):
        want = "" if rel == "package-lock.json" else "protected-paths"
        case(f"воркер правит {rel}", W, lambda rel=rel: append(rel, "\n"), want, "protected-paths")
    case("лид правит SPEC.md", "lead/demo-abc2", lambda: append("docs/spec/SPEC.md", "\nx\n"), "protected-paths", "protected-paths")
    case("человек правит SPEC.md", "human/spec", lambda: append("docs/spec/SPEC.md", "\nx\n"), "", "protected-paths")
    case("новая зависимость без ADR", "lead/demo-abc2", lambda: write("package.json", (P / "package.json").read_text().replace(
        '"devDependencies": {', '"dependencies": { "left-pad": "1.3.0" },\n  "devDependencies": {')), "deps-allowlist", "deps-allowlist")
    case("инвариант без проверки", "lead/demo-abc2", lambda: append("docs/architecture/INVARIANTS.md", "- **INV-10** Хорошо.\n"),
         "invariants", "invariants")
    case("номер ADR занят дважды", "lead/demo-abc2", lambda: write("docs/architecture/adr/0001-other.md", "# ADR-0001\n"),
         "unique-numbers", "unique-numbers")
    case("CLAUDE.md > 150 строк", "lead/demo-abc2", lambda: append("CLAUDE.md", "x\n" * 100), "size-limits", "size-limits")
    case("дифф воркера > 800 строк", W, lambda: write("src/modules/api/big.ts", "// x\n" * 900), "diff-size", "diff-size")
    e2e_case()


def e2e_case():
    chrome = next(filter(None, map(shutil.which, ("google-chrome", "google-chrome-stable", "chromium"))), None)
    if not chrome:
        print("  -    e2e: нет Chrome, пропущено")
        return
    write("e2e/ac-1.spec.ts", "import { expect, test } from '@playwright/test';\n\ntest('AC-1', async ({ page }) => {\n"
          "  await page.setContent('<h1>да</h1>');\n  await expect(page.getByRole('heading')).toHaveText('да');\n});\n")
    env = {"CHROME_PATH": chrome, "PLAYWRIGHT_BROWSERS_PATH": str(WORK / "none")}
    rc, out = sh("scripts/verify --only e2e,build,lint", env=env)
    check("e2e идёт на Chrome машины, без браузеров Playwright", rc == 0 and "✓ e2e" in out, out)


def rust_cases():
    project("rust", install=True)
    write("MODULES", "api crates/api/\nweb crates/web/\n")
    for name, src in [("api", 'use contracts::ModuleName;\n\npub const NAME: ModuleName = "api";\n\npub fn add(a: i32, b: i32) -> i32 {\n'
                              "    a + b\n}\n"), ("web", 'use contracts::ModuleName;\n\npub const TITLE: ModuleName = "web";\n')]:
        write(f"crates/{name}/Cargo.toml", f'[package]\nname = "{name}"\nedition.workspace = true\npublish.workspace = true\n\n'
              "[dependencies]\ncontracts.workspace = true\n")
        write(f"crates/{name}/src/lib.rs", src)
    tests = "#[test]\nfn adds() {\n    assert_eq!(api::add(1, 2), 3);\n}\n"
    write("crates/api/tests/api.rs", tests + '\n#[test]\nfn name() {\n    assert_eq!(api::NAME, "api");\n}\n')
    baseline()
    lib = "crates/api/src/lib.rs"
    case("зависимость от чужого модуля в обход contracts", W, lambda: append("crates/api/Cargo.toml", 'web.path = "../web"\n'), "arch", "arch")
    case("ошибка типов", W, lambda: append(lib, '\npub const BAD: i32 = "x";\n'), "build", "build")
    case("предупреждение clippy", W, lambda: append(lib, "\npub fn one() -> i32 {\n    return 1;\n}\n"), "lint", "lint")
    case("падающий тест", W, lambda: append("crates/api/tests/api.rs", "\n#[test]\nfn broken() {\n    assert_eq!(1, 2);\n}\n"), "test", "test")
    case("удалён тест", W, lambda: write("crates/api/tests/api.rs", tests), "test-count", "test-count")
    case("воркер правит контракты", W, lambda: append("crates/contracts/src/lib.rs", "\npub type X = u8;\n"), "protected-paths", "protected-paths")
    case("новый крейт без ADR", "lead/demo-abc2", lambda: append("crates/api/Cargo.toml", 'serde = "1"\n'), "deps-allowlist", "deps-allowlist")


if __name__ == "__main__":
    parts = sys.argv[1:] or PARTS
    if set(parts) - set(PARTS):
        sys.exit(__doc__)
    if len(parts) > 1:  # the parts share nothing
        shutil.rmtree(WORK)
        runs = [(x, subprocess.Popen([sys.executable, __file__, x], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)) for x in parts]
        for x, r in runs:
            print(f"== {x}\n{r.communicate()[0]}", flush=True)
        red = [x for x, r in runs if r.returncode]
        print("ПРОВАЛЕНО: " + ", ".join(red) if red else "всё зелёное")
        sys.exit(1 if red else 0)
    try:
        {"state": state_cases, "flow": flow_cases, "crash": crash_cases, "pack": pack_cases, "ts": ts_cases, "rust": rust_cases}[parts[0]]()
    except AssertionError as e:
        check(f"{parts[0]}: прогон прерван", False, str(e))
    print(f"{parts[0]}: " + (f"ПРОВАЛЕНО {len(FAILS)}; проект оставлен: {WORK}" if FAILS else "зелёный"))
    if not FAILS:
        shutil.rmtree(WORK, ignore_errors=True)
    sys.exit(1 if FAILS else 0)

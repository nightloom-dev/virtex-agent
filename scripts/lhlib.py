"""Shared helpers for scripts/* and the guard hook. Stdlib only, Python 3.11+."""
import fnmatch
import json
import os
import re
import subprocess
import time
import tomllib
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
# Hooks do not see CLAUDE_ENV_FILE: tools that scripts/setup puts in ~/.local/bin must be found anyway.
_BIN = str(Path("~/.local/bin").expanduser())
if _BIN not in os.environ.get("PATH", "").split(os.pathsep):
    os.environ["PATH"] = _BIN + os.pathsep + os.environ.get("PATH", "")

DEFAULTS = {
    "name": "",
    "max_workers": 2,           # workers + reviewers at once
    "gates": True,              # false: milestones go on without a human demo gate
    "state_chars": 4000,
    "review_small_lines": 150,  # a smaller diff without contracts/ADR/protected paths → models.reviewer_small
    "merge": "pr",              # pr: PR + squash through the GitHub REST API; push: squash commit pushed to main
    "models": {"worker": "sonnet", "reviewer": "opus", "reviewer_small": "sonnet"},
}

# Paths a worker branch (<module>/<bd-id>) must not touch. Directories end with "/".
# e2e/ is not here: a worker may fix the scenarios its UI change breaks; verify flags it for the reviewer.
WORKER_PROTECTED = [
    "docs/spec/SPEC.md", "docs/spec/ACCEPTANCE.md", "scripts/",
    "docs/architecture/adr/", "docs/architecture/deps.allow", "docs/architecture/INVARIANTS.md",
    "docs/architecture/contracts/", "MODULES", "CLAUDE.md", ".github/", ".claude/", ".longhaul/",
]
HUMAN_ONLY = ["docs/spec/SPEC.md", "docs/spec/sources/"]  # agents never edit these, on any branch except human/*
# <module>/<bd-id>, or the same after a forced rebase: <module>/<bd-id>-r2.
WORKER_BRANCH = re.compile(r"^(?!lead/|human/|claude/)([\w.-]+)/([\w-]+?-[a-z0-9]{3,}(?:\.\d+)*)(?:-r\d+)?$", re.A)
ACTIVE = ("in_progress", "review", "approved", "merging")
CUSTOM_STATUS = "review:wip,approved:wip,merging:wip"


def _toml(rel):
    f = ROOT / ".longhaul" / rel
    return tomllib.loads(f.read_text()) if f.is_file() else {}


def config():
    """.longhaul/config.toml over DEFAULTS."""
    conf = {**DEFAULTS, **_toml("config.toml")}
    conf["models"] = {**DEFAULTS["models"], **conf["models"]}
    return conf


def is_template():
    """The template itself, not a project yet: scripts/init has not put the name in."""
    return config()["name"].startswith("{{")


def stack():
    """.longhaul/verify.toml: steps and limits of the stack profile."""
    return _toml("verify.toml")


def run(cmd, cwd=ROOT, env=None, timeout=None, inp=None):
    """Run a command (list or shell string); return (returncode, combined output)."""
    try:
        r = subprocess.run(cmd, cwd=cwd, env=env, shell=isinstance(cmd, str), timeout=timeout, input=inp,
                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
        return r.returncode, r.stdout
    except FileNotFoundError as e:
        return 127, str(e)
    except subprocess.TimeoutExpired:
        return 124, f"timeout after {timeout}s: {cmd}"


GIT = ["git", "-c", "core.quotePath=false", "-c", "diff.renames=false"]  # paths as they are; a rename changes both paths


class OriginDown(Exception):
    """origin did not answer: whether a branch is there is unknown, which is not the same as «there is none»."""


def git(*args, cwd=ROOT):
    """Output without the trailing newline; "" on any error. Leading whitespace is data (`status --porcelain`)."""
    rc, out = run([*GIT, *args], cwd=cwd)
    return out.rstrip("\n") if rc == 0 else ""


def common_dir():
    """Git dir shared by all worktrees of the repo (evidence and locks live there)."""
    d = git("rev-parse", "--path-format=absolute", "--git-common-dir")
    return Path(d) if d else ROOT / ".git"


def main_root():
    """The main checkout: the bd database lives in its .beads/."""
    return common_dir().parent


def has_origin():
    return bool(git("remote", "get-url", "origin"))


def slug():
    """owner/repo from the address of origin. `gh` cannot tell it itself: in a cloud session origin is a proxy URL."""
    m = re.search(r"([^/:]+)/([^/]+?)(?:\.git)?/?$", git("remote", "get-url", "origin"))
    return f"{m[1]}/{m[2]}" if m else "?/?"


def fetch(*branches):
    """Fetch origin/<branch>; the refspec is explicit because a cloud clone may track only one branch."""
    specs = [f"+refs/heads/{b}:refs/remotes/origin/{b}" for b in branches]
    deep = git("rev-parse", "--is-shallow-repository") == "true"  # without history there is no merge-base to diff with
    for _ in range(4):
        rc, out = run(["git", "fetch", "-q", *(["--unshallow"] if deep else []), "origin", *specs], timeout=300 if deep else 60)
        if rc == 0 or "cannot lock ref" not in out:  # another process fetches the same branch right now
            break
        time.sleep(0.5)
    return rc == 0


def main_ref():
    return "origin/main" if git("rev-parse", "-q", "--verify", "refs/remotes/origin/main") else "main"


# ---------- bd (embedded database in the main checkout, no server) ----------

def bd_env():
    # BEADS_DOLT_*: a machine that also works with a shared Dolt server must not lead `bd init` there
    env = {k: v for k, v in os.environ.items() if not k.startswith("BEADS_DOLT_")}
    env.setdefault("BEADS_ACTOR", "lead")
    env.setdefault("BD_NON_INTERACTIVE", "1")
    env.setdefault("LC_ALL", "C.UTF-8")
    return env


def bd_run(*args, timeout=60, cwd=ROOT):
    return run(["bd", *args], env=bd_env(), timeout=timeout, cwd=cwd)


def bd_json(*args):
    """Run `bd <args> --json`; return (data, error_text)."""
    rc, out = bd_run(*args, "--json")
    if rc != 0:
        return None, out.strip().splitlines()[0][:200] if out.strip() else f"bd exit {rc}"
    try:
        start = min([i for i in (out.find("["), out.find("{")) if i >= 0], default=0)
        return json.loads(out[start:]), None
    except json.JSONDecodeError as e:
        return None, f"bd: bad json ({e})"


def show(task_id):
    """(task, error)."""
    data, err = bd_json("show", task_id)
    if err or not data:
        return None, err or "нет такой задачи"
    return (data[0] if isinstance(data, list) else data), None


def meta_of(task):
    m = task.get("metadata")
    return m if isinstance(m, dict) else {}


def hours_since(ts):
    try:
        return (datetime.now(timezone.utc) - datetime.fromisoformat(ts.replace("Z", "+00:00"))).total_seconds() / 3600
    except (AttributeError, ValueError):
        return 0.0


# ---------- modules and protected paths ----------

def modules():
    """MODULES -> {module: [paths]}."""
    res, f = {}, ROOT / "MODULES"
    for line in f.read_text().splitlines() if f.is_file() else []:
        parts = line.split("#", 1)[0].split()
        if len(parts) >= 2:
            res[parts[0]] = parts[1:]
    return res


def under(path, prefixes):
    return any(path == p or (p.endswith("/") and path.startswith(p)) for p in prefixes)


def current_branch():
    return os.environ.get("LONGHAUL_BRANCH") or git("rev-parse", "--abbrev-ref", "HEAD")


def worker_branch(branch):
    """'<module>/<bd-id>' -> (module, id) or None."""
    m = WORKER_BRANCH.match(branch or "")
    return (m.group(1), m.group(2)) if m else None


def worker_may_not_write(path):
    return under(path, WORKER_PROTECTED + stack().get("worker_protected", []))


def protected_for(branch, path):
    """Reason string if `path` must not be changed on `branch`, else None."""
    if under(path, HUMAN_ONLY) and not (branch == "main" or (branch or "").startswith("human/")):
        return "ТЗ и его исходники меняет только человек (ветка human/* или main)"
    if worker_branch(branch) and worker_may_not_write(path):
        return "защищённый путь: воркеру только чтение"
    return None


# ---------- branches and worktrees ----------

def worktrees():
    """{branch: path} of all worktrees, the main checkout included."""
    res = {}
    for block in git("worktree", "list", "--porcelain").split("\n\n"):
        m = re.search(r"^branch refs/heads/(.+)$", block, re.M)
        if m:
            res[m.group(1)] = Path(block.splitlines()[0][len("worktree "):])
    return res


def find_branch(task_id, meta=None):
    """Branch of a task: metadata `branch`, else the one `*/<id>` (local or on origin); None if not unique."""
    if (meta or {}).get("branch"):
        return meta["branch"]
    refs = git("for-each-ref", "--format=%(refname)", "refs/heads", "refs/remotes/origin").splitlines()
    names = {re.sub(r"^refs/(heads|remotes/origin)/", "", r) for r in refs if r.endswith(f"/{task_id}")}
    return names.pop() if len(names) == 1 else None


def local_branch(branch):
    """Make sure the branch exists locally (after the cloud VM was rebuilt it is only on origin). False — it is nowhere;
    no answer from origin — OriginDown."""
    if git("rev-parse", "-q", "--verify", f"refs/heads/{branch}"):
        return True
    if not has_origin():
        return False
    rc, out = run(["git", "ls-remote", "--heads", "origin", f"refs/heads/{branch}"], timeout=60)
    if rc == 0 and not out.strip():
        return False
    if rc != 0 or not fetch(branch) or run(["git", "branch", "-q", branch, f"origin/{branch}"])[0] != 0:
        raise OriginDown(f"origin не отвечает — есть ли там ветка {branch}, неизвестно; повтори позже")
    return True


def deps_stale(path):
    """node_modules is absent or older than package-lock.json (a new worktree, a rebase over a new dependency)."""
    lock, installed = path / "package-lock.json", path / "node_modules" / ".package-lock.json"
    return lock.is_file() and not (installed.is_file() and installed.stat().st_mtime >= lock.stat().st_mtime)


def install_deps(path):
    """(ok, output)."""
    if deps_stale(path):
        rc, out = run(["npm", "ci", "--no-audit", "--no-fund"], cwd=path, timeout=900)
        return rc == 0, out
    return True, ""


def ensure_worktree(task_id, branch):
    """(path, error): the worktree that has `branch` checked out, a new `.longhaul/tmp/wt-<id>` if there is none."""
    if not local_branch(branch):
        return None, f"ветки {branch} нет ни здесь, ни на origin"
    path = worktrees().get(branch)
    if not path or not path.is_dir():
        run(["git", "worktree", "prune"])
        path = main_root() / ".longhaul" / "tmp" / f"wt-{task_id}"
        rc, out = run(["git", "worktree", "add", "-q", str(path), branch])
        if rc != 0:
            return None, (f"git worktree add: {out.strip()[-300:]} (прерванный rebase в той worktree: "
                          "git -C <путь> rebase --abort)")
    ok, out = install_deps(path)
    return (path, None) if ok else (None, f"npm ci в {path}: {out.strip()[-300:]}")


# ---------- diff of a branch ----------

LOCKS = re.compile(r"(^|/)(package-lock\.json|pnpm-lock\.yaml|yarn\.lock|Cargo\.lock|bun\.lockb?|[\w.-]+\.lockfile)$")
NOT_CODE = re.compile(r"(^|/)(fixtures?|__snapshots__|snapshots|vendor|testdata|golden)(/|$)|\.snap$|"
                      r"\.(png|jpe?g|webp|gif|svg|ico|riv|blend|mp4|ttf|otf|woff2?|bin|wasm|zip|pdf)$", re.I)


def diff_lines(base, head=None, exclude=()):
    """Added+deleted lines of the branch against `base` (working tree when head is None), without lock files,
    fixtures, snapshots, binaries and `exclude` globs. Untracked files count as added."""
    rc, out = run([*GIT, "diff", "-M", "--numstat", base, *([head] if head else [])])
    rows = [line.split("\t") for line in out.splitlines() if line.count("\t") >= 2] if rc == 0 else []
    if not head:
        for rel in git("ls-files", "--others", "--exclude-standard").splitlines():
            try:
                rows.append([str(len((ROOT / rel).read_text().splitlines())), "0", rel])
            except (UnicodeDecodeError, OSError):
                pass
    return sum(int(a) + int(d) for a, d, path in rows
               if a != "-" and not LOCKS.search(path) and not NOT_CODE.search(path)
               and not any(fnmatch.fnmatch(path, g) for g in exclude))


def patch_id(rng):
    """Stable id of a diff `a..b`: equal after a clean rebase; "" for an empty diff. Verbatim: by default git ignores
    whitespace, and an indent is a change of behaviour in Python."""
    diff = run(["git", "diff", rng])[1]
    return (run(["git", "patch-id", "--verbatim"], inp=diff)[1].split() or [""])[0]


def branch_patch(sha):
    base = git("merge-base", sha, main_ref())
    return patch_id(f"{base}..{sha}") if base else ""


def same_change(sha, head):
    """`sha` (approved earlier) is `head`, or the same patch on a newer main."""
    if not sha or len(sha) < 7:
        return False
    if head.startswith(sha):
        return True
    pid = branch_patch(sha)
    return bool(pid) and pid == branch_patch(head)


def since_approve(meta, base, head):
    """An approved patch that changed since (a rebase, fixes): (tree, old base), where `git diff <tree> <head>` is what
    the reviewer has not seen — the tree is the approved patch carried to the new base, conflict markers included.
    None: no approve on another commit, or that commit is gone (the VM was rebuilt)."""
    sha = meta.get("review_sha") or ""
    if meta.get("review") != "approved" or sha == head or git("cat-file", "-t", sha) != "commit":
        return None
    old = git("merge-base", sha, main_ref())
    if not old:
        return None
    rc, out = run(["git", "merge-tree", "--write-tree", "--no-messages", f"--merge-base={old}", base, sha])
    return (out.split()[0], old) if rc in (0, 1) and out.strip() else None


def landed_commit(task_id, branch=None, approved=""):
    """Commit that brought the task to main or None. With `branch` it must hold this very change: a reopened task has an
    older `<id>: …` commit there. Covers a merge by hand on GitHub: squash, merge commit, rebase."""
    log = git("log", main_ref(), "-n", "500", "--format=%H%x09%s")
    mine = [line.split("\t")[0] for line in log.splitlines() if line.partition("\t")[2].startswith(f"{task_id}: ")]
    if not branch:
        return mine[0] if mine else None
    patch, head = branch_patch(branch), git("rev-parse", f"refs/heads/{branch}")
    for sha in mine:
        if patch and patch_id(f"{sha}~1..{sha}") == patch:
            return sha
    if run(["git", "merge-base", "--is-ancestor", head, main_ref()])[0] == 0:
        # a merge commit has the branch as its second parent; a branch without own commits sits on the first-parent line
        first = git("rev-list", "--first-parent", main_ref()).split()
        return head if head == approved or head not in first else None
    own = git("cherry", main_ref(), head).splitlines()
    return head if own and all(x.startswith("- ") for x in own) else None

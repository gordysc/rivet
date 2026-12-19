#!/usr/bin/env python3
"""Rebase this branch onto origin/main. Set FROM to the old tip of a squash-merged parent."""

import os
from pathlib import Path
import re
import subprocess
import sys


def git(*args):
    return subprocess.check_output(["git", *args])


# Only match the three-way markers we ask Git to write. An empty middle part
# means neither side replaced a line. Inside a use list we check names instead.
HUNK = re.compile(
    r"^<<<<<<< [^\n]*\n(.*?)^\|{7} [^\n]*\n(.*?)^=======\n(.*?)^>>>>>>> [^\n]*\n",
    re.MULTILINE | re.DOTALL,
)
MARKER = re.compile(rb"^(?:<{7}|\|{7}|={7}|>{7})", re.MULTILINE)
NAME = r"[A-Za-z_][A-Za-z_0-9]*"
USE = rf"(?:pub )?use (?:{NAME}::)+"
GROUP = re.compile(rf"({USE})\{{\s*({NAME}(?:,\s*{NAME})*),?\s*\}};\n")
OPEN = re.compile(rf"^{USE}\{{\n\Z", re.MULTILINE)
# An outer attribute must already belong to a complete declaration.
HEADER = re.compile(
    r"(?:(?://!.*|#!\[[^\[\]]*\])?\n|"
    r"(?:#\[[^\[\]]*\]\n+)*(?:pub )?(?:use|mod) [\w: ,{}\n]+;\n)*"
)
ROUTE = rf" *let rpc = {NAME}::routes\(rpc\);\n"
ROUTER = re.compile(
    r"(?:\A|^    pub fn router\(self\) -> Router \{\n)"
    rf"(?: *let rpc = Rpc::default\(\);\n)?(?:{ROUTE})*\Z",
    re.MULTILINE,
)


def merge_names(left, base, right):
    # Both sides must keep the path and all the old names in order.
    prefix = None
    names = set()
    original = []
    for index, part in enumerate((base, left, right)):
        if not part and index == 0:
            continue
        match = GROUP.fullmatch(part)
        if not match or (prefix is not None and prefix != match[1]):
            return
        prefix = match[1]
        items = [name.strip() for name in match[2].split(",")]
        if len(items) != len(set(items)):
            return
        if index == 0:
            original = items
        elif len(items) <= len(original) or [n for n in items if n in original] != original:
            return
        names.update(items)
    # Let rustfmt sort and wrap just this import. Other hunks may still conflict.
    line = f"{prefix}{{{', '.join(sorted(names))}}};\n"
    try:
        return subprocess.check_output(["rustfmt", "--edition", "2024", "--emit", "stdout"],
                                       input=line, text=True)
    except (OSError, subprocess.CalledProcessError):
        print("Rustfmt could not format the import. Join its names by hand.")


def merge(before, after, left, base, right):
    if not left or not right:
        return
    lines = (left + right).splitlines(keepends=True)
    if not base and all(re.fullmatch(ROUTE, line) for line in lines) and ROUTER.search(before):
        routes = {line.strip(): line for line in lines}
        if any(route in before or route in after for route in routes):
            return
        return "".join(routes.values())

    # Only take declarations at the top of the module.
    if not HEADER.fullmatch(before) or before.endswith("]\n"):
        return
    if "{" in left + right or base:
        return merge_names(left, base, right)

    bindings = {}
    for line in lines:
        match = re.fullmatch(rf"(?:pub )?(?:mod |use (?:{NAME}::)*)({NAME});\n", line)
        if not match or bindings.setdefault(match[1], line) != line:
            return
    return "".join(sorted(bindings.values()))


def conflicts():
    files = {}
    for record in git("ls-files", "-u", "-z").split(b"\0"):
        if record:
            info, path = record.split(b"\t", 1)
            mode, blob, stage = info.split()
            files.setdefault(Path(os.fsdecode(path)), {})[stage] = (mode, blob)
    return files


def settle(path, stages):
    # Leave adds, deletes, mode changes and existing conflict markers alone.
    if path.suffix != ".rs" or len(stages) != 3 or path.is_symlink():
        return
    for mode, blob in stages.values():
        if mode != b"100644":
            return
        data = git("cat-file", "blob", blob)
        if MARKER.search(data) or (data and not data.endswith(b"\n")):
            return

    data = path.read_bytes()
    newline = b"\r\n" if b"\r\n" in data else b"\n"
    if newline == b"\r\n" and b"\n" in data.replace(newline, b""):
        return
    text = data.replace(newline, b"\n").decode("utf-8", "surrogateescape")
    hunks = list(HUNK.finditer(text))
    if not hunks or len(MARKER.findall(data)) != 4 * len(hunks):
        return

    result = ""
    start = 0
    settled = []
    for hunk in hunks:
        first, end = hunk.span()
        parts = hunk.groups()
        # Include the braces only if the hunk holds the entire list of names.
        opening = OPEN.search(text, start, first)
        if opening and text.startswith("};\n", end):
            first = opening.start()
            end += 3
            parts = tuple(opening[0] + part + "};\n" for part in parts)
        result += text[start:first]
        start = end
        replacement = merge(result, text[end:], *parts)
        if replacement:
            settled.append(result.count("\n") + 1)
        result += replacement or text[first:end]
    if settled:
        result += text[start:]
        path.write_bytes(result.encode("utf-8", "surrogateescape").replace(b"\n", newline))
        for line in settled:
            print(f"Joined additions in {path}:{line}", flush=True)
        if len(settled) == len(hunks):
            git("--literal-pathspecs", "add", "--", str(path))


def start():
    branch = git("branch", "--show-current").strip()
    if not branch or branch == b"main":
        sys.exit("Switch to a branch other than main first.")
    if git("status", "--porcelain", "--untracked-files=all"):
        sys.exit("Commit your changes or move them out of this worktree first.")

    old = git("rev-parse", "HEAD").decode().strip()
    print(f"Old tip: {old}", flush=True)
    parent = os.getenv("FROM")
    if parent:
        parent = git("rev-parse", "--verify", "--end-of-options", parent + "^{commit}").decode().strip()
        if parent == old or subprocess.call(["git", "merge-base", "--is-ancestor", parent, old]):
            sys.exit("Set FROM to an earlier commit on this branch.")

    git("fetch", "--no-tags", "--no-prune", "--no-recurse-submodules", "--refmap=",
        "origin", "+refs/heads/main:refs/remotes/origin/main")
    main = "refs/remotes/origin/main"
    if git("rev-list", "--merges", "-1", f"{parent or main}..HEAD"):
        sys.exit("This branch contains a merge. Rebase it by hand to preserve the merge.")
    if parent:
        print(f"Leaving out the parent through {parent}. Replaying its children onto origin/main.")
        return ["--onto", main, parent]
    print("Rebasing onto origin/main. To exclude a squash-merged parent, set FROM to its old tip.")
    return [main]


def continuation(paused):
    pick, head = paused.read_bytes().splitlines()
    if pick != git("rev-parse", "REBASE_HEAD").strip():
        sys.exit("The rebase has moved on. Run git status to see what to do next.")
    remaining = conflicts()
    if remaining:
        print("Resolve and stage these files:", *remaining, sep="\n  ", flush=True)
        sys.exit("Then run make branch/rebase again. To back out, run git rebase --abort.")
    # --empty=keep covers clean picks. After a conflict Git can still skip
    # the commit if the resolution leaves the index identical to HEAD.
    # A person may already have committed the resolution.
    if head == git("rev-parse", "HEAD").strip() and not git("diff", "--cached", "--name-only", "HEAD"):
        if git("diff", "--name-only"):
            sys.exit("Stage your changes before continuing, or run git rebase --abort.")
        print("The resolution leaves no changes. Keeping the commit empty.", flush=True)
        git("-c", "rerere.enabled=false", "commit", "--allow-empty", "-C", "REBASE_HEAD")
    return ["--continue"]


def main():
    os.chdir(os.fsdecode(git("rev-parse", "--show-toplevel").rstrip(b"\n")))
    state = Path(os.fsdecode(git("rev-parse", "--git-path", "rebase-merge").rstrip(b"\n")))
    # Git removes this file on finish or abort. Resume only our own stop.
    paused = state / "rivet-paused"
    if paused.exists():
        print("Old tip:", (state / "orig-head").read_text().strip(), flush=True)
        args = continuation(paused)
    elif state.exists() or (state.parent / "rebase-apply").exists():
        sys.exit("A rebase is in progress. Finish it or run git rebase --abort first.")
    else:
        args = ["--merge", "--no-autostash", "--no-fork-point", "--no-autosquash",
                "--reapply-cherry-picks", "--empty=keep", *start()]

    # A saved rerere resolution can replace markers and even stage the file.
    # Keep this rebase independent of those choices and of other local branches.
    command = ["git", "-c", "rerere.enabled=false", "-c", "merge.conflictStyle=diff3",
               "-c", "rebase.updateRefs=false", "rebase"]
    os.environ["GIT_EDITOR"] = "true"
    sys.stdout.flush()
    while subprocess.call([*command, *args]):
        files = conflicts()
        if not files or not state.is_dir():
            sys.exit("Git stopped. Run git status to see what to do next.")
        paused.write_bytes(git("rev-parse", "REBASE_HEAD", "HEAD"))
        for path, stages in files.items():
            settle(path, stages)
        args = continuation(paused)

    sys.exit(subprocess.call(["bash", "scripts/check-migrations.sh", "origin/main"]))


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        sys.exit(error.returncode)

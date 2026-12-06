#!/usr/bin/env python3
"""artifact_import.py <incoming> <mirror> <id>: places what artifact_export.sh sent (unpacked in
<incoming>) into the local mirror of that machine's artifact store, so tx's artifacts code opens
it like one of its own.

A document: its record and working copy. A diff: its record, rewritten to point at a local
checkout (<mirror>/<id>/checkout) that holds the base as its one commit and the other machine's
changes applied on top; diffview then runs here against that commit. The base is unpacked only
when it was sent (a new base); otherwise the checkout is reset to its base and the new patch
applied.

Also kept in <mirror>/<id>/: `.remote-path` (the working copy's path there, where an edit goes
back) and `.imported` (a copy of the working copy as last imported, to tell an edit here from
one there).
"""

import json
import os
import shutil
import subprocess
import sys

incoming, mirror, artifact_id = sys.argv[1:]
content = os.path.join(mirror, artifact_id)
os.makedirs(content, exist_ok=True)
with open(os.path.join(incoming, "record.json")) as file:
    record = json.load(file)
shutil.copy(os.path.join(incoming, "path"), os.path.join(content, ".remote-path"))


def git(*arguments, cwd):
    subprocess.run(["git", "-c", "user.name=tx", "-c", "user.email=tx@localhost",
                    "-c", "commit.gpgsign=false", *arguments], cwd=cwd, check=True,
                   stdout=subprocess.DEVNULL)


def replace(source, target):
    shutil.copy(source, target + ".new")
    os.replace(target + ".new", target)


kind = record.get("kind") or {"kind": "document"}
if kind["kind"] == "diff":
    checkout = os.path.join(content, "checkout")
    held = os.path.join(content, ".base")
    base_tar = os.path.join(incoming, "base.tar")
    if os.path.exists(base_tar):
        shutil.rmtree(checkout, ignore_errors=True)
        os.makedirs(checkout)
        git("init", "-q", cwd=checkout)
        subprocess.run(["tar", "-xf", base_tar], cwd=checkout, check=True)
        git("add", "-A", cwd=checkout)
        git("commit", "-q", "--allow-empty", "-m", "base", cwd=checkout)
        with open(held, "w") as file:
            file.write(kind["base"])
    git("reset", "-q", "--hard", "HEAD", cwd=checkout)
    git("clean", "-qfdx", cwd=checkout)
    patch = os.path.join(incoming, "patch")
    if os.path.getsize(patch):
        git("apply", "--binary", patch, cwd=checkout)
        # the files the changes add, as added rather than untracked: diffview against a commit
        # lists only tracked files
        git("add", "--all", "--intent-to-add", cwd=checkout)
    local_base = subprocess.run(["git", "rev-parse", "HEAD"], cwd=checkout, check=True,
                                capture_output=True, text=True).stdout.strip()
    record["kind"] = {"kind": "diff", "worktree": checkout, "base": local_base,
                      "repository": os.path.join(checkout, ".git")}
    replace(patch, os.path.join(content, "current.patch"))
    # the last revision is what tx compares the checkout against on open: the same patch, so
    # opening does not record a revision of its own
    revisions = os.path.join(content, "revs")
    os.makedirs(revisions, exist_ok=True)
    replace(patch, os.path.join(revisions, f"{record['history'][-1]['rev']}.patch"))
else:
    for name in os.listdir(incoming):
        if name.startswith("current"):
            replace(os.path.join(incoming, name), os.path.join(content, name))
            replace(os.path.join(incoming, name), os.path.join(content, ".imported"))

target = os.path.join(mirror, artifact_id + ".json")
with open(target + ".new", "w") as file:
    json.dump(record, file)
os.replace(target + ".new", target)

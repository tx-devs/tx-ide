#!/usr/bin/env python3
"""When each message to a tx agent was sent, from its engine's transcript (the path its tx record
names: Claude's, Codex's rollout or Antigravity's log): prints `<epoch> TAB <first line>` per message after `since`, then each new one as it is
sent, and an empty line now and then (on another machine, over ssh, a closed stream then ends
it). Runs on the agent's machine: `python3 - <agent> <since> < message_times.py` there.

    message_times.py <agent> <since epoch>

The record is read again now and then: after /clear the agent writes a new transcript. An agent
without one prints only the empty lines.
"""

import json
import re
import subprocess
import sys
import time
from datetime import datetime

POLL_SECONDS = 2
RECORD_SECONDS = 15
HEARTBEAT_SECONDS = 10
# what a transcript wraps a message in (a paste tx typed in; Antigravity's every request): the
# screen shows what is inside
WRAPPER_OPENING = re.compile(r'^<(pasted_content id="[^"]*"|USER_REQUEST)>$')


def transcript_path(agent):
    shown = subprocess.run(["tx", "show", agent], capture_output=True, text=True)
    if shown.returncode:
        return None
    # the engine's own block: {"claude": {...}}, {"codex": {...}}, {"antigravity": {...}}
    engines = json.loads(shown.stdout).get("ext") or {"none": {}}
    return next(iter(engines.values())).get("transcript_path")


def first_text(content):
    """The text of a message's content: a string, or a list of parts of which the first text
    counts (none for an image alone)."""
    if isinstance(content, str):
        return content
    texts = [part["text"] for part in content if part.get("type") == "text"]
    return texts[0] if texts else None


def message(entry):
    """(when, text) of a message sent, or None for anything else (a tool's result, the agent's
    own output)."""
    kind = entry.get("type")
    if kind == "user":                                                   # Claude
        return entry["timestamp"], first_text(entry["message"]["content"])
    if kind == "queue-operation" and entry.get("operation") == "enqueue":
        return entry["timestamp"], entry.get("content")                  # Claude, sent while busy
    if kind == "USER_INPUT":                                             # Antigravity
        return entry["created_at"], entry["content"]
    payload = entry.get("payload") or {}
    if kind == "event_msg" and payload.get("type") == "item_completed" \
            and payload["item"]["type"] == "UserMessage":                # Codex
        return entry["timestamp"], first_text(payload["item"]["content"])
    return None


def main():
    agent, since = sys.argv[1], float(sys.argv[2])
    path, transcript, pending = None, None, ""
    checked = heartbeat = 0.0
    while True:
        now = time.time()
        if now - checked >= RECORD_SECONDS:
            checked = now
            current = transcript_path(agent)
            if current != path:
                path, pending = current, ""
                transcript = open(path) if path else None
        # line by line: a long transcript is never held whole
        for line in iter(transcript.readline if transcript else str, ""):
            pending += line
            if line.endswith("\n"):
                entry, pending = json.loads(pending), ""
                found = message(entry)
                if found is None or found[1] is None:
                    continue
                when, text = found
                sent = datetime.fromisoformat(when.replace("Z", "+00:00")).timestamp()
                if sent > since:
                    first = next((row for row in text.split("\n")
                                  if row.strip() and not WRAPPER_OPENING.match(row)), "")
                    print(f"{sent:.3f}\t{first}")
                    since = sent
        if now - heartbeat >= HEARTBEAT_SECONDS:
            heartbeat = now
            print()
        sys.stdout.flush()
        time.sleep(POLL_SECONDS)


if __name__ == "__main__":
    main()

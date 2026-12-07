#!/usr/bin/env python3
"""When each message to a tx agent was sent, from its Claude transcript (the path its tx record
names): prints `<epoch> TAB <first line>` per message after `since`, then each new one as it is
sent, and an empty line now and then (on another machine, over ssh, a closed stream then ends
it). Runs on the agent's machine: `python3 - <agent> <since> < message_times.py` there.

    message_times.py <agent> <since epoch>

The record is read again now and then: after /clear the agent writes a new transcript. An agent
without one (another engine) prints only the empty lines.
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
# a message tx typed in as a paste is kept wrapped in this; the screen shows what is inside
PASTE_OPENING = re.compile(r'^<pasted_content id="[^"]*">$')


def transcript_path(agent):
    shown = subprocess.run(["tx", "show", agent], capture_output=True, text=True)
    if shown.returncode:
        return None
    return json.loads(shown.stdout).get("ext", {}).get("claude", {}).get("transcript_path")


def message(entry):
    """The text of a message sent (not a tool's result), or None. One sent while the agent was
    busy is kept as it was queued."""
    if entry.get("type") == "queue-operation" and entry.get("operation") == "enqueue":
        return entry.get("content")   # none for an image alone
    if entry.get("type") != "user":
        return None
    content = entry["message"]["content"]
    if isinstance(content, str):
        return content
    texts = [part["text"] for part in content if part.get("type") == "text"]
    return texts[0] if texts else None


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
                text = message(entry)
                if text is None:
                    continue
                sent = datetime.fromisoformat(entry["timestamp"].replace("Z", "+00:00")).timestamp()
                if sent > since:
                    first = next((row for row in text.split("\n")
                                  if row.strip() and not PASTE_OPENING.match(row)), "")
                    print(f"{sent:.3f}\t{first}")
                    since = sent
        if now - heartbeat >= HEARTBEAT_SECONDS:
            heartbeat = now
            print()
        sys.stdout.flush()
        time.sleep(POLL_SECONDS)


if __name__ == "__main__":
    main()

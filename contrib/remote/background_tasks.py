#!/usr/bin/env python3
"""How many subagents and background shells a tx agent has running. Prints `<epoch> TAB
<subagents> TAB <shells>` at the start and whenever that changes, and an empty line now and then
(over ssh, a closed stream then ends it, and the view sees that the count is current). Runs on
the agent's machine: `python3 - <agent> <since> < background_tasks.py` there.

    background_tasks.py <agent> <since epoch>

<since> is what agent_stream.sh gives every script; the count now is all that matters here.

The source is the transcript the agent's tx record names, and for Antigravity the files next to
it. Only what was written since the engine's process started counts: work of an earlier process
died with it, without a word in the transcript. These are the engines' internal files: when an
update changes them this fails, and the view says so.
"""

import glob
import json
import os
import re
import sqlite3
import subprocess
import sys
import time
from datetime import datetime

POLL_SECONDS = 2
HEARTBEAT_SECONDS = 10
# a subagent that stopped while work of its own still runs is "completed" too: it goes on when that
# ends, and notifies again
CLAUDE_END = re.compile(r"<task-id>(\w+)</task-id>(?:(?!</task-notification>).)*?<status>\w+</status>"
                        r"(?!\s*<summary>[^\n]* is waiting on its own background work</summary>)", re.DOTALL)


def run(*command):
    return subprocess.run(command, capture_output=True, text=True, check=True).stdout


def epoch(timestamp):
    return datetime.fromisoformat(timestamp.replace("Z", "+00:00")).timestamp()


def engine_start(agent):
    """When the engine's process (the agent's pane) started."""
    socket, _, pane = run("tx", "where", agent).split()[:3]
    process = run("tmux", "-S", socket, "display", "-p", "-t", pane, "#{pane_pid}").strip()
    # the C locale for ps alone (its date is parsed): under it tmux prints tabs as "_", and tx
    # where fails on that
    started = run("env", "LC_ALL=C", "ps", "-o", "lstart=", "-p", process).strip()
    return time.mktime(time.strptime(started, "%a %b %d %H:%M:%S %Y"))


class Claude:
    """The launch is a tool's result, the end a notification with a status."""

    def __init__(self, transcript_path):
        self.agents, self.shells = set(), set()

    def read(self, entry):
        result = entry.get("toolUseResult")
        if isinstance(result, dict):
            if result.get("backgroundTaskId"):
                self.shells.add(result["backgroundTaskId"])
            elif result.get("isAsync"):
                self.agents.add(result["agentId"])
        elif entry["type"] == "queue-operation":
            self.end(entry.get("content"))
        elif entry["type"] == "user":
            self.end(entry["message"]["content"])

    def end(self, text):
        if isinstance(text, str):
            ended = set(CLAUDE_END.findall(text))
            self.agents -= ended
            self.shells -= ended

    def count(self):
        return len(self.agents), len(self.shells)


class Codex:
    """A shell's id shows up as running in the world state; its end is the command's own record
    (the world state follows only in the next turn). Subagents have a record for both."""

    def __init__(self, transcript_path):
        self.agents, self.shells = set(), set()

    def read(self, entry):
        payload = entry["payload"]
        if entry["type"] == "world_state":
            sessions = payload["state"].get("command_sessions") or {}
            for shell, session in (sessions.get("sessions") or {}).items():
                if session is None or session.get("status") == "Exited":
                    self.shells.discard(shell)
                elif session.get("status") == "Running":
                    self.shells.add(shell)
        elif payload.get("type") == "item_completed":
            item = payload["item"]
            if item["type"] == "CommandExecution":
                self.shells.discard(item.get("process_id"))
            elif item["type"] == "SubAgentActivity":
                if item["kind"] == "started":
                    self.agents.add(item["agent_thread_id"])
                elif item["kind"] in ("completed", "interrupted"):
                    self.agents.discard(item["agent_thread_id"])

    def count(self):
        return len(self.agents), len(self.shells)


class Antigravity:
    """A shell's start is in the transcript; its end is a message file at once, and in the
    transcript only later. Subagents each have a file, which does not say whether they still
    run: the conversation database does."""

    def __init__(self, transcript_path):
        self.directory = os.path.dirname(os.path.dirname(transcript_path))
        home = os.path.dirname(os.path.dirname(os.path.dirname(self.directory)))
        self.database = os.path.join(home, "conversation_summaries.db")
        self.steps, self.shells = set(), set()

    def read(self, entry):
        self.steps.add(entry["step_index"])
        if entry.get("status") == "RUNNING":
            self.shells.add(f"task-{entry['step_index']}")

    def count(self):
        if self.shells:
            for path in glob.glob(os.path.join(self.directory, "messages", "*-*.json")):
                with open(path) as file:
                    self.shells.discard(json.load(file)["sender"].split("/")[-1])
        agents = []
        for path in glob.glob(os.path.join(self.directory, "subagents", "*.json")):
            with open(path) as file:
                subagent = json.load(file)
            if subagent["spawnStepIndex"] in self.steps:
                agents.append(subagent["conversationId"])
        return self.running(agents) if agents else 0, len(self.shells)

    def running(self, agents):
        connection = sqlite3.connect(f"file:{self.database}?mode=ro", uri=True)
        marks = ",".join("?" * len(agents))
        running, = connection.execute(
            "select count(*) from conversation_summaries where not_fully_idle = 1 "
            f"and conversation_id in ({marks})", agents).fetchone()
        connection.close()
        return running


ENGINES = {"claude": Claude, "codex": Codex, "antigravity": Antigravity}


def main():
    agent = sys.argv[1]
    started = engine_start(agent)
    path, transcript, pending, tasks, shown = None, None, "", None, None
    heartbeat = 0.0
    while True:
        record = json.loads(run("tx", "show", agent))
        # none before the first message; another one after /clear
        current = (record.get("ext") or {}).get(record["engine"], {}).get("transcript_path")
        if current != path or transcript is None:
            path, pending = current, ""
            tasks = ENGINES[record["engine"]](path) if path else None
            transcript = open(path) if path and os.path.exists(path) else None
        for line in iter(transcript.readline if transcript else str, ""):
            pending += line
            if line.endswith("\n"):
                entry, pending = json.loads(pending), ""
                when = entry.get("timestamp") or entry.get("created_at")
                if when and epoch(when) >= started:
                    tasks.read(entry)
        count = tasks.count() if transcript else (0, 0)
        now = time.time()
        if count != shown:
            shown = count
            print(f"{now:.3f}\t{count[0]}\t{count[1]}")
        if now - heartbeat >= HEARTBEAT_SECONDS:
            heartbeat = now
            print()
        sys.stdout.flush()
        time.sleep(POLL_SECONDS)


if __name__ == "__main__":
    main()

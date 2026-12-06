# host_state.py <since> <known agent ids>: what another machine's tx shows of this one, run
# here by remote_agents.sh's fetch (fed over ssh: `python3 - <since> <known>`). One line each,
# tab-separated:
#
#   now       <this machine's time when the scan started: the next fetch's <since>>
#   agent     <a running agent's record, as tx show prints it, plus how to open it>
#   artifact  <id> <the artifact's record, as tx keeps it>
#   name      <session id> <its name>
#
# Artifacts: those a running agent touched, and only the ones written since <since> or touched
# by an agent the caller did not know yet (<known>, comma-separated ids), so a fetch carries
# only what changed. Names: every session in those artifacts' histories (the popup's chips).
import json
import os
import subprocess
import sys
import time

since = float(sys.argv[1])
known = set(filter(None, sys.argv[2].split(",")))
print(f"now\t{time.time()}")


def run(*command):
    return subprocess.run(command, capture_output=True, text=True).stdout


def compact(value):
    return json.dumps(value, separators=(",", ":"))


running = set()
for agent in json.loads(run("tx", "ls", "--running", "--json")):
    where = run("tx", "where", agent["id"]).split()
    if len(where) < 3:
        continue
    command, alternate = run("tmux", "-S", where[0], "display", "-p", "-t", where[2],
                             "#{pane_current_command} #{alternate_on}").split()
    record = json.loads(run("tx", "show", agent["id"]))
    record["remote"] = {"engine": command if command in ("codex", "agy") else "claude",
                        "mode": "fullscreen" if alternate == "1" else "inline",
                        "socket": where[0]}
    running.add(agent["id"])
    print(f"agent\t{compact(record)}")

data = os.environ.get("TX_DATA_DIR") or os.path.join(
    os.environ.get("XDG_DATA_HOME") or os.path.expanduser("~/.local/share"), "tx-ide")
store = os.path.join(data, "plugins", "artifacts")
new = running - known
touchers = set()
for entry in os.scandir(store) if os.path.isdir(store) else []:
    if not entry.name.endswith(".json"):
        continue
    with open(entry.path) as file:
        try:
            artifact = json.load(file)
        except ValueError:
            continue
    sessions = {touch["session_id"] for touch in artifact.get("history", [])}
    if not sessions & running:
        continue
    if entry.stat().st_mtime < since and not sessions & new:
        continue
    touchers |= sessions
    print(f"artifact\t{artifact['id']}\t{compact(artifact)}")
for session in sorted(touchers):
    path = os.path.join(data, "agents", session, "agent.json")
    if os.path.isfile(path):
        with open(path) as file:
            print(f"name\t{session}\t{json.load(file)['name']}")

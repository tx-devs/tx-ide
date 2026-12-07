#!/usr/bin/env python3
"""Record an inline agent's terminal scrollback as it grows, exactly as the agent drew it.

Runs on the remote, next to the agent's tmux pane. Whenever lines scroll off the top of
the pane into tmux history, they are captured with their colours and appended to a file
that the laptop mirrors (append-only, so the mirror resumes by byte offset). Nothing is
rendered here: the lines are the agent's own output.

Each line is written with the full colour state it starts in. tmux writes colours as
changes only, so a background that began on an earlier line (the bar behind a
multi-line user message) would otherwise be lost when a pager draws lines one by one.

    scrollback.py <tmux socket name or path> <target pane> <output file>
"""

import os
import re
import subprocess
import sys
import time

SGR = re.compile(r"\x1b\[([0-9;:]*)m")
# escape sequences (CSI, and OSC such as hyperlinks): a line's text without them is what is
# compared to find reprints (tmux writes colours as changes, so they depend on where a
# capture starts)
ANSI = re.compile(r"\x1b\[[0-9;:?]*[A-Za-z]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
# Written when the pane's history is cleared (Claude clears and reprints the whole
# conversation when its terminal is resized): the reader drops everything before it.
# The file stays append-only, so the laptop's mirror keeps resuming by byte offset.
RESET_MARKER = "\x1b]777;tx;history-reset\x07"


def tmux(socket, *arguments):
    # a socket name (-L), or a socket path (-S): a tx server's
    flag = "-S" if socket.startswith("/") else "-L"
    return subprocess.run(["tmux", flag, socket, *arguments], capture_output=True, text=True).stdout


def apply_sgr(state, parameters):
    """Fold one SGR sequence into `state` (attribute -> SGR text)."""
    codes = parameters.replace(":", ";").split(";") if parameters else ["0"]
    index = 0
    while index < len(codes):
        code = int(codes[index] or 0)
        if code == 0:
            state.clear()
        elif code in (38, 48, 58):
            width = 3 if codes[index + 1] == "5" else 5
            state[code] = ";".join(codes[index:index + width])
            index += width - 1
        elif 30 <= code <= 37 or 90 <= code <= 97:
            state[38] = str(code)
        elif 40 <= code <= 47 or 100 <= code <= 107:
            state[48] = str(code)
        elif code in (39, 49, 59):
            state.pop(code - 1, None)
        elif code == 22:
            state.pop(1, None)
            state.pop(2, None)
        elif code in (23, 24, 25, 27, 28, 29):
            state.pop(code - 20, None)
        else:
            state[code] = str(code)
        index += 1


POLL_SECONDS = 0.3
# after a width change the engine reprints its conversation; wait until tmux's history has
# stopped changing this long before recording it again
SETTLE_SECONDS = 1.0


class Recorder:
    """Appends the lines that scroll off the pane to `output`, each with its colour state.

    A reprint (Claude clears and reprints its whole conversation when its width changes)
    must start the recording over. The size of tmux's history cannot tell: a long
    conversation is cleared and refilled between two polls. So the recorder checks that
    the last line it recorded is still where it was (asking tmux for the size and the
    lines at once, see snapshot), and after a width change records the whole history again
    once it has settled."""

    def __init__(self, socket, pane, output):
        self.socket, self.pane, self.output = socket, pane, output
        self.state = {}
        self.recorded = 0          # history lines recorded since the last reset
        self.last_line = None      # the newest of them, as text
        self.width = None
        self.settling_since = None # a width change waits for the reprint to settle
        self.settling_size = None

    def snapshot(self, first):
        """tmux's history size, and its lines from `first` to its end, in one tmux command: no
        output lands between the two, so the lines are exactly where the size says. (Asked
        apart, an agent printing fast shifts the lines in between, and the recorder took that
        for a reprint and recorded the whole history again on every poll.)"""
        head, *lines = self.tmux(
            "display", "-p", "-t", self.pane, "#{history_size}", ";",
            "capture-pane", "-p", "-e", "-N", "-t", self.pane, "-S", str(first), "-E", "-1",
        ).split("\n")[:-1]
        history = int(head)
        return history, lines if history else []

    def tmux(self, *arguments):
        return tmux(self.socket, *arguments)

    def write(self, lines):
        for line in lines:
            prefix = "\x1b[0;" + ";".join(self.state.values()) + "m" if self.state else "\x1b[0m"
            self.output.write(prefix + line + "\x1b[0m\n")
            for match in SGR.finditer(line):
                apply_sgr(self.state, match.group(1))
        self.output.flush()

    def record_all(self, reset):
        """Start over: everything in tmux's history now."""
        if reset:
            self.output.write(RESET_MARKER + "\n")
        self.state.clear()
        self.recorded, lines = self.snapshot("-")
        self.write(lines)
        self.last_line = ANSI.sub("", lines[-1]) if lines else None

    def poll(self):
        history, width = map(int, self.tmux("display", "-p", "-t", self.pane,
                                            "#{history_size} #{pane_width}").split())
        if self.width is None:
            self.width = width
            # a restarted recorder appends to an earlier recording: start over in it
            self.record_all(reset=self.output.tell() > 0)
            return
        now = time.time()
        if width != self.width:
            self.width, self.settling_since, self.settling_size = width, now, history
            return
        if self.settling_since is not None:
            if history != self.settling_size:
                self.settling_since, self.settling_size = now, history
            elif now - self.settling_since >= SETTLE_SECONDS:
                self.settling_since = None
                self.record_all(reset=True)
            return
        if not self.recorded:
            if history:
                self.record_all(reset=False)
            return
        if history < self.recorded:  # cleared
            self.record_all(reset=True)
            return
        # the newest recorded line and everything after it
        now_history, lines = self.snapshot(self.recorded - history - 1)
        if now_history != history:  # more output since: the next poll takes it
            return
        if ANSI.sub("", lines[0]) != self.last_line:  # not where it was: a reprint
            self.record_all(reset=True)
            return
        if len(lines) > 1:
            self.write(lines[1:])
            self.recorded = history
            self.last_line = ANSI.sub("", lines[-1])


def main():
    socket, pane, output_path = sys.argv[1:4]
    with open(output_path, "a") as output:
        output.seek(0, os.SEEK_END)
        recorder = Recorder(socket, pane, output)
        while True:
            recorder.poll()
            time.sleep(POLL_SECONDS)


if __name__ == "__main__":
    main()

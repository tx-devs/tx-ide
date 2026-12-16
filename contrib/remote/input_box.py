#!/usr/bin/env python3
"""The tx input box: a local line editor for a remote (or local) agent.

Typing stays local (zero delay); Enter delivers the finished text to the agent's pane as
one bracketed paste. Drawn like the engines' own input: a rule above (on the right the model
and context size, published by viewer.py in the tmux option @tx_status,
followed by SIGWINCH), the text after the engine's prompt
with a hanging indent and word wrap, a margin on the right, and a rule below carrying the
host the agent runs on.

    input_box.py <tmux socket name> <agent pane> <host> <engine> <view pane>

Keys: Enter sends (an empty Enter is forwarded: it confirms the agent's dialogs), Ctrl-J
inserts a newline, Esc interrupts, Shift-Tab is forwarded, Ctrl-C clears the text (or, when
empty, is forwarded). PageUp/PageDown, Ctrl-U/Ctrl-D, End/Ctrl-F and Ctrl-G scroll the
view above. Editing: arrows, Home/Ctrl-A, Ctrl-E, Ctrl-K, Ctrl-W, Alt-Backspace,
Alt-arrows/Alt-B/Alt-F, Delete; Up/Down past the first/last row walk the history.
"""

import codecs
import json
import os
import re
import select
import signal
import subprocess
import sys
import termios
import time
import tty
import unicodedata

# tells the view the operator sent a message (viewer.py SENT_KEY)
SENT_KEY = "\x1b]777;tx;sent\x1b\\"
HERE = os.path.dirname(os.path.abspath(__file__))
INDENT = 2          # the text starts after "<prompt> "; wrapped rows line up with it
RIGHT_MARGIN = 2    # like Claude's input: wrapped text stops short of the edge
MIN_ROWS, MAX_ROWS = 3, 10
HISTORY_SIZE = 500
RULE = "\x1b[38;5;240m"
DIM = "\x1b[38;5;246m"
# the same colours as tmux border styles, for the rules drawn as pane borders
BORDER_STYLE = "fg=colour240"
BORDER_LINE, BORDER_TEXT = "#[fg=colour240]", "#[fg=colour246]"
RESET = "\x1b[0m"
PASTE_START, PASTE_END = "\x1b[200~", "\x1b[201~"
# how long after an Esc the view may move a draft from the engine's input here
PULL_WINDOW_SECONDS = 5


def read_profile(path):
    """key='value' (or key=value) lines of an engine profile."""
    return dict(re.findall(r"^(\w+)='?(.*?)'?$", open(path).read(), re.MULTILINE))


def escape(text):
    """`text` shown literally in a tmux format."""
    return text.replace("#", "##")


def width_of(character):
    if unicodedata.combining(character):
        return 0
    return 2 if unicodedata.east_asian_width(character) in "WF" else 1


def wrap(text, width):
    """Rows of `text` as (start, end) index ranges: one logical line after another, each
    wrapped at word boundaries (a word longer than a row is cut). A row's trailing space
    stays on it, as in Claude's input."""
    rows = []
    line_start = 0
    for line in text.split("\n"):
        start, used, last_space = line_start, 0, None
        index = line_start
        line_end = line_start + len(line)
        while index < line_end:
            character_width = width_of(text[index])
            if used + character_width > width and index > start:
                if text[index] == " ":
                    # the space that would overflow ends the row
                    rows.append((start, index + 1))
                    start, index = index + 1, index + 1
                elif last_space is not None:
                    rows.append((start, last_space + 1))
                    start, index = last_space + 1, last_space + 1
                else:
                    rows.append((start, index))
                    start = index
                used, last_space = 0, None
                continue
            if text[index] == " ":
                last_space = index
            used += character_width
            index += 1
        rows.append((start, line_end))
        line_start = line_end + 1
    return rows


def row_of(rows, cursor):
    """The row the cursor sits on: at a soft wrap, the start of the next row."""
    for number, (start, end) in enumerate(rows):
        following = rows[number + 1][0] if number + 1 < len(rows) else None
        if start <= cursor < end or (cursor == end and following != end):
            return number
    return len(rows) - 1


class InputBox:
    def __init__(self, socket, agent_pane, host, engine, view_pane):
        profile = read_profile(os.path.join(HERE, "profiles", engine + ".zsh"))
        self.prompt = profile["input_prompt"]
        self.interrupt_key = profile["interrupt_key"]
        self.clear_input_key = profile.get("clear_input_key")
        self.socket, self.agent_pane, self.host, self.view_pane = socket, agent_pane, host, view_pane
        self.own_pane = os.environ["TMUX_PANE"]
        self.details = ""
        self.text, self.cursor = "", 0
        self.history_path = os.path.join(HERE, "cache", "input-history.jsonl")
        os.makedirs(os.path.dirname(self.history_path), exist_ok=True)
        self.history = self.load_history()
        self.history_index = len(self.history)
        self.draft = ""          # the text being written while walking the history
        self.goal_column = None  # where Up/Down aim, kept across short rows
        self.moved_vertically = False
        self.message = ""        # a one-off note shown in the top rule ("→ interrupt sent")
        self.box_rows = 0
        # the draft survives a restart of the box (a reload, a crash): kept in a file
        self.draft_path = os.path.join(HERE, "cache", f"draft-{socket}.txt")
        self.saved_text = ""
        if os.path.exists(self.draft_path):
            with open(self.draft_path) as draft_file:
                self.text = self.saved_text = draft_file.read()
            self.cursor = len(self.text)
        self.top_row = 0         # the first text row shown, when the text outgrows the box
        # above the view, the rules are tmux's pane borders (the top one over the box, the
        # bottom one between box and view), so no blank border row separates box and view
        self.borders = self.tmux("display", "-p", "-t", self.own_pane, "#{pane_at_top}").strip() == "1"
        self.border_label = None
        if self.borders:
            # tmux gives every pane a status line or none: on top, the box's is the slim rule
            # above it (model and context) and the view's is the rule between box and view
            # (which message, the host); the box itself draws only its text
            window = self.tmux("display", "-p", "-t", self.own_pane, "#{window_id}").strip()
            for option, value in (("pane-border-status", "top"), ("pane-border-lines", "single"),
                                  ("pane-border-style", BORDER_STYLE),
                                  ("pane-active-border-style", BORDER_STYLE)):
                self.tmux("set", "-w", "-t", window, option, value)
        self.read_status()

    # ----- tmux -----
    def tmux(self, *arguments):
        return subprocess.run(["tmux", "-L", self.socket, *arguments],
                              capture_output=True, text=True).stdout

    def send_text(self, text):
        # one write: bracketed paste + Enter; the paste markers tell the engine exactly where
        # the text ends, so the Enter right after it submits
        data = (PASTE_START + text + PASTE_END + "\r").encode()
        self.tmux("send-keys", "-t", self.agent_pane, "-H", *[format(byte, "02x") for byte in data])

    def forward_key(self, key):
        self.tmux("send-keys", "-t", self.agent_pane, key)

    def view_key(self, key):
        self.tmux("send-keys", "-t", self.view_pane, key)

    # ----- the draft moving between this box and the engine's own input -----
    def pulled_path(self):
        return os.path.join(HERE, "cache", f"pulled-{self.socket}.txt")

    def take_pulled(self):
        """The view found unsent text in the engine's input (an Esc-cancel puts the prompt
        back there; or it was typed in direct mode), wrote it to a file and cleared the
        engine's input: it continues here."""
        path = self.pulled_path()
        if not os.path.exists(path):
            return
        with open(path) as pulled_file:
            pulled = pulled_file.read()
        os.remove(path)
        if pulled in self.text:
            return   # already here (a second copy of the same draft)
        if self.text:
            self.text += "\n"
        self.text += pulled
        self.cursor = len(self.text)

    def hand_over(self):
        """Ctrl-] into direct mode: the draft goes into the engine's own input (a bracketed
        paste without the Enter) and this box empties."""
        if self.text:
            data = (PASTE_START + self.text + PASTE_END).encode()
            self.tmux("send-keys", "-t", self.agent_pane, "-H", *[format(byte, "02x") for byte in data])
            self.text, self.cursor, self.top_row = "", 0, 0

    def read_status(self):
        self.details = self.tmux("show", "-gv", "@tx_status").strip()

    # ----- history -----
    def load_history(self):
        if not os.path.exists(self.history_path):
            return []
        with open(self.history_path) as history_file:
            return [json.loads(line) for line in history_file][-HISTORY_SIZE:]

    def remember(self, text):
        if not self.history or self.history[-1] != text:
            self.history.append(text)
            with open(self.history_path, "a") as history_file:
                history_file.write(json.dumps(text) + "\n")
        self.history_index = len(self.history)

    def walk_history(self, step):
        index = self.history_index + step
        if not 0 <= index <= len(self.history):
            return
        if self.history_index == len(self.history):
            self.draft = self.text
        self.history_index = index
        self.text = self.history[index] if index < len(self.history) else self.draft
        self.cursor = len(self.text)

    # ----- editing -----
    def insert(self, text):
        self.text = self.text[:self.cursor] + text + self.text[self.cursor:]
        self.cursor += len(text)

    def delete_range(self, start, end):
        self.text = self.text[:start] + self.text[end:]
        self.cursor = start

    def word_start(self):
        index = self.cursor
        while index > 0 and not self.text[index - 1].isalnum():
            index -= 1
        while index > 0 and self.text[index - 1].isalnum():
            index -= 1
        return index

    def word_end(self):
        index = self.cursor
        while index < len(self.text) and not self.text[index].isalnum():
            index += 1
        while index < len(self.text) and self.text[index].isalnum():
            index += 1
        return index

    def line_start(self):
        return self.text.rfind("\n", 0, self.cursor) + 1

    def line_end(self):
        end = self.text.find("\n", self.cursor)
        return len(self.text) if end < 0 else end

    def move_vertically(self, step):
        """Up/Down: the same column on the row above/below; past the first or last row,
        the history."""
        self.moved_vertically = True
        rows = wrap(self.text, self.text_width())
        row = row_of(rows, self.cursor)
        target = row + step
        if not 0 <= target < len(rows):
            self.walk_history(step)
            self.goal_column = None
            return
        if self.goal_column is None:
            start = rows[row][0]
            self.goal_column = sum(width_of(character) for character in self.text[start:self.cursor])
        start, end = rows[target]
        if target + 1 < len(rows) and rows[target + 1][0] == end and end > start:
            end -= 1  # stay on this row: its end is the next row's start
        index, used = start, 0
        while index < end and used + width_of(self.text[index]) <= self.goal_column:
            used += width_of(self.text[index])
            index += 1
        self.cursor = index

    def submit(self):
        text = self.text
        if not text.strip():
            self.forward_key("Enter")  # an empty Enter confirms dialogs and menus in the agent
        else:
            self.remember(text)
            if self.clear_input_key and self.tmux("show", "-gv", "@tx_engine_stale").strip() == "1":
                # the engine still shows a draft that was already moved here: clear it, or
                # the engine would send it along with this text
                self.forward_key(self.clear_input_key)
            self.send_text(text)
            # like Claude: sending jumps the view back to live; and the view pins this message
            # (only this one: a peer agent's arriving later leaves the view alone)
            self.tmux("send-keys", "-t", self.view_pane, "-l", SENT_KEY)
        self.text, self.cursor, self.draft, self.top_row = "", 0, "", 0

    # ----- keys -----
    def handle(self, data):
        """Apply every key in `data` (text from the terminal)."""
        self.message = ""
        index = 0
        while index < len(data):
            rest = data[index:]
            if rest.startswith(PASTE_START):
                end = rest.find(PASTE_END)
                if end < 0:   # the rest of the paste is still on its way
                    return rest
                self.insert(rest[len(PASTE_START):end].replace("\r\n", "\n").replace("\r", "\n"))
                index += end + len(PASTE_END)
                continue
            self.moved_vertically = False
            index += self.key(rest)
            if not self.moved_vertically:   # Up/Down keep aiming at the same column
                self.goal_column = None
        return ""

    def key(self, rest):
        """Apply the key at the start of `rest`; how many characters it took."""
        sequences = {
            "\x1b[A": lambda: self.move_vertically(-1), "\x1bOA": lambda: self.move_vertically(-1),
            "\x1b[B": lambda: self.move_vertically(1), "\x1bOB": lambda: self.move_vertically(1),
            "\x1b[C": self.right, "\x1bOC": self.right,
            "\x1b[D": self.left, "\x1bOD": self.left,
            "\x1b[1;3C": self.word_right, "\x1b[1;5C": self.word_right, "\x1bf": self.word_right,
            "\x1b[1;3D": self.word_left, "\x1b[1;5D": self.word_left, "\x1bb": self.word_left,
            "\x1b\x7f": lambda: self.delete_range(self.word_start(), self.cursor),
            "\x1b[3~": lambda: self.delete_range(self.cursor, min(len(self.text), self.cursor + 1)),
            "\x1b[H": self.home, "\x1bOH": self.home, "\x1b[1~": self.home,
            # scrolling the view above (instant, local); the text and focus stay here
            "\x1b[5~": lambda: self.view_key("PPage"), "\x1b[6~": lambda: self.view_key("NPage"),
            "\x1b[F": lambda: self.view_key("End"), "\x1bOF": lambda: self.view_key("End"),
            "\x1b[4~": lambda: self.view_key("End"), "\x1b[1;5F": lambda: self.view_key("End"),
            "\x1b[Z": self.shift_tab,
            "\x1b[I": lambda: None, "\x1b[O": lambda: None,   # focus in/out
        }
        for sequence, action in sequences.items():
            if rest.startswith(sequence):
                action()
                return len(sequence)
        character = rest[0]
        if character == "\x1b":
            if len(rest) == 1:   # a lone Esc (tmux passes it at once: escape-time 0)
                self.forward_key(self.interrupt_key)
                self.message = "→ interrupt sent"
                # the engine may put the cancelled prompt back in its input: the view moves
                # it here for a few seconds (viewer.py, @tx_pull_until)
                self.tmux("set", "-g", "@tx_pull_until", str(time.time() + PULL_WINDOW_SECONDS))
                return 1
            unknown = re.match(r"\x1b\[[0-9;:?]*[ -/]*[@-~]|\x1b.", rest)
            return unknown.end()
        controls = {
            "\r": self.submit,
            "\n": lambda: self.insert("\n"),
            "\x7f": lambda: self.delete_range(max(0, self.cursor - 1), self.cursor),
            "\x08": lambda: self.delete_range(max(0, self.cursor - 1), self.cursor),
            "\x01": self.home,
            "\x05": lambda: setattr(self, "cursor", self.line_end()),
            "\x0b": lambda: self.delete_range(self.cursor, self.line_end()),
            "\x17": lambda: self.delete_range(self.word_start(), self.cursor),
            "\x03": self.control_c,
            "\x15": lambda: self.view_key("C-u"), "\x04": lambda: self.view_key("C-d"),
            "\x06": lambda: self.view_key("End"), "\x07": lambda: self.view_key("C-g"),
        }
        if character in controls:
            controls[character]()
        elif character >= " " or character == "\t":
            self.insert(character)
        return 1

    def right(self):
        if not self.text:   # an empty box: Left/Right step through the messages in the view
            self.view_key("C-n")
        self.cursor = min(len(self.text), self.cursor + 1)

    def left(self):
        if not self.text:
            self.view_key("C-g")
        self.cursor = max(0, self.cursor - 1)

    def word_right(self):
        self.cursor = self.word_end()

    def word_left(self):
        self.cursor = self.word_start()

    def home(self):
        self.cursor = self.line_start()

    def control_c(self):
        if self.text:
            self.text, self.cursor = "", 0
        else:
            self.forward_key("C-c")
            self.message = "→ Ctrl-C sent"

    def shift_tab(self):
        self.forward_key("BTab")
        self.message = "→ Shift-Tab sent"

    # ----- drawing -----
    def text_width(self):
        return max(1, os.get_terminal_size().columns - INDENT - RIGHT_MARGIN)

    def save_draft(self):
        if self.text != self.saved_text:
            with open(self.draft_path, "w") as draft_file:
                draft_file.write(self.text)
            self.saved_text = self.text

    def draw(self):
        self.save_draft()
        columns, height = os.get_terminal_size()
        rows = wrap(self.text, self.text_width())
        rules = 0 if self.borders else 2   # rule rows drawn here (else they are tmux's borders)
        wanted = min(MAX_ROWS, max(MIN_ROWS, len(rows) + 2)) - 2 + rules
        if wanted != self.box_rows or height != wanted:
            self.box_rows = wanted
            self.tmux("resize-pane", "-t", self.own_pane, "-y", str(wanted))
        visible = max(1, min(height, wanted) - rules)
        cursor_row = row_of(rows, self.cursor)
        # keep the cursor's row in view when the text outgrows the box
        self.top_row = min(max(self.top_row, cursor_row - visible + 1), cursor_row)
        self.top_row = max(0, min(self.top_row, max(0, len(rows) - visible)))
        lines = [] if self.borders else [self.top_rule(columns)]
        for number in range(self.top_row, self.top_row + visible):
            if number < len(rows):
                start, end = rows[number]
                lead = f"\x1b[1m{self.prompt}\x1b[22m " if number == 0 else " " * INDENT
                lines.append(lead + self.text[start:end].replace("\t", " "))
            else:
                lines.append("")
        if self.borders:
            self.set_border_label()
        else:
            lines.append(self.bottom_rule(columns))
        output = "\x1b[?25l\x1b[H" + "".join(
            f"\x1b[{number + 1};1H\x1b[2K{line}{RESET}" for number, line in enumerate(lines))
        start = rows[cursor_row][0]
        column = INDENT + sum(width_of(character) for character in self.text[start:self.cursor])
        output += f"\x1b[{cursor_row - self.top_row + 1 + rules // 2};{column + 1}H\x1b[?25h"
        sys.stdout.write(output)
        sys.stdout.flush()

    def set_border_label(self):
        """The rules as pane borders: above the box (its own top border) which message the view
        shows (the window option @tx_message, kept by viewer.py) on the left, and the model and
        context, or a one-off note, on the right; below it (the view's top border) the agent's
        background work (@tx_background, kept by viewer.py too) and the host."""
        details = self.message or self.details
        above = (f"#{{?@tx_message,{BORDER_TEXT} #{{@tx_message}} ,}}" + (
            f"#[align=right]{BORDER_TEXT} {escape(details)} {BORDER_LINE}─" if details else ""))
        below = (f"#[align=right]{BORDER_TEXT} #{{?@tx_background,#{{@tx_background}} - ,}}"
                 f"{escape(self.host)} {BORDER_LINE}─")
        if (above, below) != self.border_label:
            self.border_label = (above, below)
            self.tmux("set", "-p", "-t", self.own_pane, "pane-border-format", above)
            self.tmux("set", "-p", "-t", self.view_pane, "pane-border-format", below)

    def top_rule(self, columns):
        details = self.message or self.details
        label = f" {details} " if details else ""
        fill = columns - len(label) - 1
        if fill < 1:
            label, fill = "", columns
        return f"{RULE}{'─' * fill}{DIM}{label}{RULE}{'─' if label else ''}"

    def bottom_rule(self, columns):
        host = f" {self.host} "
        fill = columns - len(host) - 1
        if fill < 1:
            host, fill = "", columns
        return f"{RULE}{'─' * fill}{DIM}{host}{RULE}{'─' if host else ''}"


def main():
    box = InputBox(*sys.argv[1:6])
    descriptor = sys.stdin.fileno()
    saved = termios.tcgetattr(descriptor)
    tty.setraw(descriptor)
    # the view (viewer.py) sends SIGWINCH when the agent's model or context changed; tmux
    # sends it on resizes: both just redraw, woken through this pipe
    wake_read, wake_write = os.pipe()
    os.set_blocking(wake_write, False)
    signal.set_wakeup_fd(wake_write)
    # SIGUSR1: the view pulled the engine's draft; SIGUSR2: hand ours over (toggle.sh)
    for signal_number in (signal.SIGWINCH, signal.SIGUSR1, signal.SIGUSR2):
        signal.signal(signal_number, lambda *_: None)
    sys.stdout.write("\x1b[?2004h\x1b[2J")   # bracketed paste: a paste arrives as one piece
    pending = ""
    decoder = codecs.getincrementaldecoder("utf-8")("replace")
    try:
        box.draw()
        while True:
            ready, _, _ = select.select([descriptor, wake_read], [], [])
            if wake_read in ready:
                for signal_number in os.read(wake_read, 1024):   # the wakeup fd carries them
                    if signal_number == signal.SIGUSR1:
                        box.take_pulled()
                    elif signal_number == signal.SIGUSR2:
                        box.hand_over()
                    else:
                        box.read_status()
            if descriptor in ready:
                pending = box.handle(pending + decoder.decode(os.read(descriptor, 4096)))
            box.draw()
    finally:
        sys.stdout.write("\x1b[?2004l")
        sys.stdout.flush()
        termios.tcsetattr(descriptor, termios.TCSADRAIN, saved)


if __name__ == "__main__":
    main()

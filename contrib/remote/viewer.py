#!/usr/bin/env python3
"""A local, scrollable view of a remote agent's conversation, like Claude's full-screen
mode but without the agent's own input area: the tx input box below replaces it.

Nothing is rendered here. Every line shown is one the agent drew itself:
  - history: the lines that scrolled off the agent's screen on the remote (recorded by
    scrollback.py there, mirrored to `history_file` here);
  - live: the agent's current screen, as mosh shows it in a hidden local pane
    (`raw_pane`), up to the top of the agent's input box.
Both are stacked; at the bottom the view follows the live screen. Scrolling (wheel,
PageUp/PageDown, Ctrl-U/Ctrl-D, End) is local and instant, and while scrolled up new
output does not move the view. Ctrl-G jumps to the message before the top line, Ctrl-N to
the one after (the input box sends them for Left/Right while it is empty). With the input box above, the latest message sent stays at the
top, right below the box, and the answer grows under it until it fills the view; then the
view follows the newest output. Scrolling or End lets go of it until the next message. Like Claude's full-screen mode, small pills float at the
bottom right: the agent is waiting for an answer (a dialog replaced its input box),
new output arrived while scrolled up, or something sits below the agent's input box
(subagents, shells, unsent text).

    viewer.py <tmux socket name> <raw pane> <history file> <engine profile> [message times]
              [background work]

The message times (agent_stream.sh keeps them: `<epoch> TAB <first line>` per message sent)
add when a message was sent to the counter shown while scrolled back to it. The background work
(agent_stream.sh too, from background_tasks.py) is how many subagents and shells the agent has
running: shown in the rule between the input box and the view.

The engine profile (profiles/<engine>.zsh) says what the engine's input area looks like:
a rule line, then a line starting with `input_prompt`; and which text below that rule
(`hidden_markers`) is worth checking in the engine's own view.
"""

import codecs
import os
import re
import select
import signal
import subprocess
import sys
import termios
import time
import traceback
import tty
import unicodedata

FRAME_SECONDS = 0.05
SGR = re.compile(r"\x1b\[([0-9;:]*)m")
# CSI sequences and OSC strings (hyperlinks, ending in BEL or ESC \): zero columns wide
ANSI = re.compile(r"\x1b\[[0-9;:?]*[A-Za-z]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
CLOSE_HYPERLINK = "\x1b]8;;\x1b\\"
BOX_TOP = re.compile(r"^─{5}")

RESET_MARKER = "\x1b]777;tx;history-reset\x07"  # see scrollback.py
# what the input box sends this view when the operator sends a message (SENT_KEY there): back
# to the live tail, and the next new message is the one to pin
SENT_KEY = b"\x1b]777;tx;sent\x1b\\"
WHEEL_LINES = 3
PILL = "\x1b[0;48;5;238;38;5;252m"
PILL_URGENT = "\x1b[0;48;5;214;38;5;16;1m"
# what the engines show for content that is not on screen: such a draft cannot be read back
# longer than a mosh round trip: the screen may show the cleared text until then
CLEAR_RETRY_SECONDS = 2
# a draft is moved only once it has looked the same this long (a redraw, or a frame mosh
# has only half updated, can make the cursor test misfire for a moment) ...
DRAFT_STABLE_SECONDS = 0.4
# ... and moving is re-armed only after the engine's input has looked empty this long:
# a single frame is not enough, the old text can still be on screen after it
EMPTY_STABLE_SECONDS = 1.0
PLACEHOLDER = re.compile(r"\[(Pasted text|Image)[^\]]*\]")


def apply_sgr(state, parameters):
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


def read_profile(path):
    """key='value' lines of an engine profile."""
    return dict(re.findall(r"^(\w+)='(.*)'", open(path).read(), re.MULTILINE))


def fit(line, width):
    """`line` cut to `width` columns, keeping its escape sequences: a longer line would
    wrap onto the next row of the view."""
    columns = 0
    for match in re.finditer(ANSI.pattern + "|.", line):
        piece = match.group()
        if piece[0] != "\x1b":
            columns += 2 if unicodedata.east_asian_width(piece) in "WF" else 1
            if columns > width:
                return line[:match.start()]
    return line


def width_of(text):
    return sum(2 if unicodedata.east_asian_width(character) in "WF" else 1 for character in text)


URL = re.compile(r"https?://[^\s<>\"'`]+")
URL_CHARACTERS = re.compile(r"[^\s<>\"'`]+")
TRAILING_PUNCTUATION = ".,;:!?)]}"
OPENER = os.environ.get("TX_OPEN", "open" if sys.platform == "darwin" else "xdg-open")
OPENED_PILL_SECONDS = 2
# background_tasks.py writes at least every 10 s: after this long without, its count is old
BACKGROUND_STALE_SECONDS = 30


def cells(line):
    """The visible characters of a drawn line, one per column (wide characters take two),
    with the hyperlink target (OSC 8) each one carries, if any."""
    characters, targets = [], []
    target = None
    for match in re.finditer(ANSI.pattern + "|.", line):
        piece = match.group()
        if piece.startswith("\x1b]8;"):
            target = piece[piece.index(";", 4) + 1:].rstrip("\x07").removesuffix("\x1b\\") or None
        elif piece[0] != "\x1b":
            columns = 2 if unicodedata.east_asian_width(piece) in "WF" else 1
            characters.extend([piece] + [""] * (columns - 1))
            targets.extend([target] * columns)
    return characters, targets


def link_at(rows, row, column, width):
    """The URL under a click. A hyperlink's own target when the engine marked the text as a
    link (Claude does, even across wrapped rows); otherwise a plain URL found in the text,
    joined back together when it was wrapped onto the next rows (your own messages, and the
    live part of a remote screen, which mosh passes without hyperlinks)."""
    grid = [cells(line) for line in rows]
    characters, targets = grid[row]
    if column < len(targets) and targets[column]:
        return targets[column]
    texts = ["".join(character or "\0" for character in characters) for characters, _ in grid]
    start = row
    while start > 0 and continues(texts[start - 1], texts[start], width):
        start -= 1
    end = row
    while end + 1 < len(texts) and continues(texts[end], texts[end + 1], width):
        end += 1
    joined, positions = "", []   # the wrapped rows as one string, and where each character sits
    for current in range(start, end + 1):
        piece = texts[current].rstrip()
        offset = 0
        if current > start:
            offset = len(piece) - len(piece.lstrip())
            piece = piece.lstrip()
        joined += piece
        positions += [(current, offset + index) for index in range(len(piece))]
    for match in URL.finditer(joined):
        if (row, column) in positions[match.start():match.end()]:
            return match.group().replace("\0", "").rstrip(TRAILING_PUNCTUATION)
    return None


def continues(previous, following, width):
    """Whether a URL may carry on from the end of `previous` onto `following`: `previous` was
    filled to the edge and ends in URL characters, `following` starts with them."""
    stripped = previous.rstrip()
    return len(stripped) >= width - 3 and URL_CHARACTERS.search(stripped[-1:]) is not None \
        and URL_CHARACTERS.match(following.lstrip()) is not None


def unwrap(rows, prompt, width):
    """The text of an engine's input from its rows on screen. Every row after the first
    is indented 2 columns, whether it wrapped or followed a newline, so the newlines are
    guessed: a row was wrapped when the next row's first word would not have fitted on it
    (the engines wrap at word boundaries, 1-2 columns short of the edge)."""
    lead = len(prompt) + 1
    pieces = [row[lead:] if index == 0 else row[2:] for index, row in enumerate(rows)]
    text = pieces[0] if pieces else ""
    for index in range(1, len(pieces)):
        previous_width = width_of(rows[index - 1])
        piece = pieces[index]
        first_word = piece.split(" ")[0]
        if not piece or previous_width + 1 + width_of(first_word) <= width - 2:
            text += "\n" + piece               # it would have fitted: a real newline
        elif " " not in pieces[index - 1] and previous_width >= width - 2:
            text += piece                      # a word longer than a row, cut
        else:
            text += " " + piece                # wrapped at a space
    return text


def plain(line):
    return ANSI.sub("", line).replace(" ", " ").rstrip()


class Viewer:
    def __init__(self, socket, raw_pane, history_path, profile_path, times_path=None, background_path=None):
        profile = read_profile(profile_path)
        self.input_prompt = profile["input_prompt"]
        self.hidden_markers = re.compile(profile["hidden_markers"])
        self.status_pattern = re.compile(profile["status_pattern"], re.MULTILINE)
        self.status = None
        self.clear_input_key = profile.get("clear_input_key")
        # the draft found in the engine's input was moved to the input box: wait until the
        # engine shows its input empty before moving anything again (over mosh the screen
        # shows the old text for a round trip after the clear key)
        self.pull_pending = False
        self.cleared_at = 0.0
        self.empty_since = None              # when the engine's input started looking empty
        self.candidate, self.candidate_since = None, 0.0   # the draft seen, and since when
        self.stale_published = None
        self.pull_armed = False
        self.retry_clear_until = 0.0   # the clear key may be repeated until then (pull_draft)
        # shared with the input box (input_box.py reads the pulled draft from there)
        self.cache_directory = os.path.join(os.path.dirname(os.path.abspath(__file__)), "cache")
        self.socket = socket
        self.raw_pane = raw_pane
        # read as bytes and decoded here: the copy is mid-write now and then, and a character
        # cut in two waits for its other half instead of failing
        self.history_file = open(history_path, "rb")
        self.history_decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.history = []
        self.history_messages = []   # indexes in history of the first lines of messages sent
        self.message_label = None    # what the view's border says (message n of all)
        self.times_file = open(times_path, "rb") if times_path else None
        self.times_decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.times_pending = ""
        self.sent_times = []         # (epoch, first line) of every message sent, oldest first
        self.sent_lookup = (None, None)   # (what it was worked out for, when that was sent)
        self.background_file = open(background_path) if background_path else None
        self.background_pending = ""
        self.background = None       # (subagents, shells), the latest known
        self.background_label = None # what the view's border says about it
        self.pending = ""
        self.offset = 0          # lines scrolled up from the bottom
        self.anchor = None       # index of the top line while scrolled up
        self.jump = 0            # a message jump asked for: -1 the one before, 1 the one after
        self.held = None         # the line a jump put at the top, held there (blank rows below)
        self.frame_top = 0       # the index of the line shown at the top
        self.seen = None         # what the conversation looked like when scrolling up began
        self.opened = None       # (url, when) of the last link opened by a click
        self.total = 0
        self.previous_frame = []
        self.frame_lines, self.frame_width = [], 80
        self.resized = True
        self.box_above = False
        # with the input box above: the latest message the operator sent stays at the top, right
        # below the box, and the answer grows under it; scrolling (or End: follow the tail) lets
        # go of it until the next one. A message from anywhere else (a peer agent, a hook) leaves
        # the view where it is.
        self.pinned_text = None  # the first line of the message pinned
        self.pinning = False
        self.latest_text = None  # the first line of the newest message seen
        self.sent = True         # the operator sent the next new message (on open: the latest)

    def tmux(self, *arguments):
        return subprocess.run(["tmux", "-L", self.socket, *arguments],
                              capture_output=True, text=True).stdout

    def read_history(self):
        chunk = self.history_decoder.decode(self.history_file.read())
        if not chunk:
            return
        self.pending += chunk
        *complete, self.pending = self.pending.split("\n")
        for line in complete:
            if line == RESET_MARKER:  # the agent reprinted its history (e.g. after a resize)
                self.history = []
                self.history_messages = []
                self.anchor = None
            else:
                if self.is_message(line):
                    self.history_messages.append(len(self.history))
                self.history.append(line)

    def read_times(self):
        if not self.times_file:
            return
        self.times_pending += self.times_decoder.decode(self.times_file.read())
        *complete, self.times_pending = self.times_pending.split("\n")
        for line in complete:
            if line:   # an empty line is the stream's heartbeat
                sent, text = line.split("\t", 1)
                self.sent_times.append((float(sent), " ".join(text.split())))

    def read_background(self):
        """The agent's background work, for the view's border (the window option @tx_background,
        shown in the rule between the input box and the view)."""
        if not self.background_file:
            return
        self.background_pending += self.background_file.read()
        *complete, self.background_pending = self.background_pending.split("\n")
        for line in complete:
            if line:   # an empty line is the stream's heartbeat
                _, agents, shells = line.split("\t")
                self.background = (int(agents), int(shells))
        written = os.fstat(self.background_file.fileno()).st_mtime
        label = self.describe_background(written, time.time() - written > BACKGROUND_STALE_SECONDS)
        if label != self.background_label:
            self.background_label = label
            self.tmux("set", "-w", "-t", os.environ["TMUX_PANE"], "@tx_background", label)

    def describe_background(self, written, stale):
        if self.background is None:
            return "background work unknown" if stale else ""
        agents, shells = self.background
        work = " - ".join(f"{count} {name}{'s' if count > 1 else ''}"
                          for count, name in ((agents, "agent"), (shells, "shell")) if count)
        if work and stale:   # the connection is down, or the engine's files changed
            return f"{work} at {time.strftime('%H:%M', time.localtime(written))}"
        return work

    def sent_at(self, messages, lines, number):
        """When message `number` (1-based) on screen was sent, or None. The screen's messages
        are matched in order to the list's by their first row, a prefix of the message's first
        line (the rest wrapped); entries that never showed (a hook's, a notification) are
        skipped. A message shown again (the agent reprinted part of its conversation) takes the
        time of its earlier match."""
        prompt = len(self.input_prompt) + 1
        position = 0
        for index in messages[:number]:
            shown = " ".join(plain(lines[index])[prompt:].split())
            later = (at for at in range(position, len(self.sent_times))
                     if self.sent_times[at][1].startswith(shown))
            earlier = (at for at in range(position - 1, -1, -1)
                       if self.sent_times[at][1].startswith(shown))
            match = next(later, None)
            if match is not None:
                position = match + 1
            else:
                match = next(earlier, None)
            sent = None if match is None else self.sent_times[match][0]
        return sent

    def live_screen(self):
        """The agent's screen above its input box, and whether anything worth checking
        is hidden below it."""
        state = {}
        rows = []
        for line in self.tmux("capture-pane", "-p", "-e", "-N", "-t", self.raw_pane).split("\n")[:-1]:
            prefix = "\x1b[0;" + ";".join(state.values()) + "m" if state else "\x1b[0m"
            rows.append(prefix + line)
            for match in SGR.finditer(line):
                apply_sgr(state, match.group(1))
        texts = [plain(row) for row in rows]
        cursor_x, cursor_y, width, direct, pull_until = self.tmux(
            "display", "-p", "-t", self.raw_pane,
            "#{cursor_x}\t#{cursor_y}\t#{pane_width}\t#{window_active}\t#{@tx_pull_until}").rstrip("\n").split("\t")
        cursor_x, cursor_y, width, direct = int(cursor_x), int(cursor_y), int(width), int(direct)
        # drafts are moved only for a moment after you made one: an Esc-cancel (the box) or
        # ctrl-] back from direct mode (toggle.sh) set @tx_pull_until. Text that appears in
        # the engine's input otherwise is typed by someone else (tx send, a peer agent)
        # and is about to be submitted.
        self.pull_armed = time.time() < float(pull_until or 0)
        for top in range(len(texts) - 2, -1, -1):
            if BOX_TOP.match(texts[top]) and texts[top + 1].startswith(self.input_prompt):
                below = texts[top:]
                # every engine keeps the real cursor at the end of its input: anywhere but
                # just after the prompt means unsent text (placeholders don't move it)
                typed = (cursor_x, cursor_y) != (len(self.input_prompt) + 1, top + 1)
                worth = typed or any(self.hidden_markers.search(text) for text in below)
                self.publish_status("\n".join(below[2:]))
                if self.clear_input_key:
                    self.follow_draft(typed, direct, texts[top + 1:], width)
                live = rows[:top]
                while live and not plain(live[-1]):
                    live.pop()
                return live, worth, False
        return rows, False, True  # no input box: a dialog or question waits for an answer

    def follow_draft(self, typed, direct, rows, width):
        """Move the engine's unsent text into the input box once it is steady; re-arm only
        after the engine's input has stayed empty."""
        now = time.time()
        # text already moved to the box but still in the engine (its clear is on the way):
        # sending now would deliver it twice, so the box clears it first (@tx_engine_stale)
        stale = self.pull_pending and typed
        if stale != self.stale_published:
            self.stale_published = stale
            self.tmux("set", "-g", "@tx_engine_stale", "1" if stale else "0")
        if not typed:
            self.candidate = None
            if self.empty_since is None:
                self.empty_since = now
            if now - self.empty_since >= EMPTY_STABLE_SECONDS:
                self.pull_pending = False
            return
        self.empty_since = None
        if self.pull_pending:
            # never outside the window: the clear key interrupts an engine that is working
            # once its input is empty (Ctrl-C), so it is only sent right after you made a draft
            if now < self.retry_clear_until and now - self.cleared_at > CLEAR_RETRY_SECONDS:
                # still there: the clear key was lost (Claude swallows it while it is
                # still handling an interrupt); the draft is already in the box
                self.clear_engine_input()
            return
        if direct or not self.pull_armed:
            return
        input_rows = []
        for row in rows:
            if BOX_TOP.match(row):
                break
            input_rows.append(row)
        draft = unwrap(input_rows, self.input_prompt, width)
        if not draft.strip():
            return
        if draft != self.candidate:
            self.candidate, self.candidate_since = draft, now
        elif now - self.candidate_since >= DRAFT_STABLE_SECONDS:
            self.candidate = None
            self.pull_draft(draft)

    def pull_draft(self, draft):
        """Move the engine's unsent text into the tx input box, then clear the engine's input."""
        if PLACEHOLDER.search(draft):
            return   # the real content is not on screen: leave it in the engine
        # one draft per window: whatever appears in the engine's input afterwards is not yours
        self.tmux("set", "-gu", "@tx_pull_until")
        self.pull_armed = False
        self.retry_clear_until = time.time() + 2 * CLEAR_RETRY_SECONDS + 1
        path = os.path.join(self.cache_directory, f"pulled-{self.socket}.txt")
        with open(path, "w") as pulled_file:
            pulled_file.write(draft)
        self.pull_pending = True
        self.signal_other_panes(signal.SIGUSR1)
        self.clear_engine_input()

    def clear_engine_input(self):
        self.tmux("send-keys", "-t", self.raw_pane, self.clear_input_key)
        self.cleared_at = time.time()

    def signal_other_panes(self, signal_number):
        own_pane = os.environ["TMUX_PANE"]
        for pane in self.tmux("list-panes", "-t", own_pane, "-F", "#{pane_id} #{pane_pid}").split("\n"):
            if pane and not pane.startswith(own_pane + " "):
                os.kill(int(pane.split()[1]), signal_number)

    def publish_status(self, footer):
        """Hand the engine's model and context ("Opus 5.5 - 166.3K") to the input box
        (tmux option @tx_status, then SIGWINCH so it redraws: ignored by default, so it is
        harmless if it arrives before the box is ready), whenever they change."""
        found = self.status_pattern.search(footer)
        details = ""
        if found:
            parts = [found["model"].strip()]
            context = found.groupdict().get("context")  # not every engine shows it
            if context:
                parts.append(context)
            details = " - ".join(parts)
        status = details
        if status == self.status:
            return
        self.status = status
        self.tmux("set", "-g", "@tx_status", status)
        self.signal_other_panes(signal.SIGWINCH)

    def compose(self):
        live, worth, waiting = self.live_screen()
        # the newest history lines and the top of the live screen can overlap while the
        # two mirrors catch up with each other: drop the repeated lines
        history_texts = [plain(line) for line in self.history[-60:]]
        live_texts = [plain(line) for line in live]
        overlap = 0
        for size in range(min(len(history_texts), len(live_texts)), 0, -1):
            if history_texts[-size:] == live_texts[:size]:
                overlap = size
                break
        return self.history + live[overlap:], worth, waiting

    def handle_input(self, data, page):
        self.anchor = None
        offset_before = self.offset
        index = 0
        while index < len(data):
            rest = data[index:]
            mouse = re.match(rb"\x1b\[<(\d+);(\d+);(\d+)([Mm])", rest)
            if mouse:
                button = int(mouse.group(1))
                if button == 0 and mouse.group(4) == b"M":  # left click: open the link under it
                    self.open_link(int(mouse.group(3)) - 1, int(mouse.group(2)) - 1)
                elif button == 64:
                    self.offset += WHEEL_LINES
                elif button == 65:
                    self.offset -= WHEEL_LINES
                index += mouse.end()
                continue
            if rest.startswith(SENT_KEY):
                self.offset, self.held, self.sent = 0, None, True
                index += len(SENT_KEY)
                continue
            if rest[:1] in (b"\x07", b"\x0e"):   # ctrl-g / ctrl-n: the message before / after
                self.jump = -1 if rest[:1] == b"\x07" else 1
                index += 1
                continue
            for sequence, change in ((b"\x1b[5~", page), (b"\x1b[6~", -page),
                                     (b"\x15", page // 2), (b"\x04", -(page // 2))):
                if rest.startswith(sequence):
                    self.offset += change
                    index += len(sequence)
                    break
            else:
                for sequence in (b"\x1b[1;5F", b"\x1b[F", b"\x1b[4~", b"\x1bOF"):
                    if rest.startswith(sequence):
                        self.offset = 0
                        self.pinning, self.held = False, None
                        index += len(sequence)
                        break
                else:
                    index += 1
        if self.offset != offset_before:
            self.pinning, self.held = False, None
        if self.jump:
            self.pinning = False

    def open_link(self, row, column):
        if row >= len(self.frame_lines):
            return
        url = link_at(self.frame_lines, row, column, self.frame_width)
        if url:
            subprocess.Popen([OPENER, url], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            self.opened = (url, time.time())

    def is_message(self, line):
        """Whether `line` is the first line of a message sent: the engine's prompt, then text."""
        text = plain(line)
        prompt = self.input_prompt + " "
        return text.startswith(prompt) and bool(text[len(prompt):].strip())

    def messages(self, lines):
        """The indexes of the first lines of the messages sent: history's (kept as it grows)
        and the live screen's."""
        live = range(len(self.history), len(lines))
        return self.history_messages + [index for index in live if self.is_message(lines[index])]

    def message_from(self, messages, direction):
        """The index of the first line of the message before (-1) or after (1) the line shown
        at the top, or None."""
        if direction < 0:
            earlier = [index for index in messages if index < self.frame_top]
            return earlier[-1] if earlier else None
        later = [index for index in messages if index > self.frame_top]
        return later[0] if later else None

    def publish_message_label(self, messages, lines):
        """Which message the top line belongs to, of how many, and when it was sent, for the
        view's border (the window option @tx_message, shown in the rule the input box draws as
        its border)."""
        current = sum(1 for index in messages if index <= self.frame_top)
        # shown only scrolled back: on the newest message (up to date) the corner stays plain
        label = f"{current}/{len(messages)}" if current < len(messages) else ""
        sent = None
        if label and current:
            # matching walks every message up to this one: only when something changed
            key = (current, len(messages), len(self.history), len(self.sent_times))
            if self.sent_lookup[0] != key:
                self.sent_lookup = (key, self.sent_at(messages, lines, current))
            sent = self.sent_lookup[1]
        if sent:
            local = time.localtime(sent)
            # not today: the day too, so an old time does not read as today's
            day = "" if local[:3] == time.localtime()[:3] else f"{local.tm_mday} {time.strftime('%b', local)} "
            label += f" {day}{time.strftime('%H:%M', local)}"
        if label != self.message_label:
            self.message_label = label
            self.tmux("set", "-w", "-t", os.environ["TMUX_PANE"], "@tx_message", label)

    def pills(self, lines, worth, waiting):
        pills = []
        if self.opened and time.time() - self.opened[1] < OPENED_PILL_SECONDS:
            pills.append((PILL, " ↗ opened " + self.opened[0][:40] + ("…" if len(self.opened[0]) > 40 else "") + " "))
        if waiting:
            pills.append((PILL_URGENT, " ● waiting for your answer · ctrl-] "))
        if self.offset:
            snapshot = (len(self.history), [plain(line) for line in lines[len(self.history):]][:-2])
            if self.seen is None:
                self.seen = snapshot
            # only news is worth covering the conversation for: being scrolled up is not
            if snapshot != self.seen:
                pills.append((PILL, " ↓ new output · ^F "))
        else:
            self.seen = None
        if worth:
            pills.append((PILL, " ▼ more below · ctrl-] "))
        return pills

    def draw(self, output):
        width, height = os.get_terminal_size()
        if height < 1:  # squeezed to nothing for a moment while tmux resizes
            return 1
        lines, worth, waiting = self.compose()
        messages = self.messages(lines)
        latest = (messages[-1], plain(lines[messages[-1]])) if messages else None
        if self.jump:
            target = self.message_from(messages, self.jump)
            self.held = None
            if target is None:   # nothing before: the very top; nothing after: the live tail
                self.held, self.offset = (0, 0) if self.jump < 0 else (None, 0)
            elif self.box_above and latest and target == latest[0]:
                self.pinned_text, self.pinning = latest[1], True
            else:
                self.held = target
            self.anchor = None
            self.jump = 0
        if latest and latest[1] != self.latest_text:
            self.latest_text = latest[1]
            if self.sent:
                self.pinned_text, self.pinning, self.sent = latest[1], True, False
        pinned = None
        if self.box_above and self.pinning:
            # the pinned message stays pinned when newer ones arrive below it
            found = [index for index in messages if plain(lines[index]) == self.pinned_text]
            pinned = (found[-1], self.pinned_text) if found else None
        if pinned and len(lines) - pinned[0] > height:
            # the answer outgrew the view: follow its newest output, as without pinning
            pinned, self.offset = None, 0
        top_line = pinned[0] if pinned else self.held
        if top_line is not None:
            self.offset = max(0, len(lines) - (top_line + height))
            self.anchor = None
        elif self.offset and self.anchor is not None and self.anchor < len(self.history):
            # scrolled up into history: keep the same history line at the top, whatever
            # the live part below is doing (spinner lines come and go while it works)
            self.offset = len(lines) - (self.anchor + height)
        elif self.offset and len(lines) > self.total:
            self.offset += len(lines) - self.total
        self.total = len(lines)
        self.offset = max(0, min(self.offset, max(0, len(lines) - height)))
        end = len(lines) - self.offset
        self.anchor = max(0, end - height) if self.offset and top_line is None else None
        self.frame_top = top_line if top_line is not None else max(0, end - height)
        self.publish_message_label(messages, lines)
        if top_line is not None:   # a message at the top, what follows below, blank rows after
            frame = [fit(line, width) for line in lines[top_line:top_line + height]]
            frame = frame + [""] * (height - len(frame))
        else:
            frame = [fit(line, width) for line in lines[max(0, end - height):end]]
            frame = [""] * (height - len(frame)) + frame
        self.frame_lines, self.frame_width = list(frame), width   # what a click refers to
        if self.resized:
            # the input box may sit above this view (TX_INPUT_POSITION=top): then the pills
            # float on the top row, next to it, instead of the bottom row
            self.box_above = self.tmux("display", "-p", "-t", os.environ["TMUX_PANE"],
                                       "#{pane_at_top}").strip() == "0"
        pill_row = 0 if self.box_above else height - 1
        # pills float over the row next to the input box, right-aligned
        column = width
        for style, label in reversed(self.pills(lines, worth, waiting)):
            column -= width_of(label) + 1
            if column < 0:
                break
            frame[pill_row] += f"\x1b[{pill_row + 1};{column + 1}H{style}{label}\x1b[0m"
        if self.resized:
            output.write("\x1b[2J")
            self.previous_frame = []
            self.resized = False
        for row, line in enumerate(frame):
            if row < len(self.previous_frame) and self.previous_frame[row] == line:
                continue
            # a hyperlink left open by a cut line would underline everything after it
            output.write(f"\x1b[{row + 1};1H\x1b[0m\x1b[2K{line}\x1b[0m{CLOSE_HYPERLINK}")
        output.flush()
        self.previous_frame = frame
        return height


def main():
    viewer = Viewer(*sys.argv[1:7])
    output = sys.stdout
    descriptor = sys.stdin.fileno()
    saved = termios.tcgetattr(descriptor)
    tty.setraw(descriptor)
    # alternate screen, hidden cursor, wheel reported as SGR mouse events
    output.write("\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1006h")
    signal.signal(signal.SIGWINCH, lambda *_: setattr(viewer, "resized", True))
    page = 20
    try:
        while True:
            ready, _, _ = select.select([descriptor], [], [], FRAME_SECONDS)
            if ready:
                viewer.handle_input(os.read(descriptor, 4096), page)
            viewer.read_history()
            viewer.read_times()
            viewer.read_background()
            page = viewer.draw(output)
    except Exception:
        # a prototype: keep the reason (the pane may close before anyone reads it)
        log = os.path.join(viewer.cache_directory, f"crash-{viewer.socket}.log")
        with open(log, "a") as log_file:
            log_file.write(time.strftime("%Y-%m-%d %H:%M:%S ") + traceback.format_exc() + "\n")
        raise
    finally:
        output.write("\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[?1049l")
        output.flush()
        termios.tcsetattr(descriptor, termios.TCSADRAIN, saved)


if __name__ == "__main__":
    main()

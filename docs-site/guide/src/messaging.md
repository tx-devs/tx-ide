# Messaging

Agents talk to each other, and the operator talks to agents, with `tx send`. How a message gets
into an agent is its engine's to decide: Claude takes another agent's message through its own
messaging socket, every other message is typed into the agent's pane and submitted, as if someone
had typed it. Either way the message says who it is from.

## `tx send`

```sh
tx send worker-1 -- please rebase on main and rerun the tests
```

`tx send [--via NAME] TARGET [--] TEXT…` resolves the target (a name or an id) and calls
`TxCore::send_message`. The caller decides who the sender is; core never guesses. The CLI works
it out from where it runs:

- Inside tx's own tmux server (`$TMUX` names tx's socket) with a `$TX_SESSION_ID` that names a
  known record: the sender is **that agent**. Every agent's session carries `TX_SESSION_ID`, so
  an agent running `tx send` is framed as itself without doing anything.
- Inside tx's server in a view's pane: the sender is **the operator**, typing from that view.
- Anywhere else: the operator, from `--via NAME` when given.

## The envelopes

A typed message is wrapped by
[`build_envelope`](../internal/tx_core/messaging/fn.build_envelope.html), unless the engine frames
it its own way:

```text
<from-agent session="worker-1">please review my diff</from-agent>
<from-user session="plan.md">tighten section 2</from-user>
<from-user>status?</from-user>
```

`from-agent` names the sending agent's session. `from-user` is the human; its `session` attribute
says where they typed (a view, an nvim buffer), not who they are, and it may be absent. The
shipped COMMON role tells every agent how to read these: treat a `from-agent` message as a peer
(reply if useful, no obligation), and a `from-user` message with the same authority as anything
typed directly into the agent. To reply, an agent runs `tx send <name> -- <text>`; `tx whoami`
gives its own name.

Claude shows a message that came through its socket as one dim line, `Message from @worker-1: …`,
and tells the agent that it came from another session, `tx:worker-1`.

## Delivery

An agent's message never touches what the operator is doing at the recipient:

| engine | an agent's message | while a draft, a question or a prompt is open |
|---|---|---|
| `claude` | through Claude's messaging socket: a busy agent reads it at its next step, an idle one wakes up | goes in; nothing on the screen changes |
| `antigravity`, `codex`, `cursor`, `neywa` | typed | held until it is gone, up to 90 s |

The operator's own message is always typed, at once.

`tx send` ends once it knows what became of the message, and says so:

| exit | outcome |
|---|---|
| 0 | delivered: typed and submitted, or seen to arrive in Claude's transcript. Not: read or acted on |
| 1 | not delivered, and why. Sending it again is safe |
| 3 | unknown: it may have arrived. Find out before sending it again |

Messages that wait for one agent go in the order they were sent. `--no-wait` neither waits nor
queues: where the message cannot go in now, it fails at once. The message lands in `log.jsonl` as a
`message-sent` event once delivered; a plugin can be handed the same events through `on-event` (see
[Writing plugins](writing-plugins.md#an-event-sink-on-event)).

### Typing

Core pastes the envelope into the pane through a private tmux buffer (`paste-buffer -p`), waits
300 ms so the engine registers the text as input rather than a shortcut, then presses Enter. An
engine that turned bracketed paste on gets the text between paste markers, so a long message stays
one input however many reads the terminal splits it into. The whole delivery holds the target's
lock, so two senders never interleave keystrokes. The pause is the main throughput limit, roughly
three messages a second per recipient. An agent's message is not typed while the recipient runs a
shell command, for up to 120 s.

A draft is seen on the screen just before typing. One the operator starts in the third of a second
after that is still submitted with the message, and so is one whose first line is empty.

### Claude's messaging socket

It needs Claude Code 2.1.224 or later and an agent started by a tx that knows it: respawn older
agents. Until then, and with `crossSessionInbound` set to anything but `accept` in the plugin's
`claude_settings`, messages are typed or held as for the other engines. Claude does not document
the message format and drops messages that come too fast, so the engine looks for each message in
the transcript and answers "unknown" when it does not turn up within 5 s. A message Claude has
queued but not read yet is lost when the agent is stopped.

### Remote agents

`tx send <host>:<agent>` runs `tx send` on the host, so the host's tx and engines decide, and the
outcome is the host's. A host with an older tx types the message at once, as before. When the
connection fails the outcome is unknown: ssh does not say whether the command had run.

## Asking the assistant: prefix+/ and the focus envelope

The `assistant` plugin keeps one agent, `tx-assistant`, for managing the IDE itself: starting
workers and views, renaming, tagging, messaging. prefix+/ opens a one-line tmux prompt from any
pane. The key fragment parks the line in the paste buffer `tx-assistant-input` and runs
`tx assistant ask --from-buffer --pane <firing pane>`. The plugin starts the assistant if it is
not running, waits up to 20 seconds for it to leave `starting`, and delivers the line as the
operator, prefixed with a **focus envelope** that describes where they were:

```text
<from-user session="home"><tx-command-prompt session-name='home' window-index='1'
  pane-index='0' pane-id='%3' pane-path='/Users/me/code/app'
  inner-session-name='worker-1' session-kind='view'/> start a reviewer here</from-user>
```

The attributes are the firing pane's session, window and pane position, its id and current
directory, `inner-session-name` when that pane is nest-attached to another session, and
`session-kind` (`view` or `process`, the latter meaning an agent). The TX-ASSISTANT role uses them
to resolve deictic words: "this agent" is the inner session if there is one, else the outer;
"this view" is the outer session; "here" is the pane, and "this directory" (the `--cwd` for "start
a worker here") is `pane-path`. Without an envelope (the pane is gone, or the line came from
`tx assistant ask TEXT` or the home screen's `/`), the message is
`<from-user session="prefix+/">…</from-user>`, and the role tells the assistant not to guess a
target.

The assistant's conventions are deliberately narrow: one operation per line, no clarifying
questions except for a missing target, the bare result as the reply, and never stopping `home`
or itself on a vague "kill this".

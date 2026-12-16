#!/bin/sh
# Prototype: a remote agent on `vps`, used from the laptop.
#
#   launch.sh [session]                       plain remote agent over mosh, exactly as
#                                             without this feature (default)
#   launch.sh --tx-input <host> <session> <engine> [tx view name]
#                                             local conversation view (scrollable, instant)
#                                             + tx input box; ctrl-] switches to the agent's
#                                             own screen and input (direct mode); opens it as
#                                             a tx view (default name composer-<session>),
#                                             whose name the input box shows
#   launch.sh --tx-agent <host> <agent> <engine> [tx view name]
#                                             the same for an agent of the host's own tx
#                                             (started inline: Claude with
#                                             CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=1, Codex
#                                             with --no-alt-screen); the view attaches to the
#                                             agent's own session on tx's server
#
# The engine runs inline (engine profile), so its own rendered output scrolls into tmux
# history; scrollback.py records that history to an append-only file. A hidden window `raw`
# holds the agent's live screen; viewer.py stacks history + live screen (minus the agent's
# input box) into one scrollable view; input_box.py is the input box.
#   host `local`: the engine itself runs in `raw` (in tx: the agent's own pane), in
#                 $LOCAL_CWD (default cache/<session>), and its history is recorded here;
#   any other host: the engine runs in `tmux -L composerproto` session <session> there,
#                 `raw` is a mosh view of it, and history_mirror.sh copies the recording.
here=$(cd "$(dirname "$0")" && pwd)
. "$here/ssh.sh"

tx_agent=''
[ "$1" = "--tx-agent" ] && tx_agent=1
if [ "$1" != "--tx-input" ] && [ -z "$tx_agent" ]; then
  session=${1:-claude}
  socket=composerproto-$session
  remote_ssh vps "pids=\$(pgrep -f 'scrollbac[k].py composerproto $session '); [ -n \"\$pids\" ] && kill \$pids; true"
  tmux -L $socket kill-server 2>/dev/null
  tmux -L $socket -f /dev/null new-session -d -s remote-chat "mosh vps -- tmux -L composerproto attach -t $session"
  tmux -L $socket set -g prefix None
  tmux -L $socket set -g status off
  exit
fi

host=$2 session=$3 engine=$4 view_name=${5:-composer-$session}
# named after the view, not the agent: two machines' agents may share a name (tx-assistant)
socket=composerproto-$view_name
copy=$here/cache/scrollback-$view_name.ansi
# about a tx agent (agent_stream.sh): when each message was sent, for the view's message counter,
# and how many subagents and shells it has running in the background
times=$here/cache/times-$view_name.tsv
background=$here/cache/background-$view_name.tsv
mkdir -p "$here/cache"; rm -f "$copy" "$times" "$background"; touch "$copy" "$times"
for pid in $(pgrep -f "[.]sh .* ($times|$background) "); do kill $pid; done
for pid in $(pgrep -f "scrollbac[k].py $socket "); do kill $pid; done

if [ -n "$tx_agent" ] && [ "$host" = local ]; then
  # an agent of this machine's own tx: record its pane here, and show it in `raw` through a
  # nested client of tx's server (status is off there, as on the server's side of a mosh view)
  where=$(tx where "$session")
  tx_socket=$(printf '%s' "$where" | cut -f1) tx_pane=$(printf '%s' "$where" | cut -f3)
  [ -n "$tx_pane" ] || { echo "launch: $session is not running here" >&2; exit 1; }
  # only this view's earlier recorder: another machine's view of the same agent has its own
  for pid in $(pgrep -f "scrollbac[k].py $tx_socket $tx_pane $copy"); do kill $pid; done
  nohup python3 "$here/scrollback.py" "$tx_socket" "$tx_pane" "$copy" >/dev/null 2>&1 &
  # active-pane marks this client as ours, so local_view.sh never redirects it into the view
  raw_command="env -u TMUX tmux -S '$tx_socket' attach -f active-pane -t '=$session'"
elif [ "$host" != local ]; then
  record=/home/ubuntu/.cache/composer-proto/scrollback-$session.ansi
  kind=composerproto
  [ -n "$tx_agent" ] && kind=tx
  # a mirror of an earlier view of the agent goes before its recorder is restarted
  for pid in $(pgrep -f "history_mirro[r].sh $host $record"); do kill $pid; done
  # one round trip: install scrollback.py, (re)start the recorder, learn the agent's tmux
  # socket and tags (remote_setup.sh). For a tx agent the view attaches to the agent's own
  # session: a session grouped with it would be simpler to restyle, but tx marks the agent
  # ended when any session showing its window closes, so we never add or close one there.
  setup=$({
    echo "mkdir -p ~/.cache/composer-proto && cat > ~/.cache/composer-proto/scrollback.py <<'PYEOF'"
    cat "$here/scrollback.py"
    echo PYEOF
    cat "$here/remote_setup.sh"
  } | remote_ssh $host sh -s -- "$session" "$record" $kind) || exit 1
  remote_socket=$(printf '%s' "$setup" | cut -f1) remote_tags=$(printf '%s' "$setup" | cut -f2)
  remote_prefix=$(printf '%s' "$setup" | cut -f3)
  attach_to=$session
  if [ -n "$tx_agent" ]; then
    remote_tmux="tmux -S $remote_socket"
  else
    remote_tmux="tmux -L composerproto"
  fi
  # through sh -c: run bare, the tx server's attach exits at once under mosh (cause not found)
  # active-pane marks the client as a view's own, so the host's local_view.sh leaves it alone
  raw_command="mosh --predict=adaptive $host -- sh -c 'exec $remote_tmux attach -f active-pane -t =$attach_to'"
  # the agent stopped (its screen ends): its view goes too
  [ -n "$tx_agent" ] &&
    raw_command="$raw_command; '$here/view_ended.sh' $host $session '$view_name' $socket"
else
  . "$here/profiles/$engine.zsh"
  workdir=${LOCAL_CWD:-$here/cache/$session}; mkdir -p "$workdir"
  # a clean environment (not the launching shell's, which may itself be inside an agent),
  # and for Claude the flags tx gives its agents: no user settings (so no personal theme),
  # tx's statusline; inline instead of tx's "tui": "fullscreen". In tx proper, tx's engine
  # plugin starts the agent and this goes away.
  clean_env="env -i HOME=$HOME USER=$USER SHELL=$SHELL PATH=$PATH LANG=${LANG:-en_US.UTF-8} TERM=tmux-256color COLORTERM=truecolor"
  tx_flags=''
  if [ "$engine" = claude ]; then   # the settings file names the statusline under $HOME
    sed "s|__HOME__|$HOME|" "$here/profiles/claude-tx-settings.json" > "$here/cache/claude-tx-settings.json"
    tx_flags="--setting-sources '' --settings '$here/cache/claude-tx-settings.json'"
  fi
  raw_command="cd '$workdir' && exec $clean_env $launch_env $engine_command $launch_args $tx_flags"
fi

# local: main window = conversation view + input box; hidden window `raw` = the agent's screen
tmux -L $socket kill-server 2>/dev/null
tmux -L $socket -f /dev/null new-session -d -s remote-chat -x 200 -y 50 -n main
# another machine's agent: copy its recorded scrollback while this server runs
[ -n "$record" ] && nohup "$here/history_mirror.sh" $host "$record" "$copy" $socket >/dev/null 2>&1 &
if [ -n "$tx_agent" ]; then
  touch "$background"
  nohup "$here/agent_stream.sh" message_times.py $host "$session" "$times" $socket >/dev/null 2>&1 &
  nohup "$here/agent_stream.sh" background_tasks.py $host "$session" "$background" $socket >/dev/null 2>&1 &
else
  background=''   # nothing tells: the view shows no count
fi
# tx's own server forwards prefix+a and prefix+C-h/j/k/l (as C-a <key>) into any pane
# running tmux, expecting a nested tx session: take C-a as the prefix so they don't land
# in the input box as text, and do there what tx does
tmux -L $socket set -g prefix C-a
tmux -L $socket unbind -a -T prefix
for key in C-h C-j C-k C-l; do tmux -L $socket bind -T prefix $key send-keys $key; done
outer_socket=${TMUX%%,*}
if [ -n "$tx_agent" ] && [ "$host" = local ]; then   # prefix+a: the agent's artifacts, tx's own menu
  tmux -L $socket bind -T prefix a run-shell -b "$here/outer_menu.sh '$outer_socket' '$view_name' '$session'"
elif [ -n "$tx_agent" ]; then   # prefix+a: tx's own popup for that machine's agent, over
  # a local mirror of its artifacts (the view's @tx-remote-agent names the agent)
  tmux -L $socket bind -T prefix a run-shell -b "$here/outer_menu.sh '$outer_socket' '$view_name'"
else
  tmux -L $socket bind -T prefix a run-shell -b "$here/outer_menu.sh '$outer_socket' '$view_name'"
fi
tmux -L $socket set -g escape-time 0
tmux -L $socket set -g @tx_session "$view_name"   # the tx view's session (on tx's server)
tmux -L $socket set -g status-position top
tmux -L $socket set -g status-style 'bg=default,fg=colour244'
tmux -L $socket set -g status-left-length 120
tmux -L $socket set -g history-limit 50000
tmux -L $socket set -g @tx_host "$host"
# no status line in the tx view; direct mode turns it on to mark itself (toggle.sh)
tmux -L $socket set -g status off
tmux -L $socket set -g status-left ' #[fg=colour214,bold]DIRECT#[default] ctrl-] back '
tmux -L $socket set -g status-right ''
tmux -L $socket set -g window-status-format ''
tmux -L $socket set -g window-status-current-format ''
# the input box draws its own rules; tmux's border is left blank (no half-coloured line)
tmux -L $socket set -g pane-border-lines spaces
tmux -L $socket set -g pane-border-indicators off
tmux -L $socket set -g mouse on
tmux -L $socket bind -n WheelUpPane send -M
tmux -L $socket bind -n WheelDownPane send -M
# a click goes to the pane under it (the view opens links) without moving focus off the box
tmux -L $socket bind -n MouseDown1Pane send -M
tmux -L $socket new-window -d -n raw "$raw_command"
# the agent's screen must be as wide as the view, or its lines would not fit it
tmux -L $socket set-hook -g client-resized "run-shell 'tmux -L $socket resize-window -t remote-chat:raw -x #{client_width} -y #{e|-:#{client_height},1}'"
tmux -L $socket set-hook -g client-attached "run-shell 'tmux -L $socket resize-window -t remote-chat:raw -x #{client_width} -y #{e|-:#{client_height},1}'"
# once the view has attached, closing it (its client gone) ends this server: viewer, input box
# and the agent's screen
tmux -L $socket set-hook -ag client-attached "set -g exit-unattached on"
raw_pane=$(tmux -L $socket display -p -t remote-chat:raw '#{pane_id}')
raw_window=$(tmux -L $socket display -p -t remote-chat:raw '#{window_id}')
main_window=$(tmux -L $socket display -p -t remote-chat:main '#{window_id}')
view_pane=$(tmux -L $socket display -p -t remote-chat:main '#{pane_id}')
tmux -L $socket respawn-pane -k -t "$view_pane" "$here/viewer.py $socket $raw_pane $copy $here/profiles/$engine.zsh $times $background"
# the input box sits above the view (the view then shows its pills at its top edge, next to
# the box); TX_INPUT_POSITION=bottom puts it below, like the engines' own input
above=-b
[ "${TX_INPUT_POSITION:-top}" = bottom ] && above=''
tmux -L $socket split-window -v $above -l 3 -t "$view_pane" "$here/input_box.py $socket $raw_pane $host $engine $view_pane"
composer_pane=$(tmux -L $socket display -p -t remote-chat:main '#{pane_id}')
# a crash leaves its pane (and the viewer's log in cache/crash-<socket>.log) instead of
# silently closing it
tmux -L $socket set -w -t remote-chat:main remain-on-exit on
tmux -L $socket bind -n C-] run-shell "$here/toggle.sh $socket $raw_window $main_window $composer_pane"
if [ "$host" = local ] && [ -z "$tx_agent" ]; then   # the engine's history is right here: record it
  nohup python3 "$here/scrollback.py" $socket $raw_pane "$copy" >/dev/null 2>&1 &
fi

# the view carries the agent's own tags (what the picker groups and filters by), then the host
tag_flags="--tag $host"
if [ -n "$tx_agent" ]; then
  read_tags='python3 -c "import json, sys; print(\" \".join(json.load(sys.stdin)[\"tags\"]))"'
  if [ "$host" = local ]; then
    agent_tags=$(tx show "$session" | sh -c "$read_tags")
  else
    agent_tags=$remote_tags
  fi
  tag_flags=$(for tag in $agent_tags; do printf -- '--tag %s ' "$tag"; done)"--tag $host"
fi
tx ui view close "$view_name" 2>/dev/null
tx ui view open "$view_name" --kind shell $tag_flags --cwd "$here" \
  -- env -u TMUX tmux -L $socket attach -t remote-chat
# a local agent's view: the tile header (labels plugin) is the agent's own (state, age, tags)
if [ -n "$tx_agent" ] && [ "$host" = local ]; then
  tmux -S "$outer_socket" set -t "=$view_name:" @tx-shows "$session"
fi
# another machine's agent: the tile header is the agent's as that machine's tx reports it
# (labels plugin, through remote_agents.sh), and the agent shortcuts (prefix+X, e, f, u) go to
# that machine's tx, on the agent's own screen (tx's tmux-forward-shortcut runs this with the key)
if [ -n "$tx_agent" ] && [ "$host" != local ]; then
  tmux -S "$outer_socket" set -t "=$view_name:" @tx-remote-agent "$host $session"
  tmux -S "$outer_socket" set -t "=$view_name:" @tx-forward \
    "'$here/forward_key.sh' $socket $raw_window $main_window $composer_pane '$remote_prefix'"
fi

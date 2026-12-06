#!/bin/sh
# prefix+a inside a view: tx's outer server forwards it into any nested tmux (it expects a
# tx session there); this runs what tx would have run on the view itself: the artifacts
# menu, on the outer server, for the client showing the view: the artifacts of <session>
# (a local tx agent the view shows), else of the view itself.
#   outer_menu.sh <outer tmux socket> <view session name> [session]
outer=$1 view=$2 session=${3:-$2}
client=$(tmux -S "$outer" list-clients -t "=$view" -F '#{client_name}' | head -1)
TMUX="$outer,0,0" exec "$HOME/.local/share/tx-ide/bin/tmux-artifact-menu" "$session" "$client"

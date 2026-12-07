# ssh.sh, sourced: remote_ssh for requests, remote_stream for long-lived streams.
#
# remote_ssh: every request rides one shared connection per host. The first call opens it
# (one handshake, ~1.3 s over the tailnet); every later call, from any of these scripts, rides
# it (~0.1 s) for as long as it is used, plus 10 minutes. A dead link is noticed within a minute
# (keepalives); the next call then connects anew. remote_artifact.sh and
# remote_artifacts_menu.sh share the same socket.
#
# remote_stream: a stream that stays open (a view's history, the live timeline) gets its own
# connection. sshd allows 10 sessions per connection (MaxSessions), and a stream per open view
# would use them up: requests would then be refused.
remote_ssh() {
  ssh -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 \
    -o Compression=yes -o ControlMaster=auto -o ControlPath="$HOME/.ssh/cm-txq-%r@%h:%p" \
    -o ControlPersist=10m "$@"
}
remote_stream() {
  ssh -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 \
    -o Compression=yes -o ControlPath=none "$@"
}

# ssh.sh, sourced: remote_ssh, ssh to a host over one shared connection per host.
#
# The first call opens a master connection (one handshake, ~1.3 s over the tailnet); every
# later call, from any of these scripts, rides it (~0.1 s) for as long as it is used, plus 10
# minutes. A dead link is noticed within a minute (keepalives); the next call then connects
# anew. remote_artifact.sh and remote_artifacts_menu.sh share the same socket.
remote_ssh() {
  ssh -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 \
    -o Compression=yes -o ControlMaster=auto -o ControlPath="$HOME/.ssh/cm-tx-%r@%h:%p" \
    -o ControlPersist=10m "$@"
}

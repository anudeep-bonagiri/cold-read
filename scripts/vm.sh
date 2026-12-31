#!/usr/bin/env bash
# Sends the project to the Lima machine and runs a command there, in the project folder.
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
rsync -a --delete --exclude target --exclude .git --exclude shots -e "ssh -F $HOME/.lima/virtax/ssh.config" "$here/" lima-virtax:cold-read/
[ $# = 0 ] || limactl shell --workdir / virtax bash -c "cd ~/cold-read && $*"

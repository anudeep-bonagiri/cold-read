#!/usr/bin/env bash
# Sends the project to a Lima machine and runs a command there, in the project folder.
#   VM=virtax2 scripts/vm.sh COMMAND...
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd); vm=${VM:-virtax}
rsync -a --delete --exclude target --exclude .git --exclude shots -e "ssh -F $HOME/.lima/$vm/ssh.config" "$here/" "lima-$vm:cold-read/"
[ $# = 0 ] || limactl shell --workdir / "$vm" bash -c "cd ~/cold-read && $*"

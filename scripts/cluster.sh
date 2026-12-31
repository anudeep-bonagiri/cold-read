#!/usr/bin/env bash
# Brings up a one-server Virtax cluster on the Linux machine this runs on, and installs vx.
# Needs: KVM, a kernel of 6.17 or later, passwordless sudo, about 25 GB free.
#   scripts/cluster.sh [VERSION]      then:  . ~/virtax-one/env
set -euo pipefail
VERSION=${1:-0.1.28}
sudo -n true
[ -e /dev/kvm ] || { echo "no /dev/kvm on this machine" >&2; exit 1; }
mkdir -p ~/virtax-one ~/.ssh && cd ~/virtax-one
IP=$(ip route get 1.1.1.1 | sed -n 's/.* src \([0-9.]*\).*/\1/p')
CARD=$(ip route get 1.1.1.1 | sed -n 's/.* dev \([^ ]*\).*/\1/p')

# virtax-install works over SSH, so the machine is given a key to itself
[ -f ~/.ssh/virtax_one ] || ssh-keygen -q -t ed25519 -N '' -f ~/.ssh/virtax_one
grep -qf ~/.ssh/virtax_one.pub ~/.ssh/authorized_keys 2>/dev/null || cat ~/.ssh/virtax_one.pub >> ~/.ssh/authorized_keys
chmod go-w ~ ~/.ssh; chmod 600 ~/.ssh/authorized_keys
command -v sshd >/dev/null || sudo apt-get install -y -qq openssh-server
sudo systemctl start ssh || sudo systemctl start sshd
grep -q 'Host virtax-one' ~/.ssh/config 2>/dev/null || cat >> ~/.ssh/config <<C
Host virtax-one
  HostName $IP
  User $USER
  IdentityFile ~/.ssh/virtax_one
  StrictHostKeyChecking accept-new
C
ssh -o BatchMode=yes virtax-one true

[ -x virtax-install ] || curl -fsSL https://storage.googleapis.com/virtax-releases/install-virtax-install.sh | VIRTAX_VERSION=$VERSION sh
cat > cluster.toml <<C
[release]
url = "https://storage.googleapis.com/virtax-releases"
version = "$VERSION"
[cluster]
ssh = "virtax-one"
at = "$IP"
name_servers = ["1.1.1.1", "8.8.8.8"]
[[cluster.ranges]]
name = "ports"
use = "ports"
blocks = ["$IP/32"]
only = [{ from = 30000, to = 32767 }]
[[cluster.ranges]]
name = "hosts"
use = "hosts"
blocks = ["$IP/32"]
[cluster.worker]
outside = "$CARD"
[[control]]
name = "ctl-0"
[[worker]]
name = "worker-0"
[worker.storage.pools.local]
file = "/var/lib/virtax/pool.img"
size = "64GiB"
[[ingress]]
name = "ingress-0"
addresses = ["$IP"]
C
./virtax-install up cluster.toml
[ -x ~/.local/bin/vx ] || curl -fsSL https://storage.googleapis.com/virtax-releases/install-vx.sh | VIRTAX_VERSION=$VERSION sh
cat > env <<C
export PATH="\$HOME/.local/bin:\$PATH" VIRTAX_API=$IP VIRTAX_API_KEY="\$(cat ~/virtax-one/.virtax-state/api-key)"
C
. ./env; vx node list

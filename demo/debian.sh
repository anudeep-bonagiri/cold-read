#!/usr/bin/env bash
# The whole VM of the demo, and the symbols Debian publishes for its kernel.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); mkdir -p ~/demo; cd ~/demo; net=$(vx network list --json | jq -r '.networks[0].id'); cp "$here/drgn-ps.py" .
boot=$(vx disk from-url https://cloud.debian.org/images/cloud/trixie/latest/debian-13-genericcloud-amd64.raw --json | jq -r .id); vx disk wait "$boot" >/dev/null 2>&1
vx machine create "$boot" --kind efi --name debian --cpus 2 --memory 1G --net "eth0=$net" --wait --json 2>/dev/null | jq -r .id > debian
sleep 50; point=$(vx machine capture "$(cat debian)" --json | jq -r .id); vx point wait "$point" >/dev/null 2>&1
release=$(sudo cold-read --point "$point" kernel | awk '/^Linux/ {print $2; exit}'); version=$(sudo cold-read --point "$point" dmesg | sed -nE 's/.*Linux version .* Debian ([0-9.]+-[0-9]+) .*/\1/p' | head -1)
for from in deb.debian.org/debian/pool security.debian.org/debian-security/pool/updates; do curl -fsSL -o dbg.deb "https://$from/main/l/linux/linux-image-$release-dbg_${version}_amd64.deb" && break || true; done
dpkg-deb --fsys-tarfile dbg.deb | tar x --wildcards "*/boot/vmlinux-$release"; mv "$(find . -name "vmlinux-$release" -type f | head -1)" vmlinux; rm dbg.deb

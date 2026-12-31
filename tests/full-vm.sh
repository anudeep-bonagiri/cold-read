#!/usr/bin/env bash
# A whole virtual machine with a distribution's own kernel: virtax runs nothing in it and has no way in (`vx machine
# exec` is for oci machines). cold-read takes the kernel's types from the kernel's own memory (BTF).
#   tests/full-vm.sh TARGET_BINARY        x86-64 workers only: an efi machine is x86-64
set -euo pipefail
bin=$(realpath "$1"); work=$(mktemp -d); cd "$work"; fails=0
has() { if grep -qE "$2" "$3"; then echo "ok    $1"; else echo "FAIL  $1"; tail -30 "$3"; fails=$((fails + 1)); fi; }
net=$(vx network list --json | jq -r '.networks[0].id // empty'); [ -n "$net" ] || net=$(vx network create --name lab --json | jq -r .id)
boot=$(vx disk from-url https://cloud.debian.org/images/cloud/trixie/latest/debian-13-genericcloud-amd64.raw --json | jq -r .id); vx disk wait "$boot" >/dev/null 2>&1
m=$(vx machine create "$boot" --kind efi --name cold-read-vm --cpus 2 --memory 1G --net "eth0=$net" --wait --json 2>/dev/null | jq -r .id)
sleep "${BOOT_SECONDS:-60}"
vx machine exec "$m" -- true > exec.txt 2>&1 || true; echo "vx machine exec says: $(head -1 exec.txt)"
p=$(vx machine capture "$m" --json | jq -r .id); vx point wait "$p" >/dev/null 2>&1
read_it() { sudo "$bin" --point "$p" "$@"; }
read_it kernel | tee kernel.txt
read_it ps > ps.txt; has "init" "^ +1 +1 +0 +0 S systemd" ps.txt; has "the journal" "systemd-journal" ps.txt
read_it dmesg > dmesg.txt; has "the log" "Linux version" dmesg.txt
read_it why 1 --stack > why.txt; has "systemd waits in epoll" "waits in epoll_wait" why.txt; has "its stack in the kernel" "do_epoll_wait|ep_poll" why.txt
read_it files 1 > files.txt; has "its files" "eventpoll" files.txt
read_it maps 1 > maps.txt; has "its program" "/usr/lib/systemd/systemd" maps.txt
read_it core 1 -o systemd.core; has "a core file" "ELF 64-bit.*core file" <(sudo file systemd.core)
read_it check | tee check.txt
# drgn reads the same point with the debug symbols Debian publishes for this kernel, and has no code in common with this
release=$(awk '/^Linux/ {print $2; exit}' kernel.txt); version=$(sed -nE 's/.*Linux version .* Debian ([0-9.]+-[0-9]+) .*/\1/p' dmesg.txt | head -1)
for from in deb.debian.org/debian/pool security.debian.org/debian-security/pool/updates; do curl -fsSL -o dbg.deb "https://$from/main/l/linux/linux-image-$release-dbg_${version}_amd64.deb" && break || true; done
dpkg-deb --fsys-tarfile dbg.deb | tar x --wildcards "*/boot/vmlinux-$release"; symbols=$(find . -name "vmlinux-$release" -type f | head -1)
read_it dump -o point.dump; cat > list.py <<'PY'
import sys
import drgn
from drgn.helpers.linux import for_each_task, task_state_to_char
prog = drgn.Program()
prog.set_core_dump(sys.argv[1])
prog.load_debug_info([sys.argv[2]])
for task in sorted(for_each_task(prog), key=lambda t: t.pid.value_()):
    if task.pid == task.tgid:
        print(task.pid.value_(), task.real_parent.tgid.value_() if task.pid else 0, task_state_to_char(task), task.comm.string_().decode())
PY
sudo python3 list.py point.dump "$symbols" > drgn.txt; awk 'NR > 1 {print $1, $3, $5, $6}' ps.txt > own.txt
if [ -s drgn.txt ] && diff <(awk '{print $1, $2, $3, $4}' drgn.txt) own.txt; then echo "ok    drgn, on cold-read's dump, lists the same $(wc -l < own.txt) processes"; else echo "FAIL  drgn: $(tail -3 drgn.txt)"; fails=$((fails + 1)); fi
vx machine stop "$m" >/dev/null 2>&1 || true
echo "$fails failed"; exit "$fails"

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
read_it core 1 -o systemd.core; has "a core file" "ELF 64-bit.*core file" <(file systemd.core 2>/dev/null || echo "$(head -c4 systemd.core)")
read_it check | tee check.txt
vx machine stop "$m" >/dev/null 2>&1 || true
echo "$fails failed"; exit "$fails"

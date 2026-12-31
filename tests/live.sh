#!/usr/bin/env bash
# On a virtax worker, as a user with sudo and vx set up: makes a machine, freezes it, reads the point from the outside,
# and holds what cold-read says against what the machine's own kernel says of itself.
#   tests/live.sh TARGET_BINARY
set -euo pipefail
bin=$(realpath "$1"); here=$(cd "$(dirname "$0")" && pwd); work=$(mktemp -d); cd "$work"
fails=0
same() { if diff "$2" "$3" > diff.txt; then echo "ok    $1 ($(wc -l < "$2") lines)"; else echo "FAIL  $1"; head -20 diff.txt; fails=$((fails + 1)); fi; }
arch=$(uname -m | sed 's/x86_64/x86-64/; s/aarch64/arm64/')
net=$(vx network list --json | jq -r '.networks[0].id // empty'); [ -n "$net" ] || net=$(vx network create --name lab --json | jq -r .id)
boot=$(vx disk from-image docker.io/library/python:3.13-slim --architecture "$arch" --json | jq -r .id); vx disk wait "$boot" 2>/dev/null
m=$(vx machine create "$boot" --name cold-read-test --cpus 2 --memory 512M --net "eth0=$net" --wait --json -- python3 -c "$(cat "$here/stuck.py")" 2>/dev/null | jq -r .id)
inside() { vx machine exec "$m" -- sh -c "$1"; }
for _ in $(seq 60); do [ "$(inside 'ls /proc/1/task | wc -l')" = 3 ] && [ "$(inside 'cat /proc/1/task/*/wchan' | grep -o futex | wc -l)" -ge 2 ] && break; sleep 1; done
inside 'cat /proc/1/maps' > maps.inside; inside 'for f in /proc/1/fd/*; do echo "$(basename $f) $(readlink $f)"; done | sort -n' > files.inside
inside 'for t in /proc/1/task/*; do echo "$(basename $t) $(cut -d" " -f1 $t/syscall)"; done | sort -n' > calls.inside
p=$(vx machine capture "$m" --json | jq -r .id); vx point wait "$p" 2>/dev/null
read_it() { sudo "$bin" --machine "$m" "$@"; }
read_it kernel
pid=$(read_it ps | awk '$2 == 1 && /python3/ {print $1}')
norm() { awk '{print $1, $2, $3, ($6 ~ /^\// ? $6 : ($4 ~ /^\// ? $4 : ""))}' | sed 's/ *$//' | grep -v 'vvar\|vdso\|vsyscall\|ffffffffff600000'; }
norm < maps.inside > a; read_it maps "$pid" | norm > b; same "memory areas of the program" a b
awk '{print $1}' files.inside > a; read_it files "$pid" | awk '{print $1}' > b; same "its open files" a b
awk '{print $2}' calls.inside | sort > a; read_it calls "$pid" | awk '{print $2}' | sort > b; same "the call each thread is in" a b
echo "machine=$m point=$p pid=$pid work=$work boot=$boot" | tee ~/virtax-one/test
exit $fails

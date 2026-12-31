#!/usr/bin/env bash
# Makes the machines of the demo and leaves them as the recording finds them. Then: demo/record.sh
#   demo/prepare.sh        on a worker, with vx set up and cold-read on the path
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd); state=~/demo; mkdir -p "$state"; cd "$state"
arch=$(uname -m | sed 's/x86_64/x86-64/; s/aarch64/arm64/'); net=$(vx network list --json | jq -r '.networks[0].id // empty'); [ -n "$net" ] || net=$(vx network create --name lab --json | jq -r .id)
again() { local out; for _ in $(seq 40); do out=$("$@" 2>/dev/null | jq -r '.id // empty') && [ -n "$out" ] && { echo "$out"; return; }; sleep 1; done; echo "gave up: $*" >&2; exit 1; }
machine() { local name=$1 image=$2 d m; shift 2; d=$(again vx disk from-image "docker.io/library/$image" --architecture "$arch" --json); vx disk wait "$d" >/dev/null 2>&1
  m=$(vx machine create "$d" --name "$name" --cpus 2 --memory 512M --net "eth0=$net" --user root --wait --json -- sleep infinity 2>/dev/null | jq -r .id)
  for _ in $(seq 60); do vx machine exec "$m" -- true >/dev/null 2>&1 && break; sleep 1; done; echo "$m"; }
gcc -O1 -g -static -o shop "$here/tests/shop.c" -lpthread 2>/dev/null; gcc -O1 -g -static -o ledger "$here/tests/ledger.c"; gcc -O1 -shared -fPIC -o hide.so "$here/tests/hide.c" -ldl
(machine cache memcached:1.5.19 > cache) & (machine bank debian:13-slim > bank) & (machine quiet debian:13-slim > quiet) & (machine dead python:3.12.6-slim > dead) & wait
put() { vx machine fs write "$1" "$3" --input "$2" --mode 755 >/dev/null; }
# memcached 1.5.19, and the bug that 1.5.20 fixed
put "$(cat cache)" "$here/bench/cases/memcached-watchers/run" /tmp/run; (timeout 900 vx machine exec "$(cat cache)" -- /tmp/run >/dev/null 2>&1 || true) &
# a program that will write a known amount
put "$(cat bank)" ledger /tmp/ledger; (timeout 900 vx machine exec "$(cat bank)" -- /tmp/ledger >/dev/null 2>&1 || true) &
# one that hides
put "$(cat quiet)" shop /tmp/helper; put "$(cat quiet)" hide.so /usr/lib/hide.so; (timeout 900 vx machine exec "$(cat quiet)" -- /tmp/helper hide >/dev/null 2>&1 || true) &
sleep 3; vx machine exec "$(cat quiet)" -- sh -c 'echo /usr/lib/hide.so > /etc/ld.so.preload'
# and a leak of CPython 3.12.6 that takes the kernel with it
put "$(cat dead)" "$here/bench/cases/python-session-leak/run" /tmp/run; (timeout 900 vx machine exec "$(cat dead)" -- /tmp/run >/dev/null 2>&1 || true) &
sleep 60; for m in cache bank quiet dead; do echo "$m $(cat $m)"; done

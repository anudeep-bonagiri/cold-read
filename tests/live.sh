#!/usr/bin/env bash
# On a virtax worker, as a user with sudo and with vx set up: makes two machines, freezes them, reads the points from
# the outside, and holds what cold-read says against what the machine's own kernel, and gdb inside a fork of the same
# point, say.
#   tests/live.sh TARGET_BINARY
set -euo pipefail
bin=$(realpath "$1"); here=$(cd "$(dirname "$0")" && pwd); work=$(mktemp -d); cd "$work"
fails=0
ok() { echo "ok    $1"; }
bad() { echo "FAIL  $1"; fails=$((fails + 1)); }
same() { if diff "$2" "$3" > diff.txt && [ -s "$2" ]; then ok "$1 ($(wc -l < "$2") lines)"; else bad "$1"; head -20 diff.txt; fi; }
has() { if grep -qE "$2" "$3"; then ok "$1"; else bad "$1"; head -30 "$3"; fi; }
hasnt() { if grep -qE "$2" "$3"; then bad "$1"; else ok "$1"; fi; }
again() { local out; for _ in $(seq 40); do out=$("$@" 2>/dev/null | jq -r '.id // empty') && [ -n "$out" ] && { echo "$out"; return; }; sleep 1; done; echo "gave up: $*" >&2; exit 1; }
arch=$(uname -m | sed 's/x86_64/x86-64/; s/aarch64/arm64/')
net=$(vx network list --json | jq -r '.networks[0].id // empty'); [ -n "$net" ] || net=$(vx network create --name lab --json | jq -r .id)
image() { local d; d=$(again vx disk from-image "$1" --architecture "$arch" --json); vx disk wait "$d" >/dev/null 2>&1; echo "$d"; }
freeze() { local p; p=$(again vx machine capture "$1" --json); vx point wait "$p" >/dev/null 2>&1; echo "$p"; }
read_it() { sudo "$bin" --point "$p" "$@"; }

echo "--- a server in Python that has stopped working, and says nothing"
boot=$(image docker.io/library/python:3.13-slim)
m=$(vx machine create "$boot" --name cold-read-1 --cpus 2 --memory 512M --net "eth0=$net" --wait --json -- python3 -c "$(cat "$here/stuck.py")" 2>/dev/null | jq -r .id)
inside() { vx machine exec "$m" -- sh -c "$1"; }
answers() { for _ in $(seq 60); do vx machine exec "$m" -- true >/dev/null 2>&1 && return; sleep 1; done; echo "machine $m never answers" >&2; exit 1; }
answers
for _ in $(seq 60); do [ "$(inside 'cat /proc/1/task/*/wchan' | grep -o futex | wc -l)" -ge 2 ] && break; sleep 1; done
inside 'cat /proc/1/maps' > maps.inside; inside 'for f in /proc/1/fd/*; do echo "$(basename $f)"; done | sort -n' > files.inside
inside 'for t in /proc/1/task/*; do echo "$(basename $t) $(cut -d" " -f1 $t/syscall) $(cat $t/wchan)"; done | sort -n' > calls.inside
p=$(freeze "$m")
read_it kernel
pid=$(read_it ps | awk '$2 == 1 && /python3/ {print $1}')
norm() { awk '{print $1, $2, $3, ($6 ~ /^\// ? $6 : ($4 ~ /^\// ? $4 : ""))}' | sed 's/ *$//' | grep -v 'vvar\|vdso\|vsyscall\|ffffffffff600000'; }
norm < maps.inside > a; read_it maps "$pid" | norm > b; same "memory areas" a b
read_it files "$pid" | awk '{print $1}' > b; same "open files" files.inside b
awk '{print $2}' calls.inside | sort > a; read_it calls "$pid" | awk '{print $2}' | sort > b; same "the call each thread is in" a b
read_it why "$pid" --stack > why.txt
for word in $(awk '{print $3}' calls.inside | sort -u); do has "a thread's kernel stack goes through $word, as /proc says" "$word" why.txt; done

echo "--- a program with a deadlock, one that spins, and one that hides"
gcc -O1 -g -static -o shop "$here/shop.c" -lpthread 2>/dev/null; gcc -O1 -shared -fPIC -o hide.so "$here/hide.c" -ldl
boot=$(image docker.io/library/debian:13-slim)
m=$(vx machine create "$boot" --name cold-read-2 --cpus 2 --memory 512M --net "eth0=$net" --wait --json -- sleep infinity 2>/dev/null | jq -r .id)
answers
for f in /tmp/shop=shop /tmp/helper=shop /usr/lib/hide.so=hide.so; do vx machine fs write "$m" "${f%=*}" --input "${f#*=}" --mode 755 >/dev/null; done
(timeout 60 vx machine exec "$m" -- /tmp/shop /tmp/helper >/dev/null 2>&1 || true) &
sleep 4; inside 'echo /usr/lib/hide.so > /etc/ld.so.preload'
inside 'ls /proc | grep "^[0-9]" | while read p; do echo "$p $(cat /proc/$p/comm 2>/dev/null)"; done' > ps.inside
p=$(freeze "$m")
read_it ps > ps.txt; shop=$(awk '$6 == "shop" {print $1}' ps.txt); helper=$(awk '/helper hide/ {print $1}' ps.txt)
hasnt "the machine does not show the hidden process" kworker/u9:3 ps.inside
has "cold-read does" "kworker/u9:3 +/tmp/helper hide" ps.txt
read_it check > check.txt; has "and says that it is no thread of the kernel" "calls itself kworker/u9:3" check.txt
has "and that its program is gone from the disk" "no longer on the disk: /tmp/helper" check.txt
read_it recover "$helper" -o helper >/dev/null; if cmp -s helper shop; then ok "the deleted program, out of memory, is the same byte for byte"; else bad "the deleted program"; fi
read_it files "$helper" > files.txt; has "and the file it deleted is still open" "/tmp/secret.txt" files.txt
read_it why "$shop" > why.txt; has "the deadlock is named" "deadlock: (pay .* waits for audit|audit .* waits for pay).* and back" why.txt
has "a thread that was running is seen on its processor" "spin +was running, on processor" why.txt
read_it core "$shop" -o shop.core >/dev/null; sudo chmod 644 shop.core
gdb -nx -batch -ex "file shop" -ex "core-file shop.core" -ex "thread apply all bt" > gdb.txt 2>&1 || true
has "gdb: pay waits at its line" "in pay .*shop.c:[0-9]+" gdb.txt; has "gdb: audit waits at its line" "in audit .*shop.c:[0-9]+" gdb.txt
has "gdb: spin was counting, from its processor's registers" "^#0 .*count_forever.*shop.c:[0-9]+" gdb.txt
if [ "$(grep -c '^Thread' gdb.txt)" = 4 ]; then ok "gdb: four threads"; else bad "gdb: $(grep -c '^Thread' gdb.txt) threads"; fi
echo "machine=$m point=$p pid=$shop work=$work" > ~/virtax-one/test; point=$p

echo "--- a machine whose kernel is dead"
boot=$(image docker.io/library/debian:13-slim)
m=$(vx machine create "$boot" --name cold-read-3 --cpus 2 --memory 512M --net "eth0=$net" --wait --json -- sleep infinity 2>/dev/null | jq -r .id)
answers
# a guest of virtax starts again at once after a panic, and what happened is gone; told not to, it stays to be read
timeout 8 vx machine exec "$m" -- sh -c 'echo 0 > /proc/sys/kernel/panic; echo c > /proc/sysrq-trigger' >/dev/null 2>&1 || true
timeout 20 vx machine exec "$m" -- true > exec.txt 2>&1 || true; has "no command runs in it any more" "does not answer" exec.txt
has "and virtax still says that it runs" "Phase: running" <(vx machine get "$m")
p=$(freeze "$m"); read_it dmesg > dmesg.txt
has "its log has the panic" "Kernel panic - not syncing: sysrq triggered crash" dmesg.txt; has "and who caused it" "Comm: sh" dmesg.txt
read_it ps > ps.txt; has "its processes are still listed" "sleep infinity" ps.txt

echo "--- a point whose machine is gone: its memory is only in the pool"
p=$point; before=$(read_it ps --threads); layer=$(sudo jq -r --arg m "$(read_it points | awk -v p="$p" '$1 == p {print $3}' | tr -d ,)" '.[$m].regions[0].under[0]' /var/lib/virtax/worker/held.json)
for old in $(vx machine list --json | jq -r '.machines[] | select(.name | startswith("cold-read-")) | .id'); do vx machine stop "$old" >/dev/null 2>&1 || true; vx machine remove "$old" >/dev/null 2>&1 || true; done
for _ in $(seq 30); do sudo grep -q "$layer" /var/lib/virtax/worker/held.json || break; sleep 1; done; sleep 2
if [ "$before" = "$(read_it ps --threads)" ]; then ok "the same processes are read from it"; else bad "the same processes"; fi
read_it why "$shop" > why.txt; has "and the same deadlock" "deadlock: " why.txt
echo "$fails failed"; exit "$fails"

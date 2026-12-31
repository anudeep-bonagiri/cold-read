#!/usr/bin/env bash
# On a virtax worker, as a user with sudo and with vx set up: makes machines, freezes them, reads the points from the
# outside, and holds what cold-read says against what the machine's own kernel, gdb, and a program that does a known
# amount of writing say. Its parts do not depend on each other and run at the same time.
#   tests/live.sh TARGET_BINARY [PART...]
set -euo pipefail
bin=$(realpath "$1"); here=$(cd "$(dirname "$0")" && pwd); shift
if [ "${1:-}" != --one ]; then
  # forks is not for a virtual machine on a Mac: the interrupt controller macOS 27 gives a machine in a machine crashed
  # under it (Hypervisor, EmulatedVgic::write_end_of_interrupt_register), and took everything with it
  parts=${*:-calls shop dead waits diff grown $([ "$(uname -m)" = x86_64 ] && echo forks)}; logs=$(mktemp -d)
  clear() { for old in $(vx machine list --json | jq -r '.machines[] | select(.name | startswith("cold-read-")) | .id'); do (vx machine stop "$old" --force; vx machine remove "$old") >/dev/null 2>&1 & done; wait; }
  clear
  [ -n "$(vx network list --json | jq -r '.networks[0].id // empty')" ] || vx network create --name lab --json >/dev/null
  gcc() { command gcc -ffile-prefix-map="$here"=tests -fdebug-compilation-dir=. "$@"; }
  gcc -O1 -g -static -o "$logs/shop" "$here/shop.c" -lpthread 2>/dev/null; gcc -O1 -g -static -o "$logs/ledger" "$here/ledger.c"; gcc -O1 -g -static -o "$logs/waits" "$here/waits.c" -lpthread; gcc -O1 -shared -fPIC -o "$logs/hide.so" "$here/hide.c" -ldl
  for part in $parts; do (built=$logs "$0" "$bin" --one "$part" > "$logs/$part.log" 2>&1 || echo "FAIL  $part stopped early" >> "$logs/$part.log") & done; wait; clear
  for part in $parts; do cat "$logs/$part.log"; done
  echo "$(cat "$logs"/*.log | grep -c '^ok ') ok, $(cat "$logs"/*.log | grep -c '^FAIL') failed"; ! grep -q '^FAIL' "$logs"/*.log; exit
fi
part=$2; work=$(mktemp -d); cd "$work"
ok() { echo "ok    $1"; }
bad() { echo "FAIL  $1"; }
same() { if diff "$2" "$3" > diff.txt && [ -s "$2" ]; then ok "$1 ($(wc -l < "$2") lines)"; else bad "$1"; head -20 diff.txt; fi; }
has() { if grep -qE "$2" "$3"; then ok "$1"; else bad "$1"; head -30 "$3"; fi; }
hasnt() { if grep -qE "$2" "$3"; then bad "$1"; else ok "$1"; fi; }
again() { local out; for _ in $(seq 40); do out=$("$@" 2>/dev/null | jq -r '.id // empty') && [ -n "$out" ] && { echo "$out"; return; }; sleep 1; done; echo "gave up: $*" >&2; exit 1; }
arch=$(uname -m | sed 's/x86_64/x86-64/; s/aarch64/arm64/')
net=$(vx network list --json | jq -r '.networks[0].id // empty')
image() { local d; d=$(again vx disk from-image "$1" --architecture "$arch" --json); vx disk wait "$d" >/dev/null 2>&1; echo "$d"; }
freeze() { local p; p=$(again vx machine capture "$1" --json); vx point wait "$p" >/dev/null 2>&1; echo "$p"; }
read_it() { sudo "$bin" --point "$p" "$@"; }
# what cold-read writes is a machine's memory, and only root's to read
mine() { [ "$(sudo stat -c %a "$1")" = 600 ] || bad "$1 can be read by others"; sudo chown "$(id -u)" "$1"; }
until_inside() { for _ in $(seq "${2:-100}"); do inside "$1" >/dev/null 2>&1 && return; sleep 0.3; done; echo "never: $1" >&2; exit 1; }

inside() { vx machine exec "$m" -- sh -c "$1"; }
answers() { for _ in $(seq 60); do vx machine exec "$m" -- true >/dev/null 2>&1 && return; sleep 1; done; echo "machine $m never answers" >&2; exit 1; }
make() { local name=$1 image=$2; shift 2; vx machine create "$(image "$image")" --name "cold-read-$name" --cpus 2 --net "eth0=$net" --wait --json "$@" 2>/dev/null | jq -r .id; }
debian=docker.io/library/debian:13-slim

case $part in
calls)
echo "--- a server in Python that has stopped working, and says nothing"
m=$(make calls docker.io/library/python:3.13-slim --memory 512M -- python3 -c "$(cat "$here/stuck.py")")
answers
for _ in $(seq 60); do [ "$(inside 'cat /proc/1/task/*/wchan' | grep -o futex | wc -l)" -ge 2 ] && break; sleep 1; done
inside 'cat /proc/1/maps' > maps.inside; inside 'for f in /proc/1/fd/*; do echo "$(basename $f)"; done | sort -n' > files.inside
inside 'for t in /proc/1/task/*; do echo "$(basename $t) $(cut -d" " -f1 $t/syscall) $(cat $t/wchan)"; done | sort -n' > calls.inside
p=$(freeze "$m")
read_it kernel | tee kernel.txt; has "found by the processors' own page tables" "page tables its 2 processors were using" kernel.txt
pid=$(read_it ps | awk '$2 == 1 && /python3/ {print $1}')
norm() { awk '{print $1, $2, $3, ($6 ~ /^\// ? $6 : ($4 ~ /^\// ? $4 : ""))}' | sed 's/ *$//' | grep -v 'vvar\|vdso\|vsyscall\|ffffffffff600000'; }
norm < maps.inside > a; read_it maps "$pid" | norm > b; same "memory areas" a b
read_it files "$pid" | awk '{print $1}' > b; same "open files" files.inside b
awk '{print $2}' calls.inside | sort > a; read_it calls "$pid" | awk '{print $2}' | sort > b; same "the call each thread is in" a b
read_it why "$pid" --stack > why.txt
for word in $(awk '{print $3}' calls.inside | sort -u); do has "a thread's kernel stack goes through $word, as /proc says" "$word" why.txt; done ;;
shop)
echo "--- a program with a deadlock, one that spins, and one that hides"
cp "$built/shop" "$built/hide.so" .
m=$(make shop $debian --memory 512M -- sleep infinity)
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
read_it recover "$helper" -o helper >/dev/null; mine helper; if cmp -s helper shop; then ok "the deleted program, out of memory, is the same byte for byte"; else bad "the deleted program"; fi
read_it files "$helper" > files.txt; has "and the file it deleted is still open" "/tmp/secret.txt" files.txt
read_it why "$shop" > why.txt; has "the deadlock is named" "stuck for good: (pay .* held by audit|audit .* held by pay).* the last for the first" why.txt
has "a thread that was running is seen on its processor" "spin +was running, on processor" why.txt
read_it core "$shop" -o shop.core >/dev/null; mine shop.core
gdb -nx -batch -ex "file shop" -ex "core-file shop.core" -ex "thread apply all bt" > gdb.txt 2>&1 || true
has "gdb: pay waits at its line" "in pay .*shop.c:[0-9]+" gdb.txt; has "gdb: audit waits at its line" "in audit .*shop.c:[0-9]+" gdb.txt
has "gdb: spin was counting, from its processor's registers" "^#0 .*count_forever.*shop.c:[0-9]+" gdb.txt
# it counts in a register. Without the state of the processors, the last to be known of it is from when the kernel's
# clock last stopped it; with it, it is how far it was when the machine was frozen
spin=$(read_it ps --threads | awk '$NF == "spin" {print $2}')
counted() {
  "$bin" --file "$1" core "$shop" -o "$1.core" >/dev/null
  gdb -nx -batch -ex "file shop" -ex "core-file $1.core" -ex 'thread apply all printf "at %ld\n", $'"$([ "$arch" = arm64 ] && echo x19 || echo rbx)" 2>/dev/null | awk -v of="(LWP $spin)" '/^Thread/ {mine = index($0, of)} /^at/ && mine {print $2}'
}
first=$p; for _ in 1 2 3 4 5 6; do
  read_it copy -o whole.mem >/dev/null; mine whole.mem; python3 "$here/without_state.py" whole.mem bare.mem
  new=$(counted whole.mem); old=$(counted bare.mem)
  # the two are the same where the clock had just stopped it: then it is frozen again
  [ "$new" -gt "$old" ] && break; p=$(freeze "$m")
done; p=$first
if [ "$new" -gt "$old" ] && [ "$old" -gt 0 ]; then ok "gdb: it had counted to $new, and $((new - old)) of that is only in the saved processor"; else bad "it had counted to $new and to $old"; fi
if [ "$(grep -c '^Thread' gdb.txt)" = 4 ]; then ok "gdb: four threads"; else bad "gdb: $(grep -c '^Thread' gdb.txt) threads"; fi
echo "machine=$m point=$p pid=$shop work=$work" > ~/virtax-one/test

echo "--- the same point out of the pool, and after its machine is gone"
before=$(read_it ps --threads)
read_it copy -o here.mem >/dev/null; read_it --pool copy -o pool.mem >/dev/null; mine here.mem; mine pool.mem
if cmp -s here.mem pool.mem; then ok "every page the worker holds is the same in the pool ($(($(stat -c %s here.mem) >> 20)) MiB)"; else bad "the pool's pages"; fi
vx machine stop "$m" >/dev/null 2>&1; vx machine remove "$m" >/dev/null 2>&1 || true
sleep 3
if [ "$before" = "$(read_it ps --threads)" ]; then ok "the same processes are read from it"; else bad "the same processes"; fi
read_it why "$shop" > why.txt; has "and the same deadlock" "stuck for good: " why.txt ;;
dead)
echo "--- a machine whose kernel is dead"
m=$(make dead $debian --memory 512M -- sleep infinity)
answers
# a guest of virtax starts again at once after a panic, and what happened is gone; told not to, it stays to be read
timeout 8 vx machine exec "$m" -- sh -c 'echo 0 > /proc/sys/kernel/panic; echo c > /proc/sysrq-trigger' >/dev/null 2>&1 || true
timeout 20 vx machine exec "$m" -- true > exec.txt 2>&1 || true; has "no command runs in it any more" "does not answer" exec.txt
has "and virtax still says that it runs" "Phase: running" <(vx machine get "$m")
p=$(freeze "$m"); read_it dmesg > dmesg.txt
has "its log has the panic" "Kernel panic - not syncing: sysrq triggered crash" dmesg.txt; has "and who caused it" "Comm: sh" dmesg.txt
read_it ps > ps.txt; has "its processes are still listed" "sleep infinity" ps.txt ;;
waits)
echo "--- every way to wait for good"
m=$(make waits $debian --memory 512M -- sleep infinity); answers
vx machine fs write "$m" /tmp/waits --input "$built/waits" --mode 755 >/dev/null
(timeout 100 vx machine exec "$m" -- sh -c 'for kind in forked twice pipes sockets files; do /tmp/waits $kind & done; wait' >/dev/null 2>&1 || true) &
until_inside 'test $(cat /proc/[0-9]*/comm | grep -cE "^(forked|twice|pipes|sockets|files)") = 9'; sleep 1
p=$(freeze "$m"); read_it why | tee why.txt
has "a lock held by a thread that a fork left behind" "forked-child \([0-9]+\) waits for the lock at 0x[0-9a-f]+, held by a thread of forked \([0-9]+\), which it was forked from" why.txt
has "a lock its own thread holds already" "twice \([0-9]+\) waits for the lock at 0x[0-9a-f]+, which it holds itself" why.txt
has "a child that writes to a pipe nobody reads, and a parent that waits for it to end" "pipes \([0-9]+\) waits for its child pipes-child \([0-9]+\) to end; pipes-child \([0-9]+\) waits to write to pipe:\[[0-9]+\], which is full, which only pipes \([0-9]+\) can read from" why.txt
has "two that both write to each other" "sockets(-child)? \([0-9]+\) waits to write to a unix socket, which is full, which only sockets(-child)? \([0-9]+\) can read from; sockets" why.txt
has "a lock of a file" "files \([0-9]+\) waits for its child files-child \([0-9]+\) to end; files-child \([0-9]+\) waits for the lock of /tmp/files.lock, held by files" why.txt
if [ "$(grep -c '^stuck for good' why.txt)" = 5 ]; then ok "five, and nothing else in the machine is said to be stuck"; else bad "$(wc -l < why.txt) are said to be stuck"; fi ;;
diff)
echo "--- two points of one machine: who wrote what in between"
m=$(make diff $debian --memory 512M -- sleep infinity); answers
vx machine fs write "$m" /tmp/ledger --input "$built/ledger" --mode 755 >/dev/null
(timeout 100 vx machine exec "$m" -- /tmp/ledger >/dev/null 2>&1 || true) &
until_inside 'test -e /tmp/ready'
before=$(freeze "$m"); inside 'touch /tmp/go; until test -e /tmp/done; do sleep 0.1; done'; p=$(freeze "$m")
between() { sudo "$bin" diff "$before" "$p" "$@"; }
between > diff.txt; pid=$(read_it ps | awk '$7 == "/tmp/ledger" {print $1}')
has "the 20 MiB a program wrote are its own" "^ +20480 +20480 +ledger \($pid\) +mapped memory" diff.txt
has "the 5 MiB it wrote to a file are the file's" "^ +5120 +5120 +file +/tmp/ledger.log" diff.txt
total=$(sed -n 's/.*: \([0-9]*\) KiB written.*/\1/p' diff.txt)
if [ "$total" -ge 25600 ] && [ "$total" -lt 51200 ]; then ok "of 512 MiB, $total KiB were written, and all else was not looked at"; else bad "$total KiB written"; fi
if [ "$total" = "$(awk 'f {n += $1} /KiB WRITTEN +CHANGED/ {f = 1} END {print n}' diff.txt)" ]; then ok "and the parts add up to it"; else bad "the parts do not add up"; fi
between --pid "$pid" > inside.txt; has "one line of its memory, before and after" '"account 7: balance 1250.00"  ->  "account 7: balance 0.00"' inside.txt
has "and the 20 MiB, in one place" "mapped memory: 20971520 bytes in 1 places changed, 0 KiB new" inside.txt
if diff <(between) <(sudo "$bin" --pool diff "$before" "$p") >/dev/null; then ok "the pool's copy says the same"; else bad "the pool's copy says something else"; fi ;;
grown)
echo "--- a machine that was given more memory while it ran, and a program on overlayfs"
m=$(make grown $debian --memory 512M --most-memory 2G -- sleep infinity); answers
vx machine fs write "$m" /tmp/ledger --input "$built/ledger" --mode 755 >/dev/null
vx machine resize "$m" --memory 2G >/dev/null; for _ in $(seq 30); do [ "$(inside "awk '/MemTotal/ {print int(\$2 / 1024)}' /proc/meminfo")" -gt 1500 ] && break; sleep 0.5; done
# what a program writes goes to memory that was given later first (ZONE_MOVABLE), so this one is in it
cat > run.sh <<'RUN'
mkdir -p /ov; mount -t tmpfs t /ov; mkdir /ov/low /ov/up /ov/work /ov/all; cp /tmp/ledger /ov/low/
mount -t overlay o -o lowerdir=/ov/low,upperdir=/ov/up,workdir=/ov/work /ov/all; exec /ov/all/ledger
RUN
vx machine fs write "$m" /tmp/run.sh --input run.sh --mode 755 >/dev/null
(timeout 100 vx machine exec "$m" -- sh /tmp/run.sh >/dev/null 2>&1 || true) &
until_inside 'test -e /tmp/ready'
p=$(freeze "$m"); read_it kernel | tee kernel.txt; has "all of its memory" " of 2048 MiB" kernel.txt; echo "machine=$m point=$p" > ~/virtax-one/grown
pid=$(read_it ps | awk '$7 == "/ov/all/ledger" {print $1}')
if [ -n "$pid" ]; then ok "a program that was started in the memory it was given"; else bad "no ledger in the list"; fi
read_it maps "$pid" > maps.txt; has "its program by the path it has on overlayfs" " /ov/all/ledger$" maps.txt
read_it recover "$pid" -o program > recover.txt; mine program; if cmp -s program "$built/ledger"; then ok "and out of memory it is the same byte for byte"; else bad "the program: $(cat recover.txt)"; fi
read_it core "$pid" -o ledger.core >/dev/null; mine ledger.core
gdb -nx -batch -ex "file $built/ledger" -ex "core-file ledger.core" -ex "bt" -ex "print account" > gdb.txt 2>&1 || true
has "gdb reads its memory" "account 7: balance" gdb.txt; has "gdb: where it waits" "in main .*ledger.c" gdb.txt ;;
forks)
echo "--- two forks of one point: what one did and the other did not"
m=$(make forks $debian --memory 512M -- sleep infinity); answers; from=$(freeze "$m"); disk=$(vx point get "$from" --json | jq -r '.disks[0].disk')
fork() { local d; d=$(again vx disk copy "$disk" --json); again vx machine create "$d" --point "$from" --name "cold-read-$1" --net "eth0=$net" --wait --json; }
one=$(fork fork-one); two=$(fork fork-two)
m=$one; answers; inside 'head -c 3M /dev/urandom > /tmp/only-in-one'; m=$two; answers; inside 'head -c 7M /dev/urandom > /tmp/only-in-two'
a=$(freeze "$one"); p=$(freeze "$two"); sudo "$bin" diff "$a" "$p" > diff.txt
has "what the second wrote is told" "^ +7168 +7168 +file +/tmp/only-in-two" diff.txt
hasnt "what the first wrote is not said to be the second's" "only-in-one" diff.txt
total=$(sed -n 's/.*: \([0-9]*\) KiB written.*/\1/p' diff.txt); if [ "$total" -lt 102400 ]; then ok "of 512 MiB, $total KiB were looked at: what both have from the point was not"; else bad "$total KiB"; fi
sudo "$bin" diff "$from" "$a" > diff.txt; has "and the first against the point they both came from" "^ +3072 +3072 +file +/tmp/only-in-one" diff.txt ;;
esac

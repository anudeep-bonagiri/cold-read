#!/usr/bin/env bash
# Real bugs of released software, each in its own machine, as the image is published. For every one: the bug happens,
# the machine is frozen, and cold-read is asked why. It counts only if the answer has the words that were written into
# bench/cases/NAME/case before the bug was ever run here.
#   bench/run.sh TARGET_BINARY RESULTS_DIR [CASE...]
set -uo pipefail
bin=$(realpath "$1"); mkdir -p "$2"; results=$(realpath "$2"); here=$(cd "$(dirname "$0")" && pwd); shift 2
arch=$(uname -m | sed 's/x86_64/x86-64/; s/aarch64/arm64/')
net=$(vx network list --json | jq -r '.networks[0].id // empty'); [ -n "$net" ] || net=$(vx network create --name lab --json | jq -r .id)
one() {
  local name=$1 title report image memory settle ask words expect disk m p out=$results/$1; . "$here/cases/$name/case"; mkdir -p "$out"
  disk=$(vx disk from-image "docker.io/$([[ $image == */* ]] || echo library/)$image" --architecture "$arch" --json | jq -r .id); vx disk wait "$disk" >/dev/null 2>&1
  m=$(vx machine create "$disk" --name "bug-$name" --cpus 2 --memory "$memory" --net "eth0=$net" --user root --wait --json -- sleep infinity 2>"$out/create.txt" | jq -r .id)
  for _ in $(seq 60); do vx machine exec "$m" -- true >/dev/null 2>&1 && break; sleep 1; done
  # what somebody who gets in finds there
  vx machine exec "$m" -- sh -c 'for tool in ps strace gdb lsof; do command -v $tool; done; true' 2>/dev/null | sed 's|.*/||' | paste -sd' ' > "$out/tools"
  vx machine fs write "$m" /tmp/run --input "$here/cases/$name/run" --mode 755 >/dev/null
  (timeout 400 vx machine exec "$m" -- /tmp/run > "$out/run.txt" 2>&1; echo "ended with $?" >> "$out/run.txt") &
  sleep "$settle"
  timeout 8 vx machine exec "$m" -- true >/dev/null 2>&1 && echo yes > "$out/answers" || echo no > "$out/answers"
  timeout 8 vx machine exec "$m" -- sh -c 'cat /tmp/*.log' > "$out/logs" 2>/dev/null || true
  p=$(vx machine capture "$m" --json | jq -r .id); vx point wait "$p" >/dev/null 2>&1
  local from; from=$(date +%s%N)
  sudo "$bin" --point "$p" why > "$out/cold.txt" 2>&1; echo $((($(date +%s%N) - from) / 1000000)) > "$out/ms"
  sudo "$bin" --point "$p" ps > "$out/ps.txt" 2>&1
  [ -z "$ask" ] || for pid in $(awk -v name="$ask" 'NR > 1 && $6 == name {print $1}' "$out/ps.txt" | head -20); do sudo "$bin" --point "$p" why "$pid"; done >> "$out/cold.txt" 2>&1
  sudo "$bin" --point "$p" dmesg > "$out/dmesg.txt" 2>&1; tail -40 "$out/dmesg.txt" >> "$out/cold.txt"
  vx machine stop "$m" --force >/dev/null 2>&1; vx machine remove "$m" >/dev/null 2>&1
  if grep -qE "$words" "$out/cold.txt"; then echo yes > "$out/named"; elif grep -qE "no (hang|deadlock)" "$out/run.txt"; then echo "did not happen" > "$out/named"; else echo no > "$out/named"; fi
  grep -E "$words" "$out/cold.txt" | head -1 | cut -c1-400 > "$out/said"
  echo "$name: $(cat "$out/named")  (expected: $expect)"
}
for name in ${*:-$(ls "$here/cases")}; do one "$name"; done

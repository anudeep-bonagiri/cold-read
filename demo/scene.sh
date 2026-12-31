#!/usr/bin/env bash
# One scene, typed and run. Every line that is typed is run as it stands, and what it prints is what it printed.
cd ~/demo; . ~/virtax-one/env
cache=$(cat cache) bank=$(cat bank) quiet=$(cat quiet) dead=$(cat dead); [ -f debian ] && debian=$(cat debian)
bold=$'\e[1m' dim=$'\e[38;5;245m' off=$'\e[0m' green=$'\e[38;5;114m'
say() { printf '%s# %s%s\n' "$dim" "$1" "$off"; sleep "${2:-1.2}"; }
run() { printf '%s$%s ' "$green" "$off$bold"; local i; for ((i = 0; i < ${#1}; i++)); do printf '%s' "${1:i:1}"; sleep 0.022; done; printf '%s\n' "$off"; sleep 0.25; eval "$1"; sleep "${2:-1.5}"; }
cold-read() { sudo cold-read "$@"; }
freeze() { local p; p=$(vx machine capture "$1" --json | jq -r .id); vx point wait "$p" >/dev/null 2>&1; echo "$p"; }
case $1 in
hang)
  say 'memcached 1.5.19, as Docker Hub has it. It has stopped answering.'
  run "vx machine exec \$cache -- bash -c 'exec 3<>/dev/tcp/127.0.0.1/11211
      echo version >&3; timeout 3 head -1 <&3 || echo no answer'" 1
  say 'Look inside? There is nothing to look with.' 0.6
  run "vx machine exec \$cache -- sh -c 'command -v ps strace gdb lsof || echo none of them'" 1.2
  say 'So freeze it, and read its memory from outside.' 0.6
  run 'point=$(freeze $cache)' 0.6
  run 'cold-read --point $point why' 2.5
  say 'A thread waits for a lock that it holds itself. Its authors fixed this in 1.5.20.' 4.5 ;;
diff)
  say 'A program keeps an account. Two points of its machine, a few seconds apart.'
  run 'before=$(freeze $bank)' 0.4
  run "vx machine exec \$bank -- sh -c 'touch /tmp/go; until test -e /tmp/done; do sleep 0.1; done'" 0.4
  run 'after=$(freeze $bank)' 0.6
  say 'Who wrote what in between?' 0.4
  run 'cold-read diff $before $after --lines 5' 3.5
  pid=$(cold-read --point "$after" ps | awk '$7 == "/tmp/ledger" {print $1}')
  run "cold-read diff \$before \$after --pid $pid --lines 1 | head -2" 2.5
  say 'The layers two points do not share are the pages that were written.' 4 ;;
dead)
  say 'CPython 3.12.6 leaks a little at each look at a TLS session. This machine ran out of memory.'
  run 'vx machine get $dead | grep Phase' 0.8
  run 'timeout 20 vx machine exec $dead -- true' 1
  say 'It is dead, and so would be every fork of it. Its memory still says why.' 0.6
  run 'point=$(freeze $dead); cold-read --point $point dmesg | grep -E "Kernel panic|Comm:" | head -3' 2
  run 'cold-read --point $point ps | grep python3' 4 ;;
liar)
  say 'This machine looks quiet.'
  run "vx machine exec \$quiet -- sh -c 'cat /proc/[0-9]*/comm' | sort | uniq -c" 1.5
  say 'Its own tools were told to leave something out.' 0.6
  run 'point=$(freeze $quiet); cold-read --point $point check' 3
  pid=$(cold-read --point "$point" ps | awk '/helper hide/ {print $1}')
  say 'The program is gone from the disk. It is still in memory.' 0.6
  run "cold-read --point \$point recover $pid -o found" 0.8
  run 'sudo cmp found shop && echo the same, byte for byte' 4 ;;
debian)
  say 'A whole VM: Debian with its own kernel. Virtax runs nothing in it.'
  run 'vx machine exec $debian -- true' 1
  run 'point=$(freeze $debian)' 0.4
  run 'cold-read --point $point ps | awk "NR > 1 {print \$1, \$6}" | sort > ours; head -3 ours' 1.5
  say 'And another tool can check that: drgn, with the symbols Debian publishes.' 0.6
  run 'cold-read --point $point dump -o debian.dump' 0.8
  run 'sudo python3 drgn-ps.py debian.dump vmlinux | sort > drgns; wc -l < drgns' 0.8
  run 'cmp ours drgns && echo the same processes' 4 ;;
esac

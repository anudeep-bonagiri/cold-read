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
  say 'memcached 1.5.19 from Docker Hub. It has stopped answering.'
  run "vx machine exec \$cache -- bash -c 'exec 3<>/dev/tcp/127.0.0.1/11211; echo version >&3; timeout 3 head -1 <&3 || echo no answer'" 1
  say 'Look inside? The image has no tools.' 0.6
  run "vx machine exec \$cache -- sh -c 'command -v ps strace gdb lsof || echo none of them'" 1.2
  say 'So freeze it, and read its memory from outside.' 0.6
  run 'point=$(freeze $cache); echo $point' 0.8
  run 'cold-read --point $point why' 5 ;;
diff)
  say 'A program keeps an account. Two points, a few seconds apart.'
  run 'before=$(freeze $bank)' 0.4
  run "vx machine exec \$bank -- sh -c 'touch /tmp/go; until test -e /tmp/done; do sleep 0.1; done'" 0.4
  run 'after=$(freeze $bank)' 0.8
  say 'Who wrote what in between?' 0.5
  run 'time cold-read diff $before $after --lines 6' 4.5
  pid=$(cold-read --point "$after" ps | awk '$7 == "/tmp/ledger" {print $1}')
  run "cold-read diff \$before \$after --pid $pid --lines 1 | head -2" 5 ;;
dead)
  say 'This machine does not answer, and virtax says that it runs.'
  run 'vx machine get $dead | grep Phase' 0.8
  run 'timeout 20 vx machine exec $dead -- true' 1
  say 'A copy of it would be just as dead. Its memory is not.' 0.6
  run 'cold-read --point $(freeze $dead) dmesg | grep -A4 "Kernel panic"' 5 ;;
liar)
  say 'This one looks quiet.'
  run "vx machine exec \$quiet -- sh -c 'for p in /proc/[0-9]*; do cat \$p/comm; done' | sort | uniq -c" 1.5
  say 'Its own tools were told to leave something out.' 0.6
  run 'point=$(freeze $quiet); cold-read --point $point check' 3.5
  pid=$(cold-read --point "$point" ps | awk '/helper hide/ {print $1}')
  say 'The program is deleted from the disk. It is still in memory.' 0.6
  run "cold-read --point \$point recover $pid -o found && sudo cmp found shop && echo the same, byte for byte" 4 ;;
debian)
  say 'A whole VM: Debian with its own kernel. Virtax runs nothing in it.'
  run 'vx machine exec $debian -- true' 1
  run 'point=$(freeze $debian); cold-read --point $point ps | grep -v "\[" | head -9' 3
  say 'And drgn can have it as a crash dump.' 0.6
  run 'cold-read --point $point dump -o debian.dump' 0.8
  run 'sudo python3 drgn-ps.py debian.dump | sort > drgn.txt; cold-read --point $point ps | awk "NR > 1 {print \$1, \$6}" | sort > own.txt' 0.4
  run 'wc -l < own.txt; diff drgn.txt own.txt && echo drgn lists the same' 4 ;;
esac

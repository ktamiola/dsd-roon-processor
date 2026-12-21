#!/bin/sh
# Usage: ktimers-prio.sh <fifo-priority> <cpu>...   (cpu may be "all")
#
# snd-aloop moves the loopback with kernel timers. Under threadirqs they run
# in the per-CPU ktimers/N threads, which the kernel starts at SCHED_FIFO 1,
# so any real-time thread on that CPU delays them. Roon runs on its core with
# real-time threads up to FIFO 80: while it loads an album or the next track,
# the loopback's playback timer stops firing, RAAT is never woken to refill
# its 40 ms buffer, and the cable replays stale audio until the underrun is
# noticed. Keep these timer threads above every real-time thread on the CPUs
# carrying the loopback's two ends. "all" covers every CPU (the packaged
# install, where the player's core is not known). Without threadirqs there
# are no ktimers threads and this is a no-op.
set -u
prio=$1
shift
if [ "${1:-}" = "all" ]; then
  for pid in $(pgrep -x 'ktimers/[0-9]+' 2>/dev/null); do
    chrt -f -p "$prio" "$pid" || echo "ktimers pid $pid: could not set SCHED_FIFO $prio" >&2
  done
  exit 0
fi
for cpu in "$@"; do
  pid=$(pgrep -x "ktimers/$cpu") || continue
  chrt -f -p "$prio" "$pid" || echo "ktimers/$cpu: could not set SCHED_FIFO $prio" >&2
done
exit 0

#!/usr/bin/env bash
# Load and run nfua-sched inside a throwaway QEMU guest (busybox initramfs, nothing on the host
# is touched) and check, per kernel:
#   - the BPF object passes the verifier and attaches (CO-RE / BTF of that kernel),
#   - it survives a mixed load without ejection: busy loops at three nice levels, a 1-CPU
#     fork/exec storm, a 2-CPU pinned spinner and an RT waker on the same CPU (local-queue
#     starvation, RT preemption / re-enqueue paths), in balanced and strict esports mode,
#   - the kernel's own sched_ext event counters (slice refills, keep-last, re-enqueue repeats),
#   - on kernels with SCX_ENQ_IMMED the deprecated cpu_release callback is not registered.
#
# usage: verify-bpf.sh VMLINUZ NFUA_SCHED_BINARY [RUN_SECS]
set -euo pipefail

BZIMAGE="${1:?usage: verify-bpf.sh VMLINUZ NFUA_SCHED_BINARY [RUN_SECS]}"
BIN="${2:?usage: verify-bpf.sh VMLINUZ NFUA_SCHED_BINARY [RUN_SECS]}"
RUN_SECS="${3:-20}"
CASES="${CASES:-light balanced esports_strict esports_dynamic}"
LOAD_RT="${LOAD_RT:-1}"
for tool in qemu-system-x86_64 busybox cpio gzip ldd; do
    command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 1; }
done
[[ -r "$BZIMAGE" && -x "$BIN" ]] || { echo "kernel or binary not readable" >&2; exit 1; }

TMP="$(mktemp -d /tmp/nfua-sched-qemu.XXXXXX)"
trap 'rm -rf "$TMP"' EXIT
ROOT="$TMP/rootfs"
mkdir -p "$ROOT"/{bin,sbin,dev,proc,sys,tmp,run,etc,lib64,usr/lib/x86_64-linux-gnu}

copy_with_libs() {
    local src="$1" dst="$2"
    cp "$src" "$ROOT/$dst"
    ldd "$src" | awk '/=>/ {print $3} /^\s*\/lib64/ {print $1}' | while read -r lib; do
        [[ -n "$lib" && -e "$lib" ]] || continue
        mkdir -p "$ROOT$(dirname "$lib")"
        cp -L "$lib" "$ROOT$lib"
    done
}

cp /usr/bin/busybox "$ROOT/bin/busybox"
for cmd in sh mount mkdir cat grep sed head tail sleep usleep taskset kill seq true dmesg echo printf wc tr poweroff reboot ls test; do
    ln -sf busybox "$ROOT/bin/$cmd"
done
copy_with_libs "$BIN" bin/nfua-sched
copy_with_libs "$(command -v chrt)" bin/chrt
copy_with_libs "$(command -v nice)" bin/nice

cat > "$ROOT/init" <<EOF
#!/bin/sh
export PATH=/bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mount -t tmpfs tmpfs /run
mount -t tmpfs tmpfs /tmp
mkdir -p /run/nfua-sched /run/nfua-sched-pub
mkdir -p /sys/kernel/tracing 2>/dev/null; mount -t tracefs tracefs /sys/kernel/tracing 2>/dev/null
if [ -w /sys/kernel/tracing/events/sched_ext/sched_ext_dump/enable ]; then
    echo 16384 > /sys/kernel/tracing/buffer_size_kb
    echo 1 > /sys/kernel/tracing/events/sched_ext/sched_ext_dump/enable
fi
echo "=== NFUA_SCHED_QEMU_START ==="
echo "INFO kernel=\$(cat /proc/sys/kernel/osrelease) cpus=\$(grep -c ^processor /proc/cpuinfo)"
FAIL=0

load_start() {
    PIDS=""
    for i in 1 2 3 4; do sh -c 'while :; do :; done' & PIDS="\$PIDS \$!"; done
    for i in 1 2; do nice -n 10 sh -c 'while :; do :; done' & PIDS="\$PIDS \$!"; done
    nice -n -10 sh -c 'while :; do :; done' & PIDS="\$PIDS \$!"
    taskset -c 1 sh -c 'while :; do /bin/true; done' & PIDS="\$PIDS \$!"; echo "PID fork_storm_cpu1 \$!"
    taskset -c 1,5 sh -c 'while :; do :; done' & PIDS="\$PIDS \$!"; echo "PID spin_cpu1_5 \$!"
    if [ ${LOAD_RT} = 1 ]; then
        taskset -c 1 chrt -f 50 sh -c 'while :; do usleep 200; done' & RT=\$!; PIDS="\$PIDS \$RT"; echo "PID rt_waker_cpu1 \$RT"
    fi
    sh -c 'while :; do :; done' & GAME=\$!; PIDS="\$PIDS \$GAME"; echo "PID game \$GAME"
    echo "PIDS \$PIDS"
}

# Fewer runners than CPUs: shared queues are mostly empty, so every slice expiry goes through
# .dispatch with nothing to hand out (the path where the kernel would refill a 20 ms slice).
light_start() {
    PIDS=""
    for i in 1 2 3; do sh -c 'while :; do :; done' & PIDS="\$PIDS \$!"; done
    nice -n 10 sh -c 'while :; do :; done' & PIDS="\$PIDS \$!"
    sh -c 'while :; do :; done' & GAME=\$!; PIDS="\$PIDS \$GAME"
}

load_stop() {
    for p in \$PIDS; do kill -9 \$p 2>/dev/null; done
    sleep 1
}

run_case() {
    name="\$1"; shift
    if [ "\$name" = light ]; then light_start; else load_start; fi
    nfua-sched --no-sock --no-gamemode-watch --topo-override dual-ccd --duration ${RUN_SECS} --game-pid \$GAME "\$@" > /tmp/out.log 2>&1 &
    S=\$!
    waited=0
    while [ "\$(cat /sys/kernel/sched_ext/state)" != enabled ] && [ \$waited -lt 8 ]; do sleep 1; waited=\$((waited + 1)); done
    state="\$(cat /sys/kernel/sched_ext/state)"
    sleep \$(( ${RUN_SECS} - 3 - waited ))
    ev="\$(cat /sys/kernel/sched_ext/root/events 2>/dev/null | tr '\n' ' ')"
    wait \$S; rc=\$?
    if [ -n "\$RT" ] && [ -r /proc/\$RT/stat ]; then
        # utime stime cutime cstime (ticks) of the RT waker and its children over the run
        echo "RTCPU \$name \$(cut -d' ' -f14-17 /proc/\$RT/stat) ticks_per_s=100 run_s=${RUN_SECS}"
    fi
    stalled="\$(grep -o 'failed to run\|[a-zA-Z0-9_.-]*\[[0-9]*\] failed' /tmp/out.log | grep -o '\[[0-9]*\]' | tr -dc 0-9)"
    if [ -n "\$stalled" ] && [ -d /proc/\$stalled ]; then
        echo "STALLED pid=\$stalled cmd=\$(tr '\\0' ' ' < /proc/\$stalled/cmdline) ppid_cmd=\$(tr '\\0' ' ' < /proc/\$(sed -n 's/^PPid:\t*//p' /proc/\$stalled/status)/cmdline 2>/dev/null)"
        grep -E 'Cpus_allowed_list|^State|^PPid' /proc/\$stalled/status | tr '\n' ' '; echo
    fi
    load_stop
    if [ "\$rc" != 0 ] && [ -r /sys/kernel/tracing/trace ]; then
        echo "DUMP_BEGIN \$name"
        sed -n 's/.*sched_ext_dump: //p' /sys/kernel/tracing/trace | head -n ${DUMP_LINES:-400}
        echo "DUMP_END \$name"
    fi
    [ -w /sys/kernel/tracing/trace ] && echo > /sys/kernel/tracing/trace
    echo "CASE \$name rc=\$rc state_while_running=\$state"
    echo "EVENTS \$name \$ev"
    sed 's/^/LOG '"\$name"' /' /tmp/out.log | grep -v '^LOG [a-z]* stats' | head -n 20
    if [ "\$rc" != 0 ] || [ "\$state" != enabled ]; then FAIL=1; echo "FAIL: \$name"; else echo "PASS: \$name"; fi
}

for c in ${CASES}; do
    case \$c in
        light|balanced) run_case \$c --mode balanced ;;
        esports_strict) run_case \$c --mode esports --ccd-isolate-mode 1 ;;
        esports_dynamic) run_case \$c --mode esports --ccd-isolate-mode 2 ;;
    esac
done

echo "DMESG_SCX_BEGIN"
dmesg | grep -iE "sched_ext|nfua_sched|deprecated|stall|reenqueue" | head -n 40
echo "DMESG_SCX_END"
if dmesg | grep -qiE "runnable task stall|reenqueued .* times|scx_error|BUG:|Oops:"; then FAIL=1; echo "FAIL: kernel reported an error"; fi
if [ "\$FAIL" = 0 ]; then echo "=== NFUA_SCHED_QEMU_PASS ==="; else echo "=== NFUA_SCHED_QEMU_FAIL ==="; fi
poweroff -f
EOF
chmod 755 "$ROOT/init"
( cd "$ROOT" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -1 > "$TMP/initrd.gz" )

KVM=(-cpu max)
[[ -r /dev/kvm && -w /dev/kvm ]] && KVM=(-enable-kvm -cpu host)
LOG="$TMP/serial.log"
timeout -k 5 $(( RUN_SECS * 3 + 90 )) qemu-system-x86_64 "${KVM[@]}" -nographic -monitor none -nic none \
    -m 1536 -smp 8 -no-reboot -kernel "$BZIMAGE" -initrd "$TMP/initrd.gz" \
    -append "console=ttyS0 panic=-1 loglevel=4 quiet" < /dev/null > "$LOG" 2>&1 || true
sed -n '/=== NFUA_SCHED_QEMU_START ===/,/=== NFUA_SCHED_QEMU_\(PASS\|FAIL\) ===/p' "$LOG" | tr -d '\r'
grep -q "=== NFUA_SCHED_QEMU_PASS ===" "$LOG"

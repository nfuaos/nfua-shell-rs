#!/usr/bin/env bash
# App Guard against a real kernel, in a throwaway QEMU VM. Nothing on the host is changed:
# the kernel comes out of its .deb, the VM boots a tiny initramfs and powers off.
#
#   scripts/appguard-qemu-verify.sh KERNEL.deb [KERNEL2.deb ...]
#
# Each kernel: the verifier must accept every App Guard program and the hooks must deny exactly
# what the rules say (see examples/appguard_vmtest.rs). Exit 0 only if every kernel passes.
# APPEND_EXTRA="lockdown=integrity" repeats the run as Secure Boot would lock the kernel down.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WS="$(cd "$HERE/../.." && pwd)"
[[ $# -ge 1 ]] || { echo "usage: $0 KERNEL.deb [...]" >&2; exit 2; }
for t in qemu-system-x86_64 busybox cpio dpkg-deb; do
    command -v "$t" >/dev/null || { echo "missing $t" >&2; exit 2; }
done

(cd "$WS" && cargo build -j 4 -q -p nfua-helperd-rs --example appguard_vmtest)
BIN="$WS/target/debug/examples/appguard_vmtest"

WORK="$(mktemp -d /tmp/nfua-appguard-qemu.XXXXXX)"
trap 'rm -rf "$WORK"' EXIT

# --- initramfs ---------------------------------------------------------------------------
ROOT="$WORK/root"
mkdir -p "$ROOT"/{bin,proc,sys,dev,run,tmp,lib64,usr/lib/x86_64-linux-gnu}
cp /usr/bin/busybox "$ROOT/bin/busybox"
for f in vmtest blocked web launcher; do strip -o "$ROOT/bin/$f" "$BIN"; done
# `#!` scripts: one run by the blocked program, one by an allowed one.
printf '#!/bin/blocked\n' > "$ROOT/bin/x.sh"
printf '#!/bin/web\n' > "$ROOT/bin/y.sh"
chmod +x "$ROOT/bin/x.sh" "$ROOT/bin/y.sh"
copy_libs() {
    ldd "$1" | awk '/=>/ {print $3} /ld-linux/ {print $1}' | while read -r lib; do
        [[ -f "$lib" ]] || continue
        case "$lib" in
            /lib64/*) cp -L "$lib" "$ROOT/lib64/" ;;
            *) cp -L "$lib" "$ROOT/usr/lib/x86_64-linux-gnu/" ;;
        esac
    done
}
copy_libs "$BIN"
LIBBPF="$(ldconfig -p | awk '/libbpf.so.1 / && !f {print $NF; f=1}')"
cp -L "$LIBBPF" "$ROOT/usr/lib/x86_64-linux-gnu/libbpf.so.1"
copy_libs "$LIBBPF"
ln -s usr/lib "$ROOT/lib"
cat > "$ROOT/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
mount -t tmpfs run /run
mount -t cgroup2 none /sys/fs/cgroup
mount -t bpf bpf /sys/fs/bpf
mount -t securityfs none /sys/kernel/security
ip link set lo up
echo "0 2147483647" > /proc/sys/net/ipv4/ping_group_range
for m in inet_diag tcp_diag udp_diag; do [ -f /mod/$m.ko ] && insmod /mod/$m.ko; done
echo "VMTEST START"
/bin/vmtest run
echo "VMTEST EXIT $?"
poweroff -f
INIT
chmod +x "$ROOT/init"

rc=0
for deb in "$@"; do
    rel="$(basename "$deb" | sed -E 's/^linux-image-(unsigned-)?([^_]+)_.*/\2/')"
    rm -rf "$WORK/k" "$ROOT/mod" && mkdir -p "$WORK/k" "$ROOT/mod"
    dpkg-deb -x "$deb" "$WORK/k"
    # Distribution kernels keep their modules in a second package next to the image.
    for mods in "$(dirname "$deb")"/linux-modules-"$rel"_*.deb; do
        [[ -f "$mods" ]] && dpkg-deb -x "$mods" "$WORK/k"
    done
    # sock_diag for TCP/UDP: loaded in the VM when the kernel has them as modules.
    for m in inet_diag tcp_diag udp_diag; do
        ko="$(find "$WORK/k" -name "$m.ko*" -print -quit)"
        case "$ko" in
            *.zst) zstd -q -d -o "$ROOT/mod/$m.ko" "$ko" ;;
            *.xz) xz -dc "$ko" > "$ROOT/mod/$m.ko" ;;
            *.ko) cp "$ko" "$ROOT/mod/$m.ko" ;;
        esac
    done
    (cd "$ROOT" && find . | cpio -o -H newc --quiet > "$WORK/init.cpio")
    KIMG="$(find "$WORK/k/boot" -name 'vmlinuz-*' -print -quit)"
    LOG="$WORK/console-$rel.log"
    KVM=(); [[ -w /dev/kvm ]] && KVM=(-enable-kvm -cpu host)
    timeout 180 qemu-system-x86_64 "${KVM[@]}" -m 2048 -smp 2 -nographic -no-reboot \
        -kernel "$KIMG" -initrd "$WORK/init.cpio" \
        -append "console=ttyS0 panic=-1 quiet loglevel=3 ${APPEND_EXTRA:-}" >"$LOG" 2>&1 || true
    echo "===== $rel"
    grep -E "^(INFO|PASS|FAIL|VMTEST)" "$LOG" | tr -d '\r' || true
    if ! grep -q "VMTEST PASS" "$LOG"; then
        rc=1
        echo "--- console tail ($rel)"
        grep -iE "initramfs|/init|error -|Failed" "$LOG" | head -20 | tr -d "\r"; tail -40 "$LOG" | tr -d "\r"
    fi
done
exit $rc

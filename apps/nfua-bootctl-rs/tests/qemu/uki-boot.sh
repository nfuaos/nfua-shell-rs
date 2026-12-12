#!/bin/sh
# Boot a unified kernel image built by `nfua-bootctl uki build` on real UEFI firmware (OVMF in a
# headless QEMU) and check, pixel for pixel, the boot emblem on the kernel's framebuffer.
#
#   uki-boot.sh STUB VMLINUZ [WORKDIR]
#
# STUB    systemd's linuxx64.efi.stub (systemd-boot-efi), VMLINUZ an EFI-stub kernel with
#         simpledrm + fbdev emulation built in. Needs qemu-system-x86_64, OVMF, a static busybox,
#         cpio, python3, and the nfua-bootctl / nfua-splash binaries (NFUA_BOOTCTL / NFUA_SPLASH,
#         default: target/debug). Never touches a real display or disk: QEMU runs with
#         -display none on a throw-away FAT directory and is stopped by PID.
#
# Two boots:
#   stub-only  init paints nothing: whatever the EFI stub drew must still be on screen
#   painter    init runs nfua-splash on /dev/fb0
# Both screendumps must equal `nfua-bootctl splash render` for the framebuffer size.
#
# Coverage: the UKI as the firmware's BOOTX64.EFI (PE layout, EFI stub, .splash) and the
# nfua-splash painter on simpledrm. Not covered here: the GRUB router, the Secure Boot route,
# systemd-boot's boot-counter renames and the one-shot fallback (fake-root tests cover the files
# they read; they need their own firmware runs).
set -eu

STUB=$1
KERNEL=$2
W=${3:-$(mktemp -d /tmp/nfua-uki-qemu.XXXXXX)}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../../../.." && pwd)
BOOTCTL=${NFUA_BOOTCTL:-$REPO/target/debug/nfua-bootctl}
SPLASH=${NFUA_SPLASH:-$REPO/target/debug/nfua-splash}
OVMF_CODE=${OVMF_CODE:-/usr/share/OVMF/OVMF_CODE_4M.fd}
OVMF_VARS=${OVMF_VARS:-/usr/share/OVMF/OVMF_VARS_4M.fd}
BUSYBOX=${BUSYBOX:-/usr/bin/busybox}
QEMU_PID=""

cleanup() {
	if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
		kill "$QEMU_PID" 2>/dev/null || true
		sleep 0.5
		kill -9 "$QEMU_PID" 2>/dev/null || true
	fi
}
trap cleanup EXIT INT TERM

mkinitrd() { # $1 = paint|nopaint
	R="$W/initrd-$1"
	rm -rf "$R"
	mkdir -p "$R/bin" "$R/dev" "$R/proc" "$R/sys"
	cp "$BUSYBOX" "$R/bin/busybox"
	cp "$SPLASH" "$R/bin/nfua-splash"
	# shared libraries of the painter (the real start-up image gets them from copy_exec)
	ldd "$SPLASH" | awk '/=>/ {print $3} /^\t\/lib/ {print $1}' | while read -r lib; do
		[ -e "$lib" ] || continue
		mkdir -p "$R$(dirname "$lib")"
		cp -L "$lib" "$R$lib"
	done
	if [ "$1" = paint ]; then paint='/bin/nfua-splash --once /dev/fb0; echo "NFUA-SPLASH-EXIT: $?"'; else paint='echo "NFUA-SPLASH-EXIT: skipped"'; fi
	cat > "$R/init" <<EOF
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev 2>/dev/null
echo "NFUA-CMDLINE: \$(cat /proc/cmdline)"
i=0; while [ ! -e /dev/fb0 ] && [ \$i -lt 50 ]; do sleep 0.1; i=\$((i+1)); done
echo "NFUA-FB: \$(cat /sys/class/graphics/fb0/name) \$(cat /sys/class/graphics/fb0/virtual_size) bpp=\$(cat /sys/class/graphics/fb0/bits_per_pixel) stride=\$(cat /sys/class/graphics/fb0/stride)"
$paint
echo NFUA-READY
sleep 600
EOF
	chmod 755 "$R/init"
	(cd "$R" && find . | cpio -o -H newc --quiet | gzip -9) > "$W/initrd-$1.cpio.gz"
}

boot() { # $1 = paint|nopaint ; $2 = WxH of the splash bitmap
	mkdir -p "$W/esp-$1/EFI/BOOT"
	"$BOOTCTL" splash render --mode "$2" --format bmp -o "$W/splash.bmp" >/dev/null
	printf 'NAME="NFUA OS"\nID=nfua\nPRETTY_NAME="NFUA OS (UKI boot test)"\n' > "$W/osrel"
	"$BOOTCTL" uki build --stub "$STUB" --linux "$KERNEL" --initrd "$W/initrd-$1.cpio.gz" \
		--cmdline "console=ttyS0 quiet loglevel=3 vt.global_cursor_default=0 nfua.test=$1" \
		--osrel "$W/osrel" --uname uki-test --splash "$W/splash.bmp" -o "$W/esp-$1/EFI/BOOT/BOOTX64.EFI" >/dev/null
	cp "$OVMF_VARS" "$W/vars-$1.fd"
	rm -f "$W/serial-$1.log" "$W/qmp-$1.sock"
	qemu-system-x86_64 -machine q35,accel=kvm -cpu host -m 1024 -smp 2 \
		-drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
		-drive if=pflash,format=raw,file="$W/vars-$1.fd" \
		-drive file=fat:rw:"$W/esp-$1",format=raw,if=virtio \
		-vga std -display none -no-reboot -nodefaults -device VGA \
		-serial file:"$W/serial-$1.log" -qmp unix:"$W/qmp-$1.sock",server=on,wait=off &
	QEMU_PID=$!
	n=0
	until grep -q NFUA-READY "$W/serial-$1.log" 2>/dev/null; do
		n=$((n + 1))
		if [ $n -gt 300 ] || ! kill -0 "$QEMU_PID" 2>/dev/null; then
			echo "boot $1: no NFUA-READY on serial" >&2
			cat "$W/serial-$1.log" >&2 || true
			return 1
		fi
		sleep 0.2
	done
	sleep 1
	python3 -I - "$W/qmp-$1.sock" "$W/screen-$1.ppm" <<'PY'
import json, socket, sys
s = socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); f = s.makefile("rw")
def cmd(c, **a):
    f.write(json.dumps({"execute": c, "arguments": a} if a else {"execute": c}) + "\n"); f.flush()
    while True:
        r = json.loads(f.readline())
        if "return" in r or "error" in r:
            return r
f.readline(); cmd("qmp_capabilities")
r = cmd("screendump", filename=sys.argv[2])
assert "return" in r, r
PY
	kill "$QEMU_PID"; wait "$QEMU_PID" 2>/dev/null || true; QEMU_PID=""
	grep -a NFUA- "$W/serial-$1.log"
}

check() { # $1 = paint|nopaint
	fb=$(grep -a NFUA-FB "$W/serial-$1.log" | head -n1)
	mode=$(echo "$fb" | awk '{print $3}' | tr , x)
	"$BOOTCTL" splash render --mode "$mode" --format xrgb8888 -o "$W/expect-$1.raw" >/dev/null
	python3 -I - "$W/screen-$1.ppm" "$W/expect-$1.raw" "$1" <<'PY'
import sys
ppm, raw, name = sys.argv[1], sys.argv[2], sys.argv[3]
d = open(ppm, "rb").read()
parts = d.split(b"\n", 3)
assert parts[0] == b"P6", parts[0]
w, h = map(int, parts[1].split()); body = parts[3]
exp = open(raw, "rb").read()
assert len(exp) == w * h * 4, (len(exp), w, h)
bad = 0; colours = set(); first = None
for i in range(w * h):
    r, g, b = body[3*i], body[3*i+1], body[3*i+2]
    er, eg, eb = exp[4*i+2], exp[4*i+1], exp[4*i]
    colours.add((r, g, b))
    if (r, g, b) != (er, eg, eb):
        bad += 1
        if first is None: first = (i % w, i // w, (r, g, b), (er, eg, eb))
print(f"{name}: screen {w}x{h}, {len(colours)} colours, {bad} pixels differ" + (f", first at {first}" if first else ""))
sys.exit(1 if bad else 0)
PY
}

for m in nopaint paint; do
	mkinitrd "$m"
done
# first boot learns the framebuffer size for the splash bitmap
boot paint 1280x800 >/dev/null || true
mode=$(grep -a NFUA-FB "$W/serial-paint.log" | head -n1 | awk '{print $3}' | tr , x)
[ -n "$mode" ] || { echo "no framebuffer reported" >&2; exit 1; }
echo "firmware framebuffer: $mode"
rc=0
for m in paint nopaint; do
	boot "$m" "$mode"
	check "$m" || rc=1
done
exit $rc

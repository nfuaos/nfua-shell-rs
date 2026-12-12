#!/bin/bash
# End-to-end capture check: vkcube with the NFUA layer on lavapipe, hidden Xvfb, isolated
# HOME and a private daemon socket. Usage: e2e_lavapipe.sh <repo root> <display number >= 100>
set -u
# Private D-Bus session and runtime dir for everything below (never the user's session bus).
if [ -z "${NFUA_E2E_INNER:-}" ]; then
  RD=$(mktemp -d /tmp/nfua-e2e-run.XXXX); chmod 700 "$RD"
  NFUA_E2E_INNER=1 XDG_RUNTIME_DIR=$RD dbus-run-session -- "$0" "$@"; rc=$?
  rm -rf "$RD"; exit $rc
fi
R=$1; D=$2
[ "$D" -ge 100 ] || { echo "display must be >= 100"; exit 2; }
T=$(mktemp -d /tmp/nfua-e2e.XXXX)
mkdir -p $T/layer $T/home/.config $T/home/.cache
sed "s|\"library_path\": \"[^\"]*\"|\"library_path\": \"$R/target/debug/libnfua_hud.so\"|" $R/apps/nfua-hud-rs/data/NFUA_hud.x86_64.json > $T/layer/NFUA_hud.json
prlimit --core=1:1 Xvfb :$D -screen 0 1280x720x24 -nolisten tcp >/dev/null 2>&1 & XP=$!
sleep 1
export DISPLAY=:$D HOME=$T/home XDG_CONFIG_HOME=$T/home/.config XDG_CACHE_HOME=$T/home/.cache XDG_RUNTIME_DIR=$T
export NFUA_CAPTURE_NO_INPUT=1 NFUA_CAPTURE_INSTANCE=e2e$$ VK_DRIVER_FILES=/usr/share/vulkan/icd.d/lvp_icd.json VK_IMPLICIT_LAYER_PATH=$T/layer
prlimit --core=1:1 $R/target/debug/nfua-capture-d > $T/daemon.log 2>&1 & DP=$!
sleep 0.5
cd $T; NFUA_HUD=1 NFUA_HUD_DEBUG=1 timeout 60 prlimit --core=1:1 vkcube > $T/game.log 2>&1 & VP=$!; cd - >/dev/null
sleep 4
C=$R/target/debug/nfua-capture-ctl
echo "== status";   $C status
echo "== shot";     $C shot; sleep 2
echo "== replay";   $C replay on; sleep 2
echo "== menu";     $C menu open; sleep 1.5
xwd -root -display :$D -silent -out $T/menu.xwd
$C menu next; $C menu next; sleep 1
xwd -root -display :$D -silent -out $T/menu2.xwd
$C menu close; sleep 1
echo "== status";   $C status
echo "== shots";    ls -l $T/home/Desktop/Screenshots/ 2>&1
cp $T/home/Desktop/Screenshots/Snip_*.png ${OUT:-/tmp}/nfua-e2e-shot.png 2>/dev/null
ffmpeg -v error -y -i $T/menu.xwd ${OUT:-/tmp}/nfua-e2e-menu.png; ffmpeg -v error -y -i $T/menu2.xwd ${OUT:-/tmp}/nfua-e2e-menu2.png
kill $VP $DP 2>/dev/null; wait $VP $DP 2>/dev/null
echo "== daemon log"; cat $T/daemon.log | head -20
echo "== game log"; grep -i "nfua\|error" $T/game.log | sort | uniq -c | head
kill $XP; wait $XP 2>/dev/null
rm -rf $T

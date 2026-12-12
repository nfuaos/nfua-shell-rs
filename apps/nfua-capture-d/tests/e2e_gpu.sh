#!/bin/bash
# End-to-end capture check on a real GPU through hidden Xvfb (never the user's display):
# vkcube with the NFUA layer, nfua-capture-d on a private socket, Instant Replay -> save,
# Direct Record, lossless screenshot; every file is checked with ffprobe/ffmpeg if installed.
# Usage: [W=1281 H=721] e2e_gpu.sh <repo root> <display >= 100> <hevc|h264> [icd json]
set -u
# Private D-Bus session and runtime dir for everything below (never the user's session bus).
if [ -z "${NFUA_E2E_INNER:-}" ]; then
  RD=$(mktemp -d /tmp/nfua-e2e-run.XXXX); chmod 700 "$RD"
  NFUA_E2E_INNER=1 XDG_RUNTIME_DIR=$RD dbus-run-session -- "$0" "$@"; rc=$?
  rm -rf "$RD"; exit $rc
fi
R=$1; D=$2
[ "$D" -ge 100 ] || { echo "display must be >= 100"; exit 2; }
ICD=${4:-/usr/share/vulkan/icd.d/nvidia_icd.json}
T=$(mktemp -d /tmp/nfua-e2env.XXXX)
mkdir -p $T/layer $T/home/.config/nfua/capture $T/home/.cache
printf 'codec=%s\nfps=60\nreplay_secs=30\n' "$3" > $T/home/.config/nfua/capture/config.conf
sed "s|\"library_path\": \"[^\"]*\"|\"library_path\": \"$R/target/debug/libnfua_hud.so\"|" $R/apps/nfua-hud-rs/data/NFUA_hud.x86_64.json > $T/layer/NFUA_hud.json
prlimit --core=1:1 Xvfb :$D -screen 0 1920x1080x24 -nolisten tcp >/dev/null 2>&1 & XP=$!
sleep 1
export DISPLAY=:$D HOME=$T/home XDG_CONFIG_HOME=$T/home/.config XDG_CACHE_HOME=$T/home/.cache XDG_RUNTIME_DIR=$T
export NFUA_CAPTURE_NO_INPUT=1 NFUA_CAPTURE_INSTANCE=e2env$$ VK_DRIVER_FILES=$ICD VK_IMPLICIT_LAYER_PATH=$T/layer
# Audio: set PIPEWIRE_RUNTIME_DIR (e.g. /run/user/$UID) to let the test daemon read the session's
# default output monitor and microphone; without it the clips are video-only.
prlimit --core=1:1 nice -n 10 $R/target/debug/nfua-capture-d > $T/daemon.log 2>&1 & DP=$!
sleep 0.5
cd $T; NFUA_HUD=1 NFUA_HUD_DEBUG=1 timeout 90 prlimit --core=1:1 vkcube --width ${W:-1280} --height ${H:-720} > $T/game.log 2>&1 & VP=$!; cd - >/dev/null
sleep 4
C=$R/target/debug/nfua-capture-ctl
$C replay on; sleep 6
$C save 5; sleep 2
$C record on; sleep 4; $C record off; sleep 2
$C shot; sleep 2
$C status
kill $VP $DP 2>/dev/null; wait $VP $DP 2>/dev/null
echo "== files"; find $T/home -name "*.mp4" -o -name "*.mkv" -o -name "*.png" | sort
find $T/home \( -name "*.mp4" -o -name "*.mkv" \) -print0 | while IFS= read -r -d '' f; do
  echo "== $(basename "$f")"; ffprobe -v error -count_frames -show_entries stream=codec_name,profile,width,height,nb_read_frames,color_space:format=duration -of compact=p=0 "$f"
  ffmpeg -v error -i "$f" -f null - && echo "decode-clean"
done
find $T/home -name "*Replay*.mp4" -exec cp {} ${OUT:-/tmp}/nfua-e2e-replay.mp4 \;
echo "== game log"; grep -i "nfua" $T/game.log | sort | uniq -c
echo "== daemon log"; head -5 $T/daemon.log
kill $XP; wait $XP 2>/dev/null; rm -rf $T

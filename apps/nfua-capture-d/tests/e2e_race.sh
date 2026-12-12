#!/bin/bash
# The first hotkey press in a running game, end to end on a real GPU through hidden Xvfb (never
# the user's display), private HOME, runtime dir, session bus and daemon socket:
# - `status` with no daemon fails and starts nothing;
# - `record-toggle` with no daemon starts it, the daemon meets the running game, and the
#   recording starts on the ring the game builds after the press (no "no ring");
# - a screenshot and Instant Replay asked for after the ring was retired wait for the new one.
# OLD_D=<daemon binary> first runs the same press against that daemon (started by hand) for
# comparison. Usage: [OLD_D=...] e2e_race.sh <repo root> <display >= 100> [icd json]
set -u
if [ -z "${NFUA_E2E_INNER:-}" ]; then
  RD=$(mktemp -d /tmp/nfua-e2e-run.XXXX); chmod 700 "$RD"
  NFUA_E2E_INNER=1 XDG_RUNTIME_DIR=$RD dbus-run-session -- "$0" "$@"; rc=$?
  rm -rf "$RD"; exit $rc
fi
R=$1; D=$2
[ "$D" -ge 100 ] || { echo "display must be >= 100"; exit 2; }
ICD=${3:-/usr/share/vulkan/icd.d/nvidia_icd.json}
T=$(mktemp -d /tmp/nfua-e2erace.XXXX)
mkdir -p $T/layer $T/home/.config/nfua/capture $T/home/.cache
printf 'fps=60\nreplay_secs=30\naudio=0\n' > $T/home/.config/nfua/capture/config.conf
sed "s|\"library_path\": \"[^\"]*\"|\"library_path\": \"$R/target/debug/libnfua_hud.so\"|" $R/apps/nfua-hud-rs/data/NFUA_hud.x86_64.json > $T/layer/NFUA_hud.json
prlimit --core=1:1 Xvfb :$D -screen 0 1920x1080x24 -nolisten tcp >/dev/null 2>&1 & XP=$!
sleep 1
export DISPLAY=:$D HOME=$T/home XDG_CONFIG_HOME=$T/home/.config XDG_CACHE_HOME=$T/home/.cache XDG_RUNTIME_DIR=$T
export NFUA_CAPTURE_NO_INPUT=1 NFUA_CAPTURE_INSTANCE=e2erace$$ VK_DRIVER_FILES=$ICD VK_IMPLICIT_LAYER_PATH=$T/layer
C=$R/target/debug/nfua-capture-ctl
NEW_D=$R/target/debug/nfua-capture-d
# Daemons of this test only: our binary and our instance tag.
pids_of() {
  for p in /proc/[0-9]*; do
    [ "$(readlink $p/exe 2>/dev/null)" = "$1" ] || continue
    tr '\0' '\n' < $p/environ 2>/dev/null | grep -qx "NFUA_CAPTURE_INSTANCE=$NFUA_CAPTURE_INSTANCE" && echo ${p#/proc/}
  done
}
# Files written since the last `touch $T/mark`, each checked.
probe() {
  local n=0
  while IFS= read -r f; do
    n=$((n + 1))
    case "$f" in
      *.png) echo "    $(basename "$f"): $(file -b "$f" | cut -c1-60)";;
      *) echo "    $(basename "$f"): $(ffprobe -v error -count_frames -show_entries stream=codec_name,width,height,nb_read_frames -of compact=p=0 "$f" | head -1)";;
    esac
  done < <(find $T/home \( -name "*.mkv" -o -name "*.mp4" -o -name "*.png" \) -newer $T/mark 2>/dev/null | sort)
  echo "  files: $n"
}
# One Record press in the running game (the ring retired beforehand), then stop.
record_round() {
  sleep 1; touch $T/mark
  $C "$1"; sleep 3; echo "  status: $($C status | grep -o '"recording":[a-z]*')"; $C record off; sleep 2
  probe
}

cd $T; NFUA_HUD=1 timeout 120 prlimit --core=1:1 vkcube --width 1280 --height 720 > $T/game.log 2>&1 & VP=$!; cd - >/dev/null
sleep 4

if [ -n "${OLD_D:-}" ]; then
  echo "== before: the same press against $OLD_D"
  touch $T/mark
  prlimit --core=1:1 $OLD_D > $T/old.log 2>&1 & OP=$!
  sleep 1.5
  echo " first press"; record_round "record"
  echo " second press"; record_round "record"
  kill $OP; wait $OP 2>/dev/null; sleep 0.5
fi

echo "== status with no daemon (must not start one)"
$C status; echo "  rc=$? daemons=$(pids_of $NEW_D | wc -l)"

echo "== record-toggle with no daemon"
touch $T/mark
t0=$(date +%s%N); $C record-toggle; rc=$?; t1=$(date +%s%N)
echo "  rc=$rc in $(( (t1 - t0) / 1000000 )) ms, daemons=$(pids_of $NEW_D | wc -l)"
sleep 0.5; echo "  status: $($C status)"
sleep 3; $C record-toggle; sleep 2
probe
echo "== second press, after the ring was retired"; record_round "record-toggle"

echo "== screenshot after the ring was retired"
sleep 1; touch $T/mark; $C screenshot; sleep 2
probe

echo "== replay-toggle after the ring was retired, then save"
sleep 1; touch $T/mark; $C replay-toggle; sleep 5; $C save 5; sleep 2; $C replay off
probe

echo "== stop commands never start anything"
for p in $(pids_of $NEW_D); do kill $p; done; sleep 1
$C reload; echo "  reload rc=$?"; $C record off; echo "  record off rc=$? daemons=$(pids_of $NEW_D | wc -l)"

kill $VP 2>/dev/null; wait $VP 2>/dev/null
for p in $(pids_of $NEW_D); do kill $p; done
echo "== game log"; grep -ci "error" $T/game.log
kill $XP; wait $XP 2>/dev/null; rm -rf $T

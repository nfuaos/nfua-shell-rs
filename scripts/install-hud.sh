#!/usr/bin/env bash
# Install the NFUA HUD Vulkan layer (+ optional settings/ctl binaries) from target/release.
#
# - The .so destination is read from the repo manifest's "library_path", never typed by hand.
# - Every artifact must carry the exact marker NFUA_HUD_BUILD=<version>-<git short sha of HEAD>,
#   so a stale or foreign build is refused.
# - Atomic: each file is staged as a hidden temp file in the destination directory (same
#   filesystem), its build marker and bytes are verified ON THE STAGED COPY, it is fsync'ed, then
#   rename(2)d over the old one. A game launching mid-install sees either the old complete file
#   or the new complete file, never a partial ELF. The old inode stays valid for running games
#   (never `cp` over a mapped .so: that truncates it in place and running games get SIGBUS).
# - The layer manifest is switched last.
#
# Usage:
#   sudo scripts/install-hud.sh                 # layer + manifest + /usr/local/bin bins
#   sudo scripts/install-hud.sh --no-bins       # layer + manifest only
#   scripts/install-hud.sh --root /tmp/fakeroot # stage into a fake root (no sudo needed)
#   scripts/install-hud.sh --dry-run            # print what would happen
# Options: --allow-dirty (accept uncommitted changes in the HUD sources)

set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
MANIFEST_SRC="$REPO/apps/nfua-hud-rs/data/NFUA_hud.x86_64.json"
TARGET="${CARGO_TARGET_DIR:-$REPO/target}/release"
SO_SRC="$TARGET/libnfua_hud.so"
MANIFEST_DIR="/usr/share/vulkan/implicit_layer.d"
BIN_DIR="/usr/local/bin"

ROOT=""
DRY=0
BINS=1
ALLOW_DIRTY=0
while [ $# -gt 0 ]; do
    case "$1" in
        --root) ROOT="${2:?--root needs a directory}"; shift ;;
        --dry-run) DRY=1 ;;
        --no-bins) BINS=0 ;;
        --allow-dirty) ALLOW_DIRTY=1 ;;
        -h|--help) sed -n '2,24p' "$0"; exit 0 ;;
        *) echo "install-hud: unknown option $1" >&2; exit 2 ;;
    esac
    shift
done

die() { echo "install-hud: $*" >&2; exit 1; }
git_r() { git -c safe.directory="$REPO" -C "$REPO" "$@"; }

[ -f "$MANIFEST_SRC" ] || die "missing manifest $MANIFEST_SRC"
[ -f "$SO_SRC" ] || die "missing $SO_SRC (build: cargo build --release -p nfua-hud-rs -p nfua-hud-settings-rs)"

# Exact library path from the manifest (single source of truth).
LIB_PATH="$(sed -n 's/^[[:space:]]*"library_path"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$MANIFEST_SRC" | head -n1)"
case "$LIB_PATH" in
    /*.so) ;;
    *) die "manifest library_path is not an absolute .so path: '$LIB_PATH'" ;;
esac

# Expected build id: <workspace version>-<git short sha>. Versions may carry a prerelease suffix
# with '-' or '+' (0.2.0-beta.1), so the id is matched as a whole, never split on '-'.
VERSION="$(awk '/^\[workspace.package\]/{f=1;next} /^\[/{f=0} f && /^version[[:space:]]*=/{gsub(/.*=[[:space:]]*"|".*/,"");print;exit}' "$REPO/Cargo.toml")"
SHA="$(git_r rev-parse --short=7 HEAD 2>/dev/null || true)"
[ -n "$VERSION" ] && [ -n "$SHA" ] || die "cannot determine version/git sha (VERSION='$VERSION' SHA='$SHA')"
EXPECTED="$VERSION-$SHA"

# Everything the HUD artifacts are built from, shared code and the lockfile included.
DIRTY_PATHS=(apps/nfua-hud-rs apps/nfua-hud-settings-rs apps/nfua-session-rs crates/nfua-common-rs Cargo.toml Cargo.lock)
if [ "$ALLOW_DIRTY" = 0 ] && [ -n "$(git_r status --porcelain -- "${DIRTY_PATHS[@]}" 2>/dev/null)" ]; then
    die "uncommitted changes in ${DIRTY_PATHS[*]}: commit first (build id must name the code), or pass --allow-dirty"
fi

# Exact marker "NFUA_HUD_BUILD=<id>" followed by its NUL terminator.
marker_of() { grep -a -o 'NFUA_HUD_BUILD=[0-9A-Za-z.+_-]*' "$1" | head -n1 | cut -d= -f2- || true; }
check_build() { # file label
    local got
    got="$(marker_of "$1")"
    [ "$got" = "$EXPECTED" ] || die "$2 build is '${got:-none}', expected '$EXPECTED' — rebuild after committing"
}
check_build "$SO_SRC" "libnfua_hud.so"

BINS_LIST=()
if [ "$BINS" = 1 ]; then
    for b in nfua-hud-settings nfua-hud-ctl; do
        [ -f "$TARGET/$b" ] || die "missing $TARGET/$b"
        check_build "$TARGET/$b" "$b"
        BINS_LIST+=("$b")
    done
fi

if [ -z "$ROOT" ] && [ "$DRY" = 0 ] && [ "$(id -u)" != 0 ]; then
    die "writing to / needs root: sudo $0 $*"
fi

STAGED=()
cleanup() { for f in "${STAGED[@]}"; do [ -e "$f" ] && rm -f -- "$f"; done; }
trap cleanup EXIT

# stage SRC DEST MODE LABEL CHECK_MARKER -> sets STAGE_OUT to the staged path (same dir as
# DEST). Runs in the main shell (never inside $(...)) so the cleanup trap sees every temp file.
STAGE_OUT=""
stage() {
    local src="$1" dest="$2" mode="$3" label="$4" check="$5" dir tmp
    dir="$(dirname "$dest")"
    install -d -m 0755 "$dir"
    tmp="$(mktemp "$dir/.$(basename "$dest").new.XXXXXX")"
    STAGED+=("$tmp")
    install -m "$mode" "$src" "$tmp"
    cmp -s "$src" "$tmp" || die "staged $label differs from $src"
    if [ "$check" = 1 ]; then check_build "$tmp" "staged $label"; fi
    sync -- "$tmp"
    STAGE_OUT="$tmp"
}

commit() { # staged dest
    mv -f -- "$1" "$2"
    sync -- "$(dirname "$2")"
}

DEST_SO="$ROOT$LIB_PATH"
DEST_MANIFEST="$ROOT$MANIFEST_DIR/$(basename "$MANIFEST_SRC")"
echo "install-hud: build $EXPECTED"
echo "  layer    $SO_SRC -> $DEST_SO"
echo "  manifest $MANIFEST_SRC -> $DEST_MANIFEST"
for b in "${BINS_LIST[@]}"; do echo "  bin      $TARGET/$b -> $ROOT$BIN_DIR/$b"; done
if [ "$DRY" = 1 ]; then
    echo "install-hud: dry run, nothing written"
    exit 0
fi

# Stage everything first (a failure here leaves the installed release untouched) ...
stage "$SO_SRC" "$DEST_SO" 0755 "libnfua_hud.so" 1; S_SO="$STAGE_OUT"
declare -A S_BIN=()
for b in "${BINS_LIST[@]}"; do
    stage "$TARGET/$b" "$ROOT$BIN_DIR/$b" 0755 "$b" 1; S_BIN[$b]="$STAGE_OUT"
done
stage "$MANIFEST_SRC" "$DEST_MANIFEST" 0644 "manifest" 0; S_MAN="$STAGE_OUT"

# ... then switch: library, binaries, manifest last.
commit "$S_SO" "$DEST_SO"
for b in "${BINS_LIST[@]}"; do commit "${S_BIN[$b]}" "$ROOT$BIN_DIR/$b"; done
commit "$S_MAN" "$DEST_MANIFEST"
STAGED=()

# Remove the hand-typed wrong-name orphan (hyphen) that no loader ever reads.
ORPHAN="$(dirname "$DEST_SO")/libnfua-hud.so"
if [ -e "$ORPHAN" ] && [ "$ORPHAN" != "$DEST_SO" ]; then
    echo "  remove orphan $ORPHAN"
    rm -f -- "$ORPHAN"
fi

check_build "$DEST_SO" "installed layer"
cmp -s "$SO_SRC" "$DEST_SO" || die "installed layer differs from $SO_SRC"
for b in "${BINS_LIST[@]}"; do cmp -s "$TARGET/$b" "$ROOT$BIN_DIR/$b" || die "installed $b differs"; done
echo "install-hud: OK — restart running games to load the new layer (hot-reload only re-reads config)."

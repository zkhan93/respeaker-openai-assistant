#!/usr/bin/env bash
# Build the Raneen .deb for this machine's architecture.
#
#   scripts/build-deb.sh [VERSION]        # from apps/raneen-linux
#   → build/raneen_<VERSION>-1_<arch>.deb
#
# VERSION defaults to Cargo.toml's. The release workflow passes the tag.
#
# Built with dpkg-deb from a staged tree rather than cargo-deb or a debian/
# source package, for the reason the Mac bundle is assembled by a Makefile:
# the layout is reviewable as text, and nothing about it is hidden in a tool's
# defaults.
#
# ## The core, one build per x86-64 level (AD-24)
#
# whisper.cpp fixes its instruction set at compile time. With GGML_NATIVE=OFF
# (`.cargo/config.toml`) this ggml version does NOT fall back to a safe
# baseline: it turns AVX, AVX2, FMA, F16C and BMI2 *on*, so a plain build is an
# x86-64-v3 binary that dies with SIGILL on any CPU without AVX2. Every level
# is therefore spelled out flag by flag below, each in its own target
# directory — whisper-rs-sys does not rebuild when a GGML_* variable changes,
# so sharing one would silently reuse the first level's objects for all three.
#
# And each build is *checked*: ggml's functions are disassembled and a binary
# carrying instructions above its level is refused. Without the check, a flag
# that stopped reaching CMake would ship the crash with nothing to say so.
#
# The shell picks a level at launch from /proc/cpuinfo (helper.rs, x86_level).
# arm64 needs one build: aarch64 mandates NEON.

set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=${1:-$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)}
ARCH=$(dpkg --print-architecture)
REPO=$(cd ../.. && pwd)
CORE_MANIFEST=$REPO/crates/raneen-core/Cargo.toml
OUT=$PWD/build
STAGE=$OUT/stage
APP_ID=com.nexuscraftlabs.Raneen
EXT_UUID=raneen-indicator@nexuscraftlabs.com
DEB=$OUT/raneen_${VERSION}-1_${ARCH}.deb
# Not anyone's personal address unless they choose to put it here.
MAINTAINER=${DEB_MAINTAINER:-"Raneen maintainers <maintainers@raneen.invalid>"}

say() { printf '\n==> %s\n' "$*"; }

# ---------------------------------------------------------------------------
# The core
# ---------------------------------------------------------------------------

LEVEL_FLAGS_v2="GGML_SSE42=ON GGML_AVX=OFF GGML_AVX2=OFF GGML_BMI2=OFF GGML_FMA=OFF GGML_F16C=OFF GGML_AVX512=OFF"
LEVEL_FLAGS_v3="GGML_SSE42=ON GGML_AVX=ON GGML_AVX2=ON GGML_BMI2=ON GGML_FMA=ON GGML_F16C=ON GGML_AVX512=OFF"
LEVEL_FLAGS_v4="GGML_SSE42=ON GGML_AVX=ON GGML_AVX2=ON GGML_BMI2=ON GGML_FMA=ON GGML_F16C=ON GGML_AVX512=ON"

build_core() { # build_core <name> [VAR=value ...]
    local name=$1; shift
    say "core: $name"
    # Unstripped, so the check below can find ggml's functions by name; the
    # binary is stripped once it has passed.
    env "$@" GGML_NATIVE=OFF \
        CARGO_TARGET_DIR="$OUT/target-core-$name" \
        CARGO_PROFILE_RELEASE_STRIP=false \
        cargo build --release --locked --manifest-path "$CORE_MANIFEST"
    cp "$OUT/target-core-$name/release/raneen-core" "$OUT/raneen-core-$name"
}

# Count instructions using ymm (AVX/AVX2) and zmm (AVX-512) registers inside
# ggml's own functions. Rust's std and tract contain AVX code too, but behind
# runtime CPU detection, which is safe — so only ggml is examined.
vector_widths() { # vector_widths <binary> → "<ymm> <zmm>"
    objdump -d --no-show-raw-insn "$1" |
        awk '/^[0-9a-f]+ <ggml_[^>]*>:$/ {p = 1; next} /^$/ {p = 0} p' |
        awk '/%ymm/ {y++} /%zmm/ {z++} END {printf "%d %d\n", y, z}'
}

check_level() { # check_level <binary> <v2|v3|v4>
    local ymm zmm
    read -r ymm zmm < <(vector_widths "$1")
    printf '    %s: %s ymm, %s zmm instructions in ggml\n' "$2" "$ymm" "$zmm"
    case $2 in
        v2) [ "$ymm" -eq 0 ] && [ "$zmm" -eq 0 ] ;;
        v3) [ "$ymm" -gt 0 ] && [ "$zmm" -eq 0 ] ;;
        v4) [ "$zmm" -gt 0 ] ;;
    esac || {
        echo "error: the $2 core does not match its level — refusing to package it." >&2
        echo "       A GGML_* flag is probably not reaching CMake (whisper-rs-sys build.rs)." >&2
        exit 1
    }
}

mkdir -p "$OUT"
CORES=()
case $ARCH in
    amd64)
        for level in v2 v3 v4; do
            flags_var=LEVEL_FLAGS_$level
            # shellcheck disable=SC2086
            build_core "x86-64-$level" ${!flags_var}
            check_level "$OUT/raneen-core-x86-64-$level" "$level"
            CORES+=("raneen-core-x86-64-$level")
        done
        ;;
    arm64)
        build_core arm64
        mv "$OUT/raneen-core-arm64" "$OUT/raneen-core"
        CORES+=("raneen-core")
        ;;
    *)
        echo "error: no packaging recipe for $ARCH" >&2
        exit 1
        ;;
esac
for core in "${CORES[@]}"; do strip --strip-all "$OUT/$core"; done

# ---------------------------------------------------------------------------
# The shell
# ---------------------------------------------------------------------------

say "shell"
# RANEEN_VERSION is read at compile time for the About dialog.
RANEEN_VERSION=$VERSION cargo build --release --locked
SHELL_BIN=$PWD/target/release/raneen

# ---------------------------------------------------------------------------
# Stage the tree
# ---------------------------------------------------------------------------

say "staging"
rm -rf "$STAGE"
install -Dm755 "$SHELL_BIN" "$STAGE/usr/bin/raneen"
for core in "${CORES[@]}"; do
    install -Dm755 "$OUT/$core" "$STAGE/usr/lib/raneen/$core"
done
install -Dm644 "data/$APP_ID.desktop" "$STAGE/usr/share/applications/$APP_ID.desktop"
install -Dm644 "data/$APP_ID.metainfo.xml" "$STAGE/usr/share/metainfo/$APP_ID.metainfo.xml"
# The release entry comes from the version being built, not from the file:
# one version line (the tag) for every platform, and nothing to remember to
# edit. AppStream wants the date as YYYY-MM-DD.
sed -i "s|<release version=\"[^\"]*\" date=\"[^\"]*\"/>|<release version=\"$VERSION\" date=\"$(date -u +%F)\"/>|" \
    "$STAGE/usr/share/metainfo/$APP_ID.metainfo.xml"
grep -q "<release version=\"$VERSION\"" "$STAGE/usr/share/metainfo/$APP_ID.metainfo.xml" || {
    echo "error: could not stamp version $VERSION into the metainfo" >&2
    exit 1
}
install -Dm644 "data/icons/$APP_ID.svg" "$STAGE/usr/share/icons/hicolor/scalable/apps/$APP_ID.svg"
install -Dm644 "data/icons/$APP_ID-symbolic.svg" \
    "$STAGE/usr/share/icons/hicolor/symbolic/apps/$APP_ID-symbolic.svg"
# System-wide, so every user has it; each enables it once (the app's
# Dictation pane offers the button). GNOME only discovers it at login.
for f in metadata.json extension.js stylesheet.css raneen-symbolic.svg; do
    install -Dm644 "gnome-extension/$EXT_UUID/$f" \
        "$STAGE/usr/share/gnome-shell/extensions/$EXT_UUID/$f"
done
install -Dm644 data/copyright "$STAGE/usr/share/doc/raneen/copyright"

# ---------------------------------------------------------------------------
# Control
# ---------------------------------------------------------------------------

# Library dependencies are computed, not hand-listed: dpkg-shlibdeps reads the
# binaries' NEEDED entries and maps them to packages and minimum versions —
# which is also what makes building on the *oldest* supported Ubuntu matter.
say "dependencies"
SHLIBS=$(
    tmp=$(mktemp -d)
    mkdir "$tmp/debian"
    printf 'Source: raneen\n\nPackage: raneen\nArchitecture: any\n' >"$tmp/debian/control"
    args=(-e "$STAGE/usr/bin/raneen")
    for core in "${CORES[@]}"; do args+=(-e "$STAGE/usr/lib/raneen/$core"); done
    (cd "$tmp" && dpkg-shlibdeps -O "${args[@]}" 2>/dev/null) | sed -n 's/^shlibs:Depends=//p'
    rm -rf "$tmp"
)
# Not libraries, so dpkg-shlibdeps cannot see them: the GStreamer elements the
# pipeline instantiates by name (audioconvert, audioresample from -base;
# autoaudiosink, pulsesrc from -good) and the portal the shortcut and typing
# go through.
DEPENDS="$SHLIBS, gstreamer1.0-plugins-base, gstreamer1.0-plugins-good, xdg-desktop-portal"
echo "    Depends: $DEPENDS"

mkdir -p "$STAGE/DEBIAN"
cat >"$STAGE/DEBIAN/control" <<EOF
Package: raneen
Version: ${VERSION}-1
Architecture: ${ARCH}
Maintainer: ${MAINTAINER}
Installed-Size: $(du -sk --exclude=DEBIAN "$STAGE" | cut -f1)
Depends: ${DEPENDS}
Recommends: gstreamer1.0-pipewire, xdg-desktop-portal-gnome | xdg-desktop-portal-backend
Suggests: gnome-shell
Section: utils
Priority: optional
Description: dictation: hold a key, speak, and your words are typed
 Raneen turns speech into text on this computer and types it into the window
 you are working in. Speech recognition runs locally with whisper.cpp; a model
 is downloaded on first run and nothing is sent anywhere.
 .
 The global shortcut and typing go through the desktop's portals, so GNOME
 asks once for each. A GNOME Shell extension is included for the floating
 indicator; enable it from Raneen's Dictation settings.
EOF

# ---------------------------------------------------------------------------
# Build
# ---------------------------------------------------------------------------

say "package"
dpkg-deb --root-owner-group -Zxz --build "$STAGE" "$DEB" >/dev/null
echo "    $DEB ($(du -h "$DEB" | cut -f1))"

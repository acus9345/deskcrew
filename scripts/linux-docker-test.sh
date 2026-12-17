#!/bin/bash
# Build deskcrew and run the X11 live suite (GTK3, GTK4, Qt6, ghost pen) in a throwaway Docker
# container: Ubuntu 24.04 with the same packages as the "Linux (X11 / Xvfb)" job of ci.yml, an Xvfb
# display with openbox and xcompmgr, and a D-Bus session with the accessibility bus.
#
#   bash scripts/linux-docker-test.sh [--uinput] [--wayland] [--fresh]
#
#   --uinput   pass /dev/uinput through, so the pen pressure check can run (it is skipped without it;
#              a bare Xvfb does not pick up new input devices either way, so it may skip regardless)
#   --wayland  also run the headless Wayland suite (weston) afterwards
#   --fresh    drop the cached cargo registry and target volumes first
#
# Every check prints "ok", "FAIL" or "SKIP" with its name; a summary follows. The exit code is 0 only
# when nothing failed. Nothing is installed on the host: the image, the two cache volumes and the
# container are all docker's, and the container is removed when it ends.
set -u
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/.." && pwd)"
uinput=""
wayland=0
fresh=0
for arg in "$@"; do
    case "$arg" in
        --uinput) uinput="--device /dev/uinput" ;;
        --wayland) wayland=1 ;;
        --fresh) fresh=1 ;;
        *) echo "unknown option $arg"; exit 2 ;;
    esac
done
command -v docker >/dev/null || { echo "docker is not installed"; exit 2; }
image="deskcrew-linux-test:24.04"
registry_volume="deskcrew-test-cargo"
target_volume="deskcrew-test-target"
if [ "$fresh" = 1 ]; then
    docker volume rm "$registry_volume" "$target_volume" >/dev/null 2>&1 || true
fi

context="$(mktemp -d)"
trap 'rm -rf "$context"' EXIT
cat > "$context/Dockerfile" <<'DOCKERFILE'
FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
# The packages of the X11 job in .github/workflows/ci.yml (and weston, qt6-wayland for --wayland),
# plus what building Rust needs.
RUN apt-get update && apt-get install -y --no-install-recommends \
        xvfb openbox xcompmgr at-spi2-core dbus-x11 \
        python3-gi python3-gi-cairo gir1.2-gtk-3.0 gir1.2-gtk-4.0 libatk-adaptor python3-pyqt6 \
        tesseract-ocr tesseract-ocr-eng \
        xclip xsel xdotool x11-apps \
        fonts-liberation fonts-dejavu-core \
        weston qt6-wayland \
        build-essential pkg-config curl ca-certificates git \
    && rm -rf /var/lib/apt/lists/*
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
ENV PATH=/root/.cargo/bin:$PATH
DOCKERFILE

cat > "$context/inside.sh" <<'INSIDE'
#!/bin/bash
set -u
wayland="${1:-0}"
export CARGO_TARGET_DIR=/work/target
cd /work/src
log=/work/suite.log
: > "$log"
echo "=== unit tests (cargo test --release --locked --bins)"
cargo test --release --locked --bins 2>&1 | tail -n 5
echo "=== build"
cargo build --release --locked --bins --examples 2>&1 | tail -n 3

run_x11() {
    Xvfb :99 -screen 0 1280x800x24 +extension COMPOSITE +extension RENDER >/tmp/xvfb.log 2>&1 &
    xvfb=$!
    for _ in $(seq 50); do [ -S /tmp/.X11-unix/X99 ] && break; sleep 0.1; done
    export DISPLAY=:99
    openbox >/tmp/openbox.log 2>&1 &
    wm=$!
    sleep 0.5
    xcompmgr >/tmp/xcompmgr.log 2>&1 &
    comp=$!
    sleep 0.5
    cargo test --release --locked --test linux_desktop linux_x11_desktop -- --ignored --nocapture 2>&1
    code=$?
    kill $comp $wm $xvfb 2>/dev/null
    return $code
}
echo "=== X11 live suite (Xvfb + openbox + xcompmgr)"
dbus-run-session -- bash -c "$(declare -f run_x11); run_x11" 2>&1 | tee -a "$log"
x11_code=${PIPESTATUS[0]}

wl_code=0
if [ "$wayland" = 1 ]; then
    run_wayland() {
        export XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
        export WAYLAND_DISPLAY=wayland-deskcrew
        weston --backend=headless --no-config --socket="$WAYLAND_DISPLAY" --width=1280 --height=800 --idle-time=0 >/tmp/weston.log 2>&1 &
        w=$!
        for _ in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ] && break; sleep 0.1; done
        cargo test --release --locked --test linux_desktop linux_wayland_headless -- --ignored --nocapture 2>&1
        code=$?
        kill $w 2>/dev/null
        return $code
    }
    echo "=== headless Wayland suite (weston)"
    dbus-run-session -- bash -c "$(declare -f run_wayland); run_wayland" 2>&1 | tee -a "$log"
    wl_code=${PIPESTATUS[0]}
fi

echo
echo "=== per-check results"
grep -E '^(ok  |FAIL|SKIP) ' "$log"
echo
echo "ok:   $(grep -c '^ok  ' "$log")"
echo "SKIP: $(grep -c '^SKIP ' "$log")"
echo "FAIL: $(grep -c '^FAIL ' "$log")"
grep -E '^FAIL ' "$log" | sed 's/^/  /'
[ "$x11_code" = 0 ] && [ "$wl_code" = 0 ]
INSIDE

echo "--- building the image $image (cached after the first time)"
docker build -q -t "$image" "$context" >/dev/null || { echo "the image did not build"; exit 1; }
echo "--- running the suite${uinput:+ (with /dev/uinput)}"
# The source goes in read-only; build output and the cargo registry live in named volumes.
# shellcheck disable=SC2086
docker run --rm $uinput \
    -v "$repo":/work/src:ro \
    -v "$context/inside.sh":/work/inside.sh:ro \
    -v "$registry_volume":/root/.cargo/registry \
    -v "$target_volume":/work/target \
    -e RUST_BACKTRACE=1 \
    "$image" bash /work/inside.sh "$wayland"

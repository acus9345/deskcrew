# Live desktop test suites and CI setup

deskcrew ships live desktop integration test suites for **Windows**, **Linux (X11/Xvfb and headless Wayland)**, and **macOS**. All live tests are marked `#[ignore]` so plain `cargo test --locked` runs fast, deterministic unit tests only.

## Overview

| Platform | Test target & filter | CI job (`.github/workflows/ci.yml`) | What it drives |
| --- | --- | --- | --- |
| Windows | `--test desktop` | Local (not run on hosted Windows CI) | Throwaway WinForms (`tests/form.ps1`) + WPF (`tests/wpf.ps1`) windows (78 checks) |
| Linux (X11 / Xvfb) | `--test linux_desktop linux_x11_desktop` | `linux` (`ubuntu-latest`) | Throwaway GTK3 + Qt5 windows under Xvfb + `openbox` + `xcompmgr` + `tesseract-ocr` |
| Linux (headless Wayland) | `--test linux_desktop linux_wayland_headless` | `linux-wayland` (`ubuntu-latest`) | Throwaway GTK3 + Qt5 windows under `weston --backend=headless` + AT-SPI + clean portal refusal without consent |
| macOS (hosted CI) | `--test macos_desktop macos_desktop_suite` (`DESKCREW_MAC_CI_HOSTED=1`) | `macos` (`macos-15`) | Throwaway AppKit window (`tests/mac_form.swift`) covering Accessibility, `CGEventPostToPid`, menus, covered windows, drawing, focus give-back, quiet mode, and clipboard |
| macOS (full / self-hosted) | `--test macos_desktop macos_desktop_suite` (`DESKCREW_MAC_REQUIRE_SCREEN_RECORDING=1`) | `macos-self-hosted` (`workflow_dispatch`, optional) | Full macOS suite including ScreenCaptureKit `shot`, `--marks`, coordinate mapping, and Apple Vision OCR |

---

## Windows

```bash
cargo test --release --locked --test desktop -- --ignored --nocapture
```

This opens throwaway WinForms and WPF windows, drives both background routes and brief `--real` / `--mouse` checks, and counts synthetic mouse events. Leave the keyboard and mouse alone while it runs.

---

## Linux (X11 / Xvfb)

### Required packages (Ubuntu / Debian)

```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  xvfb openbox xcompmgr at-spi2-core dbus-x11 \
  python3-gi gir1.2-gtk-3.0 libatk-adaptor python3-pyqt5 \
  tesseract-ocr tesseract-ocr-eng \
  xclip xsel xdotool x11-apps \
  fonts-liberation fonts-dejavu-core
```

Why each component is used:
- **`xvfb`**: virtual X11 display (`+extension COMPOSITE +extension RENDER`).
- **`openbox`**: lightweight EWMH window manager for stacking, focus, and window-switch checks.
- **`xcompmgr`**: lightweight compositor claiming `_NET_WM_CM_S0` so covered-window `XCompositeNameWindowPixmap` screenshots work under Xvfb.
- **`at-spi2-core`, `dbus-x11`, `libatk-adaptor`**: session and accessibility buses.
- **`python3-gi`, `gir1.2-gtk-3.0`, `python3-pyqt5`**: throwaway GTK3 and Qt5 test windows.
- **`tesseract-ocr`, `tesseract-ocr-eng`**: offline OCR used by `see` blind-spot reading and OCR name lookup.
- **`xclip`, `xsel`, `xdotool`, `x11-apps`**: clipboard save/restore verification and pointer/X11 checks.
- **`fonts-liberation`, `fonts-dejavu-core`**: crisp text rendering for OCR and agent cursor labels.

### Running locally

```bash
dbus-run-session -- bash -c '
  set -euo pipefail
  xvfb_pid="" wm_pid="" comp_pid=""
  cleanup() {
    for pid in $comp_pid $wm_pid $xvfb_pid; do kill "$pid" 2>/dev/null || true; done
    for pid in $comp_pid $wm_pid $xvfb_pid; do wait "$pid" 2>/dev/null || true; done
  }
  trap cleanup EXIT
  Xvfb :99 -screen 0 1280x800x24 +extension COMPOSITE +extension RENDER >/tmp/xvfb.log 2>&1 &
  xvfb_pid=$!
  for _ in $(seq 50); do [ -S /tmp/.X11-unix/X99 ] && break; sleep 0.1; done
  export DISPLAY=:99
  openbox >/tmp/openbox.log 2>&1 & wm_pid=$!; sleep 0.5
  xcompmgr >/tmp/xcompmgr.log 2>&1 & comp_pid=$!; sleep 0.5
  cargo test --release --locked --test linux_desktop linux_x11_desktop -- --ignored --nocapture
'
```

---

## Linux (headless Wayland)

### Required packages (Ubuntu / Debian)

```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  weston at-spi2-core dbus-x11 \
  python3-gi gir1.2-gtk-3.0 libatk-adaptor \
  python3-pyqt5 qtwayland5 fonts-liberation
```

### Running locally

```bash
dbus-run-session -- bash -c '
  set -euo pipefail
  weston_pid=""
  runtime_dir="$(mktemp -d)"
  chmod 700 "$runtime_dir"
  cleanup() {
    if [ -n "$weston_pid" ]; then kill "$weston_pid" 2>/dev/null || true; wait "$weston_pid" 2>/dev/null || true; fi
    rm -rf "$runtime_dir"
  }
  trap cleanup EXIT
  export XDG_RUNTIME_DIR="$runtime_dir"
  unset DISPLAY
  export WAYLAND_DISPLAY="wayland-deskcrew"
  weston --backend=headless --no-config --socket="$WAYLAND_DISPLAY" \
    --width=1280 --height=800 --idle-time=0 >/tmp/weston.log 2>&1 &
  weston_pid=$!
  for _ in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ] && break; sleep 0.1; done
  cargo test --release --locked --test linux_desktop linux_wayland_headless -- --ignored --nocapture
'
```

The Wayland headless suite verifies:
- AT-SPI reading and control actions (`windows`, `see`, `get`, `set`, `click`, `select`, `check`, `do`) against native Wayland GTK3 and Qt5 windows (no X11 `DISPLAY`).
- Portal-dependent commands (`shot`, `--real`, `--mouse`, `key`) fail cleanly with clear, actionable errors when no interactive `xdg-desktop-portal` consent exists, without hanging or panicking.

---

## macOS

The macOS suite (`tests/macos_desktop.rs`) compiles `tests/mac_form.swift` once per run with Xcode Command Line Tools (`swiftc -framework AppKit`) — no extra Homebrew packages are required.

### GitHub-hosted `macos-15` runners (Accessibility only)

GitHub-hosted `macos-15` runners come with **Accessibility (`AXIsProcessTrusted`)** enabled, but **Screen Recording (`CGPreflightScreenCaptureAccess`)** is unavailable because macOS TCC does not allow programmatic headless grants of `kTCCServiceScreenCapture` while SIP is enabled.

The `macos` CI job runs:

```bash
DESKCREW_BIN="$PWD/out/deskcrew" DESKCREW_MAC_CI_HOSTED=1 \
  cargo test --release --locked --test macos_desktop macos_desktop_suite -- --ignored --nocapture
```

- **Runs and must pass on hosted CI**: Accessibility (`windows`, `apps`, `screens`, `see`, `get`, `table`, `is`, `wait`, `do`), background `CGEventPostToPid` clicks/typing/modifiers, AppKit menu bar and pop-up menus, modal dialogs, covered-window input, canvas drawing (`draw`), `--real` focus give-back and preservation of user window switches, `quiet` mode (`on`/`off`/`status` and refusals for `focus`, `--real`, `--mouse`, `launch --front`, `down`), clipboard (`clip`, `clip set`, `clip clear`, `type --paste` restoring text and PNG), multi-agent concurrency, and error/pipe checks.
- **Verified refusal + skipped on hosted CI**: confirms `shot` returns a clear Screen Recording permission error without hanging, then skips only pixel-capture/OCR checks (`shot`, `shot --marks`, `shot --changed`, `shot --region`, shot-pixel coordinate mapping, and Apple Vision OCR).

### Self-hosted macOS runner (full suite: Accessibility + Screen Recording + Vision OCR)

To run the entire macOS suite—including ScreenCaptureKit window/screen shots, `--marks`, shot-pixel coordinate mapping, and Apple Vision OCR—use a Mac logged into an active GUI desktop session.

#### 1. Machine prerequisites

- macOS 14 (Sonoma) or macOS 15 (Sequoia) with an **active logged-in GUI session** (WindowServer running; screen unlocked or auto-login enabled). Do **not** run the runner as a headless root `LaunchDaemon` or pure SSH session without a GUI session—ScreenCaptureKit and AppKit require Aqua/WindowServer access.
- Xcode Command Line Tools (`xcode-select --install`) and Rust (`rustup`).

#### 2. Register and run the GitHub Actions runner in the GUI user session

Register a self-hosted runner for this repository with the labels:

```text
self-hosted, macOS, deskcrew-live
```

Start the runner inside the logged-in GUI user's session:
- Either install it as a **user LaunchAgent** (`./svc.sh install` while logged into the GUI user account, **not** with `sudo`), or
- Launch `./run.sh` from Terminal.app / iTerm inside the GUI session (which inherits that terminal's TCC grants).

#### 3. Grant TCC permissions (Accessibility + Screen Recording)

Open **System Settings → Privacy & Security** on the Mac and enable **both**:

1. **Accessibility** (`kTCCServiceAccessibility`):
   - Allow the host app running the runner (e.g., `Terminal.app`, `iTerm.app`, or the runner launcher binary).
2. **Screen Recording** (macOS 15 Sequoia: **Screen & System Audio Recording**, `kTCCServiceScreenCapture`):
   - Allow the same host app running the runner.

Then **restart the runner** (and any running `deskcrew` background service via `deskcrew quit`) so macOS picks up the updated TCC entries.

> **Tip (ad-hoc code signing & TCC stability):** Rebuilding `deskcrew` with `cargo build` or ad-hoc signing (`codesign --force --sign -`) changes its CDHash on every build. Granting Accessibility and Screen Recording to the stable parent host app (such as `Terminal.app` or a consistently signed launcher) avoids having macOS invalidate TCC grants after every rebuild. On macOS 15 Sequoia, note that Apple periodically asks for interactive re-confirmation of Screen Recording permissions on long-lived runners.

#### 4. Run the full suite

Locally on your Mac:

```bash
DESKCREW_MAC_REQUIRE_SCREEN_RECORDING=1 \
  cargo test --release --locked --test macos_desktop macos_desktop_suite -- --ignored --nocapture
```

Or trigger the optional CI job manually in GitHub Actions:
1. Open **Actions → ci → Run workflow**.
2. Check **Run the full macOS live suite (including ScreenCaptureKit & Vision OCR) on a self-hosted Mac runner** (`run_self_hosted_macos: true`).
3. Click **Run workflow**.

With `DESKCREW_MAC_REQUIRE_SCREEN_RECORDING=1`, missing Screen Recording permission causes the test run to **fail** rather than skip pixel/OCR checks.

---

## Common environment variables & CI artifacts

| Variable | Effect |
| --- | --- |
| `DESKCREW_BIN` | Path to the `deskcrew` binary to invoke (overrides `CARGO_BIN_EXE_deskcrew`, used in macOS CI to test the universal `out/deskcrew` binary). |
| `DESKCREW_KEEP_TEST_DIR` | When set, keeps the temporary work directory and throwaway-window logs on disk after a test run for debugging. |
| `DESKCREW_MAC_CI_HOSTED=1` | Tells `tests/macos_desktop.rs` it is running on a GitHub-hosted Mac runner without Screen Recording. |
| `DESKCREW_MAC_REQUIRE_SCREEN_RECORDING=1` | Tells `tests/macos_desktop.rs` to fail hard if Screen Recording is unavailable (for self-hosted runners and local full runs). |

CI uploads screenshots and display/compositor logs on `if: always()` under:
- `deskcrew-linux` (`target/release/deskcrew`, `shots/`, including `shots/x11/` and Xvfb/openbox/xcompmgr logs)
- `deskcrew-linux-wayland-logs` (`shots/wayland/`, including `weston.log`)
- `deskcrew-universal-apple-darwin` (`out/deskcrew`, `shots/macos/`)
- `deskcrew-macos-self-hosted-shots` (`shots/macos-self-hosted/`)

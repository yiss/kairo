#!/usr/bin/env bash
# Run the GPUI desktop app in demo mode against the built-in mock console and
# capture the PS Remote Play (iPad-style) flow screenshots. Works on a normal
# desktop (uses $DISPLAY) or headless (starts Xvfb on $KAIRO_DISPLAY, default
# :99, and uses software Vulkan).
#
# Requirements for the headless path: Xvfb, xdotool and the scripts/x11shot
# helper (cargo build --manifest-path scripts/x11shot/Cargo.toml), plus the
# runtime libraries the GPUI binary links against (xkbcommon, xcb, fontconfig,
# fonts and a Vulkan ICD such as Mesa lavapipe).
#
# Environment overrides:
#   KAIRO_DISPLAY=:99            X display to use / start
#   KAIRO_OUT=docs/screenshots   where to write screenshots
#   KAIRO_LD_LIBRARY_PATH=...    extra library directory (e.g. a local sysroot)
#   KAIRO_FONTCONFIG_FILE=...    fontconfig file with a fonts directory
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${KAIRO_OUT:-$ROOT/docs/screenshots}"
DISPLAY_NUM="${KAIRO_DISPLAY:-:99}"
SHOT="${KAIRO_X11SHOT:-$ROOT/scripts/x11shot/target/debug/x11shot}"
APP="${KAIRO_APP:-$ROOT/target/debug/kairo-desktop}"
WIN_W=1600
WIN_H=1000
mkdir -p "$OUT"

# Start Xvfb if no display is available.
if [ -z "${DISPLAY:-}" ]; then
  export DISPLAY="$DISPLAY_NUM"
  if ! pgrep -f "Xvfb $DISPLAY_NUM" >/dev/null 2>&1; then
    Xvfb "$DISPLAY_NUM" -screen 0 1920x1200x24 -ac -nolisten tcp >/tmp/kairo-xvfb.log 2>&1 &
    sleep 1
  fi
fi
[ -n "${KAIRO_LD_LIBRARY_PATH:-}" ] && export LD_LIBRARY_PATH="$KAIRO_LD_LIBRARY_PATH${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
[ -n "${KAIRO_FONTCONFIG_FILE:-}" ] && export FONTCONFIG_FILE="$KAIRO_FONTCONFIG_FILE"
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp/kairo-xdg}"
mkdir -p "$XDG_RUNTIME_DIR" && chmod 700 "$XDG_RUNTIME_DIR"
export RUST_LOG="${RUST_LOG:-warn,kairo=info,mock=info}"

# Window is centered on the 1920x1200 screen: x=(1920-1600)/2, y=(1200-1000)/2.
WX=$(( (1920 - WIN_W) / 2 ))
WY=$(( (1200 - WIN_H) / 2 ))

XDO="${KAIRO_XDOTOOL:-xdotool}"
APP_PID=""

launch() {
  "$APP" "$@" >/tmp/kairo-app.log 2>&1 &
  APP_PID=$!
}
stop_app() {
  if [ -n "$APP_PID" ]; then
    kill "$APP_PID" 2>/dev/null || true
    wait "$APP_PID" 2>/dev/null || true
    APP_PID=""
    sleep 0.6
  fi
}
trap 'stop_app' EXIT

click() { "$XDO" mousemove $((WX + $1)) $((WY + $2)) click 1; }
key() { "$XDO" key "$1"; }
shot() { "$SHOT" "$OUT/$1" "$WX" "$WY" "$WIN_W" "$WIN_H"; }

# ---- 1. Home flow: last console -> choose -> searching -> controller help ---
launch --demo
sleep 6
shot home.png

click 800 610        # "Other Connections"
sleep 0.6
shot choose.png

click 899 531        # PS4 circle
sleep 0.35
shot searching.png

sleep 3.4            # let discovery finish
key Escape           # back to choose
sleep 0.5
key Escape           # back to last console
sleep 0.5

click 1503 38        # controller help (gamepad icon, top right)
sleep 0.6
shot controller-help.png
key Escape
sleep 0.5

click 800 660        # "PSN Remote Play" link
sleep 0.6
shot psn-login.png

click 800 632        # "Log in to PSN"
sleep 0.7
shot psn-login-modal.png
key Escape
sleep 0.4
key Escape
sleep 0.4
stop_app

# ---- 2. PIN dialog ----------------------------------------------------------
launch --demo --auto-connect --ask-pin
sleep 5
shot pin.png
stop_app

# ---- 3. Stream: native, settings sheet, 4K 120 Hz ---------------------------
launch --demo --auto-connect
sleep 8
shot stream-native.png

click 1553 36        # stream settings (gear icon, top right)
sleep 0.6
shot stream-settings.png
click 935 330        # "4K 120Hz" segment
sleep 0.5
click 800 744        # "Done"
sleep 8
shot stream-4k120.png
stop_app

echo "Screenshots written to $OUT"

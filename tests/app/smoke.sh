#!/usr/bin/env bash
# Smoke test for the MultiCoder desktop app surface.
#
# The crate is binary-only (src/main.rs, no src/lib.rs), so this drives the
# built binary instead of linking against it: it launches
# target/release/multicoder under a virtual X display with lavapipe software
# Vulkan, waits for the app to settle, checks that it stayed up and created
# its SQLite store, then terminates it. Results are written as JUnit XML to
# $REPORT_DIR.
set -u

REPO="${REPO:-/app}"
BIN="$REPO/target/release/multicoder"
REPORT_DIR="${REPORT_DIR:-/reports}"
mkdir -p "$REPORT_DIR"

if [ ! -x "$BIN" ]; then
  echo "missing binary: $BIN (run cargo build --release --locked)" >&2
  exit 1
fi

# Fresh HOME so the store starts empty; XDG_RUNTIME_DIR must exist and be
# private for the platform layers.
TEST_HOME="$(mktemp -d)"
cleanup() { rm -rf "$TEST_HOME"; }
trap cleanup EXIT
export HOME="$TEST_HOME"
export XDG_RUNTIME_DIR="$TEST_HOME/xdg"
mkdir -p "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"

# Virtual display: the container has no X server or Wayland compositor.
Xvfb :99 -screen 0 1280x800x24 >"$TEST_HOME/xvfb.log" 2>&1 &
XVFB_PID=$!
sleep 2
export DISPLAY=:99
# No GPU either: render through lavapipe (software Vulkan), the path the
# README documents for Linux.
export VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.x86_64.json

log_tail() { tail -c 1500 "$TEST_HOME/app.log" 2>/dev/null | tr - '\000' | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'; }

"$BIN" >"$TEST_HOME/app.log" 2>&1 &
APP_PID=$!

# Give the app up to 20 s to open its window and settle; stop early if it
# exits on its own.
for _ in $(seq 1 20); do
  sleep 1
  kill -0 "$APP_PID" 2>/dev/null || break
done

app_alive=false
kill -0 "$APP_PID" 2>/dev/null && app_alive=true

# The workspace loads its SQLite store on startup (src/store.rs), so a
# running app has created ~/.multicoder/multicoder.db.
db_created=false
[ -f "$TEST_HOME/.multicoder/multicoder.db" ] && db_created=true

kill "$APP_PID" 2>/dev/null
wait "$APP_PID" 2>/dev/null
kill "$XVFB_PID" 2>/dev/null
wait "$XVFB_PID" 2>/dev/null

failures=0
case1=pass; msg1=""
if [ "$app_alive" != true ]; then
  case1=fail; failures=$((failures + 1))
  msg1="the app did not stay running for 20 s; log tail: $(log_tail)"
fi

case2=pass; msg2=""
if [ "$db_created" != true ]; then
  case2=fail; failures=$((failures + 1))
  msg2="no SQLite store at \$HOME/.multicoder/multicoder.db; log tail: $(log_tail)"
fi

{
  echo '<?xml version="1.0" encoding="UTF-8"?>'
  echo "<testsuites>"
  echo "  <testsuite name=\"app.smoke\" tests=\"2\" failures=\"$failures\">"
  if [ "$case1" = pass ]; then
    echo '    <testcase classname="app.smoke" name="app_starts_and_keeps_running"/>'
  else
    echo '    <testcase classname="app.smoke" name="app_starts_and_keeps_running">'
    echo "      <failure message=\"$(printf '%s' "$msg1" | sed -e 's/\"/\\\"/g')\">$(printf '%s' "$msg1")</failure>"
    echo '    </testcase>'
  fi
  if [ "$case2" = pass ]; then
    echo '    <testcase classname="app.smoke" name="store_database_created"/>'
  else
    echo '    <testcase classname="app.smoke" name="store_database_created">'
    echo "      <failure message=\"$(printf '%s' "$msg2" | sed -e 's/\"/\\\"/g')\">$(printf '%s' "$msg2")</failure>"
    echo '    </testcase>'
  fi
  echo '  </testsuite>'
  echo '</testsuites>'
} > "$REPORT_DIR/app-smoke.xml"

if [ "$failures" -gt 0 ]; then
  echo "FAILED: $failures of 2 cases (see $REPORT_DIR/app-smoke.xml)" >&2
  exit 1
fi
echo "OK: app started, stayed running and created its store"

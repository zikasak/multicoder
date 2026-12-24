#!/usr/bin/env bash
# Runner for the `app` surface: drives the built desktop binary through the
# smoke test in tests/app/smoke.sh, which writes JUnit XML to $REPORT_DIR.
set -euo pipefail

REPO=/app
BIN="$REPO/target/release/multicoder"

if [ ! -x "$BIN" ]; then
  echo "missing binary: $BIN (the image should have run cargo build --release --locked)" >&2
  exit 1
fi

exec bash "$REPO/tests/app/smoke.sh"

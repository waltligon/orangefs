#!/bin/bash
# Build the shared Rust pieces and, when the GUI libraries are present, the panel.
set -euo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
cd "$HERE"
cargo build --workspace --exclude ofs-panel
if cargo build -p ofs-panel; then
  echo "panel built"
else
  echo "panel build skipped or failed; install Tauri platform libraries and retry" >&2
  exit 1
fi

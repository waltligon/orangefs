#!/bin/bash
# macOS build and unit tests. Live NFS mounts are not run here.
set -euo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
cd "$HERE"
cargo test --workspace --exclude ofs-panel
cargo build -p ofs-panel
echo "macOS unit tests and panel build finished. launchd and include-line wiring still need the Mac client branch."

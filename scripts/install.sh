#!/usr/bin/env bash
# Build and install cc-central + cc-report into ~/.local/bin and register the hooks.
set -euo pipefail
cd "$(dirname "$0")/.."
PREFIX="${PREFIX:-$HOME/.local}"
cargo build --release
install -d "$PREFIX/bin"
install -m 755 target/release/cc-central target/release/cc-report "$PREFIX/bin/"
"$PREFIX/bin/cc-central" install-hooks --command "$PREFIX/bin/cc-report"
echo "done — run: cc-central"

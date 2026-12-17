#!/usr/bin/env bash
# Frees the disk space target/ takes. Cargo never removes old builds: every change to the code,
# dependencies or features adds a new hash folder next to the old one, so target/ keeps growing.
# The next build compiles everything again from ~/.cargo/registry (nothing is downloaded).
#
#   scripts/clean-target.sh             → all of target/
#   scripts/clean-target.sh --release   → only target/release
#   scripts/clean-target.sh --profile dev → only target/debug
set -euo pipefail
cd "$(dirname "$0")/.."

[[ -d target ]] || { echo "target/ is already gone"; exit 0; }
echo "target/ before: $(du -sh target | cut -f1)"
cargo clean "$@"
[[ -d target ]] && echo "target/ after: $(du -sh target | cut -f1)" || echo "target/ after: 0"

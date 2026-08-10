#!/usr/bin/env bash
#
# Build the four Linux release targets and collect the binaries into dist/.
# Every target is built inside Docker via cross, so the host only needs
# Docker and cross itself.
#
# For all platforms at once, use build.sh.
#
# Requirements:
#   - Docker (running)
#   - cross  (cargo install cross)
#
# Usage:
#   ./scripts/build-linux.sh
#   DIST=out ./scripts/build-linux.sh   # override output directory

set -euo pipefail

cd "$(dirname "$0")/.."

DIST="${DIST:-dist}"
mkdir -p "$DIST"

command -v cross &>/dev/null || {
    echo "error: cross not found. Install with: cargo install cross"
    exit 1
}

TARGETS=(
    x86_64-unknown-linux-gnu
    x86_64-unknown-linux-musl
    aarch64-unknown-linux-gnu
    aarch64-unknown-linux-musl
)

for target in "${TARGETS[@]}"; do
    echo "==> $target"
    cross build --release --target "$target"
    cp "target/$target/release/orka" "$DIST/orka-$target"
    echo "   -> $DIST/orka-$target"
done

echo ""
echo "Artifacts in $DIST/:"
ls -lh "$DIST/orka-"*

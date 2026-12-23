#!/usr/bin/env bash
#
# Build every release artifact by running the platform-specific scripts:
#
#   build-linux.sh   four Linux targets, cross-compiled in Docker
#   build-macos.sh   aarch64-apple-darwin, built on a remote Mac
#
# The macOS build needs a remote host ($ORKA_BUILD_HOST or --host); without
# one this script fails rather than producing a partial set, since
# publish.sh uploads whatever it finds in dist/.  Pass --linux-only to build
# the Linux targets on their own.
#
# dist/ is cleared before building, so it holds exactly one release's
# artifacts; a partial build therefore discards the other platform's files.
#
# Requirements: the union of both scripts' requirements. See each for detail.
#
# Usage:
#   ORKA_BUILD_HOST=mini.local ./scripts/build.sh
#   ./scripts/build.sh --host mini.local
#   ./scripts/build.sh --linux-only
#   ./scripts/build.sh --macos-only --clean
#   DIST=out ./scripts/build.sh          # override output directory

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR/.."

HOST="${ORKA_BUILD_HOST:-}"
DIST="${DIST:-dist}"
DO_LINUX=1
DO_MACOS=1
CLEAN=0

usage() {
    cat <<'EOF'
Usage: build.sh [OPTIONS]

  --host HOST    Remote Mac for the macOS build (required for that build,
                 or set $ORKA_BUILD_HOST)
  --linux-only   Build only the Linux targets
  --macos-only   Build only the macOS target
  --clean        Discard the remote build directory before the macOS build
  -h, --help     Show this message

Output goes to dist/, or to $DIST when set.  dist/ is cleared first.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --host)
            HOST="${2:?--host requires a value}"
            shift 2
            ;;
        --linux-only)
            DO_MACOS=0
            shift
            ;;
        --macos-only)
            DO_LINUX=0
            shift
            ;;
        --clean)
            CLEAN=1
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

[[ "$DO_LINUX" -eq 1 || "$DO_MACOS" -eq 1 ]] || {
    echo "error: --linux-only and --macos-only are mutually exclusive" >&2
    exit 2
}

# Checked up front so a missing host does not surface only after the Linux
# builds have run.
if [[ "$DO_MACOS" -eq 1 && -z "$HOST" ]]; then
    echo "error: no remote host for the macOS build; set \$ORKA_BUILD_HOST," >&2
    echo "       pass --host, or skip it with --linux-only" >&2
    exit 2
fi

# Stale artifacts from a previous version would ride along into
# publish.sh's upload; dist/ holds exactly one release's set.  Cleared after
# the checks above so a failed invocation cannot destroy an existing dist/.
rm -rf "$DIST"

if [[ "$DO_LINUX" -eq 1 ]]; then
    echo "==> Linux targets"
    DIST="$DIST" "$SCRIPT_DIR/build-linux.sh"
    echo ""
fi

if [[ "$DO_MACOS" -eq 1 ]]; then
    echo "==> macOS target"
    macos_args=(--host "$HOST")
    [[ "$CLEAN" -eq 1 ]] && macos_args+=(--clean)
    DIST="$DIST" "$SCRIPT_DIR/build-macos.sh" "${macos_args[@]}"
    echo ""
fi

echo "Artifacts in $DIST/:"
ls -lh "$DIST/orka-"*

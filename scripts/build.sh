#!/bin/bash
#
# build.sh [cargo build args…] — `cargo build`, then sign the binary, so it's signed however it's run.
#
set -euo pipefail

cd "$(dirname "$0")/.."
cargo build "$@"
PROFILE=debug
for arg in "$@"; do
  [ "$arg" = "--release" ] && PROFILE=release
done
scripts/codesign.sh "target/$PROFILE/container-sandbox"

#!/bin/bash
#
# sign-and-run.sh <binary> [args…] — cargo's runner (.cargo/config.toml): `cargo run` / `cargo test`.
# Signs the container-sandbox binary, then runs it. Test binaries run unsigned: they don't use the Keychain.
#
set -euo pipefail

if [ "$(basename "$1")" = "container-sandbox" ]; then
  "$(dirname "$0")/codesign.sh" "$1"
fi
exec "$@"

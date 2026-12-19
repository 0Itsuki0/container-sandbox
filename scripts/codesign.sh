#!/bin/bash
#
# codesign.sh <binary> — sign a built binary with an Apple Development identity.
# The Keychain then trusts it by identity + identifier, which stay the same across rebuilds,
# instead of the ad-hoc signature, which changes every build (and re-asks for Keychain access).
#
set -euo pipefail

IDENTIFIER="itsuki.enjoy.container-sandbox"
# The first Apple Development identity in the keychain, whichever account it belongs to.
IDENTITY=$(security find-identity -v -p codesigning | grep -m1 -o '"Apple Development: [^"]*"' | tr -d '"' || true)
if [ -z "$IDENTITY" ]; then
  echo "codesign.sh: no Apple Development identity in the keychain (Xcode → Settings → Accounts)" >&2
  exit 1
fi
codesign --force --sign "$IDENTITY" --identifier "$IDENTIFIER" "$1"

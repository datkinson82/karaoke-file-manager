#!/bin/bash
# Signed, notarized release build for Apple Silicon and Intel (one app):
# dist/Karaoke File Manager Rust.app and a DMG beside it.
#
# Uses the same Developer ID and notarytool keychain profile as SingWS 2
# ("singws-notary", from xcrun notarytool store-credentials).
#
#   ./release-mac.sh             sign + notarize
#   NOTARIZE=0 ./release-mac.sh  sign only, to test quickly
set -euo pipefail
cd "$(dirname "$0")"

IDENTITY="${IDENTITY:-Developer ID Application: Desmond Atkinson (D4GV25A38A)}"
PROFILE="${NOTARY_PROFILE:-singws-notary}"
NOTARIZE="${NOTARIZE:-1}"
APP="dist/Karaoke File Manager Rust.app"
VERSION=$(/usr/bin/sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)
DMG="dist/Karaoke File Manager Rust ${VERSION}.dmg"

UNIVERSAL=1 ./build-mac.sh --release
lipo -info "$APP/Contents/MacOS/karaoke-file-manager"

echo "Signing with: $IDENTITY"
codesign --force --timestamp --options runtime --sign "$IDENTITY" "$APP"
codesign --verify --strict --deep --verbose=2 "$APP"

echo "Making $DMG"
STAGING=$(mktemp -d)
trap 'rm -rf "$STAGING"' EXIT
ditto "$APP" "$STAGING/$(basename "$APP")"
ln -s /Applications "$STAGING/Applications"
rm -f "$DMG"
hdiutil create -volname "Karaoke File Manager Rust" -srcfolder "$STAGING" -fs APFS -format UDZO "$DMG" >/dev/null
codesign --force --timestamp --sign "$IDENTITY" "$DMG"

if [[ "$NOTARIZE" == "1" ]]; then
  echo "Sending to Apple for notarization (usually a few minutes)…"
  LOG="dist/notarize.log"
  xcrun notarytool submit "$DMG" --keychain-profile "$PROFILE" --wait | tee "$LOG"
  grep -q "status: Accepted" "$LOG" || { echo "Notarization was not accepted; see: xcrun notarytool log <id> --keychain-profile $PROFILE" >&2; exit 1; }
  # The DMG's ticket also covers the app inside it, so staple both.
  staple() { for attempt in 1 2 3; do xcrun stapler staple "$1" && return; echo "Stapling failed (attempt $attempt); retrying in 10 s" >&2; sleep 10; done; exit 1; }
  staple "$DMG"
  staple "$APP"
  spctl --assess --type execute --verbose=2 "$APP"
  spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG"
  echo "Done: notarized and stapled."
else
  echo "Signed only (NOTARIZE=0): Gatekeeper will still warn on other Macs."
fi
echo "App: $PWD/$APP"
echo "DMG: $PWD/$DMG"
# The release asset: a fixed name so .../releases/latest/download/KaraokeFileManager-mac.dmg always works.
cp "$DMG" dist/KaraokeFileManager-mac.dmg
echo "Upload: gh release create v$VERSION dist/KaraokeFileManager-mac.dmg"

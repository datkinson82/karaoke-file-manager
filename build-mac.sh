#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
# UNIVERSAL=1 builds for Apple Silicon and Intel and joins them into one app.
export MACOSX_DEPLOYMENT_TARGET=11.0
PROFILE=debug
for argument in "$@"; do
  if [[ "$argument" == "--release" ]]; then PROFILE=release; fi
done
APP="dist/Karaoke File Manager Rust.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
if [[ "${UNIVERSAL:-0}" == "1" ]]; then
  cargo build --locked --target aarch64-apple-darwin "$@"
  cargo build --locked --target x86_64-apple-darwin "$@"
  lipo -create "target/aarch64-apple-darwin/$PROFILE/karaoke-file-manager" "target/x86_64-apple-darwin/$PROFILE/karaoke-file-manager" \
    -output "$APP/Contents/MacOS/karaoke-file-manager.new"
else
  cargo build --locked "$@"
  cp "target/$PROFILE/karaoke-file-manager" "$APP/Contents/MacOS/karaoke-file-manager.new"
fi
mv -f "$APP/Contents/MacOS/karaoke-file-manager.new" "$APP/Contents/MacOS/karaoke-file-manager"
cp assets/icon.icns "$APP/Contents/Resources/icon.icns"
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>karaoke-file-manager</string>
<key>CFBundleIdentifier</key><string>com.karaokefilemanager.rust.preview</string>
<key>CFBundleName</key><string>Karaoke File Manager Rust</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>0.1.0</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundleIconFile</key><string>icon.icns</string>
<key>NSHighResolutionCapable</key><true/>
<key>LSMinimumSystemVersion</key><string>11.0</string>
</dict></plist>
PLIST
codesign --force --sign - "$APP"
echo "Built: $PWD/$APP"

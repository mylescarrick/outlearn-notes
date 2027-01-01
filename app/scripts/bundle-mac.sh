#!/usr/bin/env bash
# Builds a release Guillam.app and zips it: app/scripts/bundle-mac.sh <out-dir>.
# The release workflow runs it on a v* tag. It signs ad hoc (no Developer ID
# or notarization yet), so macOS quarantines a downloaded copy until
# `xattr -dr com.apple.quarantine Guillam.app`. Builds for the host's
# architecture only (Apple silicon on GitHub's macos-latest).
set -euo pipefail
cd "$(dirname "$0")/../.."
out=${1:?usage: bundle-mac.sh <out-dir>}

version=$(cargo metadata --no-deps --format-version 1 |
  python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "notes-app"))')
cargo build --release --locked -p notes-app

app="$out/Guillam.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/notes "$app/Contents/MacOS/notes"
cp app/macos/Guillam.icns "$app/Contents/Resources/"
cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Guillam</string>
  <key>CFBundleDisplayName</key><string>Guillam</string>
  <key>CFBundleIconFile</key><string>Guillam.icns</string>
  <key>CFBundleIdentifier</key><string>education.outlearn.notes</string>
  <key>CFBundleExecutable</key><string>notes</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
codesign --force --sign - "$app"
codesign --verify --strict "$app"

zip="$out/guillam-$version-macos-$(uname -m).zip"
ditto -c -k --keepParent "$app" "$zip"
echo "$zip"

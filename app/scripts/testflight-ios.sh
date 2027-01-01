#!/usr/bin/env bash
# Builds, signs and uploads the iPhone app to App Store Connect:
#   NOTES_PUBLIC_URL=https://<host> app/scripts/testflight-ios.sh <build-number> <out-dir>
# Uploading reaches Apple, so it needs Myles's approval. Xcode makes the
# certificate and profile itself with an Admin App Store Connect API key:
# APPLE_TEAM_ID, ASC_KEY_ID, ASC_ISSUER_ID and ASC_KEY_PATH (mac_sidecar's
# "signing" sets them). The app record must exist first.
set -euo pipefail
cd "$(dirname "$0")/../.."
usage="usage: testflight-ios.sh <build-number> <out-dir>"
export NOTES_BUILD=${1:?$usage}
out=${2:?$usage}
: "${NOTES_PUBLIC_URL:?}" "${APPLE_TEAM_ID:?}" "${ASC_KEY_ID:?}" "${ASC_ISSUER_ID:?}" "${ASC_KEY_PATH:?}"
id=education.outlearn.notes

mkdir -p "$out"
app/scripts/bundle-ios.sh device "$out"
archive="$out/Guillam.xcarchive"
rm -rf "$archive"
mkdir -p "$archive/Products/Applications"
mv "$out/Guillam.app" "$archive/Products/Applications/"
app="$archive/Products/Applications/Guillam.app"

# Xcode signs again on export, keeping these; the Keychain needs the identifier.
cat >"$out/entitlements.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>application-identifier</key><string>$APPLE_TEAM_ID.$id</string>
  <key>com.apple.developer.team-identifier</key><string>$APPLE_TEAM_ID</string>
</dict></plist>
EOF
codesign --force --sign - --entitlements "$out/entitlements.plist" "$app"

version=$(plutil -extract CFBundleShortVersionString raw "$app/Info.plist")
cat >"$archive/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>ApplicationProperties</key>
  <dict>
    <key>ApplicationPath</key><string>Applications/Guillam.app</string>
    <key>Architectures</key><array><string>arm64</string></array>
    <key>CFBundleIdentifier</key><string>$id</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$NOTES_BUILD</string>
    <key>SigningIdentity</key><string>-</string>
    <key>Team</key><string>$APPLE_TEAM_ID</string>
  </dict>
  <key>ArchiveVersion</key><integer>2</integer>
  <key>CreationDate</key><date>$(date -u +%Y-%m-%dT%H:%M:%SZ)</date>
  <key>Name</key><string>Guillam</string>
  <key>SchemeName</key><string>Guillam</string>
</dict></plist>
EOF
cat >"$out/export.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>method</key><string>app-store-connect</string>
  <key>destination</key><string>upload</string>
  <key>signingStyle</key><string>automatic</string>
  <key>teamID</key><string>$APPLE_TEAM_ID</string>
  <key>manageAppVersionAndBuildNumber</key><false/>
</dict></plist>
EOF
xcodebuild -exportArchive -archivePath "$archive" -exportOptionsPlist "$out/export.plist" \
  -exportPath "$out/export" -allowProvisioningUpdates -authenticationKeyPath "$ASC_KEY_PATH" \
  -authenticationKeyID "$ASC_KEY_ID" -authenticationKeyIssuerID "$ASC_ISSUER_ID"

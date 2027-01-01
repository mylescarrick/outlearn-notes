#!/usr/bin/env bash
# Builds Guillam.app for iOS: app/scripts/bundle-ios.sh <sim|device> <out-dir>.
# The simulator's is signed ad hoc. The device's isn't signed: testflight-ios.sh
# has Xcode do that. NOTES_PUBLIC_URL fills in the server.
set -euo pipefail
cd "$(dirname "$0")/../.."
usage="usage: bundle-ios.sh <sim|device> <out-dir>"
case ${1:?$usage} in
  sim) target=aarch64-apple-ios-sim platform=iPhoneSimulator profile=debug flags=() ;;
  device) target=aarch64-apple-ios platform=iPhoneOS profile=release flags=(--release) ;;
  *) echo "$usage" >&2; exit 2 ;;
esac
out=${2:?$usage}
rustup target add "$target" # A fresh Mac doesn't have it.
build=${NOTES_BUILD:-1}
export IPHONEOS_DEPLOYMENT_TARGET=17.0

version=$(cargo metadata --no-deps --format-version 1 |
  python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "notes-app"))')
link=()
if [[ $1 == sim ]]; then
  # The Keychain takes only an app with an identifier. A device build gets one
  # from its provisioning profile; for the simulator it goes in the binary, as
  # Xcode does.
  entitlements=$PWD/target/simulator.entitlements
  mkdir -p target
  cat >"$entitlements" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>application-identifier</key><string>SIMULATOR.education.outlearn.notes</string>
</dict></plist>
EOF
  link=(-C "link-arg=-Wl,-sectcreate,__TEXT,__entitlements,$entitlements")
fi
cargo rustc --locked -p notes-app --bin notes --target "$target" ${flags[@]+"${flags[@]}"} -- ${link[@]+"${link[@]}"}

app="$out/Guillam.app"
rm -rf "$app"
mkdir -p "$app"
cp "target/$target/$profile/notes" "$app/notes"
cat >"$app/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleName</key><string>Guillam</string>
  <key>CFBundleDisplayName</key><string>Guillam</string>
  <key>CFBundleIdentifier</key><string>education.outlearn.notes</string>
  <key>CFBundleExecutable</key><string>notes</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$build</string>
  <key>CFBundleSupportedPlatforms</key><array><string>$platform</string></array>
  <key>MinimumOSVersion</key><string>$IPHONEOS_DEPLOYMENT_TARGET</string>
  <key>LSRequiresIPhoneOS</key><true/>
  <key>UIDeviceFamily</key><array><integer>1</integer><integer>2</integer></array>
  <key>UIRequiredDeviceCapabilities</key><array><string>arm64</string><string>metal</string></array>
  <key>UISupportedInterfaceOrientations</key><array><string>UIInterfaceOrientationPortrait</string></array>
  <key>UISupportedInterfaceOrientations~ipad</key>
  <array>
    <string>UIInterfaceOrientationPortrait</string>
    <string>UIInterfaceOrientationPortraitUpsideDown</string>
    <string>UIInterfaceOrientationLandscapeLeft</string>
    <string>UIInterfaceOrientationLandscapeRight</string>
  </array>
  <key>UILaunchScreen</key><dict/>
  <key>CADisableMinimumFrameDurationOnPhone</key><true/>
  <key>UIApplicationSupportsIndirectInputEvents</key><true/>
  <key>ITSAppUsesNonExemptEncryption</key><false/>
  <!-- The redirect a sign-in comes back on (src/phone.rs). -->
  <key>CFBundleURLTypes</key>
  <array><dict>
    <key>CFBundleURLName</key><string>education.outlearn.notes</string>
    <key>CFBundleURLSchemes</key><array><string>education.outlearn.notes</string></array>
  </dict></array>
  <!-- Without Rune's scene delegate the window stays black. -->
  <key>UIApplicationSceneManifest</key>
  <dict>
    <key>UIApplicationSupportsMultipleScenes</key><false/>
    <key>UISceneConfigurations</key>
    <dict>
      <key>UIWindowSceneSessionRoleApplication</key>
      <array><dict>
        <key>UISceneConfigurationName</key><string>Default Configuration</string>
        <key>UISceneDelegateClassName</key><string>RuneIosSceneDelegate</string>
      </dict></array>
    </dict>
  </dict>
</dict>
</plist>
EOF
cp app/ios/PrivacyInfo.xcprivacy "$app/"

# The icon, and what Xcode records about itself: App Store Connect checks both.
sdk=$(tr '[:upper:]' '[:lower:]' <<<"$platform")
xcrun actool app/ios/Assets.xcassets --compile "$app" --app-icon AppIcon \
  --platform "$sdk" --target-device iphone --target-device ipad \
  --minimum-deployment-target "$IPHONEOS_DEPLOYMENT_TARGET" \
  --output-partial-info-plist "$out/icon.plist" >"$out/actool.log" ||
  { cat "$out/actool.log" >&2; exit 1; }
/usr/libexec/PlistBuddy -c "Merge $out/icon.plist" "$app/Info.plist" >/dev/null
sdk_version=$(xcrun --sdk "$sdk" --show-sdk-version)
sdk_build=$(xcrun --sdk "$sdk" --show-sdk-build-version)
xcode_build=$(xcodebuild -version | awk '/Build version/ { print $3 }')
xcode=$(xcodebuild -version | awk '/^Xcode/ { split($2, v, "."); printf "%02d%d%d", v[1], v[2], v[3] }')
for entry in "DTPlatformName $sdk" "DTPlatformVersion $sdk_version" "DTPlatformBuild $sdk_build" \
  "DTSDKName $sdk$sdk_version" "DTSDKBuild $sdk_build" "DTXcode $xcode" \
  "DTXcodeBuild $xcode_build" "DTCompiler com.apple.compilers.llvm.clang.1_0" \
  "BuildMachineOSBuild $(sw_vers -buildVersion)"; do
  plutil -insert "${entry%% *}" -string "${entry#* }" "$app/Info.plist"
done
plutil -lint "$app/Info.plist" "$app/PrivacyInfo.xcprivacy" >/dev/null
if [[ $1 == sim ]]; then
  codesign --force --sign - "$app"
fi
echo "$app"

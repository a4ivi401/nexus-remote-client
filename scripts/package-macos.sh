#!/bin/bash
# Build "Nexus Remote.app" (universal) and a DMG in dist/.
# Usage: scripts/package-macos.sh [target...]   default: both architectures
# Signing: ad-hoc unless CODESIGN_IDENTITY is set.
set -euo pipefail
cd "$(dirname "$0")/.."
targets=("$@")
[ ${#targets[@]} -gt 0 ] || targets=(aarch64-apple-darwin x86_64-apple-darwin)
export MACOSX_DEPLOYMENT_TARGET=13.0
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

bins=()
for t in "${targets[@]}"; do
  cargo build --release --locked -p nexus --target "$t"
  bins+=("target/$t/release/nexus")
done

rm -rf dist/macos
app="dist/macos/Nexus Remote.app"
mkdir -p "$app/Contents/MacOS"
lipo -create "${bins[@]}" -output "$app/Contents/MacOS/nexus"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>Nexus Remote</string>
  <key>CFBundleDisplayName</key><string>Nexus Remote</string>
  <key>CFBundleIdentifier</key><string>org.nexus.remote</string>
  <key>CFBundleExecutable</key><string>nexus</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSLocalNetworkUsageDescription</key><string>Finds and connects to your other computers on this network.</string>
  <key>NSBonjourServices</key><array><string>_nexus._udp</string></array>
</dict></plist>
PLIST
plutil -lint "$app/Contents/Info.plist"
codesign --force --options runtime --sign "${CODESIGN_IDENTITY:--}" "$app"
codesign --verify --strict "$app"
ln -s /Applications dist/macos/Applications
dmg="dist/nexus-remote-$version-macos.dmg"
rm -f "$dmg"
hdiutil create -quiet -volname "Nexus Remote" -srcfolder dist/macos -format UDZO "$dmg"
echo "$dmg"

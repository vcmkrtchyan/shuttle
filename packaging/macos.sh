#!/bin/sh
# Builds a disk image that runs on Apple silicon and Intel, from both targets'
# release builds. Usage: macos.sh VERSION
set -eu
version=$1
cd "$(dirname "$0")/.."
work=$(mktemp -d)
app=$work/Shuttle.app/Contents
mkdir -p "$app/MacOS" "$app/Resources" dist
lipo -create -output "$app/MacOS/shuttle" \
    target/aarch64-apple-darwin/release/shuttle target/x86_64-apple-darwin/release/shuttle
cp assets/logo/app.icns assets/fonts/OFL.txt "$app/Resources"
cat > "$app/Info.plist" <<END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Shuttle</string>
    <key>CFBundleDisplayName</key><string>Shuttle</string>
    <key>CFBundleIdentifier</key><string>io.github.vcmkrtchyan.shuttle</string>
    <key>CFBundleExecutable</key><string>shuttle</string>
    <key>CFBundleIconFile</key><string>app</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>${MACOSX_DEPLOYMENT_TARGET:-11.0}</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
END
# Not signed by a known developer; Apple silicon still needs a local signature.
codesign --force --sign - "$work/Shuttle.app"
codesign --verify --strict "$work/Shuttle.app"
ln -s /Applications "$work/Applications"
hdiutil create -volname Shuttle -srcfolder "$work" -format UDZO -ov "dist/Shuttle-$version-macos-universal.dmg"
rm -rf "$work"

#!/bin/sh
# Builds HikView.app (one binary for Apple silicon and Intel) and packs it into a DMG.
# Run on macOS from the repo root: scripts/build-dmg.sh  ->  target/dmg/hikview-<version>-macos-universal.dmg
set -eu

version=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
out=target/dmg
app=$out/HikView.app

rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null
cargo build --release --target aarch64-apple-darwin
cargo build --release --target x86_64-apple-darwin

rm -rf "$out"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$out/icon.iconset" "$out/stage"
lipo -create target/aarch64-apple-darwin/release/hikview target/x86_64-apple-darwin/release/hikview \
    -output "$app/Contents/MacOS/HikView"

# the app icon, from the same .ico the Windows exe embeds
sips -s format png res/hikview.ico --out "$out/icon-256.png" >/dev/null
for size in 16 32 64 128 256; do
    sips -z $size $size "$out/icon-256.png" --out "$out/icon.iconset/icon_${size}x${size}.png" >/dev/null
done
for size in 16 32 128; do
    cp "$out/icon.iconset/icon_$((size * 2))x$((size * 2)).png" "$out/icon.iconset/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$out/icon.iconset" -o "$app/Contents/Resources/HikView.icns"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>HikView</string>
  <key>CFBundleDisplayName</key><string>HikView</string>
  <key>CFBundleIdentifier</key><string>io.github.bytefoss.HikView</string>
  <key>CFBundleExecutable</key><string>HikView</string>
  <key>CFBundleIconFile</key><string>HikView</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>10.13</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.video</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSLocalNetworkUsageDescription</key><string>HikView finds and plays the cameras and recorders on your local network.</string>
</dict>
</plist>
PLIST

# ponytail: ad-hoc signature only; a Developer ID + notarization removes Gatekeeper's warning
codesign --force --deep --sign - "$app"
codesign --verify --strict "$app"

cp -R "$app" "$out/stage/"
ln -s /Applications "$out/stage/Applications"
hdiutil create -quiet -volname "HikView $version" -srcfolder "$out/stage" -fs HFS+ -format UDZO \
    -ov "$out/hikview-$version-macos-universal.dmg"
rm -rf "$out/stage" "$out/icon.iconset" "$out/icon-256.png"
echo "$out/hikview-$version-macos-universal.dmg"

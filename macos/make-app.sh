#!/usr/bin/env bash
# Builds a universal (Apple Silicon + Intel) ezscp.app and ezscp-macos.dmg.
# Run on macOS from the repo root:  ./macos/make-app.sh
set -euo pipefail

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
OUT=dist
APP="$OUT/ezscp.app"

rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null
export MACOSX_DEPLOYMENT_TARGET=11.0
cargo build --release --locked --target aarch64-apple-darwin
cargo build --release --locked --target x86_64-apple-darwin

rm -rf "$APP" && mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
lipo -create -output "$APP/Contents/MacOS/ezscp" \
  target/aarch64-apple-darwin/release/ezscp \
  target/x86_64-apple-darwin/release/ezscp
sed "s/@VERSION@/$VERSION/g" macos/Info.plist > "$APP/Contents/Info.plist"

# Icon: render every size macOS wants from the 1024px master.
ICONSET=$(mktemp -d)/ezscp.iconset && mkdir -p "$ICONSET"
for s in 16 32 128 256 512; do
  sips -z $s $s assets/icon.png --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
  sips -z $((s*2)) $((s*2)) assets/icon.png --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/ezscp.icns"

# Ad-hoc signature: not a Developer ID, but Apple Silicon refuses to run
# binaries with no signature at all.
codesign --force --deep --sign - "$APP"

# Disk image with an Applications shortcut to drag the app onto.
STAGE=$(mktemp -d)
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
rm -f "$OUT/ezscp-macos.dmg"
hdiutil create -volname ezscp -srcfolder "$STAGE" -ov -format UDZO "$OUT/ezscp-macos.dmg" >/dev/null
echo "Built $APP and $OUT/ezscp-macos.dmg"

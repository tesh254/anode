#!/bin/bash
# Build Anode.app and a disk image for handing to people.
#
#   ./scripts/bundle-macos.sh
#       Signed for this Mac only. Good for trying the app here.
#   SIGN_IDENTITY="Developer ID Application: …" NOTARY_PROFILE=anode ./scripts/bundle-macos.sh
#       Signed and notarized for anyone to open. Create the profile once with
#       `xcrun notarytool store-credentials anode`.
set -euo pipefail
cd "$(dirname "$0")/.."
if [ "$(uname -s)" != Darwin ]; then
  echo "This script requires macOS." >&2
  exit 1
fi
identity=${SIGN_IDENTITY:--}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
build=$(git rev-list --count HEAD)

# Panic messages carry source paths, which would name whoever built this.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$PWD=anode --remap-path-prefix=$HOME=~"
target=${CARGO_TARGET_DIR:-$PWD/target}
export CARGO_TARGET_DIR="$target"
cargo build --release --locked
bundle="$target/release/Anode.app"
rm -rf "$bundle"
resources="$bundle/Contents/Resources"
mkdir -p "$bundle/Contents/MacOS" "$resources"
cp "$target/release/anode" "$bundle/Contents/MacOS/anode"
strip -x "$bundle/Contents/MacOS/anode"
if strings "$bundle/Contents/MacOS/anode" | grep -qF "$HOME/"; then
  echo "The app still contains $HOME. Not packaging it." >&2
  exit 1
fi
python3 scripts/third-party-notices.py > "$resources/Third-Party-Notices.txt"
icon_png=$(find "$target/release/build" -path '*/anode-*/out/app-icon.png' -type f -exec stat -f '%m %N' {} \; | sort -nr | head -1 | cut -d' ' -f2-)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
iconset="$work/Anode.iconset"
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" "$icon_png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  sips -z "$double" "$double" "$icon_png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$resources/Anode.icns"
# Apple allows only numbers here, so the pre-release part goes in the info text.
cat > "$bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>Anode</string>
<key>CFBundleDisplayName</key><string>Anode</string>
<key>CFBundleIdentifier</key><string>dev.anode.ide</string>
<key>CFBundleExecutable</key><string>anode</string>
<key>CFBundleIconFile</key><string>Anode</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>${version%%-*}</string>
<key>CFBundleVersion</key><string>$build</string>
<key>CFBundleGetInfoString</key><string>Anode $version</string>
<key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
<key>LSMinimumSystemVersion</key><string>12.0</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
if [ "$identity" = - ]; then
  codesign --force --options runtime --sign - "$bundle"
else
  codesign --force --options runtime --timestamp --sign "$identity" "$bundle"
fi
codesign --verify --strict "$bundle"

image="$target/release/Anode-$version-$(uname -m).dmg"
mkdir "$work/image"
cp -R "$bundle" "$work/image/"
ln -s /Applications "$work/image/Applications"
rm -f "$image"
hdiutil create -quiet -volname Anode -srcfolder "$work/image" -format UDZO "$image"
if [ "$identity" != - ]; then
  codesign --force --timestamp --sign "$identity" "$image"
fi
if [ -n "${NOTARY_PROFILE:-}" ]; then
  xcrun notarytool submit "$image" --keychain-profile "$NOTARY_PROFILE" --wait
  xcrun stapler staple "$image"
else
  echo "Not notarized: other Macs will refuse to open this without a workaround." >&2
fi
echo "$bundle"
echo "$image"

#!/bin/bash
# Have Apple approve the signed Anode.app, using the account Xcode is signed in
# to, and package the approved app. Needs no app-specific password.
#
#   SIGN_IDENTITY="Developer ID Application: … (TEAMID)" ./scripts/bundle-macos.sh
#   SIGN_IDENTITY="Developer ID Application: … (TEAMID)" ./scripts/notarize-with-xcode.sh
set -euo pipefail
cd "$(dirname "$0")/.."
identity=${SIGN_IDENTITY:?Name the Developer ID Application certificate}
team=$(sed -n 's/.*(\([A-Z0-9]\{10\}\))$/\1/p' <<<"$identity")
[ -n "$team" ] || { echo "The identity does not end in a team ID" >&2; exit 1; }
target=${CARGO_TARGET_DIR:-$PWD/target}
app="$target/release/Anode.app"
codesign --verify --strict "$app"
plist() { plutil -extract "$1" raw "$app/Contents/Info.plist"; }
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

archive="$work/Anode.xcarchive"
mkdir -p "$archive/Products/Applications"
ditto "$app" "$archive/Products/Applications/Anode.app"
head='<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict>'
cat > "$archive/Info.plist" <<PLIST
$head
<key>ApplicationProperties</key><dict>
<key>ApplicationPath</key><string>Applications/Anode.app</string>
<key>Architectures</key><array><string>$(uname -m)</string></array>
<key>CFBundleIdentifier</key><string>$(plist CFBundleIdentifier)</string>
<key>CFBundleShortVersionString</key><string>$(plist CFBundleShortVersionString)</string>
<key>CFBundleVersion</key><string>$(plist CFBundleVersion)</string>
<key>SigningIdentity</key><string>$identity</string>
<key>Team</key><string>$team</string></dict>
<key>ArchiveVersion</key><integer>2</integer>
<key>CreationDate</key><date>$(date -u +%FT%TZ)</date>
<key>Name</key><string>Anode</string><key>SchemeName</key><string>Anode</string>
</dict></plist>
PLIST
cat > "$work/options.plist" <<PLIST
$head
<key>method</key><string>developer-id</string><key>destination</key><string>upload</string>
<key>teamID</key><string>$team</string><key>signingStyle</key><string>manual</string>
<key>signingCertificate</key><string>Developer ID Application</string>
</dict></plist>
PLIST
xcodebuild -exportArchive -archivePath "$archive" -exportOptionsPlist "$work/options.plist" \
  -exportPath "$work/upload" > "$work/log" 2>&1 || { tail -20 "$work/log" >&2; exit 1; }
echo "Sent to Apple. This took two hours the first time."
until xcodebuild -exportNotarizedApp -archivePath "$archive" -exportPath "$work/approved" > "$work/log" 2>&1; do
  grep -q processing "$work/log" || { tail -20 "$work/log" >&2; exit 1; }
  sleep 30
done
spctl -a -t exec "$work/approved/Anode.app"

image="$target/release/Anode-$version-$(uname -m).dmg"
mkdir "$work/image"
ditto "$work/approved/Anode.app" "$work/image/Anode.app"
cp packaging/*.txt "$work/image/"
ln -s /Applications "$work/image/Applications"
rm -f "$image"
hdiutil create -quiet -volname "Anode $version" -srcfolder "$work/image" -format UDZO "$image"
codesign --force --timestamp --sign "$identity" "$image"
echo "$image"

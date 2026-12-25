#!/bin/bash
# Build the signed, notarized universal dmg with the manual in it, into dist-release/. See RELEASING.md.
set -euo pipefail
cd "$(dirname "$0")/.."

# Tauri reads these too: it signs the app with the identity, then notarizes and staples it with the API key.
: "${APPLE_SIGNING_IDENTITY:?}" "${APPLE_API_KEY:?}" "${APPLE_API_ISSUER:?}" "${APPLE_API_KEY_PATH:?}"

name="OSC to OS2L Bridge"
version=$(node -p 'require("./src-tauri/tauri.conf.json").version')
dmg="${name}_${version}_universal.dmg"
out="dist-release/$dmg"

tmp=$(mktemp -d)
trap 'hdiutil detach "$tmp/mnt" >/dev/null 2>&1 || true; rm -rf "$tmp"' EXIT

npx tauri build --target universal-apple-darwin

python3 -m venv "$tmp/venv"
"$tmp/venv/bin/pip" install -q ds_store mac_alias
mkdir -p dist-release
"$tmp/venv/bin/python" scripts/add-manual-to-dmg.py \
  "src-tauri/target/universal-apple-darwin/release/bundle/dmg/$dmg" "docs/manual/User Manual.pdf" "$out"

# Rewriting the dmg drops its signature, so sign and notarize the final file.
codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$out"
xcrun notarytool submit "$out" --key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" \
  --issuer "$APPLE_API_ISSUER" --wait
xcrun stapler staple "$out" # fails if notarization was rejected

# Check what a user's Mac will check.
spctl --assess --type open --context context:primary-signature --verbose "$out"
mkdir "$tmp/mnt"
hdiutil attach "$out" -readonly -nobrowse -mountpoint "$tmp/mnt" >/dev/null
app="$tmp/mnt/$name.app"
codesign --verify --deep --strict "$app"
spctl --assess --type execute --verbose "$app"
xcrun stapler validate "$app"
archs=$(lipo -archs "$app/Contents/MacOS/"*)
[[ $archs == *x86_64* && $archs == *arm64* ]] || { echo "not universal: $archs" >&2; exit 1; }
echo "OK: $out"

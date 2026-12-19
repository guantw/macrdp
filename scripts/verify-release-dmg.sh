#!/bin/bash
set -euo pipefail

output=${1:?Pass a new directory for the release assets}
bundle=${CARGO_TARGET_DIR:?Set CARGO_TARGET_DIR to the build output directory}/release/bundle
images=("$bundle"/dmg/*.dmg)
if [[ ${#images[@]} != 1 || ! -f ${images[0]} ]]; then
  echo "Expected one DMG in $bundle/dmg" >&2
  exit 1
fi
image=${images[0]}
hdiutil verify "$image"

mount=$(mktemp -d)
trap 'rmdir "$mount"' EXIT
hdiutil attach "$image" -readonly -nobrowse -mountpoint "$mount"
trap 'hdiutil detach "$mount" && rmdir "$mount"' EXIT

app="$mount/macrdp.app"
driver="$app/Contents/Resources/macrdpMicrophone.driver"
if ! git diff --no-index --quiet --no-ext-diff --no-textconv "$bundle/macos/macrdp.app" "$app"; then
  echo "The app in the DMG differs from the build output" >&2
  exit 1
fi
for item in "$app" "$driver"; do
  codesign --verify --deep --strict "$item"
  codesign --display --verbose=4 "$item" 2>&1 | grep -Fx 'Signature=adhoc'
done

plist="$app/Contents/Info.plist"
version=$(node -p 'require("./macrdp-ui/src-tauri/tauri.conf.json").version')
test "$(plutil -extract CFBundleShortVersionString raw "$plist")" = "$version"
test "$(plutil -extract LSUIElement raw "$plist")" = true
test "$(lipo -archs "$app/Contents/MacOS/macrdp-ui")" = arm64
lipo -verify_arch arm64 "$driver/Contents/MacOS/macrdpMicrophone"

mkdir "$output"
name="macrdp-$version-arm64.dmg"
cp "$image" "$output/$name"
cd "$output"
shasum -a 256 "$name" > SHA256SUMS

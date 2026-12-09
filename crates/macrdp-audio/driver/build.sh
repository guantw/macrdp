#!/bin/sh
set -eu
source_dir=$(dirname "$0")
bundle=$1
mkdir -p "$bundle/Contents/MacOS"
cp "$source_dir/Info.plist" "$bundle/Contents/Info.plist"
xcrun --sdk macosx clang -arch arm64 -arch x86_64 -mmacosx-version-min=14.0 \
    -std=c11 -O2 -fblocks -fvisibility=hidden -bundle \
    "$source_dir/microphone.c" -framework CoreAudio -framework CoreFoundation \
    -o "$bundle/Contents/MacOS/macrdpMicrophone"
codesign --force --sign "${APPLE_SIGNING_IDENTITY:--}" "$bundle"

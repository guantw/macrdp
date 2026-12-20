#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
tauri=./node_modules/.bin/tauri
action=${1:-app}
case "$action" in
    tauri)
        shift
        case "${1:-}" in
            build|bundle) ;;
            *) exec "$tauri" "$@" ;;
        esac ;;
    app|--install|--check-sign)
        export APPLE_SIGNING_IDENTITY="${APPLE_SIGNING_IDENTITY:-macrdp-dev}"
        set -- build --bundles app -- --locked ;;
    *) echo "Usage: $0 [--install | --check-sign | tauri <args>]" >&2; exit 2 ;;
esac

# Resolve the local identity once for both Tauri and the embedded driver.
# Self-signed identities are omitted by security find-identity -v.
identity=${APPLE_SIGNING_IDENTITY:-}
if [[ "$identity" == macrdp-dev || ( -z "$identity" && -z "${APPLE_CERTIFICATE:-}" ) ]]; then
    ids=$(security find-identity -p codesigning | awk '$3 == "\"macrdp-dev\"" {print $2}' | sort -u)
    if [[ "$ids" == *$'\n'* ]]; then
        echo "Multiple macrdp-dev certificates. Set APPLE_SIGNING_IDENTITY to the intended fingerprint." >&2
        exit 1
    elif [[ -n "$ids" ]]; then
        export APPLE_SIGNING_IDENTITY="$ids"
    elif [[ -n "$identity" ]] || codesign -dvv /Applications/macrdp.app 2>&1 | grep -Fxq 'Authority=macrdp-dev'; then
        echo "Missing macrdp-dev signing identity. Restore the original certificate and private key." >&2
        exit 1
    fi
fi

if [[ "$action" == --check-sign ]]; then
    if [[ "$APPLE_SIGNING_IDENTITY" != "-" ]] && ! security find-identity -p codesigning | grep -Fi -- "$APPLE_SIGNING_IDENTITY" >/dev/null; then
        echo "Signing identity not found: $APPLE_SIGNING_IDENTITY" >&2
        exit 1
    fi
    echo "Signing identity: $APPLE_SIGNING_IDENTITY"
    exit 0
fi

if [[ "$action" == --install ]]; then
    # Resolve relative paths and Cargo config in the GUI workspace before building.
    target=$(cd src-tauri && cargo metadata --locked --no-deps --format-version 1 \
        | node -p 'JSON.parse(require("fs").readFileSync(0, "utf8")).target_directory')
    export CARGO_TARGET_DIR="$target"
fi
"$tauri" "$@"
if [[ "$action" == --install ]]; then
    xcrun swift install.swift "$target/release/bundle/macos/macrdp.app" /Applications/macrdp.app
fi

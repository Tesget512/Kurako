#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TOOL="$ROOT_DIR/script/set_macos_bundle_version.sh"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/kurako-bundle-version-test.XXXXXX")"
trap 'rm -r "$WORK_DIR"' EXIT

APP_BUNDLE="$WORK_DIR/Kurako Test.app"
INFO_PLIST="$APP_BUNDLE/Contents/Info.plist"
mkdir -p "$APP_BUNDLE/Contents"
plutil -create xml1 "$INFO_PLIST"
plutil -insert CFBundleShortVersionString -string '1.2.3' "$INFO_PLIST"
plutil -insert CFBundleVersion -string '9' "$INFO_PLIST"

"$TOOL" "$APP_BUNDLE" '1.2.1' '7'

SHORT_VERSION="$(/usr/libexec/PlistBuddy \
  -c 'Print :CFBundleShortVersionString' "$INFO_PLIST")"
BUILD_NUMBER="$(/usr/libexec/PlistBuddy \
  -c 'Print :CFBundleVersion' "$INFO_PLIST")"

[[ "$SHORT_VERSION" == '1.2.1' ]]
[[ "$BUILD_NUMBER" == '7' ]]
plutil -lint "$INFO_PLIST" >/dev/null
printf 'bundle version override: %s (%s)\n' "$SHORT_VERSION" "$BUILD_NUMBER"

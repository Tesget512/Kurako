#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 3 ]]; then
  echo "usage: $0 <app-bundle> <short-version> <build-number>" >&2
  exit 2
fi

APP_BUNDLE="$1"
SHORT_VERSION="$2"
BUILD_NUMBER="$3"
INFO_PLIST="$APP_BUNDLE/Contents/Info.plist"

if [[ ! "$SHORT_VERSION" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
  echo "invalid short version: $SHORT_VERSION" >&2
  exit 2
fi
if [[ ! "$BUILD_NUMBER" =~ ^[0-9]+$ ]]; then
  echo "invalid build number: $BUILD_NUMBER" >&2
  exit 2
fi
if [[ ! -f "$INFO_PLIST" ]]; then
  echo "missing Info.plist: $INFO_PLIST" >&2
  exit 1
fi

/usr/libexec/PlistBuddy \
  -c "Set :CFBundleShortVersionString $SHORT_VERSION" \
  -c "Set :CFBundleVersion $BUILD_NUMBER" \
  "$INFO_PLIST"
plutil -lint "$INFO_PLIST" >/dev/null

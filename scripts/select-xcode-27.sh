#!/usr/bin/env bash
set -euo pipefail

APPS_DIR="${XCODE_APPLICATIONS_DIR:-/Applications}"
PLISTBUDDY="${PLISTBUDDY_BIN:-/usr/libexec/PlistBuddy}"

candidates=""
for app in "$APPS_DIR"/Xcode*.app; do
  [ -d "$app/Contents/Developer" ] || continue
  base="${app##*/}"
  case "$base" in
    Xcode[_-]27.app|Xcode[_-]27[._-]*.app)
      candidates="${candidates}${base}|${app}"$'\n'
      ;;
  esac
done

if [ -d "$APPS_DIR/Xcode.app/Contents/Developer" ] && [ -x "$PLISTBUDDY" ]; then
  ver="$("$PLISTBUDDY" -c "Print :CFBundleShortVersionString" "$APPS_DIR/Xcode.app/Contents/Info.plist" 2>/dev/null || true)"
  case "$ver" in
    27|27.*)
      candidates="${candidates}Xcode_${ver}.app|${APPS_DIR}/Xcode.app"$'\n'
      ;;
  esac
fi

LATEST_XCODE=""
if [ -n "$candidates" ]; then
  LATEST_XCODE="$(printf '%s' "$candidates" | awk '
    {
      sep = index($0, "|")
      if (sep <= 1) next
      name = substr($0, 1, sep - 1)
      path = substr($0, sep + 1)
      sub(/\.app$/, "", name)
      if (name !~ /^Xcode[_-]27([._-]|$)/) next
      sub(/^Xcode[_-]/, "", name)
      if (!match(name, /^[0-9]+(\.[0-9]+)*/)) next
      ver_str = substr(name, RSTART, RLENGTH)
      rest = tolower(substr(name, RSTART + RLENGTH))
      n = split(ver_str, v, ".")
      maj = v[1] + 0
      min = (n >= 2 ? v[2] + 0 : 0)
      pat = (n >= 3 ? v[3] + 0 : 0)
      rev = (n >= 4 ? v[4] + 0 : 0)
      if (maj != 27) next
      stage = 0
      pre = 0
      if (rest == "") {
        stage = 5
      } else {
        if (rest ~ /(^|[._-])(gm|golden[_-]?master)([._-]|[0-9]|$)/) stage = 4
        else if (rest ~ /(^|[._-])(rc|release[_-]?candidate)([._-]|[0-9]|$)/) stage = 3
        else if (rest ~ /(^|[._-])(beta|b[0-9]+)([._-]|[0-9]|$)/) stage = 2
        else if (rest ~ /(^|[._-])(alpha|dp|preview)([._-]|[0-9]|$)/) stage = 1
        pre = 1
        if (match(rest, /[0-9]+/)) pre = substr(rest, RSTART, RLENGTH) + 0
      }
      printf "%06d|%06d|%06d|%06d|%d|%06d|%s\n", maj, min, pat, rev, stage, pre, path
    }
  ' | LC_ALL=C sort -t'|' -k1,1n -k2,2n -k3,3n -k4,4n -k5,5n -k6,6n | tail -n 1 | cut -d'|' -f7- || true)"
fi

if [ -z "$LATEST_XCODE" ]; then
  echo "::warning::未找到 Xcode 27.x，回退到最新可用 Xcode" >&2
  ls -d "$APPS_DIR"/Xcode*.app >&2 2>/dev/null || true
  LATEST_XCODE="$(ls -d "$APPS_DIR"/Xcode*.app 2>/dev/null | sort -V | tail -n 1)"
  [ -n "$LATEST_XCODE" ] || { echo "::error::未找到任何 Xcode" >&2; exit 1; }
fi

echo "Selected Xcode: $LATEST_XCODE"
sudo xcode-select -s "$LATEST_XCODE/Contents/Developer"
xcodebuild -version
SDKS_OUTPUT="$(xcodebuild -showsdks)"
printf '%s\n' "$SDKS_OUTPUT"

if ! printf '%s\n' "$SDKS_OUTPUT" | grep -Eq -- '-sdk iphoneos27(\.[0-9]+)*([[:space:]]|$)'; then
  echo "::warning::已切换至 $LATEST_XCODE，SDK 不是 iphoneos27，继续构建" >&2
fi
if ! printf '%s\n' "$SDKS_OUTPUT" | grep -Eq -- '-sdk iphoneos27\.[1-9][0-9]*(\.[0-9]+)*([[:space:]]|$)'; then
  echo "::warning::当前仅检测到 iphoneos27.0 SDK（iOS 27.1+ 折痕观察代码需要 iphoneos27.1+）"
fi

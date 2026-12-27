#!/usr/bin/env bash
# release-mac.sh — build, package (.dmg + Sparkle .zip), optionally notarize,
# checksum (SHA-256), and publish the Atlas macOS app for a release tag.
#
# Usage:
#   scripts/release-mac.sh [options] <tag>
#
# Examples:
#   DEVELOPMENT_TEAM=ABCDE12345 scripts/release-mac.sh v0.6.0
#   DEVELOPMENT_TEAM=ABCDE12345 scripts/release-mac.sh --arch arm64 --skip-upload v0.6.0
#   scripts/release-mac.sh --adhoc --arch arm64 v0.6.0-local
#
# Options:
#   --arch <universal|arm64>    Target architecture slice(s) (default: universal)
#   --volname <name>            Mounted DMG volume name (default: "Atlas")
#   --out-dir <dir>             Directory for final artifacts (default: dist/mac)
#   --notary-profile <profile>  notarytool keychain profile (default: atlas-notary)
#   --skip-notarize             Skip Apple notarization & stapling
#   --skip-appcast              Skip Sparkle appcast.xml (always skipped for arm64)
#   --skip-upload               Keep artifacts in --out-dir; do not upload to GitHub
#   --adhoc                     Local ad-hoc build (implies --skip-notarize
#                               --skip-appcast --skip-upload; no DEVELOPMENT_TEAM)
#   -h, --help                  Show this help and exit
#
# Prerequisites (for signed releases):
#   - Xcode + xcodegen (`brew install xcodegen`)
#   - A "Developer ID Application" certificate in the keychain
#     (Xcode > Settings > Accounts > Manage Certificates)
#   - Notarization credentials stored once per Mac (unless --skip-notarize):
#       xcrun notarytool store-credentials atlas-notary
#   - Sparkle EdDSA private key in the keychain (unless --skip-appcast);
#     its public half is SUPublicEDKey in app/Mac/Info.plist
#   - GitHub CLI (`gh`) authenticated with release write access (unless --skip-upload)
#
# Environment variables:
#   DEVELOPMENT_TEAM   Apple Developer Team ID (required unless --adhoc)
#   NOTARY_PROFILE     Keychain profile for notarytool (default: atlas-notary)
#   ATLAS_MAC_ARCH     Default for --arch (default: universal)
#   DMG_VOLNAME        Default for --volname (default: Atlas)
#   GITHUB_REPO        Release repo slug (defaults to gh repository on upload)
set -euo pipefail
IFS=$'\n\t'

usage() {
  sed -n '2,40p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
  echo "error: $*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || die "required tool '$1' not found in PATH"
}

ARCH=${ATLAS_MAC_ARCH:-universal}
VOLNAME=${DMG_VOLNAME:-Atlas}
OUT_DIR="dist/mac"
PROFILE=${NOTARY_PROFILE:-atlas-notary}
GITHUB_REPO=${GITHUB_REPO:-}
SKIP_NOTARIZE=0
SKIP_APPCAST=0
SKIP_UPLOAD=0
ADHOC=0
TAG=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --arch)
      [[ $# -ge 2 ]] || die "--arch requires a value (universal or arm64)"
      ARCH=$2
      shift 2
      ;;
    --volname)
      [[ $# -ge 2 ]] || die "--volname requires a value"
      VOLNAME=$2
      shift 2
      ;;
    --out-dir)
      [[ $# -ge 2 ]] || die "--out-dir requires a value"
      OUT_DIR=$2
      shift 2
      ;;
    --notary-profile)
      [[ $# -ge 2 ]] || die "--notary-profile requires a value"
      PROFILE=$2
      shift 2
      ;;
    --skip-notarize)
      SKIP_NOTARIZE=1
      shift
      ;;
    --skip-appcast)
      SKIP_APPCAST=1
      shift
      ;;
    --skip-upload)
      SKIP_UPLOAD=1
      shift
      ;;
    --adhoc)
      ADHOC=1
      SKIP_NOTARIZE=1
      SKIP_APPCAST=1
      SKIP_UPLOAD=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      break
      ;;
    -*)
      die "unknown option: $1 (run with --help for usage)"
      ;;
    *)
      [[ -z "$TAG" ]] || die "unexpected extra argument: $1"
      TAG=$1
      shift
      ;;
  esac
done

[[ -n "$TAG" ]] || { usage >&2; exit 1; }
[[ "$ARCH" == "universal" || "$ARCH" == "arm64" ]] || die "--arch must be 'universal' or 'arm64' (got '$ARCH')"

if [[ "$ADHOC" -eq 0 ]]; then
  TEAM=${DEVELOPMENT_TEAM:-}
  [[ -n "$TEAM" ]] || die "set DEVELOPMENT_TEAM to your Apple team ID (or pass --adhoc for a local build)"
fi

# Preflight checks
[[ "$(uname -s)" == "Darwin" ]] || die "release-mac.sh must be run on macOS"
need_cmd xcodebuild
need_cmd xcodegen
need_cmd ditto
need_cmd hdiutil
need_cmd shasum
need_cmd codesign
need_cmd lipo
if [[ "$SKIP_NOTARIZE" -eq 0 ]]; then
  need_cmd xcrun
fi
if [[ "$SKIP_UPLOAD" -eq 0 ]]; then
  need_cmd gh
fi

ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=$(mktemp -d "${TMPDIR:-/tmp}/atlas-release-mac.XXXXXX")
cleanup() {
  rm -rf "$WORK"
}
trap cleanup EXIT

cd "$ROOT"
# Match the repository gh would use for uploads, including a fork. Keep
# offline packaging independent of gh when there is no explicit override.
if [[ -z "$GITHUB_REPO" && "$SKIP_UPLOAD" -eq 0 ]]; then
  GITHUB_REPO=$(gh repo view --json nameWithOwner --jq .nameWithOwner)
  [[ -n "$GITHUB_REPO" ]] || die "could not resolve GitHub repository"
fi
GITHUB_REPO=${GITHUB_REPO:-luka-loehr/atlas}
mkdir -p "$OUT_DIR"

echo "› generate Xcode project"
(cd app && xcodegen generate -q)

if [[ "$ARCH" == "universal" ]]; then
  XCODE_ARCHS="arm64 x86_64"
else
  XCODE_ARCHS="arm64"
fi

echo "› archive ($ARCH: $XCODE_ARCHS)"
ARCHIVE_ARGS=(
  -project app/Atlas.xcodeproj
  -scheme Atlas
  -destination 'generic/platform=macOS'
  -derivedDataPath build-mac
  -configuration Release
  ARCHS="$XCODE_ARCHS"
  ONLY_ACTIVE_ARCH=NO
  archive
  -archivePath "$WORK/Atlas.xcarchive"
  -quiet
)
if [[ "$ADHOC" -eq 1 ]]; then
  ARCHIVE_ARGS+=(CODE_SIGN_IDENTITY="-" CODE_SIGNING_REQUIRED=NO CODE_SIGNING_ALLOWED=NO)
else
  ARCHIVE_ARGS+=(-allowProvisioningUpdates DEVELOPMENT_TEAM="$TEAM")
fi
xcodebuild "${ARCHIVE_ARGS[@]}"

if [[ "$ADHOC" -eq 1 ]]; then
  echo "› prepare ad-hoc app bundle"
  mkdir -p "$WORK/export"
  ditto "$WORK/Atlas.xcarchive/Products/Applications/Atlas.app" "$WORK/export/Atlas.app"
  codesign --force --deep --sign - "$WORK/export/Atlas.app"
else
  echo "› export & sign with Developer ID"
  cat > "$WORK/export.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>method</key><string>developer-id</string>
  <key>teamID</key><string>$TEAM</string>
  <key>signingStyle</key><string>automatic</string>
</dict></plist>
PLIST
  xcodebuild -exportArchive -archivePath "$WORK/Atlas.xcarchive" -exportOptionsPlist "$WORK/export.plist" \
    -exportPath "$WORK/export" -allowProvisioningUpdates -quiet
fi

APP="$WORK/export/Atlas.app"
[[ -d "$APP" ]] || die "expected app bundle missing at $APP"

echo "› verify code signature & architectures"
codesign --verify --deep --strict --verbose=2 "$APP"
BUILT_ARCHS=$(lipo -archs "$APP/Contents/MacOS/Atlas")
echo "  slices: $BUILT_ARCHS"
if [[ "$ARCH" == "universal" ]]; then
  [[ "$BUILT_ARCHS" == *"arm64"* && "$BUILT_ARCHS" == *"x86_64"* ]] \
    || die "expected universal binary (arm64 + x86_64), got: $BUILT_ARCHS"
else
  [[ "$BUILT_ARCHS" == *"arm64"* ]] || die "expected arm64 slice, got: $BUILT_ARCHS"
fi

if [[ "$SKIP_NOTARIZE" -eq 0 ]]; then
  echo "› notarize Atlas.app (may take a few minutes)"
  ditto -c -k --keepParent "$APP" "$WORK/notarize-app.zip"
  xcrun notarytool submit "$WORK/notarize-app.zip" --keychain-profile "$PROFILE" --wait
  xcrun stapler staple "$APP"
  xcrun stapler validate "$APP"
else
  echo "› skipping Atlas.app notarization (--skip-notarize)"
fi

VERSION=$(defaults read "$APP/Contents/Info.plist" CFBundleShortVersionString)
ARCHIVE_BASENAME="Atlas-$VERSION-$ARCH"

echo "› package Sparkle .zip"
mkdir -p "$WORK/updates"
ZIP="$WORK/updates/$ARCHIVE_BASENAME.zip"
ditto -c -k --sequesterRsrc --keepParent "$APP" "$ZIP"

echo "› package .dmg (volname: $VOLNAME)"
DMG_STAGE="$WORK/dmg-stage"
mkdir -p "$DMG_STAGE"
ditto "$APP" "$DMG_STAGE/Atlas.app"
ln -s /Applications "$DMG_STAGE/Applications"

DMG="$WORK/$ARCHIVE_BASENAME.dmg"
hdiutil create \
  -volname "$VOLNAME" \
  -srcfolder "$DMG_STAGE" \
  -ov \
  -format UDZO \
  -imagekey zlib-level=9 \
  "$DMG" >/dev/null

if [[ "$SKIP_NOTARIZE" -eq 0 ]]; then
  echo "› notarize & staple .dmg"
  xcrun notarytool submit "$DMG" --keychain-profile "$PROFILE" --wait
  xcrun stapler staple "$DMG"
  xcrun stapler validate "$DMG"
else
  echo "› skipping .dmg notarization (--skip-notarize)"
fi

# Sparkle has one feed URL for both Intel and Apple silicon. An arm64-only
# upload must never replace the universal update with an Intel-incompatible ZIP.
APPCAST=""
if [[ "$ARCH" == arm64 ]]; then
  echo "› arm64 packages are direct downloads. Only universal builds update appcast.xml."
elif [[ "$SKIP_APPCAST" -eq 0 ]]; then
  echo "› generate Sparkle appcast.xml"
  BIN="build-mac/SourcePackages/artifacts/sparkle/Sparkle/bin"
  [[ -x "$BIN/generate_appcast" ]] || die "Sparkle tools missing at $BIN: build the Mac app once to fetch packages"
  "$BIN/generate_appcast" \
    --download-url-prefix "https://github.com/$GITHUB_REPO/releases/download/$TAG/" \
    --link "https://github.com/$GITHUB_REPO/releases/tag/$TAG" \
    "$WORK/updates"
  APPCAST="$WORK/updates/appcast.xml"
  [[ -s "$APPCAST" ]] || die "Sparkle did not generate appcast.xml"
else
  echo "› skipping Sparkle appcast (--skip-appcast)"
fi

echo "› write artifacts & SHA-256 checksums to $OUT_DIR"
FINAL_DMG="$OUT_DIR/$ARCHIVE_BASENAME.dmg"
FINAL_ZIP="$OUT_DIR/$ARCHIVE_BASENAME.zip"
cp -f "$DMG" "$FINAL_DMG"
cp -f "$ZIP" "$FINAL_ZIP"
(
  cd "$OUT_DIR"
  shasum -a 256 "$(basename "$FINAL_DMG")" > "$(basename "$FINAL_DMG").sha256"
  shasum -a 256 "$(basename "$FINAL_ZIP")" > "$(basename "$FINAL_ZIP").sha256"
)
FINAL_DMG_SHA="$FINAL_DMG.sha256"
FINAL_ZIP_SHA="$FINAL_ZIP.sha256"

UPLOAD_FILES=("$FINAL_DMG" "$FINAL_DMG_SHA" "$FINAL_ZIP" "$FINAL_ZIP_SHA")
if [[ -n "$APPCAST" && -f "$APPCAST" ]]; then
  cp -f "$APPCAST" "$OUT_DIR/appcast.xml"
  UPLOAD_FILES+=("$OUT_DIR/appcast.xml")
fi

echo "  dmg:    $FINAL_DMG"
echo "  sha256: $(cat "$FINAL_DMG_SHA")"
echo "  zip:    $FINAL_ZIP"
echo "  sha256: $(cat "$FINAL_ZIP_SHA")"

if [[ "$SKIP_UPLOAD" -eq 0 ]]; then
  echo "› upload release assets to GitHub tag $TAG"
  gh release upload "$TAG" "${UPLOAD_FILES[@]}" --repo "$GITHUB_REPO" --clobber
  echo "✓ Atlas $VERSION ($ARCH) published to $TAG"
else
  echo "✓ Atlas $VERSION ($ARCH) packaged in $OUT_DIR (upload skipped)"
fi

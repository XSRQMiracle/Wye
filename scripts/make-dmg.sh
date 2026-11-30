#!/usr/bin/env bash
# Build the Wye disk image from an already signed Wye.app, sign it, and write
# SHA256SUMS.txt for every release asset in the output directory.
#
# Usage: scripts/make-dmg.sh [options] <Wye.app>
#
# Options:
#   --out DIR             Output directory (default dist/).
#   --version VER         Version in the file name (default: workspace version).
#   --arch LABEL          Architecture label in the file name (default universal).
#   --identity NAME       Signing identity for the dmg (default "Wye Self-Signed";
#                         "-" leaves the dmg unsigned). A Developer ID identity
#                         also notarizes and staples the dmg.
#   --p12 FILE            PKCS#12 file holding the identity (temporary keychain).
#   --password-env VAR    Environment variable with the .p12 password
#                         (default WYE_SIGN_P12_PASSWORD).
#   --no-notarize         Developer ID: sign the dmg without notarizing it.
#
# Output: <out>/Wye_<ver>_macos_<arch>.dmg (volume name "同频", containing
# Wye.app and a link to /Applications) and <out>/SHA256SUMS.txt.
set -euo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
SCRIPTS="$REPO/scripts"

OUT="$REPO/dist"
VERSION=""
ARCH="universal"
VOLNAME="同频"
SIGN_ARGS=()
APP=""

die() { echo "error: $*" >&2; exit 1; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --out) OUT=${2:?--out needs a value}; shift 2 ;;
    --version) VERSION=${2:?--version needs a value}; shift 2 ;;
    --arch) ARCH=${2:?--arch needs a value}; shift 2 ;;
    --identity|--p12|--password-env) SIGN_ARGS+=("$1" "${2:?$1 needs a value}"); shift 2 ;;
    --no-notarize) SIGN_ARGS+=("$1"); shift ;;
    -h|--help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    -*) die "unknown option $1" ;;
    *) [[ -z "$APP" ]] || die "only one app bundle expected"; APP=${1%/}; shift ;;
  esac
done
[[ -n "$APP" ]] || die "usage: $0 [options] <Wye.app>"
[[ -f "$APP/Contents/Info.plist" ]] || die "$APP is not an app bundle"
codesign --verify --strict "$APP" 2>/dev/null || die "$APP is not validly signed; run scripts/sign-macos.sh first"
[[ -n "$VERSION" ]] || VERSION=$("$SCRIPTS/version.sh")

mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd -P)
DMG="$OUT/Wye_${VERSION}_macos_${ARCH}.dmg"

STAGE=$(mktemp -d "${TMPDIR:-/tmp}/wye-dmg.XXXXXX")
trap 'rm -rf "$STAGE"' EXIT INT TERM

# ditto keeps the code signature, extended attributes and symlinks intact.
ditto "$APP" "$STAGE/Wye.app"
ln -s /Applications "$STAGE/Applications"

rm -f "$DMG"
# hdiutil occasionally fails with "Resource busy" on CI runners; retry a few times.
for attempt in 1 2 3 4 5; do
  if hdiutil create -volname "$VOLNAME" -srcfolder "$STAGE" -fs HFS+ -format ULMO -ov "$DMG"; then
    break
  fi
  [[ $attempt -lt 5 ]] || die "hdiutil create failed"
  echo "hdiutil create failed (attempt $attempt), retrying..." >&2
  sleep $((attempt * 3))
done

"$SCRIPTS/sign-macos.sh" ${SIGN_ARGS[@]+"${SIGN_ARGS[@]}"} "$DMG"

hdiutil verify "$DMG" >/dev/null

# Checksums of every asset of this version (dmg, app archive, ...).
(
  cd "$OUT"
  shopt -s nullglob
  assets=("Wye_${VERSION}_"*)
  shasum -a 256 "${assets[@]}" > SHA256SUMS.txt
)

echo "Created $DMG"
echo "Checksums in $OUT/SHA256SUMS.txt:"
sed 's/^/  /' "$OUT/SHA256SUMS.txt"

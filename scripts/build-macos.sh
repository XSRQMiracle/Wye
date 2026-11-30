#!/usr/bin/env bash
# Build, sign and package Wye for macOS.
#
#   1. npm ci in ui/ (Tauri runs the frontend build hook)
#   2. cargo tauri build --target universal-apple-darwin --bundles app
#   3. sign Wye.app (scripts/sign-macos.sh; notarize with a Developer ID)
#   4. Wye_<ver>_macos_<arch>.app.tar.gz
#   5. Wye_<ver>_macos_<arch>.dmg + SHA256SUMS.txt (scripts/make-dmg.sh)
#
# Usage: scripts/build-macos.sh [options]
#
# Options:
#   --identity NAME       Signing identity (default "Wye Self-Signed"; "-" = ad-hoc;
#                         "Developer ID Application: ..." = Developer ID + notarization).
#   --p12 FILE            PKCS#12 file holding the identity (imported into a temporary
#                         keychain that is deleted afterwards).
#   --password-env VAR    Environment variable with the .p12 password
#                         (default WYE_SIGN_P12_PASSWORD).
#   --no-notarize         Developer ID: sign without notarizing.
#   --no-universal        Build for the native architecture only (quick local tests).
#   --skip-build          Do not build; sign and package the existing bundle.
#   --entitlements FILE   Entitlements for the app (default crates/wye-app/Entitlements.plist).
#   --app PATH            Package this Wye.app instead of the one under target/.
#   --out DIR             Output directory (default dist/).
#
# Requires tauri-cli 2.12.6 (`cargo install tauri-cli --version 2.12.6 --locked`).
set -euo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
SCRIPTS="$REPO/scripts"
APP_CRATE="$REPO/crates/wye-app"
TAURI_CLI_VERSION="2.12.6"

UNIVERSAL=1
SKIP_BUILD=0
APP=""
OUT="$REPO/dist"
SIGN_ARGS=()
ENT_ARGS=()

die() { echo "error: $*" >&2; exit 1; }
warn() {
  echo "warning: $*" >&2
  if [[ -n "${GITHUB_ACTIONS:-}" ]]; then echo "::warning::$*"; fi
}
step() { echo; echo "==> $*"; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --identity|--p12|--password-env) SIGN_ARGS+=("$1" "${2:?$1 needs a value}"); shift 2 ;;
    --no-notarize) SIGN_ARGS+=("$1"); shift ;;
    --entitlements) ENT_ARGS=(--entitlements "${2:?--entitlements needs a value}"); shift 2 ;;
    --no-universal) UNIVERSAL=0; shift ;;
    --skip-build) SKIP_BUILD=1; shift ;;
    --app) APP=${2:?--app needs a value}; APP=${APP%/}; shift 2 ;;
    --out) OUT=${2:?--out needs a value}; shift 2 ;;
    -h|--help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument $1" ;;
  esac
done

[[ "$(uname -s)" == Darwin ]] || die "macOS only"
VERSION=$("$SCRIPTS/version.sh")

if [[ $UNIVERSAL == 1 ]]; then
  ARCH=universal
  TARGET_ARGS=(--target universal-apple-darwin)
  BUNDLE_SUBDIR=universal-apple-darwin/release
else
  case "$(uname -m)" in
    arm64) ARCH=aarch64 ;;
    *) ARCH=$(uname -m) ;;
  esac
  TARGET_ARGS=()
  BUNDLE_SUBDIR=release
fi
TARGET_DIR=${CARGO_TARGET_DIR:-$REPO/target}
[[ -n "$APP" ]] || APP="$TARGET_DIR/$BUNDLE_SUBDIR/bundle/macos/Wye.app"

echo "Wye $VERSION, macOS $ARCH"

if [[ $SKIP_BUILD == 0 ]]; then
  step "Installing frontend dependencies"
  (cd "$REPO/ui" && npm ci)

  step "Building Wye.app"
  [[ -f "$APP_CRATE/tauri.conf.json" ]] || die "$APP_CRATE/tauri.conf.json not found"
  cargo tauri --version >/dev/null 2>&1 ||
    die "tauri-cli not found; install it with: cargo install tauri-cli --version $TAURI_CLI_VERSION --locked"
  have=$(cargo tauri --version | awk '{print $NF}')
  [[ "$have" == "$TAURI_CLI_VERSION" ]] || warn "tauri-cli $have found, $TAURI_CLI_VERSION expected"
  if [[ $UNIVERSAL == 1 ]] && command -v rustup >/dev/null; then
    installed=$(rustup target list --installed)
    for t in aarch64-apple-darwin x86_64-apple-darwin; do
      grep -qx "$t" <<<"$installed" || rustup target add "$t"
    done
  fi
  # Tauri only produces an ad-hoc signed bundle here; the real signature (and
  # notarization) is applied by sign-macos.sh so that both certificate types go
  # through the same inside-out signing and verification. Hide any Apple
  # credentials from the bundler so it does not sign or notarize on its own.
  (cd "$REPO" &&
    env -u APPLE_CERTIFICATE -u APPLE_CERTIFICATE_PASSWORD -u APPLE_ID -u APPLE_PASSWORD \
      -u APPLE_TEAM_ID -u APPLE_API_KEY -u APPLE_API_ISSUER -u APPLE_API_KEY_PATH \
      APPLE_SIGNING_IDENTITY=- \
      cargo tauri build ${TARGET_ARGS[@]+"${TARGET_ARGS[@]}"} --bundles app)
fi

[[ -d "$APP" ]] || die "app bundle not found: $APP"

mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd -P)
STAGE=$(mktemp -d "$OUT/.wye-release.XXXXXX")
trap 'rm -rf "$STAGE"' EXIT

step "Signing $(basename "$APP")"
"$SCRIPTS/sign-macos.sh" ${SIGN_ARGS[@]+"${SIGN_ARGS[@]}"} ${ENT_ARGS[@]+"${ENT_ARGS[@]}"} "$APP"

step "Archiving the app"
TARBALL="$STAGE/Wye_${VERSION}_macos_${ARCH}.app.tar.gz"
COPYFILE_DISABLE=1 tar -czf "$TARBALL" -C "$(dirname "$APP")" "$(basename "$APP")"
echo "Created $TARBALL"

step "Building the disk image"
"$SCRIPTS/make-dmg.sh" ${SIGN_ARGS[@]+"${SIGN_ARGS[@]}"} --out "$STAGE" --version "$VERSION" --arch "$ARCH" "$APP"

mv -f "$STAGE"/Wye_* "$OUT/"
(
  cd "$OUT"
  shasum -a 256 "Wye_${VERSION}_"* > "$STAGE/SHA256SUMS.txt"
)
mv -f "$STAGE/SHA256SUMS.txt" "$OUT/"
step "Done"
ls -l "$OUT"

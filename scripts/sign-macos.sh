#!/usr/bin/env bash
# Code-sign Wye.app bundles and .dmg images (and notarize them with a Developer ID).
#
# Usage: scripts/sign-macos.sh [options] <Wye.app|image.dmg>...
#   Paths are processed in the order given.
#
# Options:
#   --identity NAME       Signing identity (default "Wye Self-Signed").
#                           "Wye Self-Signed"                 fixed self-signed certificate, no timestamp
#                           "Developer ID Application: ..."   Developer ID, secure timestamp, notarization
#                           "-"                               ad-hoc signature (permissions are not kept
#                                                             across updates; avoid for releases)
#   --p12 FILE            Import the identity from this PKCS#12 file into a temporary keychain
#                         that is deleted on exit. Without it the identity is looked up in the
#                         user's existing keychains.
#   --password-env VAR    Environment variable holding the .p12 password
#                         (default WYE_SIGN_P12_PASSWORD).
#   --entitlements FILE   Entitlements for the app (default crates/wye-app/Entitlements.plist).
#   --no-notarize         With a Developer ID identity: sign only, skip notarization.
#
# Notarization (Developer ID only) uses an App Store Connect API key from the
# environment: APPLE_API_KEY (key id), APPLE_API_ISSUER (issuer id) and
# APPLE_API_KEY_PATH (path to the AuthKey_<id>.p8 file). Both the .app and the
# .dmg are notarized and stapled.
#
# Bundles are signed from the inside out (nested code first, then the app) with
# the hardened runtime, never with --deep.
set -euo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)

IDENTITY="Wye Self-Signed"
P12=""
PW_ENV="WYE_SIGN_P12_PASSWORD"
ENTITLEMENTS="$REPO/crates/wye-app/Entitlements.plist"
NOTARIZE=1
TARGETS=()

die() { echo "error: $*" >&2; exit 1; }
warn() {
  echo "warning: $*" >&2
  if [[ -n "${GITHUB_ACTIONS:-}" ]]; then echo "::warning::$*"; fi
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --identity) IDENTITY=${2:?--identity needs a value}; shift 2 ;;
    --p12) P12=${2:?--p12 needs a value}; shift 2 ;;
    --password-env) PW_ENV=${2:?--password-env needs a value}; shift 2 ;;
    --entitlements) ENTITLEMENTS=${2:?--entitlements needs a value}; shift 2 ;;
    --no-notarize) NOTARIZE=0; shift ;;
    -h|--help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    --) shift; TARGETS+=("$@"); break ;;
    -*) die "unknown option $1" ;;
    *) TARGETS+=("$1"); shift ;;
  esac
done
[[ ${#TARGETS[@]} -gt 0 ]] || die "nothing to sign (pass a .app and/or a .dmg)"

case "$IDENTITY" in
  -) MODE=adhoc ;;
  "Developer ID Application"*) MODE=devid ;;
  *) MODE=selfsigned ;;
esac

if [[ $MODE == devid && $NOTARIZE == 1 ]]; then
  for v in APPLE_API_KEY APPLE_API_ISSUER APPLE_API_KEY_PATH; do
    [[ -n "${!v:-}" ]] || die "$v is not set (needed for notarization; pass --no-notarize to only sign)"
  done
  [[ -f "$APPLE_API_KEY_PATH" ]] || die "APPLE_API_KEY_PATH does not point to a file"
fi

# ---------------------------------------------------------------------------
# Temporary keychain
# ---------------------------------------------------------------------------
WORK=$(mktemp -d "${TMPDIR:-/tmp}/wye-sign.XXXXXX")
KEYCHAIN=""
ORIG_SEARCH_LIST=$(security list-keychains -d user)

cleanup() {
  if [[ -n "$KEYCHAIN" ]]; then
    security delete-keychain "$KEYCHAIN" >/dev/null 2>&1 || true
    # `create-keychain` may add the new keychain to the user's search list;
    # put the original list back so nothing is left behind.
    if [[ "$(security list-keychains -d user)" != "$ORIG_SEARCH_LIST" ]]; then
      eval "set -- $ORIG_SEARCH_LIST"
      security list-keychains -d user -s "$@" >/dev/null 2>&1 || true
    fi
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

SIGN_ID=$IDENTITY
KEYCHAIN_ARGS=()
if [[ -n "$P12" && $MODE != adhoc ]]; then
  [[ -f "$P12" ]] || die "p12 file not found: $P12"
  [[ -n "${!PW_ENV+x}" ]] || die "environment variable $PW_ENV (the .p12 password) is not set"
  KEYCHAIN="$WORK/wye-sign.keychain-db"
  KC_PW=$(openssl rand -hex 24)
  security create-keychain -p "$KC_PW" "$KEYCHAIN"
  security set-keychain-settings -lut 21600 "$KEYCHAIN"
  security unlock-keychain -p "$KC_PW" "$KEYCHAIN"
  security import "$P12" -k "$KEYCHAIN" -f pkcs12 -P "${!PW_ENV}" \
    -T /usr/bin/codesign -T /usr/bin/security >/dev/null
  # Let codesign use the key without a GUI prompt.
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$KC_PW" "$KEYCHAIN" >/dev/null
  # A self-signed certificate is not trusted, so `find-identity -v` would hide it;
  # list all identities and pick ours by name. Signing by SHA-1 hash avoids any
  # ambiguity with identities of the same name in other keychains.
  SIGN_ID=$(security find-identity -p codesigning "$KEYCHAIN" |
    grep -F "\"$IDENTITY" | head -n1 | awk '{print $2}') || true
  if [[ -z "$SIGN_ID" ]]; then
    security find-identity -p codesigning "$KEYCHAIN" >&2 || true
    die "identity \"$IDENTITY\" not found in $P12"
  fi
  KEYCHAIN_ARGS=(--keychain "$KEYCHAIN")
  echo "Imported \"$IDENTITY\" ($SIGN_ID) into a temporary keychain"
elif [[ -n "$P12" ]]; then
  warn "--p12 is ignored for an ad-hoc signature"
fi

if [[ $MODE == adhoc ]]; then
  warn "ad-hoc signature: macOS will ask for audio-capture and microphone permission again after every update"
fi

TS_ARGS=(--timestamp=none)
[[ $MODE == devid ]] && TS_ARGS=(--timestamp)

cs() { codesign --force ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} "${TS_ARGS[@]}" -s "$SIGN_ID" "$@"; }

# ---------------------------------------------------------------------------
# Notarization
# ---------------------------------------------------------------------------
notarize() { # <file to submit>
  local file=$1 out id status
  echo "Submitting $(basename "$file") for notarization..."
  out=$(xcrun notarytool submit "$file" --key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" \
    --issuer "$APPLE_API_ISSUER" --wait --timeout 30m --output-format json) || {
    echo "$out" >&2
    die "notarytool submit failed"
  }
  id=$(plutil -extract id raw -o - - <<<"$out" 2>/dev/null || true)
  status=$(plutil -extract status raw -o - - <<<"$out" 2>/dev/null || true)
  echo "Notarization $id: $status"
  if [[ "$status" != "Accepted" ]]; then
    [[ -n "$id" ]] && xcrun notarytool log "$id" --key "$APPLE_API_KEY_PATH" \
      --key-id "$APPLE_API_KEY" --issuer "$APPLE_API_ISSUER" >&2 || true
    die "notarization of $(basename "$file") was not accepted ($status)"
  fi
}

# ---------------------------------------------------------------------------
# App bundle
# ---------------------------------------------------------------------------
is_macho() { file -b "$1" | grep -q 'Mach-O'; }

sign_app() {
  local app=${1%/}
  [[ -f "$app/Contents/Info.plist" ]] || die "$app is not an app bundle"
  [[ -f "$ENTITLEMENTS" ]] || die "entitlements file not found: $ENTITLEMENTS"
  local main_exe
  main_exe=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$app/Contents/Info.plist")

  # Nested code, deepest first: bundles (frameworks, helper apps, XPC services,
  # plug-ins) and loose Mach-O files (dylibs, helper tools). The main executable
  # is sealed by signing the app itself.
  local nested=() p
  while IFS= read -r p; do
    [[ "$p" == "$app/Contents/MacOS/$main_exe" ]] && continue
    if [[ -d "$p" ]]; then
      case "$p" in *.framework|*.app|*.xpc|*.appex|*.plugin|*.bundle) nested+=("$p") ;; esac
    elif [[ -f "$p" && ! -L "$p" ]] && is_macho "$p"; then
      nested+=("$p")
    fi
  done < <(find "$app/Contents" -mindepth 1 \( -path "$app/Contents/_CodeSignature" -prune \) -o -print |
    awk -F/ '{ print NF "\t" $0 }' | sort -rn -k1,1 | cut -f2-)

  for p in ${nested[@]+"${nested[@]}"}; do
    echo "Signing nested ${p#"$app"/}"
    cs --options runtime "$p"
  done

  echo "Signing $(basename "$app") with \"$IDENTITY\""
  cs --options runtime --entitlements "$ENTITLEMENTS" "$app"

  codesign --verify --strict --deep --verbose=2 "$app"

  local dr
  dr=$(codesign -d -r- "$app" 2>&1 | grep -E '^(designated|# designated)' || true)
  echo "codesign -dr- $(basename "$app"):"
  echo "  $dr"
  case $MODE in
    selfsigned)
      [[ "$dr" == *"certificate leaf"* && "$dr" != *cdhash* ]] ||
        die "expected a certificate-leaf designated requirement without cdhash"
      ;;
    devid)
      [[ "$dr" == *"anchor apple generic"* ]] || die "expected an Apple-anchored designated requirement"
      ;;
  esac

  if [[ $MODE == devid && $NOTARIZE == 1 ]]; then
    local zip="$WORK/$(basename "$app" .app).zip"
    ditto -c -k --keepParent "$app" "$zip"
    notarize "$zip"
    xcrun stapler staple "$app"
    xcrun stapler validate "$app"
    spctl -a -vv -t exec "$app"
  fi
}

# ---------------------------------------------------------------------------
# Disk image
# ---------------------------------------------------------------------------
sign_dmg() {
  local dmg=$1
  [[ -f "$dmg" ]] || die "dmg not found: $dmg"
  if [[ $MODE == adhoc ]]; then
    echo "Not signing $(basename "$dmg") (ad-hoc signatures on disk images carry no identity)"
    return
  fi
  echo "Signing $(basename "$dmg") with \"$IDENTITY\""
  cs "$dmg"
  codesign --verify --strict --verbose=2 "$dmg"
  if [[ $MODE == devid && $NOTARIZE == 1 ]]; then
    notarize "$dmg"
    xcrun stapler staple "$dmg"
    xcrun stapler validate "$dmg"
    spctl -a -vv -t open --context context:primary-signature "$dmg"
  fi
}

for t in "${TARGETS[@]}"; do
  case "${t%/}" in
    *.app) sign_app "$t" ;;
    *.dmg) sign_dmg "$t" ;;
    *) die "don't know how to sign $t (expected .app or .dmg)" ;;
  esac
done

#!/usr/bin/env bash
# Generate the fixed self-signed code-signing identity used to sign Wye releases
# when no paid Apple Developer account is available.
#
# Why a fixed certificate: macOS privacy permissions (system audio recording,
# microphone) are bound to the app's designated requirement. An ad-hoc signature
# yields a cdhash-based requirement that changes with every build, so users would
# have to grant permissions again after each update. Signing every release with
# the SAME certificate yields `identifier "io.github.xsrqmiracle.wye" and
# certificate leaf = H"..."`, which stays stable across versions.
#
# Generate it ONCE, back it up, and store it in GitHub secrets. Generating a new
# one later changes the designated requirement for every user.
#
# Usage: scripts/gen-selfsigned-cert.sh <output-dir>
#   The output directory must be outside the repository (keys are never committed).
#   Set WYE_SIGN_P12_PASSWORD to choose the .p12 password; otherwise a random one
#   is generated and written next to the .p12.
set -euo pipefail

CN="Wye Self-Signed"
DAYS=3650

die() { echo "error: $*" >&2; exit 1; }

[[ $# -eq 1 ]] || die "usage: $0 <output-dir>   (a directory outside the repository)"
command -v openssl >/dev/null || die "openssl not found"

OUT_ARG=$1
[[ "$OUT_ARG" = /* ]] || OUT_ARG="$PWD/$OUT_ARG"

# Resolve the nearest existing ancestor so the check happens before anything
# is created on disk.
ANCESTOR=$OUT_ARG
while [[ ! -d "$ANCESTOR" ]]; do ANCESTOR=$(dirname "$ANCESTOR"); done
ANCESTOR=$(cd "$ANCESTOR" && pwd -P)

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
case "$ANCESTOR/" in
  "$REPO"/*) die "refusing to write keys inside the repository ($REPO); choose a directory outside it" ;;
esac
if git -C "$ANCESTOR" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  die "refusing to write keys inside a git working tree ($ANCESTOR); choose a directory outside it"
fi

mkdir -p "$OUT_ARG"
OUT=$(cd "$OUT_ARG" && pwd -P)

KEY="$OUT/wye.key"
CRT="$OUT/wye.crt"
P12="$OUT/wye.p12"
P12_B64="$OUT/wye.p12.base64"
PW_FILE="$OUT/wye.p12.password"
for f in "$KEY" "$CRT" "$P12"; do
  [[ -e "$f" ]] && die "$f already exists; the signing certificate must stay fixed, refusing to overwrite"
done

umask 077

if [[ -n "${WYE_SIGN_P12_PASSWORD:-}" ]]; then
  PW=$WYE_SIGN_P12_PASSWORD
else
  PW=$(openssl rand -base64 24 | tr -d '/+=' | cut -c1-24)
fi
printf '%s' "$PW" > "$PW_FILE"

CFG=$(mktemp "${TMPDIR:-/tmp}/wye-cert.XXXXXX")
trap 'rm -f "$CFG"' EXIT
cat > "$CFG" <<EOF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $CN
[ext]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
subjectKeyIdentifier = hash
EOF

openssl req -x509 -newkey rsa:2048 -nodes -days "$DAYS" -sha256 \
  -config "$CFG" -keyout "$KEY" -out "$CRT" 2>/dev/null

# macOS `security import` cannot read the AES/PBKDF2 PKCS#12 that OpenSSL 3+
# writes by default; use the widely compatible SHA1/3DES encoding.
openssl pkcs12 -export -inkey "$KEY" -in "$CRT" -name "$CN" \
  -keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES -macalg sha1 \
  -out "$P12" -passout "file:$PW_FILE"

base64 < "$P12" | tr -d '\n' > "$P12_B64"

FP=$(openssl x509 -in "$CRT" -noout -fingerprint -sha1 | sed 's/.*=//; s/://g')

cat <<EOF

Generated the Wye self-signed code-signing identity in $OUT:
  wye.key              private key (keep secret, back up offline)
  wye.crt              certificate (CN="$CN", codeSigning EKU, valid $DAYS days)
  wye.p12              PKCS#12 bundle for codesign
  wye.p12.base64       base64 of wye.p12 (for the GitHub secret)
  wye.p12.password     .p12 password
  SHA-1 fingerprint:   $FP

Store them as GitHub Actions secrets of the repository:
  gh secret set WYE_SIGN_P12          < "$P12_B64"
  gh secret set WYE_SIGN_P12_PASSWORD < "$PW_FILE"
(or paste the file contents in Settings > Secrets and variables > Actions).

Sign locally with:
  WYE_SIGN_P12_PASSWORD="\$(cat '$PW_FILE')" scripts/build-macos.sh --p12 '$P12'

Never commit these files. Keep a backup: a new certificate changes the app's
designated requirement and every user would have to grant permissions again.
EOF

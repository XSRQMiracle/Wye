#!/usr/bin/env bash
# Print the workspace version (from [workspace.package] in Cargo.toml).
#
# Usage: scripts/version.sh                 print the version
#        scripts/version.sh --check-tag TAG  also fail unless TAG is "v<version>"
#
# When crates/wye-app/tauri.conf.json pins its own "version", it must match too.
set -euo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
die() { echo "error: $*" >&2; exit 1; }

VERSION=$(awk '
  /^\[/ { in_ws = ($0 == "[workspace.package]") }
  in_ws && /^version[[:space:]]*=/ { gsub(/.*=[[:space:]]*"|".*/, ""); print; exit }
' "$REPO/Cargo.toml")
[[ -n "$VERSION" ]] || die "no version in [workspace.package] of Cargo.toml"

CONF="$REPO/crates/wye-app/tauri.conf.json"
if [[ -f "$CONF" ]]; then
  CONF_VERSION=$(plutil -extract version raw -o - "$CONF" 2>/dev/null ||
    python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("version",""))' "$CONF" 2>/dev/null || true)
  # Tauri falls back to the crate version when "version" is absent; it may also
  # point at a package.json file instead of holding a literal version.
  if [[ "$CONF_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+ && "$CONF_VERSION" != "$VERSION" ]]; then
    die "tauri.conf.json version $CONF_VERSION differs from workspace version $VERSION"
  fi
fi

if [[ "${1:-}" == "--check-tag" ]]; then
  TAG=${2:?--check-tag needs a tag}
  [[ "$TAG" == "v$VERSION" ]] || die "tag $TAG does not match workspace version $VERSION (expected v$VERSION)"
fi

echo "$VERSION"

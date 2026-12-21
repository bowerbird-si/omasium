#!/usr/bin/env bash
set -euo pipefail
cd "${1:?directory containing the rendered PKGBUILD}"
if grep -q SKIP PKGBUILD; then
  echo 'Render release checksums before generating .SRCINFO' >&2
  exit 1
fi
tmp=$(mktemp .SRCINFO.XXXXXX)
trap 'rm -f "$tmp"' EXIT
# Published metadata must be independent of the build host.
OMASIUM_MEDIA_ENGINE=${OMASIUM_MEDIA_ENGINE:-stock} makepkg --printsrcinfo > "$tmp"
chmod 644 "$tmp"
mv "$tmp" .SRCINFO

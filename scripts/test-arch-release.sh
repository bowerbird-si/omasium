#!/usr/bin/env bash
set -euo pipefail

unset OMASIUM_MEDIA_ENGINE
dist=$(mktemp -d)
trap 'rm -rf "$dist"' EXIT
for version in 0.2.0-alpha.1 0.2.0; do
  for arch in x86_64 aarch64; do
    echo "$arch" > "$dist/omasium-$version-linux-$arch.tar.zst"
  done
  scripts/render-pkgbuild.sh "$version" "$dist"
  scripts/generate-srcinfo.sh "$dist"
  for arch in x86_64 aarch64; do
    file="omasium-$version-linux-$arch.tar.zst"
    grep -Fq "v$version/$file" "$dist/.SRCINFO"
    grep -Fq "sha256sums_$arch = $(sha256sum "$dist/$file" | cut -d' ' -f1)" "$dist/.SRCINFO"
  done
  source "$dist/PKGBUILD"
  if [[ $version == *-* ]]; then
    alpha="$epoch:$pkgver-$pkgrel"
  else
    stable="$epoch:$pkgver-$pkgrel"
  fi
done
[[ $(_installed_engine "$dist/missing") == stock ]]
echo '{"engine_source":null}' > "$dist/manifest"
[[ $(_installed_engine "$dist/manifest") == stock ]]
echo '{"engine_source":{"url":"https://github.com/magnetite-browser/magnetite-cef/releases/download/160.1.0/cef.tar.bz2"}}' > "$dist/manifest"
[[ $(_installed_engine "$dist/manifest") == magnetite ]]
OMASIUM_MEDIA_ENGINE=magnetite scripts/generate-srcinfo.sh "$dist"
for arch in x86_64 aarch64; do
  [[ $(grep -c "sha256sums_${arch} =" "$dist/.SRCINFO") == 2 ]]
  [[ $(grep -c "source_${arch} = https://github.com/magnetite-browser/" "$dist/.SRCINFO") == 1 ]]
done
grep -q 'makedepends = ffmpeg' "$dist/.SRCINFO"
scripts/generate-srcinfo.sh "$dist"
if grep -q 'magnetite-browser' "$dist/.SRCINFO"; then
  echo 'The stock recipe unexpectedly includes an optional engine' >&2
  exit 1
fi
[[ $(vercmp "$alpha" "$stable") == -1 ]]
[[ $(vercmp 0.2.0.alpha.1-1 "$stable") == -1 ]]
# This recipe and a downstream copy need the same epoch for users to
# receive the next release in either direction.
[[ $(vercmp "$stable" "1:0.2.0-1") == 0 ]]
[[ $(vercmp "$stable" "1:0.2.0-2") == -1 ]]
[[ $(vercmp "1:0.2.0-2" "1:0.2.1-1") == -1 ]]
[[ $(vercmp "1:0.2.0-1" "0.2.1-1") == 1 ]]
if [[ -n ${OMASIUM_DOWNSTREAM_VERSION:-} ]]; then
  if [[ $(vercmp "$stable" "$OMASIUM_DOWNSTREAM_VERSION") == 1 ]]; then
    echo "Switching from $stable to $OMASIUM_DOWNSTREAM_VERSION would require a downgrade" >&2
    exit 1
  fi
fi

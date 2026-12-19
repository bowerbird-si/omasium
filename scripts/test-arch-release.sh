#!/usr/bin/env bash
set -euo pipefail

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
[[ $(vercmp "$alpha" "$stable") == -1 ]]
[[ $(vercmp 0.2.0.alpha.1-1 "$stable") == -1 ]]

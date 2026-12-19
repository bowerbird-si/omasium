#!/usr/bin/env bash
set -euo pipefail

version=${1:?version}
dist=${2:-release-assets}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z][a-zA-Z0-9.]*)?$ ]] || exit 2
# Arch compares an attached alphabetic suffix below the bare release.
pkgver=${version/-/}
checksum() {
  sha256sum "$dist/omasium-$version-linux-$1.tar.zst" | cut -d' ' -f1
}
x86=$(checksum x86_64)
arm=$(checksum aarch64)
sed -e "s/^pkgver=.*/pkgver=$pkgver/" \
    -e "s/^_tagver=.*/_tagver=$version/" \
    -e "s/^sha256sums_x86_64=.*/sha256sums_x86_64=('$x86')/" \
    -e "s/^sha256sums_aarch64=.*/sha256sums_aarch64=('$arm')/" \
    packaging/arch/PKGBUILD > "$dist/PKGBUILD"

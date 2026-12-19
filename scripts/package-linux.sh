#!/usr/bin/env bash
set -euo pipefail

version=${1:?version}
arch=${2:?architecture}
dist=${3:-dist}
case "$arch" in
  x86_64) export NFPM_ARCH=amd64 ;;
  aarch64) export NFPM_ARCH=arm64 ;;
  *) exit 2 ;;
esac
# Both dpkg and RPM sort a tilde before the final version.
export NFPM_VERSION="${version/-/\~}"
name="omasium-$version-linux-$arch"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tar --zstd -xf "$dist/$name.tar.zst" -C "$tmp"
config="$PWD/packaging/nfpm.yaml"
cp -R packaging/ubuntu "$tmp/$name/ubuntu"
dist=$(realpath "$dist")
cd "$tmp/$name"
for format in deb rpm; do
  nfpm package --config "$config" --packager "$format" --target "$dist/$name.$format"
done

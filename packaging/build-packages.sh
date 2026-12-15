#!/usr/bin/env bash
# Builds the .deb and .rpm in containers from a git ref, then installs each
# package in clean containers and checks that every library symbol resolves.
#
#   packaging/build-packages.sh [git-ref]        (default: HEAD)
#
# Environment:
#   BLOBDROP_CLIENT_ID  application (client) ID for the built-in sign-in.
#                       Without it the packages only offer "use my own app registration".
#   OUT                 output directory (default: <repo>/dist)
#   ENGINE              container command (default: docker; podman works too)
#
# The binary is built once on Ubuntu 24.04 (the oldest supported base:
# GTK 4.14, libadwaita 1.5, glibc 2.39) and packaged for both formats.
set -euo pipefail

ref=${1:-HEAD}
repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
manifest=$(git -C "$repo" show "$ref:Cargo.toml")
version=$(sed -n 's/^version = "\(.*\)"/\1/p' <<<"$manifest" | head -n1)
rust=$(sed -n 's/^rust-version = "\(.*\)"/\1/p' <<<"$manifest" | head -n1)
pkgver=$(git -C "$repo" show "$ref:packaging/arch/PKGBUILD" | sed -n 's/^pkgver=//p')
if [ "$pkgver" != "$version" ]; then
    echo "error: PKGBUILD pkgver $pkgver does not match Cargo version $version" >&2
    exit 1
fi
out=${OUT:-$repo/dist}
engine=${ENGINE:-docker}
build_image=${BUILD_IMAGE:-ubuntu:24.04}
rpm_image=fedora:latest

if [ -z "${BLOBDROP_CLIENT_ID:-}" ]; then
    echo "warning: BLOBDROP_CLIENT_ID is not set; the packages will have no built-in sign-in" >&2
fi

mkdir -p "$out"
rm -rf "$out/stage"
tarball="blobdrop-$version.tar.gz"
git -C "$repo" archive --format=tar.gz --prefix="blobdrop-$version/" -o "$out/$tarball" "$ref"
echo "source: $out/$tarball ($(git -C "$repo" rev-parse --short "$ref"))"
sum=$(sha256sum "$out/$tarball" | cut -d' ' -f1)
git -C "$repo" show "$ref:packaging/arch/PKGBUILD" \
    | sed "s/^sha256sums=.*/sha256sums=('$sum')/" > "$out/PKGBUILD"

ids="$(id -u):$(id -g)"
run() {
    local image=$1 script=$2
    $engine run --rm --network host \
        -e BLOBDROP_CLIENT_ID="${BLOBDROP_CLIENT_ID:-}" -e VERSION="$version" -e RUST_VERSION="$rust" -e OWNER="$ids" \
        -v "$out:/out" "$image" \
        bash -c "set -e; mkdir -p /build; tar -xzf /out/$tarball -C /build; cd /build/blobdrop-$version; bash $script"
}

run "$build_image" packaging/deb/build.sh
run "$rpm_image" packaging/rpm/build.sh

for image in ubuntu:24.04 debian:trixie; do
    $engine run --rm --network host -v "$out:/out:ro" "$image" bash -c "
        set -e
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq >/dev/null
        apt-get install -y -qq /out/blobdrop_${version}-1_amd64.deb >/dev/null
        LD_BIND_NOW=1 blobdrop --help >/dev/null
        echo '$image: installed, all symbols resolve'"
done
$engine run --rm --network host -v "$out:/out:ro" "$rpm_image" bash -c "
    set -e
    dnf -y -q install /out/blobdrop-${version}-1.x86_64.rpm >/dev/null
    LD_BIND_NOW=1 blobdrop --help >/dev/null
    echo '$rpm_image: installed, all symbols resolve'"

rm -rf "$out/stage"
(cd "$out" && sha256sum "$tarball" "blobdrop_${version}-1_amd64.deb" "blobdrop-${version}-1.x86_64.rpm" > SHA256SUMS)
echo "done:"
ls -l "$out"

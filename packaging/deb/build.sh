#!/usr/bin/env bash
# Runs inside a Debian/Ubuntu container from the unpacked source tree
# (see ../build-packages.sh). Builds the binary, stages the install tree in
# /out/stage for the rpm step, and writes /out/blobdrop_<version>-1_amd64.deb.
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
    build-essential pkg-config curl ca-certificates dpkg-dev \
    libgtk-4-dev libadwaita-1-dev >/dev/null

curl --proto '=https' --tlsv1.2 -sSf -o /tmp/rustup-init \
    https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init
chmod +x /tmp/rustup-init
/tmp/rustup-init -y -q --profile minimal --default-toolchain "$RUST_VERSION"
. "$HOME/.cargo/env"

cargo build --release --locked -p blobdrop
if [ -n "${BLOBDROP_CLIENT_ID:-}" ] && ! grep -q -F "$BLOBDROP_CLIENT_ID" target/release/blobdrop; then
    echo "error: BLOBDROP_CLIENT_ID is set but the binary does not contain it" >&2
    exit 1
fi

app=io.github.danieltylerreece.Blobdrop
stage=/out/stage
rm -rf "$stage"
install -Dm755 target/release/blobdrop "$stage/usr/bin/blobdrop"
strip --strip-unneeded "$stage/usr/bin/blobdrop"
install -Dm644 "data/$app.desktop" "$stage/usr/share/applications/$app.desktop"
install -Dm644 "data/icons/$app.svg" "$stage/usr/share/icons/hicolor/scalable/apps/$app.svg"
install -Dm644 LICENSE "$stage/usr/share/licenses/blobdrop/LICENSE"

root=/tmp/debroot
rm -rf "$root"
cp -a "$stage" "$root"
rm -rf "$root/usr/share/licenses"
install -Dm644 LICENSE "$root/usr/share/doc/blobdrop/copyright"

# dpkg-shlibdeps reads the package name from debian/control.
mkdir -p /tmp/shlibs/debian
printf 'Source: blobdrop\n\nPackage: blobdrop\nArchitecture: amd64\n' > /tmp/shlibs/debian/control
depends=$(cd /tmp/shlibs && dpkg-shlibdeps -O "$root/usr/bin/blobdrop" | sed -n 's/^shlibs:Depends=//p')

mkdir -p "$root/DEBIAN"
cat > "$root/DEBIAN/control" <<EOF
Package: blobdrop
Version: $VERSION-1
Architecture: amd64
Maintainer: Tyler Reece <261867060+DanielTylerReece@users.noreply.github.com>
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Depends: $depends, ca-certificates
Suggests: gnome-keyring
Section: net
Priority: optional
Homepage: https://github.com/DanielTylerReece/blobdrop
Description: Upload files to Azure Blob Storage and share a public link
 Blobdrop uploads files dropped on its window to an Azure Blob Storage
 container and copies a public download link. It signs in with a Microsoft
 work or school account and lists, downloads, re-tiers and deletes the
 files it manages.
EOF

dpkg-deb --build --root-owner-group "$root" "/out/blobdrop_${VERSION}-1_amd64.deb" >/dev/null
dpkg-deb --info "/out/blobdrop_${VERSION}-1_amd64.deb" | sed -n '/Depends/p'
chown -R "$OWNER" /out

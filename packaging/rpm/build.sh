#!/usr/bin/env bash
# Runs inside a Fedora container from the unpacked source tree after
# ../deb/build.sh has staged the install tree in /out/stage.
set -euo pipefail

dnf -y -q install rpm-build >/dev/null
rpmbuild -bb packaging/rpm/blobdrop.spec \
    --define "pkg_version $VERSION" \
    --define "_sourcedir /out/stage" \
    --define "_rpmdir /tmp/rpms" \
    --define "_build_id_links none" >/dev/null
cp /tmp/rpms/x86_64/blobdrop-"$VERSION"-1.x86_64.rpm /out/
rpm -qp --requires "/out/blobdrop-$VERSION-1.x86_64.rpm" | grep -v '^rpmlib'
chown -R "$OWNER" /out

# Packages the binary built by ../deb/build.sh (staged in _sourcedir); see
# ../build-packages.sh. Library requirements come from rpm's automatic
# soname dependencies, so the package installs on Fedora and openSUSE alike.
%global debug_package %{nil}
%global __strip /bin/true

Name:           blobdrop
Version:        %{pkg_version}
Release:        1
Summary:        Upload files to Azure Blob Storage and share a public link
License:        AGPL-3.0-or-later
URL:            https://github.com/DanielTylerReece/blobdrop
Requires:       ca-certificates

%description
Blobdrop uploads files dropped on its window to an Azure Blob Storage
container and copies a public download link. It signs in with a Microsoft
work or school account and lists, downloads, re-tiers and deletes the
files it manages.

%install
cp -a %{_sourcedir}/usr %{buildroot}/

%files
%license %{_datadir}/licenses/blobdrop/LICENSE
%{_bindir}/blobdrop
%{_datadir}/applications/io.github.danieltylerreece.Blobdrop.desktop
%{_datadir}/icons/hicolor/scalable/apps/io.github.danieltylerreece.Blobdrop.svg

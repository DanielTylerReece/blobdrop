# Blobdrop

Desktop uploader for Azure Blob Storage. Files dropped on the window are uploaded to a configured container, and a public download link is copied to the clipboard.

Rust, GTK4, libadwaita. Linux only.

**Status:** 0.1.0, first release.

## Behaviour

- Sign-in uses the Microsoft account in the browser. The storage account and container are chosen in Preferences.
- All uploads are public. The container uses Blob-level anonymous access: blobs are readable by URL, and the container cannot be listed.
- By default each upload is stored under a random 8-character folder, for example `q7Rk2mXa/report.pdf`, so links cannot be guessed from the file name. With the folder turned off, a name that is already taken gets a number: `report (1).pdf`.
- The access tier is chosen per file: Hot, Cool or Cold. Archive is not supported, because an archived blob cannot be read until it is rehydrated.
- Files are uploaded as block blobs. Block size and the number of parallel blocks are configurable.

## Azure requirements

- An Entra app registration: public client, multitenant, redirect URI `http://localhost`. Its client ID is read from `BLOBDROP_CLIENT_ID` at build time. A build without it asks for a tenant ID and client ID on the first-run screen.
- The Storage Blob Data Contributor role on the storage account. Preferences can assign it to the signed-in user if that user is allowed to assign roles.

## Install

Packages are attached to each GitHub release:

- `.deb` for Debian 13 and Ubuntu 24.04 or later
- `.rpm` for Fedora
- `PKGBUILD` for Arch Linux, built with the release's source tarball

## Build

```
cargo build --release
cargo test
```

The GTK application requires GTK 4.14 and libadwaita 1.5 or later. `packaging/build-packages.sh` builds the `.deb` and `.rpm` in containers.

## License

AGPL-3.0-or-later. See `LICENSE`.

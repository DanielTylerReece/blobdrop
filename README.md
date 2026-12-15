# Blobdrop

Desktop uploader for Azure Blob Storage. Files dropped on the window are uploaded to a configured container, and a public download link is copied to the clipboard.

Rust, GTK4, libadwaita. Linux only.

**Status:** in development. The core library (settings, naming, block uploads) is complete with tests; sign-in and the UI are in progress.

## Behaviour

- Sign-in uses the Microsoft account in the browser. The storage account and container are chosen in Preferences.
- All uploads are public. The container uses Blob-level anonymous access: blobs are readable by URL, and the container cannot be listed.
- Each upload is stored under a random 8-character prefix, for example `drop/q7Rk2mXa/report.pdf`.
- The access tier is chosen per file: Hot, Cool or Cold. Archive is not supported, because an archived blob cannot be read until it is rehydrated.
- Files are uploaded as block blobs. Block size and the number of parallel blocks are configurable.

## Azure requirements

- An Entra app registration: public client, multitenant, redirect URI `http://localhost`. Its client ID is read from `BLOBDROP_CLIENT_ID` at build time. A build without it asks for a tenant ID and client ID on the first-run screen.
- The Storage Blob Data Contributor role on the storage account. Preferences can assign it to the signed-in user if that user is allowed to assign roles.

## Build

```
cargo build --release
cargo test
```

The GTK application requires GTK 4 and libadwaita 1.7 or later.

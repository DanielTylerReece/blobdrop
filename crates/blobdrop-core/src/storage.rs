//! Data plane: block uploads, listing, tier changes, deletes and downloads.

use crate::auth::Auth;
use crate::model::Tier;
use crate::upload::{BlockSink, CommitOptions, SinkError};
use azure_core::credentials::TokenCredential;
use azure_core::error::ErrorKind;
use azure_core::http::{Etag, Url};
use azure_core::time::OffsetDateTime;
use azure_storage_blob::models::{
    AccessTier, BlockBlobClientCommitBlockListOptions, BlockLookupList,
};
use azure_storage_blob::{BlobContainerClient, BlobServiceClient, BlockBlobClient};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures::{Stream, TryStreamExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct StorageError(pub String);

impl From<azure_core::Error> for StorageError {
    fn from(e: azure_core::Error) -> Self {
        let code = match e.kind() {
            ErrorKind::HttpResponse { error_code, .. } => error_code.clone(),
            _ => None,
        };
        StorageError(describe(&e.to_string(), code.as_deref()))
    }
}

/// The text between `<name>` and `</name>`, if both are there.
fn tag<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let start = text.find(&open)? + open.len();
    let len = text[start..].find(&format!("</{name}>"))?;
    Some(&text[start..start + len])
}

fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// `<Code>` and `<Message>` from a storage service XML error body, as "Code: Message".
/// Only the message's first line is kept (the rest is the request ID and time).
pub fn xml_error(text: &str) -> Option<String> {
    let code = unescape_xml(tag(text, "Code")?.trim());
    if code.is_empty() {
        return None;
    }
    let message = tag(text, "Message")
        .map(|m| unescape_xml(m.lines().next().unwrap_or("").trim()))
        .filter(|m| !m.is_empty());
    Some(match message {
        Some(m) => format!("{code}: {m}"),
        None => code,
    })
}

/// Plain error text: the XML code and message when the body has them, else the text,
/// prefixed with the `x-ms-error-code` header when the text does not already carry it.
fn describe(text: &str, code: Option<&str>) -> String {
    if let Some(m) = xml_error(text) {
        return m;
    }
    match code {
        Some(c) if !c.is_empty() && !text.contains(c) => format!("{c}: {text}"),
        _ => text.to_string(),
    }
}

/// `.<file name>.<8 random chars>.blobdrop-part` next to `dest`: hidden, and unique so it
/// never collides with a sibling or another download of the same name.
fn part_path(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Keep the whole name within the usual 255-byte limit.
    let mut cut = name.len().min(200);
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    let file = format!(
        ".{}.{}.blobdrop-part",
        &name[..cut],
        crate::naming::random_folder()
    );
    match dest.parent() {
        Some(dir) => dir.join(file),
        None => PathBuf::from(file),
    }
}

/// Writes `body` to a fresh temporary file beside `dest`, then renames it into place.
/// On any error the temporary file is removed and `dest` is left untouched.
async fn save_stream<S, E>(mut body: S, dest: &Path) -> Result<u64, StorageError>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    StorageError: From<E>,
{
    let io = |e: std::io::Error| StorageError(format!("{}: {e}", dest.display()));
    let part = part_path(dest);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .await
        .map_err(io)?;
    let written = async {
        let mut n = 0u64;
        while let Some(chunk) = body.try_next().await? {
            file.write_all(&chunk).await.map_err(io)?;
            n += chunk.len() as u64;
        }
        file.flush().await.map_err(io)?;
        file.sync_all().await.map_err(io)?;
        Ok::<_, StorageError>(n)
    }
    .await;
    drop(file);
    let result = match written {
        Ok(n) => tokio::fs::rename(&part, dest).await.map(|_| n).map_err(io),
        Err(e) => Err(e),
    };
    if result.is_err() {
        let _ = tokio::fs::remove_file(&part).await;
    }
    result
}

impl StorageError {
    /// The signed-in user lacks a data role (Storage Blob Data Contributor).
    pub fn is_missing_role(&self) -> bool {
        self.0.contains("AuthorizationPermissionMismatch")
    }
}

/// How a listed blob's tier is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobTier {
    Online(Tier),
    Archive,
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BlobEntry {
    pub name: String,
    pub size: u64,
    pub tier: BlobTier,
    pub last_modified: Option<OffsetDateTime>,
}

fn tier_from(t: Option<&AccessTier>) -> BlobTier {
    match t {
        Some(AccessTier::Hot) => BlobTier::Online(Tier::Hot),
        Some(AccessTier::Cool) => BlobTier::Online(Tier::Cool),
        Some(AccessTier::Cold) => BlobTier::Online(Tier::Cold),
        Some(AccessTier::Archive) => BlobTier::Archive,
        _ => BlobTier::Unknown,
    }
}

fn tier_to(t: Tier) -> AccessTier {
    match t {
        Tier::Hot => AccessTier::Hot,
        Tier::Cool => AccessTier::Cool,
        Tier::Cold => AccessTier::Cold,
    }
}

pub struct Storage {
    service: BlobServiceClient,
}

impl Storage {
    pub fn new(account: &str, auth: Arc<Auth>) -> Result<Self, StorageError> {
        let url = Url::parse(&format!("https://{account}.blob.core.windows.net/"))
            .map_err(|e| StorageError(e.to_string()))?;
        let cred: Arc<dyn TokenCredential> = auth;
        Ok(Self {
            service: BlobServiceClient::new(url, Some(cred), None)?,
        })
    }

    fn container(&self, name: &str) -> BlobContainerClient {
        self.service.blob_container_client(name)
    }

    pub async fn list(&self, container: &str) -> Result<Vec<BlobEntry>, StorageError> {
        let mut pager = self.container(container).list_blobs(None)?;
        let mut out = Vec::new();
        while let Some(item) = pager.try_next().await? {
            let props = item.properties.as_ref();
            out.push(BlobEntry {
                name: item.name.clone().unwrap_or_default(),
                size: props.and_then(|p| p.content_length).unwrap_or(0),
                tier: tier_from(props.and_then(|p| p.access_tier.as_ref())),
                last_modified: props.and_then(|p| p.last_modified),
            });
        }
        Ok(out)
    }

    pub fn sink(&self, container: &str, blob: &str) -> AzureSink {
        AzureSink {
            blob: self
                .container(container)
                .blob_client(blob)
                .block_blob_client(),
        }
    }

    pub async fn set_tier(
        &self,
        container: &str,
        blob: &str,
        tier: Tier,
    ) -> Result<(), StorageError> {
        self.container(container)
            .blob_client(blob)
            .set_tier(tier_to(tier), None)
            .await?;
        Ok(())
    }

    pub async fn delete(&self, container: &str, blob: &str) -> Result<(), StorageError> {
        self.container(container)
            .blob_client(blob)
            .delete(None)
            .await?;
        Ok(())
    }

    /// Streams the blob to `dest` through a hidden temporary file, renamed when complete.
    pub async fn download(
        &self,
        container: &str,
        blob: &str,
        dest: &Path,
    ) -> Result<u64, StorageError> {
        let resp = self
            .container(container)
            .blob_client(blob)
            .download(None)
            .await?;
        save_stream(resp.body, dest).await
    }
}

pub struct AzureSink {
    blob: BlockBlobClient,
}

fn raw_id(id: &str) -> Result<Vec<u8>, SinkError> {
    STANDARD
        .decode(id)
        .map_err(|e| SinkError(format!("bad block id: {e}")))
}

impl BlockSink for AzureSink {
    async fn stage(&self, block_id: String, data: Bytes) -> Result<(), SinkError> {
        let id = raw_id(&block_id)?;
        let len = data.len() as u64;
        self.blob
            .stage_block(&id, len, data.into(), None)
            .await
            .map(|_| ())
            .map_err(|e| SinkError(StorageError::from(e).0))
    }

    async fn commit(&self, block_ids: Vec<String>, opts: CommitOptions) -> Result<(), SinkError> {
        let latest = block_ids
            .iter()
            .map(|i| raw_id(i))
            .collect::<Result<Vec<_>, _>>()?;
        let list = BlockLookupList {
            committed: None,
            latest: Some(latest),
            uncommitted: None,
        };
        let options = BlockBlobClientCommitBlockListOptions {
            tier: Some(tier_to(opts.tier)),
            blob_content_type: Some(opts.content_type),
            blob_content_disposition: opts.content_disposition,
            // Never replace a blob that already exists: the service answers 409 BlobAlreadyExists.
            if_none_match: Some(Etag::from("*")),
            ..Default::default()
        };
        let body = list
            .try_into()
            .map_err(|e: azure_core::Error| SinkError(StorageError::from(e).0))?;
        self.blob
            .commit_block_list(body, Some(options))
            .await
            .map(|_| ())
            .map_err(|e| SinkError(StorageError::from(e).0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers_map_both_ways() {
        for t in Tier::ALL {
            assert_eq!(tier_from(Some(&tier_to(t))), BlobTier::Online(t));
        }
        assert_eq!(tier_from(Some(&AccessTier::Archive)), BlobTier::Archive);
        assert_eq!(tier_from(None), BlobTier::Unknown);
    }

    #[test]
    fn engine_ids_decode_to_raw_bytes() {
        assert_eq!(
            raw_id(&crate::blocks::block_id(7)).unwrap(),
            b"blk0000000007"
        );
        assert!(raw_id("not base64!").is_err());
    }

    #[test]
    fn missing_role_is_recognised() {
        assert!(StorageError("403 AuthorizationPermissionMismatch".into()).is_missing_role());
        assert!(!StorageError("404 BlobNotFound".into()).is_missing_role());
    }

    const CONFLICT: &str = "409: \u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?><Error>\
        <Code>BlobAlreadyExists</Code><Message>The specified blob already exists.\n\
        RequestId:0f1e\nTime:2026-12-14T10:00:00.0000000Z</Message></Error>";

    #[test]
    fn xml_error_bodies_become_code_and_message() {
        assert_eq!(
            xml_error(CONFLICT).as_deref(),
            Some("BlobAlreadyExists: The specified blob already exists.")
        );
        assert_eq!(
            xml_error("<Error><Code>X</Code><Message>a &amp; b &lt;c&gt; &quot;d&quot; &apos;e&apos;</Message></Error>")
                .as_deref(),
            Some("X: a & b <c> \"d\" 'e'")
        );
        assert_eq!(
            xml_error("<Error><Code>OnlyCode</Code></Error>").as_deref(),
            Some("OnlyCode")
        );
        assert_eq!(xml_error("403 Forbidden"), None);
        assert_eq!(xml_error("<Error><Code></Code></Error>"), None);
    }

    #[test]
    fn error_text_prefers_the_xml_then_the_header_code() {
        assert_eq!(
            describe(CONFLICT, Some("BlobAlreadyExists")),
            "BlobAlreadyExists: The specified blob already exists."
        );
        assert_eq!(describe("404", Some("BlobNotFound")), "BlobNotFound: 404");
        assert_eq!(
            describe("409 BlobBeingRehydrated", Some("BlobBeingRehydrated")),
            "409 BlobBeingRehydrated"
        );
        assert_eq!(describe("timed out", None), "timed out");
        let e = azure_core::Error::with_message(azure_core::error::ErrorKind::Io, CONFLICT);
        assert_eq!(
            StorageError::from(e).0,
            "BlobAlreadyExists: The specified blob already exists."
        );
    }

    #[test]
    fn part_files_are_hidden_unique_siblings() {
        let dest = Path::new("/d/report.pdf");
        let a = part_path(dest);
        assert_eq!(a.parent(), Some(Path::new("/d")));
        let name = a.file_name().unwrap().to_str().unwrap();
        let middle = name
            .strip_prefix(".report.pdf.")
            .and_then(|r| r.strip_suffix(".blobdrop-part"))
            .unwrap();
        assert_eq!(middle.len(), 8);
        assert!(middle.bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_ne!(a, part_path(dest));
        assert_eq!(
            part_path(Path::new("bare.txt")).parent(),
            Some(Path::new(""))
        );
        let long = format!("/d/{}", "é".repeat(200));
        let p = part_path(Path::new(&long));
        assert!(p.file_name().unwrap().len() <= 255);
    }

    fn chunks(
        parts: Vec<Result<&'static [u8], &'static str>>,
    ) -> impl futures::Stream<Item = azure_core::Result<Bytes>> + Unpin {
        futures::stream::iter(parts.into_iter().map(|p| {
            p.map(Bytes::from_static)
                .map_err(|m| azure_core::Error::with_message(azure_core::error::ErrorKind::Io, m))
        }))
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[tokio::test]
    async fn a_download_lands_whole_and_leaves_siblings_alone() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("report.pdf");
        std::fs::write(dir.path().join("report.part"), b"mine").unwrap();
        let n = save_stream(chunks(vec![Ok(b"hello "), Ok(b"world")]), &dest)
            .await
            .unwrap();
        assert_eq!(n, 11);
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello world");
        assert_eq!(
            std::fs::read(dir.path().join("report.part")).unwrap(),
            b"mine"
        );
        assert_eq!(names(dir.path()), ["report.part", "report.pdf"]);
    }

    #[tokio::test]
    async fn a_failed_download_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("report.pdf");
        let r = save_stream(chunks(vec![Ok(b"hello "), Err("connection reset")]), &dest).await;
        assert_eq!(r.unwrap_err().0, "connection reset");
        assert!(names(dir.path()).is_empty());
        let missing = dir.path().join("no-such-dir").join("x");
        assert!(save_stream(chunks(vec![Ok(b"x")]), &missing).await.is_err());
        assert!(names(dir.path()).is_empty());
    }
}

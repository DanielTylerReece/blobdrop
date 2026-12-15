//! Data plane: block uploads, listing, tier changes, deletes and downloads.

use crate::auth::Auth;
use crate::model::Tier;
use crate::upload::{BlockSink, CommitOptions, SinkError};
use azure_core::credentials::TokenCredential;
use azure_core::http::Url;
use azure_core::time::OffsetDateTime;
use azure_storage_blob::models::{
    AccessTier, BlockBlobClientCommitBlockListOptions, BlockLookupList,
};
use azure_storage_blob::{BlobContainerClient, BlobServiceClient, BlockBlobClient};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures::TryStreamExt;
use std::path::Path;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct StorageError(pub String);

impl From<azure_core::Error> for StorageError {
    fn from(e: azure_core::Error) -> Self {
        StorageError(e.to_string())
    }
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

    /// Streams the blob to `dest` through a `.part` file, renamed when complete.
    pub async fn download(
        &self,
        container: &str,
        blob: &str,
        dest: &Path,
    ) -> Result<u64, StorageError> {
        let io = |e: std::io::Error| StorageError(format!("{}: {e}", dest.display()));
        let resp = self
            .container(container)
            .blob_client(blob)
            .download(None)
            .await?;
        let mut body = resp.body;
        let part = dest.with_extension("part");
        let mut file = tokio::fs::File::create(&part).await.map_err(io)?;
        let mut n = 0u64;
        while let Some(chunk) = body.try_next().await? {
            file.write_all(&chunk).await.map_err(io)?;
            n += chunk.len() as u64;
        }
        file.flush().await.map_err(io)?;
        drop(file);
        tokio::fs::rename(&part, dest).await.map_err(io)?;
        Ok(n)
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
            .map_err(|e| SinkError(e.to_string()))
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
            ..Default::default()
        };
        let body = list
            .try_into()
            .map_err(|e: azure_core::Error| SinkError(e.to_string()))?;
        self.blob
            .commit_block_list(body, Some(options))
            .await
            .map(|_| ())
            .map_err(|e| SinkError(e.to_string()))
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
}

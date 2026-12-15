//! Block upload engine: reads a file in blocks, keeps at most `parallel` blocks in flight,
//! then commits the block list. Talks to storage only through [`BlockSink`].

use crate::arm::Container;
use crate::blocks::{self, TooLarge};
use crate::model::Tier;
use bytes::Bytes;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::io::AsyncReadExt;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitOptions {
    pub tier: Tier,
    pub content_type: String,
    pub content_disposition: Option<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SinkError(pub String);

/// Where blocks go. The Azure implementation lives in the storage module; tests use a fake.
pub trait BlockSink: Send + Sync + 'static {
    fn stage(
        &self,
        block_id: String,
        data: Bytes,
    ) -> impl Future<Output = Result<(), SinkError>> + Send;
    fn commit(
        &self,
        block_ids: Vec<String>,
        opts: CommitOptions,
    ) -> impl Future<Output = Result<(), SinkError>> + Send;
}

#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("Can't read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("The file changed while it was uploading")]
    FileChanged,
    /// A blob of that name was created while this one uploaded (the commit refuses to replace it).
    #[error("A file with this name already exists in the container")]
    Exists,
    #[error(transparent)]
    TooLarge(#[from] TooLarge),
    #[error("{0}")]
    Service(#[from] SinkError),
    /// A queued upload whose target went away before its turn came.
    #[error(transparent)]
    Target(#[from] TargetError),
    #[error("Cancelled")]
    Cancelled,
}

/// Why a queued upload can't go to the container it was queued for.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TargetError {
    #[error("No upload container is chosen")]
    NoContainer,
    #[error("The storage account was changed")]
    AccountChanged,
    #[error("{0} no longer exists")]
    Gone(String),
    #[error("{0} is no longer the upload container")]
    NotUploadContainer(String),
}

/// Checks a queued upload's target when its turn comes: uploads wait in line, and
/// meanwhile the upload container can be changed or deleted. `containers` is the account's
/// container list, or None when it is not loaded (then it is not checked).
pub fn check_target(
    account: &str,
    container: &str,
    now_account: Option<&str>,
    now_upload: Option<&str>,
    containers: Option<&[Container]>,
) -> Result<(), TargetError> {
    if now_account != Some(account) {
        return Err(TargetError::AccountChanged);
    }
    if containers.is_some_and(|cs| !cs.iter().any(|c| c.name == container)) {
        return Err(TargetError::Gone(container.to_string()));
    }
    if now_upload != Some(container) {
        return Err(TargetError::NotUploadContainer(container.to_string()));
    }
    Ok(())
}

pub struct UploadJob {
    pub path: PathBuf,
    pub block_size: u64,
    pub parallel: usize,
    pub commit: CommitOptions,
}

/// Uploads `job.path`; `progress` gets the bytes confirmed so far. Returns the file size.
pub async fn upload_file<S: BlockSink>(
    sink: Arc<S>,
    job: UploadJob,
    cancel: CancellationToken,
    progress: impl Fn(u64),
) -> Result<u64, UploadError> {
    let read_err = |source| UploadError::Read {
        path: job.path.clone(),
        source,
    };
    let stamp = |m: std::fs::Metadata| (m.len(), m.modified().ok());
    let before: (u64, Option<SystemTime>) =
        stamp(tokio::fs::metadata(&job.path).await.map_err(read_err)?);
    let size = before.0;
    let block_size = blocks::block_size_for(size, job.block_size)?;
    let count = blocks::block_count(size, block_size);
    let parallel = job.parallel.max(1);

    let mut file = tokio::fs::File::open(&job.path).await.map_err(read_err)?;
    let mut in_flight: JoinSet<Result<u64, SinkError>> = JoinSet::new();
    let mut ids = Vec::with_capacity(count as usize);
    let mut done = 0u64;

    for index in 0..count {
        while in_flight.len() >= parallel {
            done += next_done(&mut in_flight, &cancel).await?;
            progress(done);
        }
        let len = block_size.min(size - index * block_size) as usize;
        let mut buf = vec![0u8; len];
        tokio::select! {
            r = file.read_exact(&mut buf) => match r {
                Ok(_) => {}
                // The file is shorter than when the upload started.
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Err(UploadError::FileChanged);
                }
                Err(e) => return Err(read_err(e)),
            },
            _ = cancel.cancelled() => return Err(UploadError::Cancelled),
        }
        let id = blocks::block_id(index);
        ids.push(id.clone());
        let sink = Arc::clone(&sink);
        in_flight.spawn(async move { sink.stage(id, Bytes::from(buf)).await.map(|_| len as u64) });
    }
    while !in_flight.is_empty() {
        done += next_done(&mut in_flight, &cancel).await?;
        progress(done);
    }

    let after = stamp(tokio::fs::metadata(&job.path).await.map_err(read_err)?);
    if after != before {
        return Err(UploadError::FileChanged);
    }
    if cancel.is_cancelled() {
        return Err(UploadError::Cancelled);
    }
    sink.commit(ids, job.commit).await.map_err(|e| {
        if e.0.contains("BlobAlreadyExists") {
            UploadError::Exists
        } else {
            UploadError::Service(e)
        }
    })?;
    progress(size);
    Ok(size)
}

/// Waits for one staged block. Dropping the JoinSet on an error aborts the others.
async fn next_done(
    set: &mut JoinSet<Result<u64, SinkError>>,
    cancel: &CancellationToken,
) -> Result<u64, UploadError> {
    tokio::select! {
        r = set.join_next() => match r.expect("set is not empty") {
            Ok(Ok(n)) => Ok(n),
            Ok(Err(e)) => Err(e.into()),
            Err(join) => Err(SinkError(format!("upload task failed: {join}")).into()),
        },
        _ = cancel.cancelled() => Err(UploadError::Cancelled),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm::PublicAccess;
    use crate::blocks::MIB;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn queued_uploads_check_their_target() {
        let list = |names: &[&str]| -> Vec<Container> {
            names
                .iter()
                .map(|n| Container {
                    name: n.to_string(),
                    public_access: PublicAccess::Blob,
                })
                .collect()
        };
        let both = list(&["files", "docs"]);
        let check = |acct, up, cs| check_target("exampleacct", "files", acct, up, cs);
        assert_eq!(
            check(Some("exampleacct"), Some("files"), Some(&both[..])),
            Ok(())
        );
        // The list is not loaded yet: only the settings are checked.
        assert_eq!(check(Some("exampleacct"), Some("files"), None), Ok(()));
        assert_eq!(
            check(Some("otheracct"), Some("files"), Some(&both[..])),
            Err(TargetError::AccountChanged)
        );
        assert_eq!(
            check(None, Some("files"), Some(&both[..])),
            Err(TargetError::AccountChanged)
        );
        assert_eq!(
            check(Some("exampleacct"), Some("docs"), Some(&both[..])),
            Err(TargetError::NotUploadContainer("files".into()))
        );
        // Deleted wins over "not the upload container": it says what happened.
        assert_eq!(
            check(Some("exampleacct"), None, Some(&list(&["docs"])[..])),
            Err(TargetError::Gone("files".into()))
        );
        assert_eq!(
            UploadError::from(TargetError::Gone("files".into())).to_string(),
            "files no longer exists"
        );
    }

    #[derive(Default)]
    struct FakeSink {
        staged: Mutex<Vec<(String, Bytes)>>,
        committed: Mutex<Option<(Vec<String>, CommitOptions)>>,
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
        fail_at: Option<usize>,
        grow_file_on_first_stage: Option<PathBuf>,
        truncate_file_on_first_stage: Option<PathBuf>,
        commit_error: Option<String>,
    }

    impl BlockSink for FakeSink {
        async fn stage(&self, id: String, data: Bytes) -> Result<(), SinkError> {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            let n = {
                let mut s = self.staged.lock().unwrap();
                s.push((id, data));
                s.len()
            };
            if n == 1
                && let Some(p) = &self.grow_file_on_first_stage
            {
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(p)
                    .unwrap()
                    .write_all(b"x")
                    .unwrap();
            }
            if n == 1
                && let Some(p) = &self.truncate_file_on_first_stage
            {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(p)
                    .unwrap()
                    .set_len(0)
                    .unwrap();
            }
            if self.fail_at == Some(n) {
                Err(SinkError("503 Server Busy".into()))
            } else {
                Ok(())
            }
        }
        async fn commit(&self, ids: Vec<String>, opts: CommitOptions) -> Result<(), SinkError> {
            if let Some(e) = &self.commit_error {
                return Err(SinkError(e.clone()));
            }
            *self.committed.lock().unwrap() = Some((ids, opts));
            Ok(())
        }
    }

    fn opts() -> CommitOptions {
        CommitOptions {
            tier: Tier::Cool,
            content_type: "application/pdf".into(),
            content_disposition: None,
        }
    }

    fn job(path: PathBuf) -> UploadJob {
        UploadJob {
            path,
            block_size: MIB,
            parallel: 3,
            commit: opts(),
        }
    }

    fn file_of(dir: &tempfile::TempDir, len: usize) -> (PathBuf, Vec<u8>) {
        let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
        let p = dir.path().join("f.bin");
        std::fs::write(&p, &data).unwrap();
        (p, data)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn uploads_every_block_in_order_within_the_parallel_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (path, data) = file_of(&dir, 5 * MIB as usize + 123);
        let sink = Arc::new(FakeSink::default());
        let last = Mutex::new(0);
        let n = upload_file(sink.clone(), job(path), CancellationToken::new(), |d| {
            *last.lock().unwrap() = d
        })
        .await
        .unwrap();

        assert_eq!(n, data.len() as u64);
        assert_eq!(*last.lock().unwrap(), n);
        let (ids, o) = sink.committed.lock().unwrap().clone().unwrap();
        assert_eq!(o, opts());
        assert_eq!(ids, (0..6).map(blocks::block_id).collect::<Vec<_>>());
        let mut staged = sink.staged.lock().unwrap().clone();
        staged.sort_by(|a, b| a.0.cmp(&b.0));
        let joined: Vec<u8> = staged.iter().flat_map(|(_, b)| b.to_vec()).collect();
        assert_eq!(joined, data);
        let max = sink.max_in_flight.load(Ordering::SeqCst);
        assert!((2..=3).contains(&max), "max in flight {max}");
    }

    #[tokio::test]
    async fn empty_file_commits_an_empty_block_list() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = file_of(&dir, 0);
        let sink = Arc::new(FakeSink::default());
        upload_file(sink.clone(), job(path), CancellationToken::new(), |_| {})
            .await
            .unwrap();
        assert_eq!(sink.committed.lock().unwrap().as_ref().unwrap().0.len(), 0);
    }

    #[tokio::test]
    async fn a_failed_block_fails_the_upload_without_commit() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = file_of(&dir, 4 * MIB as usize);
        let sink = Arc::new(FakeSink {
            fail_at: Some(2),
            ..Default::default()
        });
        let r = upload_file(sink.clone(), job(path), CancellationToken::new(), |_| {}).await;
        assert!(matches!(r, Err(UploadError::Service(SinkError(ref m))) if m == "503 Server Busy"));
        assert!(sink.committed.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn cancel_stops_without_commit() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = file_of(&dir, 4 * MIB as usize);
        let sink = Arc::new(FakeSink::default());
        let token = CancellationToken::new();
        token.cancel();
        let r = upload_file(sink.clone(), job(path), token, |_| {}).await;
        assert!(matches!(r, Err(UploadError::Cancelled)));
        assert!(sink.committed.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_file_that_changes_is_not_committed() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = file_of(&dir, 2 * MIB as usize);
        let sink = Arc::new(FakeSink {
            grow_file_on_first_stage: Some(path.clone()),
            ..Default::default()
        });
        let r = upload_file(sink.clone(), job(path), CancellationToken::new(), |_| {}).await;
        assert!(matches!(r, Err(UploadError::FileChanged)));
        assert!(sink.committed.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_file_that_shrinks_while_staging_is_a_change_not_a_read_error() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = file_of(&dir, 6 * MIB as usize);
        let sink = Arc::new(FakeSink {
            truncate_file_on_first_stage: Some(path.clone()),
            ..Default::default()
        });
        let r = upload_file(sink.clone(), job(path), CancellationToken::new(), |_| {}).await;
        assert!(matches!(r, Err(UploadError::FileChanged)), "{r:?}");
        assert!(sink.committed.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn an_existing_blob_is_reported_as_exists() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = file_of(&dir, 10);
        let sink = Arc::new(FakeSink {
            commit_error: Some("BlobAlreadyExists: The specified blob already exists.".into()),
            ..Default::default()
        });
        let r = upload_file(sink, job(path.clone()), CancellationToken::new(), |_| {}).await;
        assert!(matches!(r, Err(UploadError::Exists)), "{r:?}");
        let other = Arc::new(FakeSink {
            commit_error: Some("ServerBusy: try later".into()),
            ..Default::default()
        });
        let r = upload_file(other, job(path), CancellationToken::new(), |_| {}).await;
        assert!(matches!(r, Err(UploadError::Service(_))), "{r:?}");
    }

    #[tokio::test]
    async fn missing_file_is_a_read_error() {
        let r = upload_file(
            Arc::new(FakeSink::default()),
            job("/nonexistent/x".into()),
            CancellationToken::new(),
            |_| {},
        )
        .await;
        assert!(matches!(r, Err(UploadError::Read { .. })));
    }
}

//! Memory bounds of the upload engine, measured with a counting allocator:
//! the peak stays within `parallel + 1` blocks whatever the file size, and
//! repeated uploads leave nothing behind. Its own test binary, so no other
//! test allocates while it measures.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use blobdrop_core::blocks::MIB;
use blobdrop_core::model::Tier;
use blobdrop_core::upload::{BlockSink, CommitOptions, SinkError, UploadJob, upload_file};
use bytes::Bytes;
use tokio_util::sync::CancellationToken;

struct Counting;
static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(by: usize) {
    let now = CURRENT.fetch_add(by, Relaxed) + by;
    PEAK.fetch_max(now, Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) };
        CURRENT.fetch_sub(layout.size(), Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, layout, new) };
        if !q.is_null() {
            if new >= layout.size() {
                grew(new - layout.size());
            } else {
                CURRENT.fetch_sub(layout.size() - new, Relaxed);
            }
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Accepts every block after a short delay and keeps nothing, so `parallel`
/// blocks are in flight at once.
struct Discard;

impl BlockSink for Discard {
    async fn stage(&self, _id: String, data: Bytes) -> Result<(), SinkError> {
        std::hint::black_box(data.len());
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        Ok(())
    }
    async fn commit(&self, _ids: Vec<String>, _opts: CommitOptions) -> Result<(), SinkError> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peak_memory_is_bounded_by_parallel_blocks_and_uploads_leave_nothing() {
    const BLOCK: u64 = 4 * MIB;
    const PARALLEL: usize = 4;
    const FILE: u64 = 96 * MIB;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.bin");
    // Sparse: reads return zeros without the test holding the data.
    std::fs::File::create(&path).unwrap().set_len(FILE).unwrap();

    let upload = || {
        let job = UploadJob {
            path: path.clone(),
            block_size: BLOCK,
            parallel: PARALLEL,
            commit: CommitOptions {
                tier: Tier::Hot,
                content_type: "application/octet-stream".into(),
                content_disposition: None,
            },
        };
        upload_file(Arc::new(Discard), job, CancellationToken::new(), |_| {})
    };

    // The first run sets up runtime and file-system state that stays.
    assert_eq!(upload().await.unwrap(), FILE);
    let base = CURRENT.load(Relaxed);
    PEAK.store(base, Relaxed);

    for _ in 0..10 {
        assert_eq!(upload().await.unwrap(), FILE);
    }

    let peak = PEAK.load(Relaxed) - base;
    let bound = (PARALLEL + 1) * BLOCK as usize;
    assert!(
        peak <= bound,
        "peak {peak} bytes above baseline, bound {bound}"
    );
    // Several blocks were really held at once, so the bound was exercised.
    assert!(
        peak >= (PARALLEL - 1) * BLOCK as usize,
        "peak {peak} too low to test the bound"
    );
    let left = CURRENT.load(Relaxed) as i64 - base as i64;
    assert!(
        left.abs() < 256 * 1024,
        "{left} bytes left after 10 uploads"
    );
    eprintln!(
        "peak above baseline: {:.1} MiB (bound {:.1} MiB); left after 10 uploads: {left} bytes",
        peak as f64 / MIB as f64,
        bound as f64 / MIB as f64
    );
}

//! Live test against a real storage account:
//! `cargo run --example livetest -- <storage-account-name>`
//!
//! Signs in (browser, or paste the final address), then works only inside a temporary
//! container it creates and deletes. The container is deleted at the end even when a step
//! fails or panics. Report: stdout and ~/.cache/blobdrop/livetest.log.

use blobdrop_core::arm::{Arm, PublicAccess, StorageAccount};
use blobdrop_core::auth::{self, App, Auth, ORGANIZATIONS, Store};
use blobdrop_core::blocks::MIB;
use blobdrop_core::model::Tier;
use blobdrop_core::naming;
use blobdrop_core::storage::{BlobTier, Storage};
use blobdrop_core::upload::{CommitOptions, UploadError, UploadJob, upload_file};
use futures::FutureExt;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncBufReadExt;
use tokio_util::sync::CancellationToken;

struct Report {
    lines: Vec<String>,
    failed: usize,
}

impl Report {
    fn record(&mut self, name: &str, started: Instant, r: Result<String, String>) -> bool {
        let secs = started.elapsed().as_secs_f32();
        let (ok, line) = match r {
            Ok(d) => (true, format!("PASS  {name}  ({secs:.1}s)  {d}")),
            Err(e) => (false, format!("FAIL  {name}  ({secs:.1}s)  {e}")),
        };
        println!("{line}");
        self.lines.push(line);
        if !ok {
            self.failed += 1;
        }
        ok
    }
}

macro_rules! step {
    ($rep:expr, $name:expr, $body:expr) => {{
        let t = Instant::now();
        let r: Result<String, String> = async { $body }.await;
        $rep.record($name, t, r)
    }};
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn random_bytes(n: usize) -> Result<Vec<u8>, String> {
    let mut v = vec![0u8; n];
    for chunk in v.chunks_mut(1 << 16) {
        getrandom::fill(chunk).map_err(|e| e.to_string())?;
    }
    Ok(v)
}

async fn sign_in() -> Result<Arc<Auth>, String> {
    let client_id = option_env!("BLOBDROP_CLIENT_ID")
        .ok_or("built without BLOBDROP_CLIENT_ID")?
        .to_string();
    let app = App {
        tenant: ORGANIZATIONS.into(),
        client_id,
    };
    let auth = Arc::new(Auth::new(app.clone(), Store::Memory).await);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect = format!("http://localhost:{port}");
    let p = auth::pkce();
    let state = auth::random_state();
    println!(
        "\nOpen this URL and sign in:\n\n{}\n",
        app.authorize_url(&redirect, &p.challenge, &state)
    );
    println!(
        "If the browser is on another machine, paste the address it ends on (http://localhost:{port}/?code=...) and press Enter.\n"
    );
    let pasted = async {
        let mut line = String::new();
        match tokio::io::BufReader::new(tokio::io::stdin())
            .read_line(&mut line)
            .await
        {
            // No terminal input (stdin closed): wait for the browser instead.
            Ok(0) => std::future::pending::<std::io::Result<String>>().await,
            r => r.map(|_| line),
        }
    };
    let code = tokio::select! {
        r = auth::wait_for_redirect(&listener, &state) => r.map_err(|e| e.to_string())?,
        l = pasted => auth::parse_redirect(&l.map_err(|e| e.to_string())?, &state).map_err(|e| e.to_string())?,
    };
    auth.finish_sign_in(&code, &redirect, &p.verifier)
        .await
        .map_err(|e| e.to_string())?;
    Ok(auth)
}

async fn upload(
    storage: &Storage,
    container: &str,
    path: &Path,
    tier: Tier,
    block_mib: u64,
    parallel: usize,
    cancel: Option<CancellationToken>,
) -> Result<String, UploadError> {
    let name = file_name(path);
    let blob = naming::blob_name(&name, Some(&naming::random_folder()));
    let job = UploadJob {
        path: path.to_path_buf(),
        block_size: block_mib * MIB,
        parallel,
        commit: CommitOptions {
            tier,
            content_type: naming::content_type(&name),
            content_disposition: Some(naming::attachment_disposition(&name)),
        },
    };
    let sink = Arc::new(storage.sink(container, &blob));
    match cancel {
        Some(token) => {
            let t = token.clone();
            upload_file(sink, job, token, move |_| t.cancel()).await?;
        }
        None => {
            upload_file(sink, job, CancellationToken::new(), |_| {}).await?;
        }
    }
    Ok(blob)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Everything that runs inside the temporary container.
struct Ctx<'a> {
    arm: &'a Arm,
    auth: &'a Arc<Auth>,
    account: &'a StorageAccount,
    id: &'a str,
    temp: &'a str,
    dir: &'a Path,
    granted: bool,
    files: &'a [(PathBuf, Vec<u8>, Tier, u64, usize)],
}

#[tokio::main]
async fn main() {
    let Some(account_name) = std::env::args().nth(1) else {
        eprintln!("usage: livetest <storage-account-name>");
        std::process::exit(2);
    };
    let mut rep = Report {
        lines: Vec::new(),
        failed: 0,
    };
    let dir = tempfile::tempdir().expect("tempdir");

    let auth = match sign_in().await {
        Ok(a) => a,
        Err(e) => {
            rep.record("sign in", Instant::now(), Err(e));
            return finish(&rep);
        }
    };
    rep.record(
        "sign in (organizations, built-in client ID)",
        Instant::now(),
        Ok(format!("tenant from token: {}", auth.tenant())),
    );
    let arm = Arm::new(auth.clone());

    let mut account: Option<StorageAccount> = None;
    step!(rep, "find storage account", {
        for s in arm.subscriptions().await.map_err(|e| e.to_string())? {
            if let Some(a) = arm
                .storage_accounts(&s.subscription_id)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|a| a.name == account_name)
            {
                account = Some(a);
                break;
            }
        }
        let a = account
            .as_ref()
            .ok_or(format!("{account_name} not found"))?;
        Ok(format!(
            "{} rg={} anonymous access allowed={}",
            a.name, a.resource_group, a.allow_blob_public_access
        ))
    });
    let Some(account) = account else {
        return finish(&rep);
    };
    let id = account.id.clone();

    let before = arm.containers(&id).await.map_err(|e| e.to_string());
    step!(rep, "list containers (baseline)", {
        let b = before.as_ref().map_err(|e| e.clone())?;
        Ok(b.iter()
            .map(|c| format!("{}={:?}", c.name, c.public_access))
            .collect::<Vec<_>>()
            .join(", "))
    });

    let mut granted = false;
    step!(rep, "rights check", {
        let r = arm.rights(&id).await.map_err(|e| e.to_string())?;
        if !r.read_write_delete_blobs {
            if !r.assign_roles {
                return Err("no data role and no right to grant it".into());
            }
            arm.grant_data_role(&id).await.map_err(|e| e.to_string())?;
            granted = true;
            return Ok(format!("{r:?}; granted Storage Blob Data Contributor"));
        }
        Ok(format!("{r:?}"))
    });

    // Test files are written before the container exists, so nothing after it can fail early.
    let mut files: Vec<(PathBuf, Vec<u8>, Tier, u64, usize)> = Vec::new();
    let prepared = step!(rep, "prepare test files", {
        let specs: [(&str, Vec<u8>, Tier, u64, usize); 4] = [
            ("empty.txt", Vec::new(), Tier::Hot, 8, 4),
            (
                "hello.txt",
                b"hello from blobdrop\n".repeat(50),
                Tier::Cool,
                8,
                4,
            ),
            ("Résumé #1.pdf", random_bytes(3000)?, Tier::Cold, 8, 4),
            (
                "big.bin",
                random_bytes(20 * MIB as usize + 777)?,
                Tier::Hot,
                4,
                4,
            ),
        ];
        for (name, data, tier, block, par) in specs {
            let path = dir.path().join(name);
            std::fs::write(&path, &data).map_err(|e| format!("{}: {e}", path.display()))?;
            files.push((path, data, tier, block, par));
        }
        Ok(format!("{} files", files.len()))
    });
    if !prepared {
        return finish(&rep);
    }

    let temp = format!("blobdrop-test-{}", naming::random_folder().to_lowercase());
    // Set once a create was sent: from then on the container is ours to delete.
    let mut attempted = false;
    let created = step!(rep, &format!("create container {temp} (Blob)"), {
        if arm
            .container_exists(&id, &temp)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err(format!("{temp} already exists; not touching it"));
        }
        attempted = true;
        arm.create_container(&id, &temp, PublicAccess::Blob)
            .await
            .map_err(|e| e.to_string())?;
        let c = arm.containers(&id).await.map_err(|e| e.to_string())?;
        match c.iter().find(|c| c.name == temp).map(|c| c.public_access) {
            Some(PublicAccess::Blob) => Ok("access level Blob".into()),
            other => Err(format!("access level {other:?}")),
        }
    });

    if created {
        let ctx = Ctx {
            arm: &arm,
            auth: &auth,
            account: &account,
            id: &id,
            temp: &temp,
            dir: dir.path(),
            granted,
            files: &files,
        };
        // A panic in a step must not skip the cleanup below.
        let outcome = std::panic::AssertUnwindSafe(exercise(&mut rep, &ctx))
            .catch_unwind()
            .await;
        if let Err(p) = outcome {
            let msg = p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "unknown panic".into());
            rep.record(
                "test steps",
                Instant::now(),
                Err(format!("panicked: {msg}")),
            );
        }
    }

    if attempted {
        step!(rep, &format!("delete container {temp}"), {
            if !arm
                .container_exists(&id, &temp)
                .await
                .map_err(|e| e.to_string())?
            {
                return Ok("never created, nothing to delete".into());
            }
            arm.delete_container(&id, &temp)
                .await
                .map_err(|e| e.to_string())?;
            Ok("deleted".into())
        });
    }
    step!(rep, "other containers unchanged", {
        let after = arm.containers(&id).await.map_err(|e| e.to_string())?;
        let b = before.as_ref().map_err(|e| e.clone())?;
        let norm = |v: &Vec<blobdrop_core::arm::Container>| {
            let mut x: Vec<_> = v
                .iter()
                .filter(|c| c.name != temp)
                .map(|c| (c.name.clone(), c.public_access))
                .collect();
            x.sort_by(|a, b| a.0.cmp(&b.0));
            x
        };
        if norm(&after) == norm(b) {
            Ok(format!("{} containers, same access levels", norm(b).len()))
        } else {
            Err(format!("before {:?} after {:?}", norm(b), norm(&after)))
        }
    });
    finish(&rep);
}

async fn exercise(rep: &mut Report, ctx: &Ctx<'_>) {
    let (arm, id, temp) = (ctx.arm, ctx.id, ctx.temp);

    step!(
        rep,
        "container_exists: true for it, false for an unused name",
        {
            let unused = format!("blobdrop-none-{}", naming::random_folder().to_lowercase());
            let yes = arm
                .container_exists(id, temp)
                .await
                .map_err(|e| e.to_string())?;
            let no = arm
                .container_exists(id, &unused)
                .await
                .map_err(|e| e.to_string())?;
            if yes && !no {
                Ok("true / false".into())
            } else {
                Err(format!("{temp}={yes} {unused}={no}"))
            }
        }
    );

    step!(rep, "set access None then Blob (PATCH)", {
        let level = |cs: Vec<blobdrop_core::arm::Container>| {
            cs.into_iter()
                .find(|c| c.name == temp)
                .map(|c| c.public_access)
        };
        arm.set_container_access(id, temp, PublicAccess::None)
            .await
            .map_err(|e| e.to_string())?;
        let mid = level(arm.containers(id).await.map_err(|e| e.to_string())?);
        arm.set_container_access(id, temp, PublicAccess::Blob)
            .await
            .map_err(|e| e.to_string())?;
        let end = level(arm.containers(id).await.map_err(|e| e.to_string())?);
        if mid == Some(PublicAccess::None) && end == Some(PublicAccess::Blob) {
            Ok("None, then Blob".into())
        } else {
            Err(format!("after None: {mid:?}, after Blob: {end:?}"))
        }
    });

    let storage = match Storage::new(&ctx.account.name, ctx.auth.clone()) {
        Ok(s) => s,
        Err(e) => {
            rep.record("storage client", Instant::now(), Err(e.0));
            return;
        }
    };
    let ready = step!(rep, "data access (waits up to 10 min after a grant)", {
        let deadline = Instant::now() + Duration::from_secs(if ctx.granted { 600 } else { 60 });
        loop {
            match storage.list(temp).await {
                Ok(_) => break Ok("list works".into()),
                Err(e) if e.is_missing_role() && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_secs(20)).await
                }
                Err(e) => break Err(e.0),
            }
        }
    });
    if !ready {
        return;
    }

    let anon = reqwest::Client::new();
    let mut uploaded: Vec<(String, String, Tier, PathBuf)> = Vec::new();
    for (path, data, tier, block, par) in ctx.files {
        let name = file_name(path);
        step!(
            rep,
            &format!(
                "upload {name} ({}, {} bytes, {block} MiB blocks)",
                tier.as_str(),
                data.len()
            ),
            {
                let blob = upload(&storage, temp, path, *tier, *block, *par, None)
                    .await
                    .map_err(|e| e.to_string())?;
                uploaded.push((blob.clone(), sha(data), *tier, path.clone()));
                Ok(blob)
            }
        );
    }

    step!(rep, "list shows sizes and tiers", {
        let list = storage.list(temp).await.map_err(|e| e.0)?;
        for (blob, _, tier, path) in &uploaded {
            let e = list
                .iter()
                .find(|e| &e.name == blob)
                .ok_or(format!("{blob} missing"))?;
            let size = std::fs::metadata(path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .len();
            if e.size != size || e.tier != BlobTier::Online(*tier) {
                return Err(format!(
                    "{blob}: size {} tier {:?}, expected {size} {tier:?}",
                    e.size, e.tier
                ));
            }
        }
        Ok(format!("{} blobs match", uploaded.len()))
    });

    for (blob, hash, _, path) in &uploaded {
        let link = naming::public_url(&ctx.account.name, temp, blob);
        step!(rep, &format!("anonymous download {}", blob), {
            let r = anon.get(&link).send().await.map_err(|e| e.to_string())?;
            let status = r.status();
            let disp = r
                .headers()
                .get("content-disposition")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let ctype = r
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = r.bytes().await.map_err(|e| e.to_string())?;
            if !status.is_success() || sha(&body) != *hash || !disp.starts_with("attachment") {
                return Err(format!(
                    "status {status}, sha ok={}, disposition '{disp}'",
                    sha(&body) == *hash
                ));
            }
            Ok(format!(
                "200, content matches, {ctype}, {}",
                if file_name(path).ends_with(".pdf") {
                    disp
                } else {
                    "attachment".into()
                }
            ))
        });
    }

    step!(rep, "anonymous container listing is refused", {
        let url = format!(
            "https://{}.blob.core.windows.net/{temp}?restype=container&comp=list",
            ctx.account.name
        );
        let r = anon.get(&url).send().await.map_err(|e| e.to_string())?;
        if r.status().is_success() {
            Err("listing returned 200: container is enumerable".into())
        } else {
            Ok(format!("{}", r.status()))
        }
    });
    step!(
        rep,
        "anonymous guess of a name without the random folder is 404",
        {
            let url = naming::public_url(&ctx.account.name, temp, "hello.txt");
            let r = anon.get(&url).send().await.map_err(|e| e.to_string())?;
            if r.status().as_u16() == 404 {
                Ok("404".into())
            } else {
                Err(format!("{}", r.status()))
            }
        }
    );

    if let Some((blob, _, _, _)) = uploaded.iter().find(|u| u.2 == Tier::Cool).cloned() {
        step!(rep, "change tier Cool -> Hot", {
            storage
                .set_tier(temp, &blob, Tier::Hot)
                .await
                .map_err(|e| e.0)?;
            let list = storage.list(temp).await.map_err(|e| e.0)?;
            match list.iter().find(|e| e.name == blob).map(|e| e.tier) {
                Some(BlobTier::Online(Tier::Hot)) => Ok("now Hot".into()),
                other => Err(format!("tier {other:?}")),
            }
        });
    }

    if let Some((blob, hash, _, _)) = uploaded.iter().find(|u| u.3.ends_with("big.bin")).cloned() {
        step!(rep, "download big.bin", {
            let dest = ctx.dir.join("big.download");
            let n = storage
                .download(temp, &blob, &dest)
                .await
                .map_err(|e| e.0)?;
            let got = sha(&std::fs::read(&dest).map_err(|e| format!("{}: {e}", dest.display()))?);
            let leftovers = std::fs::read_dir(ctx.dir)
                .map_err(|e| e.to_string())?
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().ends_with(".blobdrop-part"))
                .count();
            if got != hash {
                Err("sha256 differs".into())
            } else if leftovers > 0 {
                Err(format!("{leftovers} temporary files left"))
            } else {
                Ok(format!("{n} bytes, sha256 matches, no temporary file left"))
            }
        });
        step!(rep, "cancel mid-upload publishes nothing", {
            let token = CancellationToken::new();
            let path = ctx.dir.join("big.bin");
            match upload(&storage, temp, &path, Tier::Hot, 4, 1, Some(token)).await {
                Err(UploadError::Cancelled) => {}
                other => return Err(format!("expected Cancelled, got {other:?}")),
            }
            let list = storage.list(temp).await.map_err(|e| e.0)?;
            if list.len() == uploaded.len() {
                Ok("no new blob".into())
            } else {
                Err(format!("{} blobs listed", list.len()))
            }
        });
    }

    if let Some((blob, ..)) = uploaded.first().cloned() {
        step!(rep, "a commit never replaces an existing blob", {
            // Same blob name as an existing upload: the conditional commit must refuse it.
            let (path, ..) = ctx.files.get(1).ok_or("no second test file")?;
            let name = file_name(path);
            let job = UploadJob {
                path: path.clone(),
                block_size: 8 * MIB,
                parallel: 1,
                commit: CommitOptions {
                    tier: Tier::Hot,
                    content_type: naming::content_type(&name),
                    content_disposition: None,
                },
            };
            let sink = Arc::new(storage.sink(temp, &blob));
            match upload_file(sink, job, CancellationToken::new(), |_| {}).await {
                Err(UploadError::Exists) => Ok("409 BlobAlreadyExists -> Exists".into()),
                other => Err(format!("expected Exists, got {other:?}")),
            }
        });
    }

    step!(rep, "delete every test blob", {
        for (blob, ..) in &uploaded {
            storage.delete(temp, blob).await.map_err(|e| e.0)?;
        }
        let list = storage.list(temp).await.map_err(|e| e.0)?;
        if list.is_empty() {
            Ok("container empty".into())
        } else {
            Err(format!("{} left", list.len()))
        }
    });
    if let Some((blob, ..)) = uploaded.first() {
        let link = naming::public_url(&ctx.account.name, temp, blob);
        step!(rep, "deleted link is 404", {
            let s = anon
                .get(&link)
                .send()
                .await
                .map_err(|e| e.to_string())?
                .status();
            if s.as_u16() == 404 {
                Ok("404".into())
            } else {
                Err(format!("{s}"))
            }
        });
    }
}

fn finish(rep: &Report) {
    let total = rep.lines.len();
    let summary = format!("\n{} of {total} checks passed", total - rep.failed);
    println!("{summary}");
    let dir = PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache/blobdrop");
    let path = dir.join("livetest.log");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(&path, rep.lines.join("\n") + &summary + "\n");
    println!("Report written to {}", path.display());
}

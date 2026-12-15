//! Live sign-in check: `cargo run --example signin -- <tenant-id> <client-id>`
//! Signs in, lists subscriptions and storage accounts, then gets a storage token.

use blobdrop_core::arm::Arm;
use blobdrop_core::auth::{
    App, Auth, Store, parse_redirect, pkce, random_state, wait_for_redirect,
};
use std::sync::Arc;
use tokio::io::AsyncBufReadExt;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(tenant), Some(client_id)) = (args.next(), args.next()) else {
        eprintln!("usage: signin <tenant-id> <client-id>");
        std::process::exit(2);
    };
    let app = App { tenant, client_id };
    let store = Store::open().await;
    println!(
        "Keyring: {}",
        if store.remembers() {
            "Secret Service"
        } else {
            "none (memory only)"
        }
    );
    let auth = Arc::new(Auth::new(app.clone(), store).await);

    if !auth.is_signed_in().await {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let redirect = format!("http://localhost:{port}");
        let p = pkce();
        let state = random_state();
        println!(
            "\nOpen this URL and sign in:\n\n{}\n",
            app.authorize_url(&redirect, &p.challenge, &state)
        );
        println!("If the browser is on another machine, it will end on a page that does not load.");
        println!("Copy that address (http://localhost:{port}/?code=...) here and press Enter.\n");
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
            r = wait_for_redirect(&listener, &state) => r?,
            l = pasted => parse_redirect(&l?, &state)?,
        };
        auth.finish_sign_in(&code, &redirect, &p.verifier).await?;
        println!("Signed in.");
    }

    let arm = Arm::new(auth.clone());
    for s in arm.subscriptions().await? {
        println!("Subscription: {} ({})", s.display_name, s.subscription_id);
        for a in arm.storage_accounts(&s.subscription_id).await? {
            println!(
                "  {}  {}  {}  rg={}  anonymous access allowed={}",
                a.name, a.location, a.kind, a.resource_group, a.allow_blob_public_access
            );
        }
    }
    let (_, exp) = auth.token("https://storage.azure.com/.default").await?;
    println!("Storage token from the same refresh token: OK (expires {exp})");
    Ok(())
}

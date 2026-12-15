//! Microsoft sign-in: authorization code + PKCE with a loopback redirect.
//! The refresh token lives in the Secret Service (memory only when there is none);
//! access tokens live in memory.

use azure_core::credentials::{AccessToken, TokenCredential, TokenRequestOptions};
use azure_core::time::OffsetDateTime;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

pub const ARM_SCOPE: &str = "https://management.azure.com/user_impersonation";
pub const STORAGE_SCOPE: &str = "https://storage.azure.com/user_impersonation";
/// Sign-in authority when the tenant is not known yet; the real tenant comes from the token.
pub const ORGANIZATIONS: &str = "organizations";

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("Network error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Sign-in was refused: {0}")]
    Denied(String),
    #[error("The sign-in reply did not match this request")]
    StateMismatch,
    #[error("The sign-in reply had no code")]
    MissingCode,
    #[error("Microsoft returned {error}: {description}")]
    Token { error: String, description: String },
    #[error("Not signed in")]
    NotSignedIn,
    #[error("Sign-in expired, sign in again")]
    Expired,
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

fn random_b64(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("OS random source");
    URL_SAFE_NO_PAD.encode(buf)
}

pub fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

pub fn pkce() -> Pkce {
    let verifier = random_b64(32);
    let challenge = challenge_for(&verifier);
    Pkce {
        verifier,
        challenge,
    }
}

pub fn random_state() -> String {
    random_b64(16)
}

#[derive(Clone, Debug)]
pub struct App {
    pub tenant: String,
    pub client_id: String,
}

impl App {
    fn endpoint(&self, what: &str) -> String {
        format!(
            "https://login.microsoftonline.com/{}/oauth2/v2.0/{what}",
            self.tenant
        )
    }

    pub fn authorize_url(&self, redirect: &str, challenge: &str, state: &str) -> String {
        let mut url = url::Url::parse(&self.endpoint("authorize")).expect("valid URL");
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", redirect)
            .append_pair("response_mode", "query")
            // Both resources are consented here; the code is redeemed for ARM only and the
            // refresh token then serves storage too.
            .append_pair(
                "scope",
                &format!("{ARM_SCOPE} {STORAGE_SCOPE} offline_access"),
            )
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state)
            .append_pair("prompt", "select_account");
        url.to_string()
    }
}

/// The SDK asks for `<resource>/.default`; both resources used here expose only
/// `user_impersonation`, which is what was consented at sign-in.
pub fn normalize_scope(scope: &str) -> String {
    match scope.strip_suffix("/.default") {
        Some(resource) => format!("{resource}/user_impersonation"),
        None => scope.to_string(),
    }
}

/// True only when the refresh token itself is dead (expired, revoked, sign-in frequency).
/// Other `invalid_grant` replies, such as missing consent, are reported as they are.
pub fn session_ended(error: &str, description: &str) -> bool {
    const CODES: [&str; 5] = [
        "AADSTS700082",
        "AADSTS70008:",
        "AADSTS50173",
        "AADSTS70043",
        "AADSTS50133",
    ];
    error == "invalid_grant" && CODES.iter().any(|c| description.contains(c))
}

/// Reads a claim from a JWT's payload (no signature check: only used on our own tokens).
pub fn claim(token: &str, name: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    v.get(name)?.as_str().map(str::to_string)
}

pub const ADMIN_APPROVAL: &str = "Your organization requires an administrator to approve Blobdrop. Ask an admin to sign in once and approve it for everyone.";

/// Entra's consent refusals (user consent not allowed, admin approval needed) as one plain message.
pub fn consent_message(error: &str, description: &str) -> Option<&'static str> {
    const CODES: [&str; 3] = ["AADSTS65001", "AADSTS90094", "AADSTS90095"];
    (error == "consent_required" || CODES.iter().any(|c| description.contains(c)))
        .then_some(ADMIN_APPROVAL)
}

/// Takes the redirect (full URL, or the path and query) and returns the code.
pub fn parse_redirect(input: &str, state: &str) -> Result<String, AuthError> {
    let input = input.trim();
    let url = url::Url::parse(input)
        .or_else(|_| url::Url::parse("http://localhost").unwrap().join(input))
        .map_err(|_| AuthError::MissingCode)?;
    let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
    if let Some(err) = q.get("error") {
        let desc = q.get("error_description").cloned().unwrap_or_default();
        if let Some(m) = consent_message(err, &desc) {
            return Err(AuthError::Denied(m.to_string()));
        }
        return Err(AuthError::Denied(
            format!("{err} {desc}").trim().to_string(),
        ));
    }
    if q.get("state").map(String::as_str) != Some(state) {
        return Err(AuthError::StateMismatch);
    }
    q.get("code").cloned().ok_or(AuthError::MissingCode)
}

const DONE_PAGE: &str = "<!doctype html><meta charset=utf-8><title>Blobdrop</title>\
<p style=\"font:16px sans-serif;margin:3em\">Signed in. You can close this tab.</p>";

/// Answers browser requests on the loopback listener until one carries the sign-in reply.
pub async fn wait_for_redirect(listener: &TcpListener, state: &str) -> Result<String, AuthError> {
    loop {
        let (mut sock, _) = listener.accept().await?;
        let mut buf = Vec::with_capacity(2048);
        let mut chunk = [0u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
            let n = sock.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let head = String::from_utf8_lossy(&buf);
        let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
        if !path.contains("code=") && !path.contains("error=") {
            let _ = sock
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            continue;
        }
        let result = parse_redirect(&path, state);
        let body = match &result {
            Ok(_) => DONE_PAGE.to_string(),
            Err(e) => format!("<!doctype html><meta charset=utf-8><p>{e}</p>"),
        };
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(reply.as_bytes()).await;
        return result;
    }
}

/// Where the refresh token is kept.
pub enum Store {
    Keyring(oo7::Keyring),
    Memory,
}

const ATTRS: [(&str, &str); 2] = [("application", "blobdrop"), ("kind", "refresh-token")];

impl Store {
    /// The Secret Service if there is one, otherwise memory (sign-in not remembered).
    pub async fn open() -> Self {
        match oo7::Keyring::new().await {
            Ok(k) => Store::Keyring(k),
            Err(_) => Store::Memory,
        }
    }

    pub fn remembers(&self) -> bool {
        matches!(self, Store::Keyring(_))
    }

    async fn load(&self) -> Option<String> {
        let Store::Keyring(k) = self else { return None };
        let items = k.search_items(&ATTRS).await.ok()?;
        let secret = items.first()?.secret().await.ok()?;
        String::from_utf8(secret.as_bytes().to_vec()).ok()
    }

    async fn save(&self, token: &str) {
        if let Store::Keyring(k) = self {
            let _ = k
                .create_item("Blobdrop sign-in", &ATTRS, token.as_bytes(), true)
                .await;
        }
    }

    async fn clear(&self) {
        if let Store::Keyring(k) = self {
            let _ = k.delete(&ATTRS).await;
        }
    }
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: i64,
}

#[derive(Deserialize)]
struct TokenFailure {
    error: String,
    #[serde(default)]
    error_description: String,
}

pub struct Auth {
    app: App,
    tenant: std::sync::RwLock<String>,
    http: reqwest::Client,
    store: Store,
    refresh: Mutex<Option<String>>,
    cache: Mutex<HashMap<String, (String, OffsetDateTime)>>,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth")
            .field("tenant", &self.tenant())
            .finish_non_exhaustive()
    }
}

impl Auth {
    pub async fn new(app: App, store: Store) -> Self {
        let refresh = store.load().await;
        Self {
            tenant: std::sync::RwLock::new(app.tenant.clone()),
            app,
            http: reqwest::Client::new(),
            store,
            refresh: Mutex::new(refresh),
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn remembers(&self) -> bool {
        self.store.remembers()
    }

    /// The signed-in tenant: the one from the token once signed in.
    pub fn tenant(&self) -> String {
        self.tenant.read().expect("tenant lock").clone()
    }

    pub async fn is_signed_in(&self) -> bool {
        self.refresh.lock().await.is_some()
    }

    /// Exchanges the code from the redirect for tokens.
    pub async fn finish_sign_in(
        &self,
        code: &str,
        redirect: &str,
        verifier: &str,
    ) -> Result<(), AuthError> {
        let scope = format!("{ARM_SCOPE} offline_access");
        let form = [
            ("client_id", self.app.client_id.as_str()),
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect),
            ("code_verifier", verifier),
            ("scope", &scope),
        ];
        let (token, _) = match self.request(&form, ARM_SCOPE).await {
            Err(AuthError::Token { error, description })
                if consent_message(&error, &description).is_some() =>
            {
                return Err(AuthError::Denied(ADMIN_APPROVAL.to_string()));
            }
            r => r?,
        };
        if let Some(tid) = claim(&token, "tid") {
            *self.tenant.write().expect("tenant lock") = tid;
        }
        Ok(())
    }

    /// A valid access token for `scope`, refreshed when it has under 5 minutes left.
    pub async fn token(&self, scope: &str) -> Result<(String, OffsetDateTime), AuthError> {
        let scope = &normalize_scope(scope);
        if let Some((t, exp)) = self.cache.lock().await.get(scope)
            && *exp > OffsetDateTime::now_utc() + Duration::from_secs(300)
        {
            return Ok((t.clone(), *exp));
        }
        let refresh = self
            .refresh
            .lock()
            .await
            .clone()
            .ok_or(AuthError::NotSignedIn)?;
        let scope_param = format!("{scope} offline_access");
        let form = [
            ("client_id", self.app.client_id.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh),
            ("scope", &scope_param),
        ];
        match self.request(&form, scope).await {
            Err(AuthError::Token { error, description }) if session_ended(&error, &description) => {
                self.sign_out().await;
                Err(AuthError::Expired)
            }
            other => other,
        }
    }

    pub async fn sign_out(&self) {
        *self.refresh.lock().await = None;
        self.cache.lock().await.clear();
        self.store.clear().await;
    }

    async fn request(
        &self,
        form: &[(&str, &str)],
        scope: &str,
    ) -> Result<(String, OffsetDateTime), AuthError> {
        let resp = self
            .http
            .post(format!(
                "https://login.microsoftonline.com/{}/oauth2/v2.0/token",
                self.tenant()
            ))
            .form(form)
            .send()
            .await?;
        if !resp.status().is_success() {
            let f: TokenFailure = resp.json().await?;
            return Err(AuthError::Token {
                error: f.error,
                description: f.error_description,
            });
        }
        let r: TokenReply = resp.json().await?;
        let exp = OffsetDateTime::now_utc() + Duration::from_secs(r.expires_in.max(0) as u64);
        if let Some(rt) = r.refresh_token {
            self.store.save(&rt).await;
            *self.refresh.lock().await = Some(rt);
        }
        self.cache
            .lock()
            .await
            .insert(scope.to_string(), (r.access_token.clone(), exp));
        Ok((r.access_token, exp))
    }
}

#[async_trait::async_trait]
impl TokenCredential for Auth {
    async fn get_token(
        &self,
        scopes: &[&str],
        _options: Option<TokenRequestOptions<'_>>,
    ) -> azure_core::Result<AccessToken> {
        let scope = scopes.first().copied().unwrap_or(STORAGE_SCOPE);
        let (t, exp) = self.token(scope).await.map_err(|e| {
            azure_core::Error::with_message(azure_core::error::ErrorKind::Credential, e.to_string())
        })?;
        Ok(AccessToken::new(t, exp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_example() {
        assert_eq!(
            challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let p = pkce();
        assert_eq!(p.verifier.len(), 43);
        assert_eq!(p.challenge, challenge_for(&p.verifier));
    }

    #[test]
    fn authorize_url_carries_the_pkce_and_state() {
        let app = App {
            tenant: "t1".into(),
            client_id: "c1".into(),
        };
        let u = url::Url::parse(&app.authorize_url("http://localhost:5000", "CH", "ST")).unwrap();
        assert_eq!(u.path(), "/t1/oauth2/v2.0/authorize");
        let q: HashMap<_, _> = u.query_pairs().into_owned().collect();
        assert_eq!(q["client_id"], "c1");
        assert_eq!(q["code_challenge"], "CH");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["state"], "ST");
        assert_eq!(q["redirect_uri"], "http://localhost:5000");
        assert!(q["scope"].contains("offline_access"));
        assert!(q["scope"].contains(STORAGE_SCOPE) && q["scope"].contains(ARM_SCOPE));
    }

    #[test]
    fn consent_refusals_become_one_plain_message() {
        assert_eq!(
            consent_message(
                "invalid_grant",
                "AADSTS65001: The user or administrator has not consented"
            ),
            Some(ADMIN_APPROVAL)
        );
        assert_eq!(
            consent_message("access_denied", "AADSTS90094: Admin consent is required"),
            Some(ADMIN_APPROVAL)
        );
        assert_eq!(
            consent_message("consent_required", ""),
            Some(ADMIN_APPROVAL)
        );
        assert_eq!(
            consent_message("invalid_grant", "AADSTS700082: expired"),
            None
        );
        assert!(matches!(
            parse_redirect("/?error=consent_required&error_description=x&state=s", "s"),
            Err(AuthError::Denied(m)) if m == ADMIN_APPROVAL
        ));
    }

    #[test]
    fn claims_are_read_from_the_payload() {
        let payload = URL_SAFE_NO_PAD.encode(r#"{"tid":"t-1","oid":"o-1"}"#);
        let token = format!("h.{payload}.s");
        assert_eq!(claim(&token, "tid").as_deref(), Some("t-1"));
        assert_eq!(claim(&token, "nope"), None);
        assert_eq!(claim("garbage", "tid"), None);
    }

    #[test]
    fn default_scopes_map_to_user_impersonation() {
        assert_eq!(
            normalize_scope("https://storage.azure.com/.default"),
            STORAGE_SCOPE
        );
        assert_eq!(normalize_scope(ARM_SCOPE), ARM_SCOPE);
    }

    #[test]
    fn only_dead_refresh_tokens_end_the_session() {
        assert!(session_ended(
            "invalid_grant",
            "AADSTS700082: The refresh token has expired"
        ));
        assert!(session_ended(
            "invalid_grant",
            "AADSTS50173: The provided grant has expired"
        ));
        assert!(!session_ended(
            "invalid_grant",
            "AADSTS65001: The user or administrator has not consented"
        ));
        assert!(!session_ended("invalid_client", "AADSTS700082"));
    }

    #[test]
    fn redirects_are_parsed_and_checked() {
        assert_eq!(
            parse_redirect("http://localhost:1/?code=abc&state=s", "s").unwrap(),
            "abc"
        );
        assert_eq!(parse_redirect("/?code=abc&state=s", "s").unwrap(), "abc");
        assert!(matches!(
            parse_redirect("/?code=abc&state=x", "s"),
            Err(AuthError::StateMismatch)
        ));
        assert!(matches!(
            parse_redirect("/?state=s", "s"),
            Err(AuthError::MissingCode)
        ));
        assert!(matches!(
            parse_redirect("/?error=access_denied&error_description=no&state=s", "s"),
            Err(AuthError::Denied(m)) if m == "access_denied no"
        ));
    }

    #[tokio::test]
    async fn loopback_ignores_noise_and_returns_the_code() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            for path in ["/favicon.ico", "/?code=xyz&state=s"] {
                let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
                s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
                let mut out = String::new();
                s.read_to_string(&mut out).await.unwrap();
                if path.contains("code") {
                    assert!(out.contains("Signed in"));
                } else {
                    assert!(out.starts_with("HTTP/1.1 404"));
                }
            }
        });
        assert_eq!(wait_for_redirect(&listener, "s").await.unwrap(), "xyz");
        client.await.unwrap();
    }

    #[tokio::test]
    async fn signed_out_without_a_refresh_token() {
        let auth = Auth::new(
            App {
                tenant: "t".into(),
                client_id: "c".into(),
            },
            Store::Memory,
        )
        .await;
        assert!(!auth.is_signed_in().await);
        assert!(!auth.remembers());
        assert!(matches!(
            auth.token(STORAGE_SCOPE).await,
            Err(AuthError::NotSignedIn)
        ));
    }
}

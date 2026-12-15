//! Microsoft sign-in: authorization code + PKCE with a loopback redirect.
//! The refresh token lives in the Secret Service (memory only when there is none);
//! access tokens live in memory.

use azure_core::credentials::{AccessToken, TokenCredential, TokenRequestOptions};
use azure_core::time::OffsetDateTime;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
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
    #[error("Sign-in was cancelled")]
    Cancelled,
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

/// True when the refresh token can no longer be used without the user: expired, revoked,
/// sign-in frequency, or a new requirement such as MFA (AADSTS50076/50079,
/// `interaction_required`). Other `invalid_grant` replies, such as missing consent, are
/// reported as they are.
pub fn session_ended(error: &str, description: &str) -> bool {
    const CODES: [&str; 7] = [
        "AADSTS700082",
        "AADSTS70008:",
        "AADSTS50173",
        "AADSTS70043",
        "AADSTS50133",
        "AADSTS50076",
        "AADSTS50079",
    ];
    error == "interaction_required"
        || (error == "invalid_grant" && CODES.iter().any(|c| description.contains(c)))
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

/// The query of a redirect (full URL, or the path and query).
fn query_of(input: &str) -> Option<HashMap<String, String>> {
    let input = input.trim();
    let url = url::Url::parse(input)
        .or_else(|_| url::Url::parse("http://localhost").unwrap().join(input))
        .ok()?;
    Some(url.query_pairs().into_owned().collect())
}

/// True when the request carries none of the sign-in reply's parameters (favicon and the like).
fn not_a_reply(q: &HashMap<String, String>) -> bool {
    !["code", "error", "state"]
        .iter()
        .any(|k| q.contains_key(*k))
}

/// Takes the redirect (full URL, or the path and query) and returns the code.
/// A reply whose state is not `state` belongs to another sign-in, error or not.
pub fn parse_redirect(input: &str, state: &str) -> Result<String, AuthError> {
    let q = query_of(input).ok_or(AuthError::MissingCode)?;
    if not_a_reply(&q) {
        return Err(AuthError::MissingCode);
    }
    if q.get("state").map(String::as_str) != Some(state) {
        return Err(AuthError::StateMismatch);
    }
    if let Some(err) = q.get("error") {
        let desc = q.get("error_description").cloned().unwrap_or_default();
        if let Some(m) = consent_message(err, &desc) {
            return Err(AuthError::Denied(m.to_string()));
        }
        return Err(AuthError::Denied(
            format!("{err} {desc}").trim().to_string(),
        ));
    }
    q.get("code").cloned().ok_or(AuthError::MissingCode)
}

pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn page(message: &str) -> String {
    format!(
        "<!doctype html><meta charset=utf-8><title>Blobdrop</title>\
         <p style=\"font:16px sans-serif;margin:3em\">{}</p>",
        html_escape(message)
    )
}

const NOT_FOUND: &[u8] =
    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
/// How long one browser connection may take to send its request line.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The request target, or None when the connection fails, idles or sends no request line.
async fn read_target(sock: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(2048);
    let read = async {
        let mut chunk = [0u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Some(())
    };
    tokio::time::timeout(READ_TIMEOUT, read).await.ok()??;
    let head = String::from_utf8_lossy(&buf);
    head.split_whitespace().nth(1).map(str::to_string)
}

/// Answers one browser connection. Some(result) ends the wait: the code, or a refusal
/// for this sign-in. Anything else gets a page and the listener keeps waiting.
async fn answer(mut sock: TcpStream, state: &str) -> Option<Result<String, AuthError>> {
    let target = read_target(&mut sock).await?;
    if query_of(&target).is_none_or(|q| not_a_reply(&q)) {
        let _ = tokio::time::timeout(READ_TIMEOUT, sock.write_all(NOT_FOUND)).await;
        return None;
    }
    let result = parse_redirect(&target, state);
    let (status, body, ends) = match &result {
        Ok(_) => ("200 OK", page("Signed in. You can close this tab."), true),
        Err(e @ AuthError::Denied(_)) => ("200 OK", page(&e.to_string()), true),
        Err(AuthError::StateMismatch) => (
            "400 Bad Request",
            page(
                "This page belongs to an earlier sign-in. Use the newest sign-in page Blobdrop opened.",
            ),
            false,
        ),
        Err(e) => (
            "400 Bad Request",
            page(&format!("{e}. In Blobdrop, choose Open Browser Again.")),
            false,
        ),
    };
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = tokio::time::timeout(READ_TIMEOUT, sock.write_all(reply.as_bytes())).await;
    ends.then_some(result)
}

/// Answers browser requests on the loopback listener until one carries this sign-in's reply.
/// Connections are served side by side, so an idle or broken one never holds up the reply.
pub async fn wait_for_redirect(listener: &TcpListener, state: &str) -> Result<String, AuthError> {
    let mut conns = FuturesUnordered::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((sock, _)) => conns.push(answer(sock, state)),
                // A client that gave up before the accept: not the listener's fault.
                Err(e) if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::Interrupted
                ) => {}
                Err(e) => return Err(e.into()),
            },
            Some(done) = conns.next(), if !conns.is_empty() => {
                if let Some(result) = done {
                    return result;
                }
            }
        }
    }
}

/// Where the refresh token is kept.
pub enum Store {
    Keyring(oo7::Keyring),
    Memory,
}

const ATTRS: [(&str, &str); 2] = [("application", "blobdrop"), ("kind", "refresh-token")];

/// Serialises keyring use in this process, so a conditional delete or a save never
/// interleaves with another one.
static KEYRING: Mutex<()> = Mutex::const_new(());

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

    /// A locked collection (login keyring not yet opened) is unlocked first; this can
    /// show the desktop's unlock prompt.
    async fn unlock(k: &oo7::Keyring) {
        if k.is_locked().await.unwrap_or(false) {
            let _ = k.unlock().await;
        }
    }

    async fn read(k: &oo7::Keyring) -> Option<String> {
        Self::unlock(k).await;
        let items = k.search_items(&ATTRS).await.ok()?;
        let item = items.first()?;
        if item.is_locked().await.unwrap_or(false) {
            let _ = item.unlock().await;
        }
        let secret = item.secret().await.ok()?;
        String::from_utf8(secret.as_bytes().to_vec()).ok()
    }

    async fn load(&self) -> Option<String> {
        let Store::Keyring(k) = self else { return None };
        let _g = KEYRING.lock().await;
        Self::read(k).await
    }

    /// Saves the token unless `skip` is set (read under the keyring lock, so a sign-out
    /// that sets it first always wins). False only when the keyring refused the save.
    async fn save(&self, token: &str, skip: &AtomicBool) -> bool {
        let Store::Keyring(k) = self else { return true };
        let _g = KEYRING.lock().await;
        if skip.load(Ordering::SeqCst) {
            return true;
        }
        Self::unlock(k).await;
        k.create_item("Blobdrop sign-in", &ATTRS, token.as_bytes(), true)
            .await
            .is_ok()
    }

    async fn clear(&self) {
        if let Store::Keyring(k) = self {
            let _g = KEYRING.lock().await;
            Self::unlock(k).await;
            let _ = k.delete(&ATTRS).await;
        }
    }

    /// Removes the saved token only when it is `token`, so another session's token stays.
    async fn clear_if(&self, token: &str) {
        if let Store::Keyring(k) = self {
            let _g = KEYRING.lock().await;
            if Self::read(k).await.as_deref() == Some(token) {
                let _ = k.delete(&ATTRS).await;
            }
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

/// An unsuccessful token reply: Entra's JSON error, or the HTTP status and the start of the
/// body when a proxy or outage answered with something else.
fn token_failure(status: u16, body: &str) -> AuthError {
    if let Ok(f) = serde_json::from_str::<TokenFailure>(body) {
        return AuthError::Token {
            error: f.error,
            description: f.error_description,
        };
    }
    const MAX: usize = 300;
    let body = body.trim();
    let mut description: String = body.chars().take(MAX).collect();
    if body.chars().nth(MAX).is_some() {
        description.push('…');
    }
    AuthError::Token {
        error: format!("HTTP {status}"),
        description,
    }
}

pub struct Auth {
    app: App,
    tenant: std::sync::RwLock<String>,
    http: reqwest::Client,
    store: Store,
    refresh: Mutex<Option<String>>,
    cache: Mutex<HashMap<String, (String, OffsetDateTime)>>,
    /// Set by sign-out, cleared by a new sign-in: a token reply landing in between is dropped.
    signed_out: AtomicBool,
    /// The last keyring save failed, so this sign-in will not be remembered.
    save_failed: AtomicBool,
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
            signed_out: AtomicBool::new(false),
            save_failed: AtomicBool::new(false),
        }
    }

    /// Whether the sign-in survives a restart: there is a keyring and the token was saved.
    pub fn remembers(&self) -> bool {
        self.store.remembers() && !self.save_failed.load(Ordering::SeqCst)
    }

    /// The signed-in tenant: the one from the token once signed in.
    pub fn tenant(&self) -> String {
        self.tenant.read().expect("tenant lock").clone()
    }

    pub async fn is_signed_in(&self) -> bool {
        self.refresh.lock().await.is_some()
    }

    fn begin_sign_in(&self) {
        self.signed_out.store(false, Ordering::SeqCst);
    }

    /// Exchanges the code from the redirect for tokens.
    pub async fn finish_sign_in(
        &self,
        code: &str,
        redirect: &str,
        verifier: &str,
    ) -> Result<(), AuthError> {
        self.begin_sign_in();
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

    /// Forgets the session here and in the keyring.
    pub async fn sign_out(&self) {
        self.signed_out.store(true, Ordering::SeqCst);
        *self.refresh.lock().await = None;
        self.cache.lock().await.clear();
        self.store.clear().await;
    }

    /// Drops a sign-in nobody wants any more (cancelled, superseded). The keyring entry is
    /// removed only if it still holds this session's token, so a newer sign-in stays saved.
    pub async fn discard(&self) {
        self.signed_out.store(true, Ordering::SeqCst);
        let token = self.refresh.lock().await.take();
        self.cache.lock().await.clear();
        if let Some(t) = token {
            self.store.clear_if(&t).await;
        }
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
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await?;
            return Err(token_failure(status.as_u16(), &body));
        }
        let r: TokenReply = resp.json().await?;
        Ok(self.accept(r, scope).await)
    }

    /// Keeps a successful token reply, unless the session was signed out meanwhile.
    async fn accept(&self, r: TokenReply, scope: &str) -> (String, OffsetDateTime) {
        let exp = OffsetDateTime::now_utc() + Duration::from_secs(r.expires_in.max(0) as u64);
        if let Some(rt) = r.refresh_token {
            let keep = {
                let mut slot = self.refresh.lock().await;
                let keep = !self.signed_out.load(Ordering::SeqCst);
                if keep {
                    *slot = Some(rt.clone());
                }
                keep
            };
            if keep {
                let saved = self.store.save(&rt, &self.signed_out).await;
                self.save_failed.store(!saved, Ordering::SeqCst);
            }
        }
        if !self.signed_out.load(Ordering::SeqCst) {
            self.cache
                .lock()
                .await
                .insert(scope.to_string(), (r.access_token.clone(), exp));
        }
        (r.access_token, exp)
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

    #[test]
    fn mfa_and_interaction_replies_end_the_session() {
        assert!(session_ended(
            "invalid_grant",
            "AADSTS50076: Due to a configuration change made by your administrator, you must use multi-factor authentication"
        ));
        assert!(session_ended(
            "invalid_grant",
            "AADSTS50079: The user is required to use multi-factor authentication"
        ));
        assert!(session_ended(
            "interaction_required",
            "AADSTS50158: anything"
        ));
        assert!(session_ended("interaction_required", ""));
    }

    #[test]
    fn non_json_token_errors_keep_the_status_and_body() {
        assert!(matches!(
            token_failure(400, r#"{"error":"invalid_grant","error_description":"AADSTS70008: x"}"#),
            AuthError::Token { error, description } if error == "invalid_grant" && description == "AADSTS70008: x"
        ));
        let page = format!("  <html>{}</html>\n", "é".repeat(400));
        let AuthError::Token { error, description } = token_failure(502, &page) else {
            panic!("expected Token");
        };
        assert_eq!(error, "HTTP 502");
        assert_eq!(description.chars().count(), 301);
        assert!(description.starts_with("<html>") && description.ends_with('…'));
        assert!(matches!(
            token_failure(503, ""),
            AuthError::Token { error, description } if error == "HTTP 503" && description.is_empty()
        ));
    }

    #[test]
    fn html_is_escaped() {
        assert_eq!(
            html_escape(r#"<b>"x" & 'y'</b>"#),
            "&lt;b&gt;&quot;x&quot; &amp; &#39;y&#39;&lt;/b&gt;"
        );
    }

    #[test]
    fn a_reply_for_another_sign_in_is_a_mismatch_even_with_an_error() {
        assert!(matches!(
            parse_redirect("/?error=access_denied&state=other", "s"),
            Err(AuthError::StateMismatch)
        ));
        assert!(matches!(
            parse_redirect("hello there", "s"),
            Err(AuthError::MissingCode)
        ));
        assert_eq!(AuthError::Cancelled.to_string(), "Sign-in was cancelled");
    }

    async fn get(addr: std::net::SocketAddr, path: &str) -> String {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn loopback_waits_past_a_reply_for_another_sign_in() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let wrong = get(addr, "/?code=old&state=x").await;
            assert!(wrong.starts_with("HTTP/1.1 400"), "{wrong}");
            let none = get(addr, "/?state=s").await;
            assert!(none.starts_with("HTTP/1.1 400"), "{none}");
            let right = get(addr, "/?code=new&state=s").await;
            assert!(right.contains("Signed in"));
        });
        assert_eq!(wait_for_redirect(&listener, "s").await.unwrap(), "new");
        client.await.unwrap();
    }

    #[tokio::test]
    async fn an_idle_or_dropped_connection_does_not_block_the_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            // Connects and never sends: a browser's speculative connection.
            let idle = tokio::net::TcpStream::connect(addr).await.unwrap();
            // Connects and hangs up at once.
            drop(tokio::net::TcpStream::connect(addr).await.unwrap());
            let right = get(addr, "/?code=ok&state=s").await;
            assert!(right.contains("Signed in"));
            drop(idle);
        });
        let code = tokio::time::timeout(Duration::from_secs(2), wait_for_redirect(&listener, "s"))
            .await
            .expect("the idle connection blocked the listener")
            .unwrap();
        assert_eq!(code, "ok");
        client.await.unwrap();
    }

    #[tokio::test]
    async fn a_refusal_for_this_sign_in_ends_the_wait_with_an_escaped_page() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            get(
                addr,
                "/?error=access_denied&error_description=%3Cscript%3Ex%3C%2Fscript%3E&state=s",
            )
            .await
        });
        let r = wait_for_redirect(&listener, "s").await;
        assert!(
            matches!(r, Err(AuthError::Denied(ref m)) if m == "access_denied <script>x</script>")
        );
        let page = client.await.unwrap();
        assert!(page.contains("&lt;script&gt;x&lt;/script&gt;"), "{page}");
        assert!(!page.contains("<script>"));
    }

    fn reply(refresh: Option<&str>) -> TokenReply {
        TokenReply {
            access_token: "at".into(),
            refresh_token: refresh.map(str::to_string),
            expires_in: 3600,
        }
    }

    async fn memory_auth() -> Auth {
        Auth::new(
            App {
                tenant: "t".into(),
                client_id: "c".into(),
            },
            Store::Memory,
        )
        .await
    }

    #[tokio::test]
    async fn a_reply_after_sign_out_is_not_kept() {
        let auth = memory_auth().await;
        auth.accept(reply(Some("r1")), STORAGE_SCOPE).await;
        assert!(auth.is_signed_in().await);
        auth.sign_out().await;
        // An in-flight refresh that lands after sign-out.
        auth.accept(reply(Some("r2")), STORAGE_SCOPE).await;
        assert!(!auth.is_signed_in().await);
        assert!(matches!(
            auth.token(STORAGE_SCOPE).await,
            Err(AuthError::NotSignedIn)
        ));
        // Signing in again clears the flag.
        auth.begin_sign_in();
        auth.accept(reply(Some("r3")), STORAGE_SCOPE).await;
        assert!(auth.is_signed_in().await);
    }

    #[tokio::test]
    async fn discard_drops_the_session() {
        let auth = memory_auth().await;
        auth.accept(reply(Some("r1")), STORAGE_SCOPE).await;
        auth.discard().await;
        assert!(!auth.is_signed_in().await);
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

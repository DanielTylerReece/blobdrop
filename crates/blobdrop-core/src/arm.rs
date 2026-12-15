//! Azure Resource Manager calls (management plane), plain REST.

use crate::auth::{ARM_SCOPE, Auth, AuthError};
use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::Arc;

const BASE: &str = "https://management.azure.com";
const SUBS_API: &str = "2022-12-01";
const STORAGE_API: &str = "2023-05-01";
const AUTHZ_API: &str = "2022-04-01";
pub const DATA_ROLE: &str = "Storage Blob Data Contributor";

#[derive(Debug, thiserror::Error)]
pub enum ArmError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error("Network error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Azure returned {status} {code}: {message}")]
    Status {
        status: u16,
        code: String,
        message: String,
    },
    #[error("Azure sent a reply Blobdrop did not expect: {0}")]
    Unexpected(String),
}

impl ArmError {
    pub fn is_forbidden(&self) -> bool {
        matches!(self, ArmError::Status { status: 403, .. })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subscription {
    pub subscription_id: String,
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageAccount {
    pub id: String,
    pub name: String,
    pub location: String,
    pub kind: String,
    pub resource_group: String,
    pub allow_blob_public_access: bool,
}

/// Container anonymous access level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum PublicAccess {
    None,
    Blob,
    Container,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Container {
    pub name: String,
    pub public_access: PublicAccess,
}

/// What the signed-in user may do on a storage account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rights {
    pub read_write_delete_blobs: bool,
    pub assign_roles: bool,
    pub write_account: bool,
}

#[derive(Deserialize)]
struct RawAccount {
    id: String,
    name: String,
    location: String,
    kind: String,
    #[serde(default)]
    properties: RawProps,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawProps {
    allow_blob_public_access: Option<bool>,
}

impl From<RawAccount> for StorageAccount {
    fn from(r: RawAccount) -> Self {
        Self {
            resource_group: resource_group(&r.id),
            id: r.id,
            name: r.name,
            location: r.location,
            kind: r.kind,
            // Unset means false on accounts created since late 2023.
            allow_blob_public_access: r.properties.allow_blob_public_access.unwrap_or(false),
        }
    }
}

#[derive(Deserialize)]
struct RawContainer {
    name: String,
    properties: RawContainerProps,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawContainerProps {
    public_access: Option<PublicAccess>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Permission {
    actions: Vec<String>,
    not_actions: Vec<String>,
    data_actions: Vec<String>,
    not_data_actions: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    value: Vec<T>,
    next_link: Option<String>,
}

#[derive(Deserialize)]
struct ErrBody {
    error: ErrInner,
}

#[derive(Deserialize)]
struct ErrInner {
    code: String,
    message: String,
}

fn resource_group(id: &str) -> String {
    let parts: Vec<&str> = id.split('/').collect();
    parts
        .iter()
        .position(|p| p.eq_ignore_ascii_case("resourceGroups"))
        .and_then(|i| parts.get(i + 1))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

/// Azure action pattern match: case-insensitive glob, each `*` matches any run of characters.
fn action_matches(pattern: &str, action: &str) -> bool {
    let p = pattern.to_ascii_lowercase().into_bytes();
    let a = action.to_ascii_lowercase().into_bytes();
    let (mut pi, mut ai) = (0, 0);
    // Last `*` seen and where in `a` its current match ends, for backtracking.
    let mut star: Option<(usize, usize)> = None;
    while ai < a.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, ai));
            pi += 1;
        } else if pi < p.len() && p[pi] == a[ai] {
            pi += 1;
            ai += 1;
        } else if let Some((sp, sa)) = star {
            // Let the last `*` swallow one more character and retry.
            pi = sp + 1;
            ai = sa + 1;
            star = Some((sp, sa + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == b'*')
}

fn container_url(account_id: &str, name: &str) -> String {
    format!("{BASE}{account_id}/blobServices/default/containers/{name}?api-version={STORAGE_API}")
}

fn access_body(access: PublicAccess) -> Value {
    let level = match access {
        PublicAccess::None => "None",
        PublicAccess::Blob => "Blob",
        PublicAccess::Container => "Container",
    };
    json!({ "properties": { "publicAccess": level } })
}

/// A GET of the container: 404 means it does not exist.
fn exists_from(r: Result<Value, ArmError>) -> Result<bool, ArmError> {
    match r {
        Ok(_) => Ok(true),
        Err(ArmError::Status { status: 404, .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

fn allowed(perms: &[Permission], action: &str, data: bool) -> bool {
    perms.iter().any(|p| {
        let (yes, no) = if data {
            (&p.data_actions, &p.not_data_actions)
        } else {
            (&p.actions, &p.not_actions)
        };
        yes.iter().any(|y| action_matches(y, action))
            && !no.iter().any(|n| action_matches(n, action))
    })
}

fn rights_from(perms: &[Permission]) -> Rights {
    const BLOBS: &str = "Microsoft.Storage/storageAccounts/blobServices/containers/blobs";
    Rights {
        read_write_delete_blobs: ["read", "write", "delete"]
            .iter()
            .all(|v| allowed(perms, &format!("{BLOBS}/{v}"), true)),
        assign_roles: allowed(
            perms,
            "Microsoft.Authorization/roleAssignments/write",
            false,
        ),
        write_account: allowed(perms, "Microsoft.Storage/storageAccounts/write", false),
    }
}

/// The signed-in user's object ID, read from the `oid` claim of an access token.
pub fn object_id_from_token(token: &str) -> Option<String> {
    crate::auth::claim(token, "oid")
}

fn new_uuid() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("OS random source");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

pub struct Arm {
    http: reqwest::Client,
    auth: Arc<Auth>,
}

impl Arm {
    pub fn new(auth: Arc<Auth>) -> Self {
        Self {
            http: reqwest::Client::new(),
            auth,
        }
    }

    async fn call(
        &self,
        method: Method,
        url: &str,
        body: Option<Value>,
    ) -> Result<Value, ArmError> {
        let (token, _) = self.auth.token(ARM_SCOPE).await?;
        let mut req = self.http.request(method, url).bearer_auth(token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            let (code, message) = serde_json::from_str::<ErrBody>(&text)
                .map(|b| (b.error.code, b.error.message))
                .unwrap_or_else(|_| (String::new(), text));
            return Err(ArmError::Status {
                status: status.as_u16(),
                code,
                message,
            });
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| ArmError::Unexpected(e.to_string()))
    }

    async fn list<T: DeserializeOwned>(&self, first: String) -> Result<Vec<T>, ArmError> {
        let mut out = Vec::new();
        let mut next = Some(first);
        while let Some(url) = next {
            let v = self.call(Method::GET, &url, None).await?;
            let page: Page<T> =
                serde_json::from_value(v).map_err(|e| ArmError::Unexpected(e.to_string()))?;
            out.extend(page.value);
            next = page.next_link;
        }
        Ok(out)
    }

    pub async fn subscriptions(&self) -> Result<Vec<Subscription>, ArmError> {
        self.list(format!("{BASE}/subscriptions?api-version={SUBS_API}"))
            .await
    }

    pub async fn storage_accounts(
        &self,
        subscription: &str,
    ) -> Result<Vec<StorageAccount>, ArmError> {
        let url = format!(
            "{BASE}/subscriptions/{subscription}/providers/Microsoft.Storage/storageAccounts?api-version={STORAGE_API}"
        );
        let raw: Vec<RawAccount> = self.list(url).await?;
        Ok(raw.into_iter().map(Into::into).collect())
    }

    pub async fn containers(&self, account_id: &str) -> Result<Vec<Container>, ArmError> {
        let url =
            format!("{BASE}{account_id}/blobServices/default/containers?api-version={STORAGE_API}");
        let raw: Vec<RawContainer> = self.list(url).await?;
        Ok(raw
            .into_iter()
            .map(|c| Container {
                name: c.name,
                public_access: c.properties.public_access.unwrap_or(PublicAccess::None),
            })
            .collect())
    }

    /// Whether a container of that name exists on the account.
    pub async fn container_exists(&self, account_id: &str, name: &str) -> Result<bool, ArmError> {
        exists_from(
            self.call(Method::GET, &container_url(account_id, name), None)
                .await,
        )
    }

    /// Creates a container. PUT is create-or-replace in ARM, so it replaces the access
    /// level of a container that already exists: check [`Arm::container_exists`] first,
    /// and change an existing container with [`Arm::set_container_access`].
    pub async fn create_container(
        &self,
        account_id: &str,
        name: &str,
        access: PublicAccess,
    ) -> Result<(), ArmError> {
        self.call(
            Method::PUT,
            &container_url(account_id, name),
            Some(access_body(access)),
        )
        .await?;
        Ok(())
    }

    /// Changes the access level of an existing container (Blob Containers - Update, PATCH).
    /// Fails when the container does not exist.
    pub async fn set_container_access(
        &self,
        account_id: &str,
        name: &str,
        access: PublicAccess,
    ) -> Result<(), ArmError> {
        self.call(
            Method::PATCH,
            &container_url(account_id, name),
            Some(access_body(access)),
        )
        .await?;
        Ok(())
    }

    pub async fn delete_container(&self, account_id: &str, name: &str) -> Result<(), ArmError> {
        self.call(Method::DELETE, &container_url(account_id, name), None)
            .await?;
        Ok(())
    }

    pub async fn allow_public_access(&self, account_id: &str) -> Result<(), ArmError> {
        let url = format!("{BASE}{account_id}?api-version={STORAGE_API}");
        self.call(
            Method::PATCH,
            &url,
            Some(json!({ "properties": { "allowBlobPublicAccess": true } })),
        )
        .await?;
        Ok(())
    }

    pub async fn rights(&self, account_id: &str) -> Result<Rights, ArmError> {
        let url = format!(
            "{BASE}{account_id}/providers/Microsoft.Authorization/permissions?api-version={AUTHZ_API}"
        );
        let perms: Vec<Permission> = self.list(url).await?;
        Ok(rights_from(&perms))
    }

    /// Gives the signed-in user Storage Blob Data Contributor on the account.
    /// Takes up to 10 minutes to apply (Microsoft Learn).
    pub async fn grant_data_role(&self, account_id: &str) -> Result<(), ArmError> {
        let (token, _) = self.auth.token(ARM_SCOPE).await?;
        let oid = object_id_from_token(&token)
            .ok_or_else(|| ArmError::Unexpected("token has no oid".into()))?;
        let filter = format!("roleName eq '{DATA_ROLE}'")
            .replace(' ', "%20")
            .replace('\'', "%27");
        let url = format!(
            "{BASE}{account_id}/providers/Microsoft.Authorization/roleDefinitions?$filter={filter}&api-version={AUTHZ_API}"
        );
        let defs: Vec<Value> = self.list(url).await?;
        let role_id = defs
            .first()
            .and_then(|d| d.get("id"))
            .and_then(Value::as_str)
            .ok_or_else(|| ArmError::Unexpected(format!("role '{DATA_ROLE}' not found")))?
            .to_string();
        let url = format!(
            "{BASE}{account_id}/providers/Microsoft.Authorization/roleAssignments/{}?api-version={AUTHZ_API}",
            new_uuid()
        );
        let body = json!({ "properties": { "roleDefinitionId": role_id, "principalId": oid, "principalType": "User" } });
        match self.call(Method::PUT, &url, Some(body)).await {
            Err(ArmError::Status {
                status: 409, code, ..
            }) if code == "RoleAssignmentExists" => Ok(()),
            other => other.map(|_| ()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    #[test]
    fn resource_group_from_id() {
        let id =
            "/subscriptions/s/resourceGroups/rg-drop/providers/Microsoft.Storage/storageAccounts/a";
        assert_eq!(resource_group(id), "rg-drop");
        assert_eq!(resource_group("/nothing"), "");
    }

    #[test]
    fn account_json_maps_and_defaults_public_access_off() {
        let json = r#"{"value":[
            {"id":"/subscriptions/s/resourceGroups/RG/providers/Microsoft.Storage/storageAccounts/a1",
             "name":"a1","location":"westus2","kind":"StorageV2","properties":{"allowBlobPublicAccess":true}},
            {"id":"/subscriptions/s/resourceGroups/RG/providers/Microsoft.Storage/storageAccounts/a2",
             "name":"a2","location":"westus2","kind":"StorageV2","properties":{}}]}"#;
        let page: Page<RawAccount> = serde_json::from_str(json).unwrap();
        let accts: Vec<StorageAccount> = page.value.into_iter().map(Into::into).collect();
        assert!(accts[0].allow_blob_public_access);
        assert!(!accts[1].allow_blob_public_access);
        assert_eq!(accts[1].resource_group, "RG");
    }

    #[test]
    fn container_access_levels_parse() {
        let json = r#"{"value":[{"name":"drop","properties":{"publicAccess":"Blob"}},
                                {"name":"priv","properties":{"publicAccess":"None"}},
                                {"name":"old","properties":{}}]}"#;
        let page: Page<RawContainer> = serde_json::from_str(json).unwrap();
        let got: Vec<_> = page
            .value
            .iter()
            .map(|c| c.properties.public_access)
            .collect();
        assert_eq!(
            got,
            [Some(PublicAccess::Blob), Some(PublicAccess::None), None]
        );
    }

    #[test]
    fn wildcards_and_exclusions() {
        assert!(action_matches("*", "Microsoft.Storage/x"));
        assert!(action_matches(
            "Microsoft.Storage/*",
            "microsoft.storage/storageAccounts/write"
        ));
        assert!(action_matches(
            "Microsoft.Storage/*/read",
            "Microsoft.Storage/a/b/read"
        ));
        assert!(!action_matches(
            "Microsoft.Storage/*/read",
            "Microsoft.Storage/a/write"
        ));
        assert!(!action_matches(
            "Microsoft.Compute/*",
            "Microsoft.Storage/x"
        ));
    }

    #[test]
    fn globs_take_any_number_of_wildcards() {
        assert!(action_matches(
            "Microsoft.Storage/*/blobServices/*/read",
            "microsoft.storage/storageAccounts/blobServices/default/READ"
        ));
        assert!(!action_matches(
            "Microsoft.Storage/*/blobServices/*/read",
            "Microsoft.Storage/storageAccounts/fileServices/default/read"
        ));
        assert!(action_matches("*/read", "a/b/c/read"));
        assert!(action_matches("a**b", "ab"));
        assert!(action_matches("*a*b*", "xxaYYbzz"));
        assert!(!action_matches("*a*b*", "xxbYYazz"));
        assert!(action_matches("a*a", "aaa"));
        assert!(!action_matches("a*a", "a"));
        assert!(action_matches("", ""));
        assert!(!action_matches("", "a"));
        assert!(!action_matches("abc", "ab"));
        assert!(action_matches(
            "Microsoft.Authorization/*/Write",
            "Microsoft.Authorization/roleAssignments/write"
        ));
    }

    #[test]
    fn a_missing_container_is_not_an_error() {
        let status = |s: u16| ArmError::Status {
            status: s,
            code: "ContainerNotFound".into(),
            message: "nope".into(),
        };
        assert!(exists_from(Ok(json!({"name": "drop"}))).unwrap());
        assert!(!exists_from(Err(status(404))).unwrap());
        assert!(matches!(
            exists_from(Err(status(403))),
            Err(ArmError::Status { status: 403, .. })
        ));
    }

    #[test]
    fn access_bodies_and_container_urls() {
        assert_eq!(
            access_body(PublicAccess::Blob),
            json!({ "properties": { "publicAccess": "Blob" } })
        );
        assert_eq!(
            access_body(PublicAccess::None),
            json!({ "properties": { "publicAccess": "None" } })
        );
        assert_eq!(
            container_url("/subscriptions/s/x/storageAccounts/a", "drop"),
            "https://management.azure.com/subscriptions/s/x/storageAccounts/a/blobServices/default/containers/drop?api-version=2023-05-01"
        );
    }

    #[test]
    fn owner_without_data_role_can_grant_but_not_upload() {
        let owner = Permission {
            actions: vec!["*".into()],
            ..Default::default()
        };
        let r = rights_from(&[owner]);
        assert_eq!(
            r,
            Rights {
                read_write_delete_blobs: false,
                assign_roles: true,
                write_account: true
            }
        );
    }

    #[test]
    fn data_contributor_can_upload() {
        let dc = Permission {
            actions: vec!["Microsoft.Storage/storageAccounts/blobServices/containers/*".into()],
            data_actions: vec![
                "Microsoft.Storage/storageAccounts/blobServices/containers/blobs/*".into(),
            ],
            ..Default::default()
        };
        let r = rights_from(&[dc]);
        assert!(r.read_write_delete_blobs && !r.assign_roles && !r.write_account);
        let contributor = Permission {
            actions: vec!["*".into()],
            not_actions: vec!["Microsoft.Authorization/*/Write".into()],
            ..Default::default()
        };
        assert!(!rights_from(&[contributor]).assign_roles);
    }

    #[test]
    fn oid_is_read_from_the_token_payload() {
        let payload =
            URL_SAFE_NO_PAD.encode(r#"{"oid":"11111111-2222-3333-4444-555555555555","x":1}"#);
        let token = format!("h.{payload}.s");
        assert_eq!(
            object_id_from_token(&token).as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(object_id_from_token("garbage"), None);
    }

    #[test]
    fn uuids_are_version_4() {
        let u = new_uuid();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(u, new_uuid());
    }
}

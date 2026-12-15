//! Azure Resource Manager calls (management plane), plain REST.

use crate::auth::{ARM_SCOPE, Auth, AuthError};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::sync::Arc;

const BASE: &str = "https://management.azure.com";
const SUBS_API: &str = "2022-12-01";
const STORAGE_API: &str = "2023-05-01";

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

    async fn get<T: DeserializeOwned>(&self, url: &str) -> Result<T, ArmError> {
        let (token, _) = self.auth.token(ARM_SCOPE).await?;
        let resp = self.http.get(url).bearer_auth(token).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let (code, message) = serde_json::from_str::<ErrBody>(&text)
                .map(|b| (b.error.code, b.error.message))
                .unwrap_or_else(|_| (String::new(), text));
            return Err(ArmError::Status {
                status: status.as_u16(),
                code,
                message,
            });
        }
        Ok(resp.json().await?)
    }

    async fn list<T: DeserializeOwned>(&self, first: String) -> Result<Vec<T>, ArmError> {
        let mut out = Vec::new();
        let mut next = Some(first);
        while let Some(url) = next {
            let page: Page<T> = self.get(&url).await?;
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(page.next_link.is_none());
    }
}

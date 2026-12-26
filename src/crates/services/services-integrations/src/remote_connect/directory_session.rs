//! The new-version account directory session.
//!
//! New-version hosts (the native desktop backend and the CLI host) keep the
//! account's device rows and X25519 keys in the account directory of the new
//! service (`https://super.openbitfun.com/directory`, a relay-service
//! instance with its own database). Everything the device network, the fleet
//! and the cloud node need (pair keys, row kinds, device names) goes through
//! this session. The legacy relay login (`DEFAULT_RELAY_URL`) is kept only for
//! the legacy paths that serve older clients (Remote Connect invitations,
//! HostInvoke for older peers, Pages, delegated tokens); nothing here reads it.
//!
//! The session is created from the account identity alone (the identity
//! access token): it does not need, and never waits for, a legacy relay
//! session. It is cached per device, renewed when it ages out or the
//! directory answers 401, and revoked on sign-out or account change. The
//! device's X25519 secret is scoped to the directory URL
//! (`session_store::device_secret`), and every new-version path uses this
//! session for both its own secret and peer keys, so the two always match.
//!
//! Cloud node provisioning on sign-in is currently disabled.
//!
//! The session is kept in the profile's credential vault
//! ([`VaultDirectorySessions`], under `OPENBITFUN_USER_ROOT` when a profile has
//! its own user root), so a host start reuses the token the directory issued
//! instead of minting another 30-day one. It is reused while it is younger than
//! [`RENEW_AFTER`] and the signed-in identity is still its account; a token
//! that is replaced is revoked at the directory.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use tokio::sync::Mutex;

use super::account::{
    error_indicates_expired_token, validate_relay_base_url, AccountClient, AccountSession,
};
use super::DeviceIdentity;

/// Overrides the account directory base URL (scratch profiles, self-hosting).
pub const DIRECTORY_URL_ENV: &str = "OPENBITFUN_ACCOUNT_DIRECTORY_URL";
/// The cloud node's provisioning route, under the directory's origin.
pub const ENSURE_PATH: &str = "/agent/api/v1/ensure";
/// A cached session is renewed after this long (it also re-checks the
/// identity). Directory tokens live 30 days.
const MAX_SESSION_AGE: Duration = Duration::from_secs(12 * 3600);
/// A failed `ensure` is retried no sooner than this.
const ENSURE_RETRY: Duration = Duration::from_secs(10 * 60);
/// A directory token is replaced once it is this old (they live 30 days), so
/// a reused token never runs out mid-use.
pub const RENEW_AFTER: Duration = Duration::from_secs(15 * 86400);

/// The directory base URL: [`DIRECTORY_URL_ENV`] when it is a valid relay
/// base URL, else [`openbitfun_product_domains::account::DEFAULT_ACCOUNT_DIRECTORY_URL`].
pub fn account_directory_url() -> String {
    directory_url_from(std::env::var(DIRECTORY_URL_ENV).ok().as_deref())
}

fn directory_url_from(value: Option<&str>) -> String {
    let default = openbitfun_product_domains::account::DEFAULT_ACCOUNT_DIRECTORY_URL;
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) if validate_relay_base_url(value).is_ok() => {
            value.trim_end_matches('/').to_string()
        }
        Some(_) => {
            log::warn!("Ignoring an invalid {DIRECTORY_URL_ENV}; using the default directory");
            default.to_string()
        }
        None => default.to_string(),
    }
}

/// `<scheme>://<host>[:port]/agent/api/v1/ensure` for a directory URL.
pub fn ensure_url(directory_url: &str) -> Option<String> {
    let url = validate_relay_base_url(directory_url).ok()?;
    let origin = url.origin();
    if !origin.is_tuple() {
        return None;
    }
    Some(format!("{}{ENSURE_PATH}", origin.ascii_serialization()))
}

/// How a directory session is made and retired (the network part, so the
/// cache is tested without it).
#[async_trait]
pub trait DirectoryLogin: Send + Sync + 'static {
    /// Signs `device` in to the directory at `url` with the account identity.
    async fn login(&self, url: &str, device: &DeviceIdentity) -> Result<AccountSession>;
    /// Revokes a session's token (best effort).
    async fn revoke(&self, url: &str, session: &AccountSession);
    /// Report transient failures when retiring a persisted credential. Older
    /// providers only expose the best-effort revoke callback.
    async fn try_revoke(&self, url: &str, session: &AccountSession) -> Result<()> {
        self.revoke(url, session).await;
        Ok(())
    }
    /// Asks the account's cloud node to exist.
    async fn ensure(&self, url: &str) -> Result<()>;
    /// The signed-in identity's account id (`None` when signed out). A kept
    /// session is reused only for this account; an implementation that cannot
    /// tell never reuses one.
    async fn current_account(&self) -> Result<Option<String>> {
        Err(anyhow!(
            "this directory login cannot name the signed-in account"
        ))
    }
}

/// A directory session as the profile's credential vault keeps it.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedDirectorySession {
    pub url: String,
    pub device_id: String,
    pub user_id: String,
    pub token: String,
    /// The device's X25519 secret the session was issued for (base64).
    pub device_secret: String,
    /// When the directory issued the token (unix ms).
    pub issued_at_ms: i64,
}

impl std::fmt::Debug for PersistedDirectorySession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistedDirectorySession")
            .field("url", &self.url)
            .field("device_id", &self.device_id)
            .field("user_id", &self.user_id)
            .field("issued_at_ms", &self.issued_at_ms)
            .finish_non_exhaustive()
    }
}

impl PersistedDirectorySession {
    fn of(url: &str, device_id: &str, session: &AccountSession, issued_at_ms: i64) -> Self {
        use base64::Engine;
        Self {
            url: url.to_string(),
            device_id: device_id.to_string(),
            user_id: session.user_id.clone(),
            token: session.token.clone(),
            device_secret: base64::engine::general_purpose::STANDARD.encode(session.master_key),
            issued_at_ms,
        }
    }

    fn session(&self) -> Option<AccountSession> {
        use base64::Engine;
        let secret: [u8; 32] = base64::engine::general_purpose::STANDARD
            .decode(&self.device_secret)
            .ok()?
            .try_into()
            .ok()?;
        Some(AccountSession::new(
            self.token.clone(),
            self.user_id.clone(),
            secret,
        ))
    }

    fn age(&self, now_ms: i64) -> Duration {
        Duration::from_millis(now_ms.saturating_sub(self.issued_at_ms).max(0) as u64)
    }
}

/// Only the old bearer credential is needed to finish a logout. Pending
/// revocations never contain a device key and cannot be restored as sessions.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Revocation {
    url: String,
    user_id: String,
    token: String,
    retry_at_ms: i64,
}

#[derive(Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct DirectoryRecord {
    #[serde(flatten)]
    session: Option<PersistedDirectorySession>,
    #[serde(rename = "pendingRevocations", skip_serializing_if = "Vec::is_empty")]
    pending: Vec<Revocation>,
    // Preserve unknown fields in the encrypted slot across upgrades. Unparsed
    // data is never used as a credential or a revocation request.
    #[serde(
        rename = "unparsedDirectoryData",
        skip_serializing_if = "Vec::is_empty"
    )]
    preserved: Vec<serde_json::Value>,
    // Compare the exact unreadable input across a login, never log it.
    #[serde(skip)]
    unreadable: Option<Vec<u8>>,
}

impl DirectoryRecord {
    fn decode(bytes: &[u8]) -> Self {
        use serde_json::Value;
        let mut record = Self::default();
        let Ok(Value::Object(mut fields)) = serde_json::from_slice(bytes) else {
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
            record.preserved.push(Value::String(encoded));
            record.unreadable = Some(bytes.to_vec());
            return record;
        };
        if let Some(saved) = fields.remove("unparsedDirectoryData") {
            match saved {
                Value::Array(parts) => record.preserved = parts,
                other => record.preserved.push(other),
            }
        }

        // Decode each queued logout independently. Keep unknown payloads
        // outside the actionable list, never log their value or parse errors.
        if let Some(tasks) = fields.remove("pendingRevocations") {
            match tasks {
                Value::Array(tasks) => {
                    for task in tasks {
                        match serde_json::from_value(task.clone()) {
                            Ok(task) => record.pending.push(task),
                            Err(_) => record.preserved.push(task),
                        }
                    }
                }
                other => record.preserved.push(other),
            }
        }

        // Older builds read the active session at the top level. A slot
        // holding only pending or preserved data has no active credential.
        // A truly empty slot is removed by the writer. A stored empty
        // object is damaged data, not evidence of another host's sign-out.
        if !fields.is_empty() || (record.pending.is_empty() && record.preserved.is_empty()) {
            let active = Value::Object(fields.clone());
            match serde_json::from_value::<PersistedDirectorySession>(active.clone()) {
                Ok(session) => {
                    // Keep fields from a newer session shape with the other
                    // unrecognized data instead of letting serde drop them on
                    // the next write.
                    let known = serde_json::to_value(&session)
                        .ok()
                        .and_then(|value| value.as_object().cloned())
                        .unwrap_or_default();
                    let unknown: serde_json::Map<String, serde_json::Value> = fields
                        .into_iter()
                        .filter(|(key, _)| !known.contains_key(key))
                        .collect();
                    if !unknown.is_empty() {
                        record.preserved.push(Value::Object(unknown));
                    }
                    record.session = Some(session);
                }
                Err(_) => {
                    record.unreadable = Some(bytes.to_vec());
                    record.preserved.push(active);
                }
            }
        }
        record
    }

    fn retire(&mut self) {
        if let Some(old) = self.session.take() {
            self.pending.push(Revocation {
                url: old.url,
                user_id: old.user_id,
                token: old.token,
                retry_at_ms: 0,
            });
        }
    }
}

/// Where a device's directory session is kept across host starts.
#[async_trait]
pub trait DirectorySessionVault: Send + Sync + 'static {
    /// Execute the synchronous edit under the profile's update lock. Never
    /// perform an identity check or network call while inside this callback.
    async fn edit(
        &self,
        device_id: &str,
        action: &mut (dyn for<'r> FnMut(&'r mut DirectoryRecord) + Send),
    ) -> Result<()>;

    async fn snapshot(&self, device_id: &str) -> Result<DirectoryRecord> {
        let mut current = DirectoryRecord::default();
        self.edit(device_id, &mut |record| current = record.clone())
            .await?;
        Ok(current)
    }

    async fn load(&self, device_id: &str) -> Result<Option<PersistedDirectorySession>> {
        Ok(self.snapshot(device_id).await?.session)
    }

    async fn replace_if_current(
        &self,
        device_id: &str,
        expected: Option<&PersistedDirectorySession>,
        next: Option<&PersistedDirectorySession>,
        revoke_old: bool,
    ) -> Result<bool> {
        let mut matched = false;
        self.edit(device_id, &mut |record| {
            if record.unreadable.is_none() && record.session.as_ref() == expected {
                if revoke_old {
                    record.retire();
                }
                record.session = next.cloned();
                matched = true;
            }
        })
        .await?;
        Ok(matched)
    }
}

/// The profile's credential vault (`<user root>/data`, the same vault as the
/// account sign-in), one entry per device id.
pub struct VaultDirectorySessions;

impl VaultDirectorySessions {
    fn entry(device_id: &str) -> String {
        format!("account-directory-session:{device_id}")
    }

    fn vault() -> Result<openbitfun_services_core::credential_vault::CredentialVault> {
        crate::account_identity::profile_credential_vault().map_err(|e| anyhow!(e))
    }
}

#[async_trait]
impl DirectorySessionVault for VaultDirectorySessions {
    async fn edit(
        &self,
        device_id: &str,
        action: &mut (dyn for<'r> FnMut(&'r mut DirectoryRecord) + Send),
    ) -> Result<()> {
        let vault = Self::vault()?;
        let key = Self::entry(device_id);
        let _guard = vault.update_lock().await?;
        let stored = vault.get(&key).await?;
        let mut record = stored
            .as_deref()
            .map(DirectoryRecord::decode)
            .unwrap_or_default();
        let original = record.clone();
        action(&mut record);
        if record != original {
            if original.unreadable.is_some() {
                // No read, failed login or retirement may rewrite this slot.
                if record.session.is_none() {
                    return Err(anyhow!("Directory session record is unreadable"));
                }
                log::warn!("Preserving unreadable directory data while saving a fresh session");
            }
            if record.session.is_none() && record.pending.is_empty() && record.preserved.is_empty()
            {
                vault.remove(&key).await?;
            } else {
                vault.set(&key, &serde_json::to_vec(&record)?).await?;
            }
        }
        Ok(())
    }
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// The real login: the identity access token, the directory's
/// `/api/auth/login`, its `/api/auth/logout`, and the cloud node's ensure.
pub struct IdentityDirectoryLogin {
    host_is_cli: bool,
}

impl IdentityDirectoryLogin {
    pub fn new(host_is_cli: bool) -> Self {
        Self { host_is_cli }
    }
}

#[async_trait]
impl DirectoryLogin for IdentityDirectoryLogin {
    async fn login(&self, url: &str, device: &DeviceIdentity) -> Result<AccountSession> {
        let client = AccountClient::new();
        let kind = client.reported_device_kind(url, self.host_is_cli);
        let (session, _) = client
            .exchange_identity_with_kind(url, device, kind, None)
            .await?;
        Ok(session)
    }

    async fn revoke(&self, url: &str, session: &AccountSession) {
        if let Err(error) = AccountClient::new().revoke_token(url, session).await {
            log::warn!("Account directory sign-out failed: {error}");
        }
    }

    async fn try_revoke(&self, url: &str, session: &AccountSession) -> Result<()> {
        AccountClient::new().revoke_token(url, session).await
    }

    async fn ensure(&self, url: &str) -> Result<()> {
        let endpoint = ensure_url(url).ok_or_else(|| anyhow!("no cloud node address"))?;
        let mut identity =
            crate::account_identity::AccountIdentityClient::from_environment().await?;
        let token = identity
            .access_token()
            .await?
            .ok_or_else(|| anyhow!("not signed in"))?;
        let response = super::relay_http::relay_http_client()
            .post(endpoint)
            .bearer_auth(token)
            .timeout(Duration::from_secs(20))
            .send()
            .await?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(anyhow!(
                "cloud node ensure answered HTTP {}",
                response.status()
            ))
        }
    }

    async fn current_account(&self) -> Result<Option<String>> {
        let mut identity =
            crate::account_identity::AccountIdentityClient::from_environment().await?;
        identity
            .me()
            .await?
            .map(|profile| {
                profile
                    .user
                    .identity_id()
                    .ok_or_else(|| anyhow!("Unsupported account identity"))
            })
            .transpose()
    }
}

struct Entry {
    device_id: String,
    at: Instant,
    session: AccountSession,
    /// When the directory issued the token (unix ms).
    issued_at_ms: i64,
    retry_at_ms: i64,
}

impl Entry {
    fn record(&self, url: &str) -> PersistedDirectorySession {
        PersistedDirectorySession::of(url, &self.device_id, &self.session, self.issued_at_ms)
    }
}

/// The process's directory session (one signed-in account at a time).
pub struct DirectorySessions {
    url: String,
    login: Arc<dyn DirectoryLogin>,
    entry: Mutex<Option<Entry>>,
    /// Account id -> when its ensure last ran and whether it succeeded.
    ensured: Arc<StdMutex<HashMap<String, (Instant, bool)>>>,
    /// Keeps the session across host starts (none in tests by default).
    vault: Option<Arc<dyn DirectorySessionVault>>,
}

impl DirectorySessions {
    pub fn new(url: impl Into<String>, login: Arc<dyn DirectoryLogin>) -> Self {
        Self {
            url: url.into(),
            login,
            entry: Mutex::new(None),
            ensured: Arc::new(StdMutex::new(HashMap::new())),
            vault: None,
        }
    }

    /// Keeps the session in `vault` across host starts.
    pub fn with_vault(mut self, vault: Arc<dyn DirectorySessionVault>) -> Self {
        self.vault = Some(vault);
        self
    }

    /// The directory from the environment with the real identity login.
    pub fn from_environment(host_is_cli: bool) -> Self {
        Self::new(
            account_directory_url(),
            Arc::new(IdentityDirectoryLogin::new(host_is_cli)),
        )
        .with_vault(Arc::new(VaultDirectorySessions))
    }

    /// The directory base URL every new-version path joins its API paths on.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The session for `device` and the directory URL, signing in when there
    /// is none, it belongs to another device, or it aged out.
    pub async fn context(&self, device: &DeviceIdentity) -> Result<(AccountSession, String)> {
        let mut entry = self.entry.lock().await;
        let id = &device.device_id;
        if let Some(current) = entry.as_mut() {
            if current.device_id == *id && current.at.elapsed() < MAX_SESSION_AGE {
                if current.retry_at_ms <= unix_ms() {
                    current.retry_at_ms = self.flush(id, false).await?;
                }
                return Ok((current.session.clone(), self.url.clone()));
            }
            let record = current.record(&self.url);
            if current.device_id == *id && self.reusable(device, &record).await? {
                if let Some(vault) = &self.vault {
                    let stored = vault.snapshot(id).await?;
                    if stored.session.as_ref() != Some(&record) {
                        if stored.unreadable.is_some() {
                            self.revoke_in_background(self.url.clone(), current.session.clone());
                        }
                        *entry = None;
                        return Err(anyhow!("Directory session changed in another host"));
                    }
                }
                current.retry_at_ms = self.flush(id, false).await?;
                current.at = Instant::now();
                return Ok((current.session.clone(), self.url.clone()));
            }
            // A device change must retire the original device's credential
            // before reading the destination's independent vault slot.
            let previous = entry.take().expect("current session");
            self.retire(&previous, false).await?;
        }
        let mut retry_at_ms = i64::MAX;
        let mut unreadable = None;
        if let Some(vault) = &self.vault {
            let snapshot = vault.snapshot(id).await?;
            let saved = snapshot.session;
            unreadable = snapshot.unreadable;
            if let Some(record) = &saved {
                if self.reusable(device, record).await? {
                    let session = record.session().expect("checked device secret");
                    if vault.load(id).await? != saved {
                        return Err(anyhow!("Directory session changed in another host"));
                    }
                    retry_at_ms = self.flush(id, false).await?;
                    self.ensure_in_background(&session.user_id);
                    *entry = Some(Entry {
                        device_id: id.clone(),
                        at: Instant::now(),
                        session: session.clone(),
                        issued_at_ms: record.issued_at_ms,
                        retry_at_ms,
                    });
                    return Ok((session, self.url.clone()));
                }
                if !vault
                    .replace_if_current(id, Some(record), None, true)
                    .await?
                {
                    return Err(anyhow!("Directory session changed in another host"));
                }
            }
            if unreadable.is_none() {
                retry_at_ms = self.flush(id, false).await?;
            }
        }

        let session = self.login.login(&self.url, device).await?;
        let issued_at_ms = unix_ms();
        if let Some(vault) = &self.vault {
            let record = PersistedDirectorySession::of(&self.url, id, &session, issued_at_ms);
            let mut installed = false;
            let committed = vault
                .edit(id, &mut |current| {
                    if current.session.is_none() && current.unreadable == unreadable {
                        current.session = Some(record.clone());
                        installed = true;
                    }
                })
                .await
                .map(|()| installed);
            if !matches!(committed, Ok(true)) {
                // A competing login or a failed write cannot publish an
                // uncommitted identity into the process cache.
                if !vault
                    .load(id)
                    .await?
                    .is_some_and(|other| other.token == session.token)
                {
                    self.revoke_in_background(self.url.clone(), session);
                }
                committed?;
                return Err(anyhow!("Directory session changed in another host"));
            }
            if unreadable.is_some() {
                retry_at_ms = self.flush(id, false).await?;
            }
        }
        log::info!(
            "Account directory session ready: account={}, device={}",
            session.user_id,
            id
        );
        self.ensure_in_background(&session.user_id);
        *entry = Some(Entry {
            device_id: id.clone(),
            at: Instant::now(),
            session: session.clone(),
            issued_at_ms,
            retry_at_ms,
        });
        Ok((session, self.url.clone()))
    }

    async fn reusable(
        &self,
        device: &DeviceIdentity,
        record: &PersistedDirectorySession,
    ) -> Result<bool> {
        if record.url != self.url
            || record.device_id != device.device_id
            || record.age(unix_ms()) >= RENEW_AFTER
            || record.session().is_none()
        {
            return Ok(false);
        }
        Ok(self.login.current_account().await?.as_ref() == Some(&record.user_id))
    }

    async fn retire(&self, entry: &Entry, wait: bool) -> Result<()> {
        if let Some(vault) = &self.vault {
            let expected = entry.record(&self.url);
            let mut unreadable = false;
            let mut retired = false;
            vault
                .edit(&entry.device_id, &mut |record| {
                    unreadable = record.unreadable.is_some();
                    if record.session.as_ref() == Some(&expected) {
                        record.retire();
                        retired = true;
                    }
                })
                .await?;
            if retired {
                self.flush(&entry.device_id, wait).await?;
            }
            if !unreadable {
                return Ok(());
            }
            // Unlike a known competing retirement, an unreadable slot does
            // not establish that another host revoked our in-memory token.
        }
        if wait {
            self.login.revoke(&self.url, &entry.session).await;
        } else {
            self.revoke_in_background(self.url.clone(), entry.session.clone());
        }
        Ok(())
    }

    /// Claim before sending. A crash, timeout or rejected write leaves a
    /// retryable credential outside the session the hosts can restore.
    async fn flush(&self, id: &str, wait: bool) -> Result<i64> {
        let Some(vault) = &self.vault else {
            return Ok(i64::MAX);
        };
        let mut next = i64::MAX;
        let now = unix_ms();
        let mut claimed = Vec::new();
        vault
            .edit(id, &mut |record| {
                for task in &mut record.pending {
                    if task.retry_at_ms <= now {
                        task.retry_at_ms = now + 5 * 60_000;
                        claimed.push(task.clone());
                    }
                    next = next.min(task.retry_at_ms);
                }
            })
            .await?;
        if claimed.is_empty() {
            return Ok(next);
        }
        let id = id.to_string();
        let vault = vault.clone();
        let login = self.login.clone();
        let work = async move {
            for task in claimed {
                let old = AccountSession::new(task.token.clone(), task.user_id.clone(), [0; 32]);
                match login.try_revoke(&task.url, &old).await {
                    Ok(()) => {
                        if let Err(error) = vault
                            .edit(&id, &mut |record| {
                                record.pending.retain(|pending| pending != &task);
                            })
                            .await
                        {
                            log::warn!(
                                "Failed to save directory sign-out acknowledgement: {error:#}"
                            );
                        }
                    }
                    Err(error) => log::warn!("Directory sign-out deferred: {error:#}"),
                }
            }
        };
        if wait {
            work.await;
        } else {
            tokio::spawn(work);
        }
        Ok(next)
    }

    /// The signed-in identity's account id (`Ok(None)`: signed out; an error
    /// when it cannot be told now, for example offline).
    pub async fn signed_in_account(&self) -> Result<Option<String>> {
        self.login.current_account().await
    }

    /// The cached session while it is fresh, without any network call.
    pub async fn cached(&self) -> Option<(AccountSession, String)> {
        self.entry
            .lock()
            .await
            .as_ref()
            .filter(|entry| entry.at.elapsed() < MAX_SESSION_AGE && entry.retry_at_ms > unix_ms())
            .map(|entry| (entry.session.clone(), self.url.clone()))
    }

    /// Drops the cached session when it still holds `token` (the directory
    /// answered 401 for it); the next [`Self::context`] signs in again.
    pub async fn invalidate(&self, token: &str) {
        let mut entry = self.entry.lock().await;
        if entry
            .as_ref()
            .is_some_and(|entry| entry.session.token == token)
        {
            if let Some(dropped) = entry.take() {
                if let Some(vault) = &self.vault {
                    if let Err(error) = vault
                        .replace_if_current(
                            &dropped.device_id,
                            Some(&dropped.record(&self.url)),
                            None,
                            false,
                        )
                        .await
                    {
                        log::warn!("Failed to invalidate directory session: {error:#}");
                    }
                }
            }
            *entry = None;
        }
    }

    /// Signs out: revokes and forgets the session. Idempotent.
    pub async fn sign_out(&self) {
        let previous = self.entry.lock().await.take();
        if let Some(previous) = previous {
            if let Err(error) = self.retire(&previous, true).await {
                log::warn!("Directory sign-out not persisted: {error:#}");
                self.login.revoke(&self.url, &previous.session).await;
            }
            log::info!(
                "Account directory session closed: account={}",
                previous.session.user_id
            );
        }
    }

    /// Forgets the session when it belongs to another account than
    /// `account_id` (an account replacement), revoking it.
    pub async fn retire_other_account(&self, account_id: &str) {
        let stale = {
            let mut entry = self.entry.lock().await;
            if entry
                .as_ref()
                .is_some_and(|entry| entry.session.user_id != account_id)
            {
                entry.take()
            } else {
                None
            }
        };
        if let Some(stale) = stale {
            if let Err(error) = self.retire(&stale, true).await {
                log::warn!("Directory account switch not persisted: {error:#}");
                self.login.revoke(&self.url, &stale.session).await;
            }
        }
    }

    /// Runs `call` with the session; a 401 drops it and retries once with a
    /// fresh sign-in.
    pub async fn with_session<T, F, Fut>(&self, device: &DeviceIdentity, call: F) -> Result<T>
    where
        F: Fn(AccountSession, String) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let (session, url) = self.context(device).await?;
        let token = session.token.clone();
        match call(session, url).await {
            Err(error) if error_indicates_expired_token(&format!("{error:#}")) => {
                self.invalidate(&token).await;
                let (session, url) = self.context(device).await?;
                call(session, url).await
            }
            other => other,
        }
    }

    fn revoke_in_background(&self, url: String, session: AccountSession) {
        let login = Arc::clone(&self.login);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move { login.revoke(&url, &session).await });
        }
    }

    fn ensure_in_background(&self, account_id: &str) {
        const CLOUD_NODE_PROVISIONING_ENABLED: bool = false;
        if CLOUD_NODE_PROVISIONING_ENABLED {
            self.schedule_ensure(account_id);
        }
    }

    fn schedule_ensure(&self, account_id: &str) {
        {
            let mut ensured = self
                .ensured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match ensured.get(account_id) {
                Some((_, true)) => return,
                Some((at, false)) if at.elapsed() < ENSURE_RETRY => return,
                _ => {}
            }
            ensured.insert(account_id.to_string(), (Instant::now(), false));
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let login = Arc::clone(&self.login);
        let url = self.url.clone();
        let ensured = Arc::clone(&self.ensured);
        let account_id = account_id.to_string();
        handle.spawn(async move {
            let result = login.ensure(&url).await;
            let ok = result.is_ok();
            match result {
                Ok(()) => log::info!("Cloud node ensured: account={account_id}"),
                Err(error) => {
                    log::warn!("Cloud node ensure failed: account={account_id}, error={error}")
                }
            }
            ensured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(account_id, (Instant::now(), ok));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type LoginHook = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

    #[derive(Default)]
    struct FakeLogin {
        logins: AtomicUsize,
        revoked: StdMutex<Vec<String>>,
        ensures: AtomicUsize,
        fail_ensure: bool,
        account: StdMutex<String>,
        offline: std::sync::atomic::AtomicBool,
        during_login: StdMutex<Option<LoginHook>>,
    }

    #[async_trait]
    impl DirectoryLogin for FakeLogin {
        async fn login(&self, url: &str, device: &DeviceIdentity) -> Result<AccountSession> {
            assert_eq!(url, "https://directory.test/directory");
            let n = self.logins.fetch_add(1, Ordering::SeqCst) + 1;
            let account = self.account.lock().unwrap().clone();
            if account.is_empty() || self.offline.load(Ordering::SeqCst) {
                return Err(anyhow!("identity unavailable"));
            }
            let change = self.during_login.lock().unwrap().take();
            if let Some(change) = change {
                change.await;
            }
            Ok(AccountSession::new(
                format!("token-{n}-{}", device.device_id),
                account,
                [7; 32],
            ))
        }

        async fn revoke(&self, _url: &str, session: &AccountSession) {
            self.revoked.lock().unwrap().push(session.token.clone());
        }

        async fn ensure(&self, _url: &str) -> Result<()> {
            self.ensures.fetch_add(1, Ordering::SeqCst);
            if self.fail_ensure {
                Err(anyhow!("superagent_unavailable"))
            } else {
                Ok(())
            }
        }

        async fn current_account(&self) -> Result<Option<String>> {
            if self.offline.load(Ordering::SeqCst) {
                return Err(anyhow!("offline"));
            }
            let account = self.account.lock().unwrap().clone();
            Ok(Some(account).filter(|account| !account.is_empty()))
        }
    }

    /// The vault of one profile, shared by the "processes" of a test.
    #[derive(Default)]
    struct MemoryVault(
        StdMutex<HashMap<String, PersistedDirectorySession>>,
        StdMutex<HashMap<String, Vec<Revocation>>>,
    );

    #[async_trait]
    impl DirectorySessionVault for MemoryVault {
        async fn edit(
            &self,
            device_id: &str,
            action: &mut (dyn for<'r> FnMut(&'r mut DirectoryRecord) + Send),
        ) -> Result<()> {
            let mut active = self.0.lock().unwrap();
            let mut pending = self.1.lock().unwrap();
            let mut record = DirectoryRecord {
                session: active.remove(device_id),
                pending: pending.remove(device_id).unwrap_or_default(),
                ..Default::default()
            };
            action(&mut record);
            if let Some(session) = record.session {
                active.insert(device_id.into(), session);
            }
            if !record.pending.is_empty() {
                pending.insert(device_id.into(), record.pending);
            }
            Ok(())
        }
    }

    fn kept(fake: &Arc<FakeLogin>, vault: &Arc<MemoryVault>) -> DirectorySessions {
        sessions(fake).with_vault(vault.clone())
    }

    #[tokio::test]
    async fn signed_out_cli_polls_do_not_probe_the_directory() {
        // Use the real profile vault in an isolated process. Never change the
        // profile of other tests or read the user's account credentials.
        const CHILD_ROOT: &str = "OPENBITFUN_TEST_SIGNED_OUT_CLI_ROOT";
        if std::env::var_os(CHILD_ROOT).is_none() {
            let root = tempfile::tempdir().unwrap();
            let mut child = openbitfun_services_core::process_manager::create_tokio_command(
                std::env::current_exe().unwrap(),
            );
            child
                .args(["--exact", "remote_connect::directory_session::tests::signed_out_cli_polls_do_not_probe_the_directory"])
                .env(CHILD_ROOT, root.path())
                .env("OPENBITFUN_USER_ROOT", root.path())
                .env("OPENBITFUN_ACCOUNT_API_URL", "http://127.0.0.1:1")
                .env("NO_PROXY", "127.0.0.1")
                .kill_on_drop(true);
            let result = tokio::time::timeout(Duration::from_secs(15), child.output())
                .await
                .expect("profile vault operation timed out")
                .unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(root
                .path()
                .join("data/.market_credentials_vault.key")
                .is_file());
            return;
        }
        assert_eq!(
            std::env::var_os(CHILD_ROOT),
            std::env::var_os("OPENBITFUN_USER_ROOT")
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/directory", listener.local_addr().unwrap());
        let device = device("dev-a");
        let id = &device.device_id;
        let vault = VaultDirectorySessions;
        let session = AccountSession::new("old".into(), "acct".into(), [7; 32]);
        let saved = PersistedDirectorySession::of(&url, id, &session, unix_ms());
        assert!(vault
            .replace_if_current(id, None, Some(&saved), false)
            .await
            .unwrap());
        let claim = || vault.replace_if_current(id, Some(&saved), None, true);
        let (a, b) = tokio::join!(claim(), claim());
        assert_ne!(a.unwrap(), b.unwrap());
        assert!(vault.load(id).await.unwrap().is_none());
        let sessions = DirectorySessions::new(url, Arc::new(IdentityDirectoryLogin::new(true)))
            .with_vault(Arc::new(VaultDirectorySessions));
        // Simulate a crash before sending the request. On restart a 429
        // defers retry, and an already revoked credential (401) finishes it.
        for status in ["429 Too Many Requests", "401 Unauthorized"] {
            let reply = async {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0; 2048];
                let len = socket.read(&mut buffer).await.unwrap();
                assert!(buffer[..len].starts_with(b"POST /directory/api/auth/logout "));
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            };
            let (sent, _) = tokio::join!(sessions.flush(id, true), reply);
            sent.unwrap();
            if status.starts_with("429") {
                sessions.flush(id, true).await.unwrap();
                vault
                    .edit(id, &mut |state| {
                        assert_eq!(state.pending.len(), 1);
                        assert!(state.pending[0].retry_at_ms > unix_ms());
                        state.pending[0].retry_at_ms = 0;
                    })
                    .await
                    .unwrap();
            }
        }
        vault
            .edit(id, &mut |state| assert!(state.pending.is_empty()))
            .await
            .unwrap();
        for _ in 0..3 {
            tokio::select! {
                _ = listener.accept() => panic!("signed-out CLI contacted the directory"),
                result = sessions.context(&device) => {
                    assert_eq!(result.unwrap_err().to_string(), "Sign in to continue");
                }
            }
        }
        assert!(vault.load(id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_unreadable_kept_record_is_left_alone_until_a_new_session_replaces_it() {
        // Use the real profile vault in an isolated process. Never change the
        // profile of other tests or read the user's account credentials.
        const CHILD_ROOT: &str = "OPENBITFUN_TEST_UNREADABLE_DIRECTORY_ROOT";
        if std::env::var_os(CHILD_ROOT).is_none() {
            let root = tempfile::tempdir().unwrap();
            let mut child = openbitfun_services_core::process_manager::create_tokio_command(
                std::env::current_exe().unwrap(),
            );
            child
                .args(["--exact", "remote_connect::directory_session::tests::an_unreadable_kept_record_is_left_alone_until_a_new_session_replaces_it"])
                .env(CHILD_ROOT, root.path())
                .env("OPENBITFUN_USER_ROOT", root.path())
                .kill_on_drop(true);
            let result = tokio::time::timeout(Duration::from_secs(15), child.output())
                .await
                .expect("profile vault operation timed out")
                .unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(root
                .path()
                .join("data/.market_credentials_vault.key")
                .is_file());
            return;
        }
        assert_eq!(
            std::env::var_os(CHILD_ROOT),
            std::env::var_os("OPENBITFUN_USER_ROOT")
        );
        let root = std::path::PathBuf::from(std::env::var_os("OPENBITFUN_USER_ROOT").unwrap());
        let data = root.join("data");
        let vault = openbitfun_services_core::credential_vault::CredentialVault::new(
            data.join(".market_credentials_vault.key"),
            data.join("market_credentials_vault.json"),
        );
        let key = VaultDirectorySessions::entry("dev-a");
        let unreadable = b"not json".to_vec();
        vault.set(&key, &unreadable).await.unwrap();
        let store = VaultDirectorySessions;
        assert!(store.load("dev-a").await.unwrap().is_none());
        let stale = PersistedDirectorySession::of(
            "https://directory.test/directory",
            "dev-a",
            &AccountSession::new("stale".into(), "acct-1".into(), [1; 32]),
            unix_ms(),
        );
        assert!(!store
            .replace_if_current("dev-a", Some(&stale), None, true)
            .await
            .unwrap());
        assert_eq!(
            vault.get(&key).await.unwrap().as_deref(),
            Some(&unreadable[..])
        );
        let fake = Arc::new(FakeLogin::default());
        let sessions = sessions(&fake).with_vault(Arc::new(VaultDirectorySessions));
        sessions.sign_out().await;
        assert_eq!(
            vault.get(&key).await.unwrap().as_deref(),
            Some(&unreadable[..])
        );
        let (fresh, _) = sessions.context(&device("dev-a")).await.unwrap();
        assert_eq!(fake.logins.load(Ordering::SeqCst), 1);
        let saved = store.load("dev-a").await.unwrap().unwrap();
        assert_eq!(saved.token, fresh.token);
        sessions.sign_out().await;
        assert!(fake.revoked.lock().unwrap().contains(&fresh.token));
        assert!(store.load("dev-a").await.unwrap().is_none());
        let retained = vault.get(&key).await.unwrap().unwrap();
        let (next, _) = sessions.context(&device("dev-a")).await.unwrap();
        sessions.sign_out().await;
        assert!(fake.revoked.lock().unwrap().contains(&next.token));
        assert_eq!(vault.get(&key).await.unwrap().unwrap(), retained);

        // A live host can still revoke the credential it holds if the vault
        // becomes unreadable after sign-in. Do not disturb the new bytes.
        for damaged in [
            b"{}".as_slice(),
            br#"{"pendingRevocations":[]}"#,
            &unreadable,
        ] {
            let (active, _) = sessions.context(&device("dev-a")).await.unwrap();
            vault.set(&key, damaged).await.unwrap();
            sessions.sign_out().await;
            assert!(fake.revoked.lock().unwrap().contains(&active.token));
            assert_eq!(vault.get(&key).await.unwrap().unwrap(), damaged);
        }

        // Some newly booted hosts cannot represent a monotonic timestamp
        // twelve hours in the past.
        if let Some(then) = Instant::now().checked_sub(MAX_SESSION_AGE) {
            let (aged, _) = sessions.context(&device("dev-a")).await.unwrap();
            sessions.entry.lock().await.as_mut().unwrap().at = then;
            vault.set(&key, &unreadable).await.unwrap();
            assert!(sessions.context(&device("dev-a")).await.is_err());
            settle().await;
            assert!(fake.revoked.lock().unwrap().contains(&aged.token));
        }

        // Another host changes the unreadable slot while login is in flight.
        // Its new record and outstanding logout must win the race.
        let future = serde_json::to_vec(&serde_json::json!({
            "newSessionShape": 2,
            "pendingRevocations": [{
                "url": sessions.url(), "user_id": "acct-1", "token": "previous",
                "retry_at_ms": i64::MAX
            }]
        }))
        .unwrap();
        let writer = vault.clone();
        let next = future.clone();
        let slot = key.clone();
        *fake.during_login.lock().unwrap() = Some(Box::pin(async move {
            writer.set(&slot, &next).await.unwrap();
        }));
        assert!(sessions.context(&device("dev-a")).await.is_err());
        assert_eq!(vault.get(&key).await.unwrap().unwrap(), future);
        assert!(sessions.cached().await.is_none());
        fake.offline.store(true, Ordering::SeqCst);
        assert!(sessions.context(&device("dev-a")).await.is_err());
        assert_eq!(vault.get(&key).await.unwrap().unwrap(), future);
        fake.offline.store(false, Ordering::SeqCst);
        let (restored, _) = sessions.context(&device("dev-a")).await.unwrap();
        let bytes = vault.get(&key).await.unwrap().unwrap();
        let record = DirectoryRecord::decode(&bytes);
        assert_eq!(record.session.unwrap().token, restored.token);
        assert_eq!(record.pending.len(), 1);
        assert_eq!(record.pending[0].token, "previous");
        assert_eq!(
            record.preserved,
            vec![serde_json::json!({"newSessionShape": 2})]
        );
        sessions.sign_out().await;
        assert!(fake.revoked.lock().unwrap().contains(&restored.token));
        let after = DirectoryRecord::decode(&vault.get(&key).await.unwrap().unwrap());
        assert!(after.session.is_none());
        assert_eq!(after.pending.len(), 1);
        assert_eq!(after.pending[0].token, "previous");
        assert_eq!(after.preserved, record.preserved);
    }

    #[test]
    fn future_top_level_fields_survive_a_readable_record() {
        let session = AccountSession::new("active".into(), "acct-1".into(), [3; 32]);
        let saved =
            PersistedDirectorySession::of("https://d.test/directory", "dev-a", &session, 42);
        let mut json = serde_json::to_value(&saved).unwrap();
        json["futureTopLevelField"] = serde_json::json!({"shape": 2});
        json["futureTopLevelScalar"] = serde_json::json!("kept");
        let record = DirectoryRecord::decode(&serde_json::to_vec(&json).unwrap());
        assert_eq!(record.session.as_ref(), Some(&saved));
        assert_eq!(
            record.preserved,
            vec![serde_json::json!({
                "futureTopLevelField": {"shape": 2},
                "futureTopLevelScalar": "kept"
            })]
        );
        let encoded = serde_json::to_value(&record).unwrap();
        assert!(encoded.get("futureTopLevelField").is_none());
        assert_eq!(
            serde_json::from_value::<PersistedDirectorySession>(encoded).unwrap(),
            saved
        );
        // Retiring the active session leaves both the queued logout and the
        // preserved future fields readable on the next load.
        let mut retired = record.clone();
        retired.retire();
        let after = DirectoryRecord::decode(&serde_json::to_vec(&retired).unwrap());
        assert!(after.unreadable.is_none());
        assert!(after.session.is_none());
        assert_eq!(after.pending.len(), 1);
        assert_eq!(after.pending[0].token, retired.pending[0].token);
        assert_eq!(after.preserved, retired.preserved);
    }

    #[test]
    fn unknown_revocations_do_not_hide_readable_sessions_or_other_jobs() {
        let session = AccountSession::new("active".into(), "acct-1".into(), [3; 32]);
        let saved =
            PersistedDirectorySession::of("https://d.test/directory", "dev-a", &session, 42);
        let mut json = serde_json::to_value(&saved).unwrap();
        json["pendingRevocations"] = serde_json::json!([
            {"future": true},
            {"url": saved.url, "user_id": "acct-1", "token": "old", "retry_at_ms": 5}
        ]);
        let record = DirectoryRecord::decode(&serde_json::to_vec(&json).unwrap());
        assert!(record.unreadable.is_none());
        assert_eq!(record.pending.len(), 1);
        assert_eq!(record.pending[0].token, "old");
        assert_eq!(record.preserved, vec![serde_json::json!({"future": true})]);
        let encoded = serde_json::to_vec(&record).unwrap();
        assert_eq!(
            serde_json::from_slice::<PersistedDirectorySession>(&encoded).unwrap(),
            saved
        );
        assert!(DirectoryRecord::decode(&encoded) == record);
    }

    #[tokio::test]
    async fn a_host_start_reuses_the_kept_session_instead_of_minting_another() {
        let fake = Arc::new(FakeLogin::default());
        let vault = Arc::new(MemoryVault::default());
        let (first, _) = kept(&fake, &vault).context(&device("dev-a")).await.unwrap();
        let record = vault.0.lock().unwrap()["dev-a"].clone();
        assert_eq!(record.token, first.token);
        assert_eq!(record.user_id, "acct-1");
        assert_eq!(record.url, "https://directory.test/directory");
        // Three more starts of the host.
        for _ in 0..3 {
            let (again, _) = kept(&fake, &vault).context(&device("dev-a")).await.unwrap();
            assert_eq!(again.token, first.token);
            assert_eq!(again.master_key, first.master_key);
        }
        assert_eq!(fake.logins.load(Ordering::SeqCst), 1);
        settle().await;
        assert!(fake.revoked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn signed_out_polls_and_host_restarts_retire_a_kept_token_once() {
        let fake = Arc::new(FakeLogin::default());
        let vault = Arc::new(MemoryVault::default());
        let device = device("dev-a");
        let (first, _) = kept(&fake, &vault).context(&device).await.unwrap();
        let desktop = kept(&fake, &vault);
        let cli = kept(&fake, &vault);
        fake.account.lock().unwrap().clear();
        for _ in 0..3 {
            let (a, b) = tokio::join!(desktop.context(&device), cli.context(&device));
            assert!(a.is_err() && b.is_err());
        }
        settle().await;
        assert_eq!(*fake.revoked.lock().unwrap(), vec![first.token.clone()]);
        assert!(vault.load("dev-a").await.unwrap().is_none());
        assert!(vault.1.lock().unwrap().is_empty());

        // Signing back into the same account must not resurrect the revoked token.
        let (fresh, _) = kept(&fake, &vault).context(&device).await.unwrap();
        assert_ne!(fresh.token, first.token);
        assert_eq!(desktop.context(&device).await.unwrap().0.token, fresh.token);
        assert_eq!(
            vault.load("dev-a").await.unwrap().unwrap().token,
            fresh.token
        );
        settle().await;
        assert_eq!(fake.revoked.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn temporary_identity_failure_does_not_retire_a_kept_session() {
        let fake = Arc::new(FakeLogin::default());
        let vault = Arc::new(MemoryVault::default());
        let device = device("dev-a");
        let (first, _) = kept(&fake, &vault).context(&device).await.unwrap();
        let restarted = kept(&fake, &vault);
        fake.offline.store(true, Ordering::SeqCst);
        assert!(restarted.context(&device).await.is_err());
        assert_eq!(fake.logins.load(Ordering::SeqCst), 1);
        fake.offline.store(false, Ordering::SeqCst);
        assert_eq!(
            restarted.context(&device).await.unwrap().0.token,
            first.token
        );
        settle().await;
        assert!(fake.revoked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_lost_login_race_cannot_publish_the_losing_identity() {
        let fake = Arc::new(FakeLogin::default());
        let vault = Arc::new(MemoryVault::default());
        let host = kept(&fake, &vault);
        let device = device("dev-a");
        let newer = AccountSession::new("newer".into(), "acct-2".into(), [5; 32]);
        let record = PersistedDirectorySession::of(host.url(), "dev-a", &newer, unix_ms());
        *fake.during_login.lock().unwrap() = Some(Box::pin(async move {
            vault.0.lock().unwrap().insert("dev-a".into(), record);
        }));
        assert!(host.context(&device).await.is_err());
        assert!(host.cached().await.is_none());
        *fake.account.lock().unwrap() = newer.user_id.clone();
        assert_eq!(host.context(&device).await.unwrap().0.token, newer.token);
        settle().await;
        assert_eq!(*fake.revoked.lock().unwrap(), vec!["token-1-dev-a"]);
    }

    #[tokio::test]
    async fn a_stale_host_cannot_retire_or_clear_a_newer_credential() {
        let fake = Arc::new(FakeLogin::default());
        let vault = Arc::new(MemoryVault::default());
        let device = device("dev-a");
        let desktop = kept(&fake, &vault);
        let (first, _) = desktop.context(&device).await.unwrap();
        let stale = vault.load("dev-a").await.unwrap().unwrap();
        let cli = kept(&fake, &vault);
        *fake.account.lock().unwrap() = "acct-2".into();
        let (fresh, _) = cli.context(&device).await.unwrap();
        assert!(!vault
            .replace_if_current("dev-a", Some(&stale), None, true)
            .await
            .unwrap());
        desktop.invalidate(&first.token).await;
        assert_eq!(
            vault.load("dev-a").await.unwrap().unwrap().token,
            fresh.token
        );
        settle().await;
        assert_eq!(*fake.revoked.lock().unwrap(), vec![first.token]);
    }

    #[tokio::test]
    async fn a_kept_session_near_expiry_or_of_another_account_is_revoked_and_replaced() {
        let fake = Arc::new(FakeLogin::default());
        let vault = Arc::new(MemoryVault::default());
        let (first, _) = kept(&fake, &vault).context(&device("dev-a")).await.unwrap();
        // Issued 16 days ago: replaced, and the old token revoked.
        vault
            .0
            .lock()
            .unwrap()
            .get_mut("dev-a")
            .unwrap()
            .issued_at_ms -= 16 * 86_400_000;
        let (second, _) = kept(&fake, &vault).context(&device("dev-a")).await.unwrap();
        assert_ne!(second.token, first.token);
        settle().await;
        assert_eq!(*fake.revoked.lock().unwrap(), vec![first.token.clone()]);
        assert_eq!(vault.0.lock().unwrap()["dev-a"].token, second.token);
        // Another account signed in while the host was down.
        *fake.account.lock().unwrap() = "acct-2".into();
        let other = DirectorySessions::new("https://directory.test/directory", fake.clone())
            .with_vault(vault.clone());
        let (third, _) = other.context(&device("dev-a")).await.unwrap();
        assert_eq!(third.user_id, "acct-2");
        settle().await;
        assert_eq!(
            *fake.revoked.lock().unwrap(),
            vec![first.token.clone(), second.token.clone()]
        );
        // A record for another directory is never sent to this one as a session.
        vault.0.lock().unwrap().get_mut("dev-a").unwrap().url = "https://old.test/directory".into();
        let (fourth, _) = other.context(&device("dev-a")).await.unwrap();
        assert_eq!(fourth.token, third.token, "the in-process session stays");
        assert_eq!(fake.logins.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn an_unreadable_kept_secret_signs_in_again_and_sign_out_forgets_the_record() {
        let fake = Arc::new(FakeLogin::default());
        let vault = Arc::new(MemoryVault::default());
        kept(&fake, &vault).context(&device("dev-a")).await.unwrap();
        vault
            .0
            .lock()
            .unwrap()
            .get_mut("dev-a")
            .unwrap()
            .device_secret = "not base64".into();
        let sessions = kept(&fake, &vault);
        let (second, _) = sessions.context(&device("dev-a")).await.unwrap();
        assert_eq!(fake.logins.load(Ordering::SeqCst), 2);
        assert_eq!(vault.0.lock().unwrap()["dev-a"].token, second.token);
        settle().await;
        assert_eq!(
            fake.revoked.lock().unwrap().len(),
            1,
            "the unreadable one is revoked"
        );
        sessions.sign_out().await;
        assert!(vault.0.lock().unwrap().is_empty());
        assert_eq!(fake.revoked.lock().unwrap().last(), Some(&second.token));
    }

    #[test]
    fn a_kept_record_round_trips_and_hides_its_secrets_from_debug() {
        let session = AccountSession::new("tok".into(), "acct-1".into(), [3; 32]);
        let record =
            PersistedDirectorySession::of("https://d.test/directory", "dev-a", &session, 42);
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(json["issuedAtMs"], 42);
        assert_eq!(json["deviceId"], "dev-a");
        assert!(json.get("pendingRevocations").is_none());
        let back: PersistedDirectorySession = serde_json::from_value(json).unwrap();
        assert_eq!(
            DirectoryRecord::decode(&serde_json::to_vec(&back).unwrap()).session,
            Some(back.clone())
        );
        assert_eq!(back.session().unwrap().master_key, [3; 32]);
        let debug = format!("{record:?}");
        assert!(!debug.contains("tok\"") && !debug.contains(&record.device_secret));
    }

    fn device(id: &str) -> DeviceIdentity {
        DeviceIdentity {
            device_id: id.to_string(),
            device_name: "Test".to_string(),
            mac_address: String::new(),
        }
    }

    fn sessions(fake: &Arc<FakeLogin>) -> DirectorySessions {
        *fake.account.lock().unwrap() = "acct-1".into();
        DirectorySessions::new("https://directory.test/directory", fake.clone())
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn directory_url_defaults_and_overrides() {
        assert_eq!(
            directory_url_from(None),
            openbitfun_product_domains::account::DEFAULT_ACCOUNT_DIRECTORY_URL
        );
        assert_eq!(
            directory_url_from(Some("http://127.0.0.1:19750/directory/")),
            "http://127.0.0.1:19750/directory"
        );
        // An unusable override falls back to the default, loudly.
        assert_eq!(
            directory_url_from(Some("ftp://x")),
            openbitfun_product_domains::account::DEFAULT_ACCOUNT_DIRECTORY_URL
        );
        assert_eq!(
            ensure_url("https://super.openbitfun.com/directory").as_deref(),
            Some("https://super.openbitfun.com/agent/api/v1/ensure")
        );
        assert_eq!(
            ensure_url("http://127.0.0.1:19750/directory").as_deref(),
            Some("http://127.0.0.1:19750/agent/api/v1/ensure")
        );
        assert_eq!(ensure_url("not a url"), None);
    }

    #[tokio::test]
    async fn signs_in_once_and_reuses_the_session() {
        let fake = Arc::new(FakeLogin::default());
        let sessions = sessions(&fake);
        let (first, url) = sessions.context(&device("dev-a")).await.unwrap();
        assert_eq!(url, "https://directory.test/directory");
        let (second, _) = sessions.context(&device("dev-a")).await.unwrap();
        assert_eq!(first.token, second.token);
        assert_eq!(fake.logins.load(Ordering::SeqCst), 1);
        assert_eq!(sessions.cached().await.unwrap().0.token, first.token);
        settle().await;
        // Sign-in must not provision a cloud node while Super Agent is disabled.
        assert_eq!(fake.ensures.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn unauthorized_signs_in_again_once() {
        let fake = Arc::new(FakeLogin::default());
        let sessions = sessions(&fake);
        let calls = AtomicUsize::new(0);
        let token = sessions
            .with_session(&device("dev-a"), |session, _| {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if call == 0 {
                        Err(anyhow!("invalid or expired token (HTTP 401 Unauthorized)"))
                    } else {
                        Ok(session.token)
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(token, "token-2-dev-a");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // Other errors are returned as they are.
        let error = sessions
            .with_session(&device("dev-a"), |_, _| async {
                Err::<(), _>(anyhow!("device key lookup failed (HTTP 404)"))
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("404"));
        assert_eq!(fake.logins.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn sign_out_revokes_and_the_next_use_signs_in_again() {
        let fake = Arc::new(FakeLogin::default());
        let sessions = sessions(&fake);
        let (first, _) = sessions.context(&device("dev-a")).await.unwrap();
        sessions.sign_out().await;
        assert_eq!(*fake.revoked.lock().unwrap(), vec![first.token.clone()]);
        assert!(sessions.cached().await.is_none());
        sessions.sign_out().await;
        assert_eq!(fake.revoked.lock().unwrap().len(), 1);
        let (second, _) = sessions.context(&device("dev-a")).await.unwrap();
        assert_ne!(first.token, second.token);
    }

    #[tokio::test]
    async fn another_account_retires_the_session() {
        let fake = Arc::new(FakeLogin::default());
        let sessions = sessions(&fake);
        let (first, _) = sessions.context(&device("dev-a")).await.unwrap();
        sessions.retire_other_account("acct-1").await;
        assert!(sessions.cached().await.is_some());
        sessions.retire_other_account("acct-2").await;
        assert!(sessions.cached().await.is_none());
        assert_eq!(*fake.revoked.lock().unwrap(), vec![first.token]);
    }

    #[tokio::test]
    async fn a_failed_ensure_never_fails_the_session_and_is_not_repeated_at_once() {
        let fake = Arc::new(FakeLogin {
            fail_ensure: true,
            ..FakeLogin::default()
        });
        let sessions = sessions(&fake);
        sessions.context(&device("dev-a")).await.unwrap();
        sessions.schedule_ensure("acct-1");
        settle().await;
        sessions.sign_out().await;
        sessions.context(&device("dev-a")).await.unwrap();
        sessions.schedule_ensure("acct-1");
        settle().await;
        assert_eq!(fake.ensures.load(Ordering::SeqCst), 1);
        assert_eq!(fake.logins.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn switching_device_ids_retires_each_original_slot() {
        let fake = Arc::new(FakeLogin::default());
        let vault = Arc::new(MemoryVault::default());
        let host = kept(&fake, &vault);
        let (a, _) = host.context(&device("a")).await.unwrap();
        let (b, _) = host.context(&device("b")).await.unwrap();
        let (fresh, _) = host.context(&device("a")).await.unwrap();
        assert_ne!(a.token, fresh.token);
        let (restored, _) = kept(&fake, &vault).context(&device("a")).await.unwrap();
        assert_eq!(restored.token, fresh.token);
        assert!(vault.load("b").await.unwrap().is_none());
        settle().await;
        assert_eq!(*fake.revoked.lock().unwrap(), vec![a.token, b.token]);
    }

    #[tokio::test]
    async fn another_device_id_signs_in_again() {
        let fake = Arc::new(FakeLogin::default());
        let sessions = sessions(&fake);
        let (first, _) = sessions.context(&device("dev-a")).await.unwrap();
        let (second, _) = sessions.context(&device("dev-b")).await.unwrap();
        assert_ne!(first.token, second.token);
        settle().await;
        assert_eq!(*fake.revoked.lock().unwrap(), vec![first.token]);
    }
}

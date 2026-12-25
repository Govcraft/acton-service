//! Shared, read-through signing key snapshots.
//!
//! A standalone manager serializes maintenance locally. Once an actor takes
//! ownership, every clone routes mutations to that actor. Reads use published
//! snapshots and never hold a cache lock across a database operation.

use acton_reactive::prelude::{ActorHandle, ActorHandleInterface, Request};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::{DateTime, TimeDelta, Utc};
use mti::prelude::{MagicTypeIdExt, V7};
use std::collections::HashMap;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::config::KeyRotationConfig;
use super::key_metadata::{KeyFormat, KeyStatus, SigningKeyMetadata};
use super::storage::KeyRotationStorage;
use crate::auth::AuthConfig;
use crate::error::Error;

/// A decoded signing key ready for signing or verification.
#[derive(Clone)]
pub struct CachedKey {
    /// Unique key identifier.
    pub kid: String,
    /// Cryptographic format of this key.
    pub format: KeyFormat,
    /// Raw key material decoded from base64.
    pub key_material: Vec<u8>,
    /// Current lifecycle status.
    pub status: KeyStatus,
}

impl std::fmt::Debug for CachedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedKey")
            .field("kid", &self.kid)
            .field("format", &self.format)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

struct VerificationKey {
    key: CachedKey,
    deadline: Option<DateTime<Utc>>,
}

impl VerificationKey {
    fn valid_at(&self, now: DateTime<Utc>) -> bool {
        self.deadline.is_none_or(|deadline| now < deadline)
    }
}

#[derive(Default)]
struct KeyCache {
    active_key: Option<CachedKey>,
    verification_keys: HashMap<String, VerificationKey>,
    last_refresh: Option<Instant>,
}

/// A checked drain window. The rotation frequency does not determine the
/// lifetime of tokens signed immediately before a rollover.
#[derive(Clone, Copy)]
struct TokenLifetime(i64);

impl TokenLifetime {
    fn from_auth(auth: &AuthConfig) -> Result<Self, Error> {
        let access = auth.tokens.access_token_lifetime_secs;
        let refresh = &auth.refresh_tokens;
        if access <= 0 || (refresh.enabled && refresh.lifetime_secs <= 0) {
            return Err(figment::Error::from("enabled token lifetimes must be positive").into());
        }
        Ok(Self(if refresh.enabled {
            access.max(refresh.lifetime_secs)
        } else {
            access
        }))
    }

    fn deadline(self, since: DateTime<Utc>, grace: u64) -> Result<DateTime<Utc>, Error> {
        i64::try_from(grace)
            .ok()
            .and_then(|secs| secs.checked_add(self.0))
            .and_then(TimeDelta::try_seconds)
            .and_then(|window| since.checked_add_signed(window))
            .ok_or_else(|| figment::Error::from("key drain deadline is out of range").into())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Maintenance {
    Refresh,
    RefreshIfStale,
    Retire,
    Check,
    Force,
}

impl Request for Maintenance {
    type Response = Result<Outcome, Arc<Error>>;
}

/// Keep signing material out of Acton's diagnostic message formatter.
#[derive(Clone, Default)]
pub(super) struct Outcome {
    pub retired: u64,
    pub rotated: Option<(Option<String>, SigningKeyMetadata)>,
}

impl std::fmt::Debug for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Outcome")
            .field("retired", &self.retired)
            .field("new_kid", &self.rotated.as_ref().map(|(_, next)| &next.kid))
            .finish()
    }
}

/// A cloneable signing and verification facade over a shared key snapshot.
///
/// The rotation actor is the sole writer after startup. Before startup the
/// same operation gate serializes standalone use and transfer of ownership.
/// A stopped actor never silently falls back to unmanaged rotation.
#[derive(Clone)]
pub struct KeyManager {
    storage: Arc<dyn KeyRotationStorage>,
    service_name: String,
    config: KeyRotationConfig,
    lifetime: TokenLifetime,
    cache: Arc<RwLock<KeyCache>>,
    pub(super) owner: Arc<Mutex<Option<ActorHandle>>>,
}

/// A dropped storage future may have committed its transaction. A synchronous
/// token generator must not keep using the preceding snapshot in that case.
struct SnapshotUpdate<'a> {
    manager: &'a KeyManager,
    published: bool,
}

impl Drop for SnapshotUpdate<'_> {
    fn drop(&mut self) {
        if !self.published {
            if let Err(error) = self.manager.clear_snapshot() {
                tracing::error!(%error, "failed to invalidate signing key snapshot");
            }
        }
    }
}

impl KeyManager {
    /// Create a standalone manager with the default token lifetimes.
    ///
    /// Use [Self::from_auth_config] for service-specific lifetimes.
    pub fn new(
        storage: Arc<dyn KeyRotationStorage>,
        service_name: impl Into<String>,
        config: KeyRotationConfig,
    ) -> Self {
        let defaults = AuthConfig::default();
        Self {
            storage,
            service_name: service_name.into(),
            config,
            lifetime: TokenLifetime(
                defaults
                    .tokens
                    .access_token_lifetime_secs
                    .max(defaults.refresh_tokens.lifetime_secs),
            ),
            cache: Arc::default(),
            owner: Arc::default(),
        }
    }

    /// Construct a manager using the longest enabled token lifetime and grace.
    ///
    /// # Errors
    ///
    /// Returns a configuration error for absent rotation settings, invalid
    /// intervals, nonpositive token lifetimes, unsupported signing formats,
    /// or unrepresentable deadlines.
    pub fn from_auth_config(
        storage: Arc<dyn KeyRotationStorage>,
        service_name: impl Into<String>,
        auth: &AuthConfig,
    ) -> Result<Self, Error> {
        let config = auth
            .key_rotation
            .clone()
            .ok_or_else(|| figment::Error::from("missing auth.key_rotation configuration"))?;
        if auth
            .paseto
            .as_ref()
            .is_some_and(|paseto| paseto.version != "v4" || paseto.purpose != "local")
        {
            return Err(
                figment::Error::from("automatic PASETO key rotation requires v4.local").into(),
            );
        }
        #[cfg(feature = "jwt")]
        if auth
            .jwt
            .as_ref()
            .is_some_and(|jwt| !jwt.algorithm.eq_ignore_ascii_case("HS256"))
        {
            // RFC 7518 section 3.2 requires longer keys for HS384 and HS512.
            return Err(figment::Error::from(
                "automatic rotation with a 32-byte JWT signing key requires HS256",
            )
            .into());
        }
        let manager = Self {
            lifetime: TokenLifetime::from_auth(auth)?,
            ..Self::new(storage, service_name, config)
        };
        manager.validate()?;
        Ok(manager)
    }

    fn validate(&self) -> Result<(), Error> {
        if self.config.rotation_period_secs == 0 || self.config.check_interval_secs == 0 {
            return Err(
                figment::Error::from("key rotation and check intervals must be positive").into(),
            );
        }
        if Instant::now()
            .checked_add(Duration::from_secs(self.config.check_interval_secs))
            .is_none()
        {
            return Err(figment::Error::from("key check interval is out of range").into());
        }
        self.drain_deadline(Utc::now())?;
        Ok(())
    }

    fn drain_deadline(&self, since: DateTime<Utc>) -> Result<DateTime<Utc>, Error> {
        self.lifetime
            .deadline(since, self.config.drain_grace_period_secs)
    }

    /// Replace the cache from one consistent selection of verification keys.
    pub async fn refresh_cache(&self) -> Result<(), Error> {
        self.request(Maintenance::Refresh).await.map(|_| ())
    }

    async fn ensure_fresh(&self) -> Result<(), Error> {
        if self.is_cache_stale()? {
            self.request(Maintenance::RefreshIfStale).await?;
        }
        Ok(())
    }

    fn read_cache(&self) -> Result<RwLockReadGuard<'_, KeyCache>, Error> {
        self.cache
            .read()
            .map_err(|_| Error::Internal("key cache lock poisoned".into()))
    }

    fn write_cache(&self) -> Result<RwLockWriteGuard<'_, KeyCache>, Error> {
        self.cache
            .write()
            .map_err(|_| Error::Internal("key cache lock poisoned".into()))
    }

    /// Read the last published signing key synchronously, without storage I/O.
    ///
    /// Actor startup publishes the first snapshot. Standalone users must first
    /// call [Self::refresh_cache] or [Self::rotate].
    pub fn cached_signing_key(&self) -> Result<Option<CachedKey>, Error> {
        Ok(self.read_cache()?.active_key.clone())
    }

    /// Read a named, unexpired verification key without storage I/O.
    pub fn cached_verification_key(&self, kid: &str) -> Result<Option<CachedKey>, Error> {
        Ok(self
            .read_cache()?
            .verification_keys
            .get(kid)
            .filter(|entry| entry.valid_at(Utc::now()))
            .map(|entry| entry.key.clone()))
    }

    /// Read all unexpired verification keys without storage I/O.
    pub fn cached_verification_keys(&self) -> Result<Vec<CachedKey>, Error> {
        let cache = self.read_cache()?;
        let now = Utc::now();
        Ok(cache
            .verification_keys
            .values()
            .filter(|entry| entry.valid_at(now))
            .map(|entry| entry.key.clone())
            .collect())
    }

    /// Obtain the current signing key, loading an empty or stale snapshot first.
    pub async fn get_signing_key(&self) -> Result<Option<CachedKey>, Error> {
        self.ensure_fresh().await?;
        self.cached_signing_key()
    }

    /// Look up a verification key for this service, respecting its drain
    /// deadline even between scheduled retirement checks.
    pub async fn get_verification_key(&self, kid: &str) -> Result<Option<CachedKey>, Error> {
        self.ensure_fresh().await?;
        if let Some(entry) = self.read_cache()?.verification_keys.get(kid) {
            return Ok(entry.valid_at(Utc::now()).then(|| entry.key.clone()));
        }

        // A different instance may have rotated since this snapshot. A miss
        // is read-only so it cannot reinsert an entry after local retirement.
        let Some(meta) = self.storage.get_key_by_kid(kid).await? else {
            return Ok(None);
        };
        if meta.kid != kid {
            return Ok(None);
        }
        Ok(self
            .verification_key(&meta)?
            .filter(|entry| entry.valid_at(Utc::now()))
            .map(|entry| entry.key))
    }

    /// Get all keys still valid for token verification.
    pub async fn get_all_verification_keys(&self) -> Result<Vec<CachedKey>, Error> {
        self.ensure_fresh().await?;
        self.cached_verification_keys()
    }

    /// Force rotation, returning the newly installed active key.
    pub async fn rotate(&self) -> Result<SigningKeyMetadata, Error> {
        self.request(Maintenance::Force)
            .await?
            .rotated
            .map(|(_, next)| next)
            .ok_or_else(|| Error::Conflict("rotation did not produce a signing key".into()))
    }

    /// Retire draining keys whose verification window has expired.
    pub async fn retire_expired(&self) -> Result<u64, Error> {
        Ok(self.request(Maintenance::Retire).await?.retired)
    }

    /// The service owning this manager's keys.
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    /// The underlying storage adapter for standalone schema management.
    ///
    /// Use the manager for lifecycle changes to maintain cache consistency.
    pub fn storage(&self) -> &Arc<dyn KeyRotationStorage> {
        &self.storage
    }

    async fn request(&self, operation: Maintenance) -> Result<Outcome, Error> {
        let owner = self.owner.lock().await;
        if let Some(actor) = owner.clone() {
            drop(owner);
            return actor
                .ask(operation)
                .await
                .map_err(|e| Error::Internal(format!("rotation actor unavailable: {e}")))?
                .map_err(|error| {
                    Arc::try_unwrap(error)
                        .unwrap_or_else(|error| Error::Internal(error.to_string()))
                });
        }
        self.apply(operation).await
    }

    fn is_cache_stale(&self) -> Result<bool, Error> {
        Ok(self
            .read_cache()?
            .last_refresh
            .is_none_or(|last| last.elapsed().as_secs() >= self.config.check_interval_secs))
    }

    fn verification_key(
        &self,
        meta: &SigningKeyMetadata,
    ) -> Result<Option<VerificationKey>, Error> {
        if meta.service_name != self.service_name {
            return Ok(None);
        }
        let deadline = match meta.status {
            KeyStatus::Active => None,
            KeyStatus::Retired => return Ok(None),
            KeyStatus::Draining => Some(self.existing_deadline(meta)?),
        };
        Ok(Some(VerificationKey {
            key: decode_key_metadata(meta)?,
            deadline,
        }))
    }

    fn existing_deadline(&self, meta: &SigningKeyMetadata) -> Result<DateTime<Utc>, Error> {
        if let Some(deadline) = meta.drain_expires_at {
            return Ok(deadline);
        }
        let since = meta.draining_since.ok_or_else(|| {
            Error::Internal(format!("missing drain start time for key {}", meta.kid))
        })?;
        self.drain_deadline(since)
    }

    async fn publish_snapshot(&self, require_active: bool) -> Result<(), Error> {
        let keys = self
            .storage
            .get_verification_keys(&self.service_name)
            .await?;
        let mut snapshot = KeyCache::default();
        for meta in keys {
            let Some(entry) = self.verification_key(&meta)? else {
                continue;
            };
            if meta.status == KeyStatus::Active
                && snapshot.active_key.replace(entry.key.clone()).is_some()
            {
                return Err(Error::Conflict(format!(
                    "multiple active signing keys for {}",
                    self.service_name
                )));
            }
            snapshot.verification_keys.insert(meta.kid, entry);
        }
        if require_active && snapshot.active_key.is_none() {
            return Err(Error::Conflict("no active key after rotation check".into()));
        }
        snapshot.last_refresh = Some(Instant::now());
        *self.write_cache()? = snapshot;
        Ok(())
    }

    /// Drop the published keys after shutdown or a failed reload.
    pub(super) fn clear_snapshot(&self) -> Result<(), Error> {
        *self.write_cache()? = KeyCache::default();
        Ok(())
    }

    /// Called under the standalone gate before publishing the actor.
    pub(super) async fn initialize(&self, config: &KeyRotationConfig) -> Result<Outcome, Error> {
        if &self.config != config {
            return Err(
                figment::Error::from("manager and actor key rotation settings differ").into(),
            );
        }
        self.validate()?;
        self.storage.initialize().await?;
        // Previous releases set draining_since but omitted drain_expires_at.
        for key in self
            .storage
            .get_verification_keys(&self.service_name)
            .await?
        {
            if key.service_name == self.service_name
                && key.status == KeyStatus::Draining
                && key.drain_expires_at.is_none()
            {
                self.storage
                    .set_missing_drain_deadline(&key.kid, self.existing_deadline(&key)?)
                    .await?;
            }
        }
        self.apply(Maintenance::Check).await
    }

    /// The actor serializes these operations on its mailbox. Standalone
    /// managers call the same implementation while holding the owner gate.
    pub(super) async fn apply(&self, operation: Maintenance) -> Result<Outcome, Error> {
        let mut outcome = Outcome::default();
        if operation == Maintenance::RefreshIfStale && !self.is_cache_stale()? {
            return Ok(outcome);
        }
        let mut update = SnapshotUpdate {
            manager: self,
            published: false,
        };
        let now = Utc::now();
        let check = matches!(operation, Maintenance::Check | Maintenance::Force);
        if check || operation == Maintenance::Retire {
            // A cancelled or failed write forces an asynchronous reload.
            self.write_cache()?.last_refresh = None;
            outcome.retired = self
                .storage
                .retire_expired_for(&self.service_name, now)
                .await?;
        }
        if check {
            outcome.rotated = self
                .rotate_if_due(now, operation == Maintenance::Force)
                .await?;
        }
        self.publish_snapshot(check).await?;
        update.published = true;
        Ok(outcome)
    }

    async fn rotate_if_due(
        &self,
        now: DateTime<Utc>,
        force: bool,
    ) -> Result<Option<(Option<String>, SigningKeyMetadata)>, Error> {
        let active = self.storage.get_active_key(&self.service_name).await?;
        if let Some(key) = &active {
            if key.service_name != self.service_name || key.status != KeyStatus::Active {
                return Err(Error::Conflict(
                    "active key does not belong to this service".into(),
                ));
            }
            // Do not replace an incompatible or malformed key before
            // discovering that we cannot verify its draining tokens.
            decode_key_metadata(key)?;
            if !force
                && key.activated_at.is_some_and(|at| {
                    let age = now.signed_duration_since(at).num_seconds();
                    age < 0 || (age as u64) < self.config.rotation_period_secs
                })
            {
                return Ok(None);
            }
        }
        let previous = active.map(|old| old.kid);
        let next = self.make_key(now, previous.is_none()).await?;
        let deadline = self.drain_deadline(now)?;
        match self
            .storage
            .replace_active_key(previous.as_deref(), &next, deadline)
            .await
        {
            Ok(()) => Ok(Some((previous, next))),
            Err(error) if !force => {
                // A sibling instance may have won the bootstrap or scheduled
                // rollover. Adopt only a demonstrably different active key.
                let winner = self.storage.get_active_key(&self.service_name).await?;
                if winner.is_some_and(|key| Some(&key.kid) != previous.as_ref()) {
                    Ok(None)
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn make_key(
        &self,
        now: DateTime<Utc>,
        bootstrap: bool,
    ) -> Result<SigningKeyMetadata, Error> {
        let mut key_bytes = [0u8; 32];
        if let (true, Some(path)) = (bootstrap, &self.config.bootstrap_key_path) {
            let bytes = tokio::fs::read(path).await.map_err(|error| {
                figment::Error::from(format!(
                    "failed to read bootstrap key {}: {error}",
                    path.display()
                ))
            })?;
            key_bytes = bytes.try_into().map_err(|_| {
                figment::Error::from("bootstrap key must contain exactly 32 raw bytes")
            })?;
        } else {
            rand::fill(&mut key_bytes);
        }
        Ok(SigningKeyMetadata {
            kid: "signkey".create_type_id::<V7>().to_string(),
            format: KeyFormat::PasetoV4Local,
            key_material: BASE64.encode(key_bytes),
            status: KeyStatus::Active,
            created_at: now,
            activated_at: Some(now),
            draining_since: None,
            retired_at: None,
            drain_expires_at: None,
            service_name: self.service_name.clone(),
            key_hash: blake3::hash(&key_bytes).to_hex().to_string(),
        })
    }
}

/// Decode a [`SigningKeyMetadata`] into a [`CachedKey`] with raw key material
fn decode_key_metadata(meta: &SigningKeyMetadata) -> Result<CachedKey, Error> {
    let key_material = BASE64.decode(&meta.key_material).map_err(|e| {
        Error::Internal(format!(
            "failed to decode base64 key material for kid '{}': {}",
            meta.kid, e
        ))
    })?;

    if meta.format != KeyFormat::PasetoV4Local || key_material.len() != 32 {
        return Err(Error::Internal(format!(
            "key '{}' is incompatible with 32-byte symmetric rotation",
            meta.kid
        )));
    }
    Ok(CachedKey {
        kid: meta.kid.clone(),
        format: meta.format,
        key_material,
        status: meta.status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::sync::RwLock;

    // -----------------------------------------------------------------------
    // Mock storage for testing
    // -----------------------------------------------------------------------

    /// A simple in-memory mock of KeyRotationStorage
    struct MockStorage {
        keys: RwLock<Vec<SigningKeyMetadata>>,
        retire_call_count: AtomicU64,
        replacement_barrier: Option<tokio::sync::Barrier>,
    }

    impl MockStorage {
        fn new() -> Self {
            Self {
                keys: RwLock::new(Vec::new()),
                retire_call_count: AtomicU64::new(0),
                replacement_barrier: None,
            }
        }

        fn with_keys(keys: Vec<SigningKeyMetadata>) -> Self {
            Self {
                keys: RwLock::new(keys),
                retire_call_count: AtomicU64::new(0),
                replacement_barrier: None,
            }
        }
    }

    #[async_trait]
    impl KeyRotationStorage for MockStorage {
        async fn store_key(&self, key: &SigningKeyMetadata) -> Result<(), Error> {
            let mut keys = self.keys.write().await;
            if keys.iter().any(|k| k.kid == key.kid) {
                return Err(Error::Conflict(format!(
                    "key with kid '{}' already exists",
                    key.kid
                )));
            }
            keys.push(key.clone());
            Ok(())
        }

        async fn replace_active_key(
            &self,
            previous: Option<&str>,
            next: &SigningKeyMetadata,
            deadline: DateTime<Utc>,
        ) -> Result<(), Error> {
            if let Some(barrier) = &self.replacement_barrier {
                barrier.wait().await;
            }
            let mut keys = self.keys.write().await;
            let active = keys
                .iter_mut()
                .find(|k| k.service_name == next.service_name && k.status == KeyStatus::Active);
            if active.as_ref().map(|k| k.kid.as_str()) != previous {
                return Err(Error::Conflict("active key changed".into()));
            }
            if let Some(old) = active {
                old.status = KeyStatus::Draining;
                old.draining_since = Some(next.created_at);
                old.drain_expires_at = Some(deadline);
            }
            keys.push(next.clone());
            Ok(())
        }

        async fn get_active_key(
            &self,
            service_name: &str,
        ) -> Result<Option<SigningKeyMetadata>, Error> {
            let keys = self.keys.read().await;
            Ok(keys
                .iter()
                .find(|k| k.service_name == service_name && k.status == KeyStatus::Active)
                .cloned())
        }

        async fn get_key_by_kid(&self, kid: &str) -> Result<Option<SigningKeyMetadata>, Error> {
            let keys = self.keys.read().await;
            Ok(keys.iter().find(|k| k.kid == kid).cloned())
        }

        async fn get_verification_keys(
            &self,
            service_name: &str,
        ) -> Result<Vec<SigningKeyMetadata>, Error> {
            let keys = self.keys.read().await;
            Ok(keys
                .iter()
                .filter(|k| {
                    k.service_name == service_name
                        && (k.status == KeyStatus::Active || k.status == KeyStatus::Draining)
                })
                .cloned()
                .collect())
        }

        async fn update_key_status(
            &self,
            kid: &str,
            new_status: KeyStatus,
            timestamp: DateTime<Utc>,
        ) -> Result<(), Error> {
            let mut keys = self.keys.write().await;
            let key = keys
                .iter_mut()
                .find(|k| k.kid == kid)
                .ok_or_else(|| Error::NotFound(format!("key '{}' not found", kid)))?;
            key.status = new_status;
            match new_status {
                KeyStatus::Active => key.activated_at = Some(timestamp),
                KeyStatus::Draining => key.draining_since = Some(timestamp),
                KeyStatus::Retired => key.retired_at = Some(timestamp),
            }
            Ok(())
        }

        async fn retire_expired_draining_keys(&self, now: DateTime<Utc>) -> Result<u64, Error> {
            self.retire_call_count.fetch_add(1, Ordering::Relaxed);
            let mut keys = self.keys.write().await;
            let mut count = 0u64;
            for key in keys.iter_mut() {
                if key.status == KeyStatus::Draining {
                    if let Some(expires) = key.drain_expires_at {
                        if expires <= now {
                            key.status = KeyStatus::Retired;
                            key.retired_at = Some(now);
                            count += 1;
                        }
                    }
                }
            }
            Ok(count)
        }

        async fn initialize(&self) -> Result<(), Error> {
            Ok(())
        }
    }

    // -----------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------

    fn test_config() -> KeyRotationConfig {
        KeyRotationConfig {
            enabled: true,
            rotation_period_secs: 3600,
            drain_grace_period_secs: 300,
            check_interval_secs: 60,
            retention_days: 90,
            bootstrap_key_path: None,
        }
    }

    fn sample_metadata(kid: &str, status: KeyStatus, service: &str) -> SigningKeyMetadata {
        let key_bytes = b"test-key-material-32-bytes!!!!!!";
        let key_b64 = BASE64.encode(key_bytes);
        let key_hash = blake3::hash(key_bytes).to_hex().to_string();
        SigningKeyMetadata {
            kid: kid.to_string(),
            format: KeyFormat::PasetoV4Local,
            key_material: key_b64,
            status,
            created_at: Utc::now(),
            activated_at: if status == KeyStatus::Active {
                Some(Utc::now())
            } else {
                None
            },
            draining_since: if status == KeyStatus::Draining {
                Some(Utc::now())
            } else {
                None
            },
            retired_at: None,
            drain_expires_at: if status == KeyStatus::Draining {
                Some(Utc::now() + chrono::Duration::seconds(3600))
            } else {
                None
            },
            service_name: service.to_string(),
            key_hash,
        }
    }

    // -----------------------------------------------------------------------
    // CachedKey tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_decode_key_metadata_valid_base64() {
        let meta = sample_metadata("kid-1", KeyStatus::Active, "svc");
        let cached = decode_key_metadata(&meta).expect("should decode");
        assert_eq!(cached.kid, "kid-1");
        assert_eq!(cached.format, KeyFormat::PasetoV4Local);
        assert_eq!(cached.status, KeyStatus::Active);
        assert_eq!(cached.key_material.len(), 32);
    }

    #[test]
    fn test_decode_key_metadata_invalid_base64() {
        let mut meta = sample_metadata("kid-bad", KeyStatus::Active, "svc");
        meta.key_material = "not-valid-base64!!!".to_string();
        let result = decode_key_metadata(&meta);
        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(err_msg.contains("base64"));
    }

    #[test]
    fn test_cached_key_clone() {
        let meta = sample_metadata("kid-clone", KeyStatus::Draining, "svc");
        let cached = decode_key_metadata(&meta).expect("should decode");
        let cloned = cached.clone();
        assert_eq!(cached.kid, cloned.kid);
        assert_eq!(cached.key_material, cloned.key_material);
    }

    // -----------------------------------------------------------------------
    // KeyManager construction tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_key_manager_new() {
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::new());
        let config = test_config();
        let mgr = KeyManager::new(storage, "my-service", config.clone());
        assert_eq!(mgr.service_name(), "my-service");
        assert_eq!(mgr.config.rotation_period_secs, 3600);
    }

    #[test]
    fn test_key_manager_is_clone() {
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::new());
        let mgr = KeyManager::new(storage, "svc", test_config());
        let cloned = mgr.clone();
        assert_eq!(cloned.service_name(), "svc");
    }

    #[test]
    fn test_key_manager_storage_accessor() {
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::new());
        let mgr = KeyManager::new(Arc::clone(&storage), "svc", test_config());
        // Verify we can access storage through the manager
        let _storage_ref = mgr.storage();
    }

    // -----------------------------------------------------------------------
    // Async KeyManager tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_refresh_cache_empty_storage() {
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::new());
        let mgr = KeyManager::new(storage, "svc", test_config());

        mgr.refresh_cache().await.expect("refresh should succeed");

        let cache = mgr.read_cache().unwrap();
        assert!(cache.active_key.is_none());
        assert!(cache.verification_keys.is_empty());
    }

    #[tokio::test]
    async fn test_refresh_cache_with_active_key() {
        let key = sample_metadata("kid-active", KeyStatus::Active, "svc");
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::with_keys(vec![key]));
        let mgr = KeyManager::new(storage, "svc", test_config());

        mgr.refresh_cache().await.expect("refresh should succeed");

        let cache = mgr.read_cache().unwrap();
        assert!(cache.active_key.is_some());
        assert_eq!(cache.active_key.as_ref().unwrap().kid, "kid-active");
        assert_eq!(cache.verification_keys.len(), 1);
        assert!(cache.verification_keys.contains_key("kid-active"));
    }

    #[tokio::test]
    async fn test_refresh_cache_with_active_and_draining() {
        let active = sample_metadata("kid-active", KeyStatus::Active, "svc");
        let draining = sample_metadata("kid-drain", KeyStatus::Draining, "svc");
        let storage: Arc<dyn KeyRotationStorage> =
            Arc::new(MockStorage::with_keys(vec![active, draining]));
        let mgr = KeyManager::new(storage, "svc", test_config());

        mgr.refresh_cache().await.expect("refresh should succeed");

        let cache = mgr.read_cache().unwrap();
        assert!(cache.active_key.is_some());
        assert_eq!(cache.verification_keys.len(), 2);
        assert!(cache.verification_keys.contains_key("kid-active"));
        assert!(cache.verification_keys.contains_key("kid-drain"));
    }

    #[tokio::test]
    async fn test_get_signing_key_returns_active() {
        let key = sample_metadata("kid-sign", KeyStatus::Active, "svc");
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::with_keys(vec![key]));
        // Use a very long check interval so the cache stays fresh after refresh
        let mut config = test_config();
        config.check_interval_secs = 9999;
        let mgr = KeyManager::new(storage, "svc", config);

        // Pre-populate cache
        mgr.refresh_cache().await.unwrap();

        let signing_key = mgr.get_signing_key().await.unwrap();
        assert!(signing_key.is_some());
        assert_eq!(signing_key.unwrap().kid, "kid-sign");
    }

    #[tokio::test]
    async fn test_get_signing_key_none_when_no_active() {
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::new());
        let mut config = test_config();
        config.check_interval_secs = 9999;
        let mgr = KeyManager::new(storage, "svc", config);
        mgr.refresh_cache().await.unwrap();

        let signing_key = mgr.get_signing_key().await.unwrap();
        assert!(signing_key.is_none());
    }

    #[tokio::test]
    async fn test_get_verification_key_from_cache() {
        let key = sample_metadata(
            "550e8400-e29b-41d4-a716-446655440000",
            KeyStatus::Active,
            "svc",
        );
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::with_keys(vec![key]));
        let mgr = KeyManager::new(storage, "svc", test_config());
        mgr.refresh_cache().await.unwrap();

        let result = mgr
            .get_verification_key("550e8400-e29b-41d4-a716-446655440000")
            .await
            .unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().kid, "550e8400-e29b-41d4-a716-446655440000");
    }

    #[tokio::test]
    async fn test_get_verification_key_cache_miss_falls_back_to_storage() {
        let key = sample_metadata("kid-miss", KeyStatus::Active, "svc");
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::with_keys(vec![key]));
        let mgr = KeyManager::new(storage, "svc", test_config());
        // Don't refresh cache -- simulate cache miss

        let result = mgr.get_verification_key("kid-miss").await.unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().kid, "kid-miss");

        // Verify it was inserted into cache
        let cache = mgr.read_cache().unwrap();
        assert!(cache.verification_keys.contains_key("kid-miss"));
    }

    #[tokio::test]
    async fn test_get_verification_key_retired_returns_none() {
        let key = sample_metadata("kid-retired", KeyStatus::Retired, "svc");
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::with_keys(vec![key]));
        let mgr = KeyManager::new(storage, "svc", test_config());

        let result = mgr.get_verification_key("kid-retired").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_get_verification_key_nonexistent_returns_none() {
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::new());
        let mgr = KeyManager::new(storage, "svc", test_config());

        let result = mgr
            .get_verification_key("kid-does-not-exist")
            .await
            .unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_get_all_verification_keys() {
        let active = sample_metadata("kid-a", KeyStatus::Active, "svc");
        let draining = sample_metadata("kid-d", KeyStatus::Draining, "svc");
        let storage: Arc<dyn KeyRotationStorage> =
            Arc::new(MockStorage::with_keys(vec![active, draining]));
        let mut config = test_config();
        config.check_interval_secs = 9999;
        let mgr = KeyManager::new(storage, "svc", config);
        mgr.refresh_cache().await.unwrap();

        let keys = mgr.get_all_verification_keys().await.unwrap();
        assert_eq!(keys.len(), 2);
        let kids: Vec<&str> = keys.iter().map(|k| k.kid.as_str()).collect();
        assert!(kids.contains(&"kid-a"));
        assert!(kids.contains(&"kid-d"));
    }

    #[tokio::test]
    async fn test_rotate_creates_new_key() {
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::new());
        let mgr = KeyManager::new(storage, "svc", test_config());

        let new_key = mgr.rotate().await.unwrap();
        assert_eq!(new_key.status, KeyStatus::Active);
        assert_eq!(new_key.service_name, "svc");
        assert_eq!(new_key.format, KeyFormat::PasetoV4Local);
        assert!(new_key.activated_at.is_some());
        assert!(!new_key.kid.is_empty());
        assert!(!new_key.key_hash.is_empty());

        // Verify the key identifier is a UUIDv7 TypeID.
        let parsed: mti::prelude::MagicTypeId = new_key.kid.parse().unwrap();
        assert_eq!(parsed.prefix().as_str(), "signkey");
        assert_eq!(parsed.suffix().to_uuid().get_version_num(), 7);

        // Verify key material is valid base64 that decodes to 32 bytes
        let decoded = BASE64.decode(&new_key.key_material).unwrap();
        assert_eq!(decoded.len(), 32);
    }

    #[tokio::test]
    async fn test_rotate_transitions_old_active_to_draining() {
        let old = sample_metadata("kid-old", KeyStatus::Active, "svc");
        let storage = Arc::new(MockStorage::with_keys(vec![old]));
        let mgr = KeyManager::new(
            Arc::clone(&storage) as Arc<dyn KeyRotationStorage>,
            "svc",
            test_config(),
        );

        let new_key = mgr.rotate().await.unwrap();
        assert_ne!(new_key.kid, "kid-old");

        // Check old key is now Draining
        let old_key = storage
            .get_key_by_kid("kid-old")
            .await
            .unwrap()
            .expect("old key should exist");
        assert_eq!(old_key.status, KeyStatus::Draining);
        assert_eq!(old_key.draining_since, Some(new_key.created_at));
        assert_eq!(
            old_key.drain_expires_at,
            Some(new_key.created_at + TimeDelta::seconds(604_800 + 300))
        );
    }

    #[tokio::test]
    async fn test_rotate_refreshes_cache() {
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::new());
        let mut config = test_config();
        config.check_interval_secs = 9999;
        let mgr = KeyManager::new(storage, "svc", config);

        let new_key = mgr.rotate().await.unwrap();

        // Cache should now have the new key
        let cache = mgr.read_cache().unwrap();
        assert!(cache.active_key.is_some());
        assert_eq!(cache.active_key.as_ref().unwrap().kid, new_key.kid);
    }

    #[tokio::test]
    async fn test_retire_expired_delegates_to_storage() {
        let storage = Arc::new(MockStorage::new());
        let mgr = KeyManager::new(
            Arc::clone(&storage) as Arc<dyn KeyRotationStorage>,
            "svc",
            test_config(),
        );

        let count = mgr.retire_expired().await.unwrap();
        assert_eq!(count, 0);
        assert_eq!(storage.retire_call_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn test_retire_expired_refreshes_cache_when_keys_retired() {
        // Create a draining key that has already expired
        let mut draining = sample_metadata("kid-expired", KeyStatus::Draining, "svc");
        draining.drain_expires_at = Some(Utc::now() - chrono::Duration::seconds(100));
        let storage = Arc::new(MockStorage::with_keys(vec![draining]));
        let mut config = test_config();
        config.check_interval_secs = 9999;
        let mgr = KeyManager::new(
            Arc::clone(&storage) as Arc<dyn KeyRotationStorage>,
            "svc",
            config,
        );

        // Pre-populate cache
        mgr.refresh_cache().await.unwrap();
        assert_eq!(mgr.read_cache().unwrap().verification_keys.len(), 1);

        // Retire expired
        let count = mgr.retire_expired().await.unwrap();
        assert_eq!(count, 1);

        // Cache should be refreshed and the retired key should be gone
        let cache = mgr.read_cache().unwrap();
        assert!(cache.verification_keys.is_empty());
    }

    #[tokio::test]
    async fn test_rotate_key_hash_matches_blake3() {
        let storage: Arc<dyn KeyRotationStorage> = Arc::new(MockStorage::new());
        let mgr = KeyManager::new(storage, "svc", test_config());

        let new_key = mgr.rotate().await.unwrap();

        // Verify the stored hash matches a fresh BLAKE3 of the key material
        let decoded = BASE64.decode(&new_key.key_material).unwrap();
        let expected_hash = blake3::hash(&decoded).to_hex().to_string();
        assert_eq!(new_key.key_hash, expected_hash);
    }

    #[tokio::test]
    async fn test_different_service_names_isolated() {
        let key_a = sample_metadata("kid-a", KeyStatus::Active, "svc-a");
        let key_b = sample_metadata("kid-b", KeyStatus::Active, "svc-b");
        let storage: Arc<dyn KeyRotationStorage> =
            Arc::new(MockStorage::with_keys(vec![key_a, key_b]));

        let mgr_a = KeyManager::new(Arc::clone(&storage), "svc-a", test_config());
        let mgr_b = KeyManager::new(Arc::clone(&storage), "svc-b", test_config());

        mgr_a.refresh_cache().await.unwrap();
        mgr_b.refresh_cache().await.unwrap();

        assert!(mgr_a.get_verification_key("kid-b").await.unwrap().is_none());
        assert!(mgr_b.get_verification_key("kid-a").await.unwrap().is_none());
        let key_a_cached = mgr_a.read_cache().unwrap();
        let key_b_cached = mgr_b.read_cache().unwrap();

        assert_eq!(key_a_cached.active_key.as_ref().unwrap().kid, "kid-a");
        assert_eq!(key_b_cached.active_key.as_ref().unwrap().kid, "kid-b");
    }

    #[tokio::test]
    async fn fresh_manager_loads_active_key_on_first_read() {
        let storage = Arc::new(MockStorage::with_keys(vec![sample_metadata(
            "current",
            KeyStatus::Active,
            "svc",
        )]));
        let manager = KeyManager::new(storage, "svc", test_config());
        assert_eq!(
            manager.get_signing_key().await.unwrap().unwrap().kid,
            "current"
        );
    }

    #[tokio::test]
    async fn expired_entries_are_unavailable_before_the_next_retirement_tick() {
        let mut old = sample_metadata("old", KeyStatus::Draining, "svc");
        old.drain_expires_at = Some(Utc::now() - TimeDelta::seconds(1));
        let storage = Arc::new(MockStorage::with_keys(vec![old]));
        let manager = KeyManager::new(storage, "svc", test_config());
        manager.refresh_cache().await.unwrap();
        assert!(manager.cached_verification_key("old").unwrap().is_none());
        assert!(manager.cached_verification_keys().unwrap().is_empty());
        assert!(manager.get_verification_key("old").await.unwrap().is_none());
        assert!(manager
            .get_all_verification_keys()
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn duplicate_active_keys_cannot_publish_ambiguous_snapshot() {
        let storage = Arc::new(MockStorage::with_keys(vec![
            sample_metadata("one", KeyStatus::Active, "svc"),
            sample_metadata("two", KeyStatus::Active, "svc"),
        ]));
        let manager = KeyManager::new(storage, "svc", test_config());
        assert!(matches!(
            manager.get_signing_key().await,
            Err(Error::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn standalone_writers_share_one_serialization_gate() {
        let storage = Arc::new(MockStorage::new());
        let manager = KeyManager::new(storage.clone(), "svc", test_config());
        let operations = (0..12).map(|_| {
            let manager = manager.clone();
            async move {
                manager.rotate().await.unwrap();
                manager.refresh_cache().await.unwrap();
            }
        });
        futures::future::join_all(operations).await;
        let active = storage.get_active_key("svc").await.unwrap().unwrap();
        assert_eq!(
            manager.get_signing_key().await.unwrap().unwrap().kid,
            active.kid
        );
        let keys = manager.get_all_verification_keys().await.unwrap();
        assert_eq!(keys.len(), 12);
        assert_eq!(
            keys.iter()
                .filter(|k| k.status == KeyStatus::Active)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn competing_bootstrap_instances_adopt_the_same_winner() {
        let storage = Arc::new(MockStorage {
            replacement_barrier: Some(tokio::sync::Barrier::new(2)),
            ..MockStorage::new()
        });
        let config = test_config();
        let left = KeyManager::new(storage.clone(), "svc", config.clone());
        let right = KeyManager::new(storage.clone(), "svc", config.clone());
        let (a, b) = tokio::join!(left.initialize(&config), right.initialize(&config));
        assert_ne!(a.unwrap().rotated.is_some(), b.unwrap().rotated.is_some());
        let winner = storage.get_active_key("svc").await.unwrap().unwrap();
        for manager in [left, right] {
            assert_eq!(
                manager.cached_signing_key().unwrap().unwrap().kid,
                winner.kid
            );
            assert_eq!(manager.cached_verification_keys().unwrap().len(), 1);
            assert!(manager
                .cached_verification_key(&winner.kid)
                .unwrap()
                .is_some());
        }
    }

    #[tokio::test]
    async fn cancelled_rotation_invalidates_snapshot_until_reloaded() {
        let storage = Arc::new(MockStorage {
            replacement_barrier: Some(tokio::sync::Barrier::new(2)),
            ..MockStorage::with_keys(vec![sample_metadata("old", KeyStatus::Active, "svc")])
        });
        let manager = KeyManager::new(storage, "svc", test_config());
        manager.refresh_cache().await.unwrap();
        assert!(manager.cached_signing_key().unwrap().is_some());
        // The first poll reaches the blocked replacement, then the other
        // branch drops the in-flight future without relying on wall time.
        tokio::select! {
            biased;
            _ = manager.rotate() => panic!("the storage transaction must be pending"),
            () = std::future::ready(()) => {}
        }
        assert!(manager.cached_signing_key().unwrap().is_none());
        assert_eq!(manager.get_signing_key().await.unwrap().unwrap().kid, "old");
    }

    #[tokio::test]
    async fn malformed_or_incompatible_active_keys_are_never_replaced() {
        let mut short = sample_metadata("short", KeyStatus::Active, "svc");
        short.key_material = BASE64.encode([0u8; 31]);
        let mut public = sample_metadata("public", KeyStatus::Active, "svc");
        public.format = KeyFormat::PasetoV4Public;
        for invalid in [short, public] {
            let storage = Arc::new(MockStorage::with_keys(vec![invalid.clone()]));
            let manager = KeyManager::new(storage.clone(), "svc", test_config());
            assert!(manager.rotate().await.is_err());
            assert_eq!(
                storage.get_active_key("svc").await.unwrap().unwrap().kid,
                invalid.kid
            );
            assert!(manager.cached_signing_key().unwrap().is_none());
        }
    }

    #[test]
    fn rejects_asymmetric_paseto_generation_for_symmetric_rotation() {
        let auth = AuthConfig {
            key_rotation: Some(test_config()),
            paseto: Some(crate::auth::PasetoGenerationConfig {
                version: "v4".into(),
                purpose: "public".into(),
                key_path: "unused".into(),
                issuer: None,
                audience: None,
            }),
            ..Default::default()
        };
        assert!(KeyManager::from_auth_config(Arc::new(MockStorage::new()), "svc", &auth).is_err());
    }

    #[cfg(feature = "jwt")]
    #[test]
    fn only_hs256_uses_the_available_jwt_rotation_key_size() {
        for algorithm in ["hs256", "HS384", "HS512", "RS256", "ES256"] {
            let auth = AuthConfig {
                key_rotation: Some(test_config()),
                jwt: Some(crate::auth::config::JwtGenerationConfig {
                    private_key_path: "unused".into(),
                    algorithm: algorithm.into(),
                    issuer: None,
                    audience: None,
                }),
                ..Default::default()
            };
            assert_eq!(
                KeyManager::from_auth_config(Arc::new(MockStorage::new()), "svc", &auth).is_ok(),
                algorithm == "hs256"
            );
        }
    }

    #[test]
    fn lifetimes_obey_enabled_token_types_and_checked_arithmetic() {
        let mut auth = AuthConfig::default();
        auth.tokens.access_token_lifetime_secs = 7200;
        auth.refresh_tokens.lifetime_secs = 300;
        let at = Utc::now();
        let deadline = |cfg: &AuthConfig| {
            TokenLifetime::from_auth(cfg)
                .unwrap()
                .deadline(at, 15)
                .unwrap()
        };
        assert_eq!(deadline(&auth), at + TimeDelta::seconds(7215));
        auth.refresh_tokens.lifetime_secs = 9000;
        assert_eq!(deadline(&auth), at + TimeDelta::seconds(9015));
        auth.refresh_tokens.enabled = false;
        assert_eq!(deadline(&auth), at + TimeDelta::seconds(7215));
        auth.tokens.access_token_lifetime_secs = -1;
        assert!(TokenLifetime::from_auth(&auth).is_err());
        assert!(TokenLifetime(10).deadline(at, u64::MAX).is_err());
        assert!(TokenLifetime(i64::MAX).deadline(at, 1).is_err());
    }
}

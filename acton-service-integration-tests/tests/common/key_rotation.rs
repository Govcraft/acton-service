//! Shared contract for the production key-rotation adapters.

use std::sync::Arc;

use acton_service::auth::{
    AuthConfig, KeyManager, KeyRotationConfig, KeyRotationStorage, KeyStatus,
};
use chrono::TimeDelta;

pub async fn contract(storage: impl KeyRotationStorage + 'static) {
    let storage = Arc::new(storage);
    storage.initialize().await.expect("initialize key storage");
    storage.initialize().await.expect("idempotent key schema");
    let mut auth = AuthConfig {
        key_rotation: Some(KeyRotationConfig {
            enabled: true,
            drain_grace_period_secs: 10,
            ..Default::default()
        }),
        ..Default::default()
    };
    auth.tokens.access_token_lifetime_secs = 30;
    auth.refresh_tokens.lifetime_secs = 120;
    let manager = KeyManager::from_auth_config(storage.clone(), "fixture-a", &auth)
        .expect("valid key rotation configuration");
    let first = manager.rotate().await.expect("bootstrap key");
    let deadline = first.created_at + TimeDelta::seconds(130);

    // A duplicate ID fails *after* the old key has been selected for
    // draining. The transaction must leave the old key active.
    assert!(storage
        .replace_active_key(Some(&first.kid), &first, deadline)
        .await
        .is_err());
    let current = storage
        .get_active_key("fixture-a")
        .await
        .expect("read active key")
        .expect("failed replacement preserved active key");
    assert_eq!(current.kid, first.kid);
    assert!(current.draining_since.is_none());

    let second = manager.rotate().await.expect("replace active key");
    let old = storage
        .get_key_by_kid(&first.kid)
        .await
        .expect("read old key")
        .expect("old key retained");
    assert_eq!(old.status, KeyStatus::Draining);
    let expires = old.drain_expires_at.expect("persisted deadline");
    assert_eq!(
        expires - old.draining_since.expect("drain start"),
        TimeDelta::seconds(130)
    );
    // Use a fresh ID here to isolate the stale-write check from uniqueness.
    let mut stale = second.clone();
    stale.kid = "fixture-stale".into();
    assert!(storage
        .replace_active_key(Some(&first.kid), &stale, deadline)
        .await
        .is_err());
    assert!(storage
        .replace_active_key(None, &stale, deadline)
        .await
        .is_err());
    assert!(storage.get_key_by_kid(&stale.kid).await.unwrap().is_none());

    // Independent services sharing a database can bootstrap concurrently.
    // Contenders for the same service must agree on a single active key.
    let mut left = first.clone();
    left.service_name = "fixture-race".into();
    left.kid = "fixture-left".into();
    let mut right = second.clone();
    right.service_name = left.service_name.clone();
    right.kid = "fixture-right".into();
    let (a, b) = tokio::join!(
        storage.replace_active_key(None, &left, deadline),
        storage.replace_active_key(None, &right, deadline),
    );
    assert_ne!(
        a.is_ok(),
        b.is_ok(),
        "competing bootstrap outcomes {a:?}, {b:?}"
    );
    let race = storage.get_verification_keys("fixture-race").await.unwrap();
    assert_eq!(race.len(), 1);
    assert_eq!(race[0].kid, if a.is_ok() { left.kid } else { right.kid });
    assert_eq!(
        storage
            .retire_expired_for("fixture-b", expires + TimeDelta::seconds(1))
            .await
            .expect("other service retirement"),
        0
    );
    assert_eq!(
        storage
            .retire_expired_for("fixture-a", expires - TimeDelta::seconds(1))
            .await
            .expect("before expiry"),
        0
    );
    assert_eq!(
        storage
            .retire_expired_for("fixture-a", expires)
            .await
            .expect("at expiry"),
        1
    );
    let keys = storage
        .get_verification_keys("fixture-a")
        .await
        .expect("read remaining keys");
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].kid, second.kid);

    // Reproduce a row written by versions that omitted drain_expires_at.
    storage
        .update_key_status(&second.kid, KeyStatus::Draining, deadline)
        .await
        .expect("legacy row");
    let repair = deadline + TimeDelta::seconds(130);
    storage
        .set_missing_drain_deadline(&second.kid, repair)
        .await
        .expect("repair missing deadline");
    storage
        .set_missing_drain_deadline(&second.kid, repair + TimeDelta::seconds(500))
        .await
        .expect("do not extend the repaired deadline");
    assert_eq!(
        storage
            .retire_expired_draining_keys(repair + TimeDelta::seconds(1))
            .await
            .expect("retire repaired key"),
        1
    );
}

use super::*;
use crate::auth::{AuthConfig, KeyRotationStorage, KeyStatus, TursoKeyRotationStorage};
use chrono::{TimeDelta, Utc};
use std::time::Duration;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const SERVICE: &str = "rotation-test";

struct Fixture {
    dir: tempfile::TempDir,
    database: Arc<libsql::Database>,
    storage: Arc<TursoKeyRotationStorage>,
    config: KeyRotationConfig,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let database = Arc::new(
            libsql::Builder::new_local(dir.path().join("keys.db"))
                .build()
                .await
                .unwrap(),
        );
        Self {
            dir,
            storage: Arc::new(TursoKeyRotationStorage::new(database.clone())),
            database,
            config: KeyRotationConfig {
                enabled: true,
                check_interval_secs: 10,
                drain_grace_period_secs: 7,
                ..Default::default()
            },
        }
    }

    fn manager(&self) -> KeyManager {
        let mut settings = AuthConfig {
            key_rotation: Some(self.config.clone()),
            ..Default::default()
        };
        settings.tokens.access_token_lifetime_secs = 120;
        settings.refresh_tokens.lifetime_secs = 360;
        KeyManager::from_auth_config(self.storage.clone(), SERVICE, &settings).unwrap()
    }

    async fn spawn(
        &self,
        runtime: &mut ActorRuntime,
        manager: KeyManager,
    ) -> anyhow::Result<ActorHandle> {
        KeyRotationAgent::spawn(
            runtime,
            manager,
            self.config.clone(),
            #[cfg(feature = "audit")]
            None,
        )
        .await
    }
}

#[tokio::test]
async fn scheduled_rotation_serializes_manager_operations_and_stops_its_timer() {
    let fixture = Fixture::new().await;
    let manager = fixture.manager();
    let mut runtime = ActonApp::launch_async().await;
    let clock = Arc::new(ManualClock::new());
    let (handle, schedule) = KeyRotationAgent::start(
        &mut runtime,
        manager.clone(),
        fixture.config.clone(),
        #[cfg(feature = "audit")]
        None,
        Some(clock.clone()),
    )
    .await
    .unwrap();

    let first = manager.get_signing_key().await.unwrap().unwrap();
    assert!(fixture.spawn(&mut runtime, manager.clone()).await.is_err());
    let conn = fixture.database.connect().unwrap();
    conn.execute(
        "UPDATE signing_keys SET activated_at = '2020-01-01T00:00:00+00:00'",
        (),
    )
    .await
    .unwrap();
    clock.advance(Duration::from_secs(fixture.config.check_interval_secs));
    assert_eq!(
        timeout(WAIT, schedule.wait_for_deliveries(1))
            .await
            .unwrap(),
        1
    );
    // An acknowledged refresh queues behind the tick, so it observes its full effect.
    timeout(WAIT, manager.refresh_cache())
        .await
        .unwrap()
        .unwrap();
    let second = manager.get_signing_key().await.unwrap().unwrap();
    assert_ne!(first.kid, second.kid);
    let old = fixture
        .storage
        .get_key_by_kid(&first.kid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.status, KeyStatus::Draining);
    let deadline = old.drain_expires_at.unwrap();
    assert_eq!(
        deadline - old.draining_since.unwrap(),
        TimeDelta::seconds(367)
    );
    assert_eq!(
        fixture
            .storage
            .retire_expired_for("another-service", deadline)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        fixture
            .storage
            .retire_expired_for(SERVICE, deadline - TimeDelta::nanoseconds(1))
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        fixture
            .storage
            .retire_expired_for(SERVICE, deadline)
            .await
            .unwrap(),
        1
    );

    handle.send(ForceRotation).await;
    let third = timeout(WAIT, manager.rotate()).await.unwrap().unwrap();
    let active = manager.get_signing_key().await.unwrap().unwrap();
    assert_eq!(active.kid, third.kid);
    assert_eq!(manager.get_all_verification_keys().await.unwrap().len(), 3);

    timeout(WAIT, handle.stop()).await.unwrap().unwrap();
    assert!(schedule.is_settled());
    assert!(manager.cached_signing_key().unwrap().is_none());
    assert!(manager.cached_verification_keys().unwrap().is_empty());
    assert!(timeout(WAIT, manager.rotate()).await.unwrap().is_err());
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn stop_finishes_queued_forced_rotations_before_returning() {
    let fixture = Fixture::new().await;
    let mut runtime = ActonApp::launch_async().await;
    let actor = fixture
        .spawn(&mut runtime, fixture.manager())
        .await
        .unwrap();
    actor.send(ForceRotation).await;
    actor.send(ForceRotation).await;
    timeout(WAIT, actor.stop()).await.unwrap().unwrap();
    let keys = fixture
        .storage
        .get_verification_keys(SERVICE)
        .await
        .unwrap();
    assert_eq!(keys.len(), 3);
    assert_eq!(
        keys.iter()
            .filter(|k| k.status == KeyStatus::Active)
            .count(),
        1
    );
    for old in keys.iter().filter(|k| k.status == KeyStatus::Draining) {
        assert_eq!(
            old.drain_expires_at.unwrap() - old.draining_since.unwrap(),
            TimeDelta::seconds(367)
        );
    }
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn duplicate_insert_and_outdated_rotation_leave_current_key_intact() {
    let fixture = Fixture::new().await;
    fixture.storage.initialize().await.unwrap();
    let manager = fixture.manager();
    let first = manager.rotate().await.unwrap();
    let deadline = first.created_at + TimeDelta::seconds(367);
    assert!(fixture
        .storage
        .replace_active_key(Some(&first.kid), &first, deadline)
        .await
        .is_err());
    let active = fixture
        .storage
        .get_active_key(SERVICE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.kid, first.kid);
    assert!(active.draining_since.is_none());
    let second = manager.rotate().await.unwrap();
    assert!(fixture
        .storage
        .replace_active_key(Some(&first.kid), &second, deadline)
        .await
        .is_err());
    let active = fixture
        .storage
        .get_active_key(SERVICE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.kid, second.kid);
}

#[tokio::test]
async fn bootstrap_requires_valid_key_material_and_is_only_read_on_first_start() {
    let mut fixture = Fixture::new().await;
    let path = fixture.dir.path().join("bootstrap.key");
    fixture.config.bootstrap_key_path = Some(path.clone());
    let mut runtime = ActonApp::launch_async().await;
    tokio::fs::write(&path, [1u8; 31]).await.unwrap();
    let count = runtime.actor_count();
    assert!(fixture
        .spawn(&mut runtime, fixture.manager())
        .await
        .is_err());
    assert_eq!(runtime.actor_count(), count);
    assert!(fixture
        .storage
        .get_active_key(SERVICE)
        .await
        .unwrap()
        .is_none());
    tokio::fs::write(&path, [42u8; 32]).await.unwrap();
    let first_manager = fixture.manager();
    let first = fixture
        .spawn(&mut runtime, first_manager.clone())
        .await
        .unwrap();
    let imported = first_manager.get_signing_key().await.unwrap().unwrap();
    assert_eq!(imported.key_material, [42u8; 32]);
    first.stop().await.unwrap();
    tokio::fs::remove_file(&path).await.unwrap();

    let second_manager = fixture.manager();
    let second = fixture
        .spawn(&mut runtime, second_manager.clone())
        .await
        .unwrap();
    assert_eq!(
        second_manager.get_signing_key().await.unwrap().unwrap().kid,
        imported.kid
    );
    second.stop().await.unwrap();
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn startup_backfills_and_retires_orphaned_legacy_draining_keys() {
    let fixture = Fixture::new().await;
    fixture.storage.initialize().await.unwrap();
    let old = fixture.manager().rotate().await.unwrap();
    let since = Utc::now() - TimeDelta::days(2);
    fixture
        .storage
        .update_key_status(&old.kid, KeyStatus::Draining, since)
        .await
        .unwrap();
    let manager = fixture.manager();
    let mut runtime = ActonApp::launch_async().await;
    let handle = fixture.spawn(&mut runtime, manager.clone()).await.unwrap();
    let repaired = fixture
        .storage
        .get_key_by_kid(&old.kid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repaired.status, KeyStatus::Retired);
    assert_eq!(
        repaired.drain_expires_at,
        Some(since + TimeDelta::seconds(367))
    );
    assert!(manager
        .get_verification_key(&old.kid)
        .await
        .unwrap()
        .is_none());
    assert!(manager.get_signing_key().await.unwrap().is_some());
    handle.stop().await.unwrap();
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn invalid_intervals_fail_before_starting_an_actor() {
    let mut fixture = Fixture::new().await;
    let mut runtime = ActonApp::launch_async().await;
    let count = runtime.actor_count();
    for (check, period) in [(0, 60), (10, 0), (u64::MAX, 60)] {
        fixture.config.check_interval_secs = check;
        fixture.config.rotation_period_secs = period;
        let manager = KeyManager::new(fixture.storage.clone(), SERVICE, fixture.config.clone());
        assert!(fixture.spawn(&mut runtime, manager).await.is_err());
        assert_eq!(runtime.actor_count(), count);
    }
    runtime.shutdown_all().await.unwrap();
}

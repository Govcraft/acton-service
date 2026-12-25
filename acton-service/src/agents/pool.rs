//! A single startup protocol for every connection driver.
//!
//! A tracked task dials outside the mailbox. Only the actor publishes the
//! client, answers parked readiness requests, and withdraws it on shutdown.

use super::{ComponentHealth, GetPoolHealth, HealthStatus, IoContext, PoolReady, WaitForPoolReady};
use crate::error::Result;
use acton_reactive::{prelude::*, runtime::sync::CancellationToken};
use futures::FutureExt;
use std::{fmt, panic::AssertUnwindSafe, sync::Arc};
use tokio::sync::RwLock;

type Storage<C> = Arc<RwLock<Option<C>>>;

#[derive(Clone)]
struct Connected<C>(std::result::Result<C, String>);

// Client Debug implementations can contain credentials. Some provide none.
impl<C> fmt::Debug for Connected<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connected")
            .field("success", &self.0.is_ok())
            .finish()
    }
}

#[derive(Debug, Default)]
struct PoolState {
    health: ComponentHealth,
    waiters: Vec<OutboundEnvelope>,
    stop: CancellationToken,
}

#[async_trait::async_trait]
pub(crate) trait PoolDriver: Send + Sync + 'static {
    const NAME: &'static str;
    type Config: Send + Sync + Clone + 'static;
    type Client: Send + Sync + Clone + 'static;

    async fn connect(config: &Self::Config) -> Result<Self::Client>;

    async fn close(_client: Self::Client) {}

    async fn spawn(
        runtime: &mut ActorRuntime,
        config: Self::Config,
        storage: Option<Storage<Self::Client>>,
    ) -> ActorHandle {
        let storage = storage.unwrap_or_default();
        let mut actor = runtime.new_actor::<PoolState>();
        actor.model.health = ComponentHealth {
            name: Self::NAME.to_owned(),
            status: HealthStatus::Connecting,
            message: "connecting".into(),
        };

        let io = IoContext::capture();
        let connect_io = io.clone();
        actor.after_start(move |actor| {
            let handle = actor.handle().clone();
            let stop = actor.model.stop.clone();
            let config = config.clone();
            let io = connect_io.clone();
            handle.tracker().spawn(async move {
                let result = tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    result = AssertUnwindSafe(io.run(Self::connect(&config))).catch_unwind() => {
                        match result {
                            Ok(outcome) => outcome.map_err(|err| err.to_string()),
                            Err(_) => Err(format!("{} connection task panicked", Self::NAME)),
                        }
                    }
                };
                // The actor may be stopping while a full inbox delays delivery.
                tokio::select! {
                    biased;
                    () = stop.cancelled() => {}
                    () = handle.send(Connected(result)) => {}
                }
            });
            Reply::ready()
        });

        let publish = storage.clone();
        let broker = runtime.broker();
        actor.mutate_on::<Connected<Self::Client>>(move |actor, envelope| {
            let result = &envelope.message().0;
            let health = &mut actor.model.health;
            match result {
                Ok(_) => {
                    health.status = HealthStatus::Healthy;
                    health.message = "connected".into();
                }
                Err(error) => {
                    tracing::error!(pool = Self::NAME, %error, "pool connection failed");
                    health.status = HealthStatus::Unhealthy;
                    health.message.clone_from(error);
                }
            }
            let health = health.clone();
            let client = result.as_ref().ok().cloned();
            let storage = publish.clone();
            let broker = broker.clone();
            let waiters = std::mem::take(&mut actor.model.waiters);
            Reply::pending(async move {
                if let Some(client) = client {
                    *storage.write().await = Some(client);
                    broker.broadcast(PoolReady { name: Self::NAME }).await;
                }
                for reply in waiters {
                    reply.send(health.clone()).await;
                }
            })
        });

        actor.mutate_on::<WaitForPoolReady>(|actor, envelope| {
            let Some(reply) = super::external_reply(envelope.reply_envelope()) else {
                return Reply::ready();
            };
            if actor.model.health.status == HealthStatus::Connecting {
                actor.model.waiters.push(reply);
                return Reply::ready();
            }
            let health = actor.model.health.clone();
            Reply::pending(async move { reply.send(health).await })
        });

        actor.act_on::<GetPoolHealth>(|actor, envelope| {
            let Some(reply) = super::external_reply(envelope.reply_envelope()) else {
                return Reply::ready();
            };
            let health = actor.model.health.clone();
            Reply::pending(async move { reply.send(health).await })
        });

        actor.before_stop(|actor| {
            actor.model.stop.cancel();
            Reply::ready()
        });
        // Stop drains messages already in the inbox. A successful connection
        // queued just behind the stop must also be withdrawn and closed.
        actor.after_stop(move |actor| {
            // Forced shutdown can bypass before_stop while the dial is pending.
            actor.model.stop.cancel();
            let waiters = actor.model.waiters.clone();
            let storage = storage.clone();
            let io = io.clone();
            Reply::pending(async move {
                for reply in waiters {
                    reply
                        .send(ComponentHealth {
                            name: Self::NAME.to_owned(),
                            status: HealthStatus::Unhealthy,
                            message: "pool stopped during startup".into(),
                        })
                        .await;
                }
                let client = storage.write().await.take();
                if let Some(client) = client {
                    io.run(Self::close(client)).await;
                }
            })
        });
        actor.start().await
    }
}

#[cfg(feature = "database")]
pub(crate) struct DatabasePoolAgent;

#[cfg(feature = "database")]
#[async_trait::async_trait]
impl PoolDriver for DatabasePoolAgent {
    const NAME: &'static str = "database";
    type Config = crate::config::DatabaseConfig;
    type Client = sqlx::PgPool;

    async fn connect(config: &Self::Config) -> Result<Self::Client> {
        crate::database::create_pool(config).await
    }

    async fn close(client: Self::Client) {
        client.close().await;
    }
}

#[cfg(feature = "mssql")]
pub(crate) struct MssqlPoolAgent;

#[cfg(feature = "mssql")]
#[async_trait::async_trait]
impl PoolDriver for MssqlPoolAgent {
    const NAME: &'static str = "mssql";
    type Config = crate::config::DatabaseConfig;
    type Client = crate::mssql::MssqlPool;

    async fn connect(config: &Self::Config) -> Result<Self::Client> {
        crate::mssql::create_pool(config).await
    }
}

#[cfg(feature = "cache")]
pub(crate) struct RedisPoolAgent;

#[cfg(feature = "cache")]
#[async_trait::async_trait]
impl PoolDriver for RedisPoolAgent {
    const NAME: &'static str = "cache";
    type Config = crate::config::RedisConfig;
    type Client = deadpool_redis::Pool;

    async fn connect(config: &Self::Config) -> Result<Self::Client> {
        crate::cache::create_pool(config).await
    }

    async fn close(client: Self::Client) {
        client.close();
    }
}

#[cfg(feature = "events")]
pub(crate) struct NatsPoolAgent;

#[cfg(feature = "events")]
#[async_trait::async_trait]
impl PoolDriver for NatsPoolAgent {
    const NAME: &'static str = "events";
    type Config = crate::config::NatsConfig;
    type Client = async_nats::Client;

    async fn connect(config: &Self::Config) -> Result<Self::Client> {
        crate::events::create_client(config).await
    }

    async fn close(client: Self::Client) {
        if let Err(error) = client.drain().await {
            tracing::warn!(%error, "failed to drain NATS");
        }
    }
}

#[cfg(feature = "turso")]
pub(crate) struct TursoDbAgent;

#[cfg(feature = "turso")]
#[async_trait::async_trait]
impl PoolDriver for TursoDbAgent {
    const NAME: &'static str = "turso";
    type Config = crate::config::TursoConfig;
    type Client = Arc<libsql::Database>;

    async fn connect(config: &Self::Config) -> Result<Self::Client> {
        crate::turso::create_database(config).await.map(Arc::new)
    }
}

#[cfg(feature = "surrealdb")]
pub(crate) struct SurrealDbAgent;

#[cfg(feature = "surrealdb")]
#[async_trait::async_trait]
impl PoolDriver for SurrealDbAgent {
    const NAME: &'static str = "surrealdb";
    type Config = crate::config::SurrealDbConfig;
    type Client = Arc<crate::surrealdb_backend::SurrealClient>;

    async fn connect(config: &Self::Config) -> Result<Self::Client> {
        crate::surrealdb_backend::create_client(config)
            .await
            .map(Arc::new)
    }
}

#[cfg(feature = "clickhouse")]
pub(crate) struct ClickHousePoolAgent;

#[cfg(feature = "clickhouse")]
#[async_trait::async_trait]
impl PoolDriver for ClickHousePoolAgent {
    const NAME: &'static str = "clickhouse";
    type Config = crate::config::ClickHouseConfig;
    type Client = clickhouse::Client;

    async fn connect(config: &Self::Config) -> Result<Self::Client> {
        crate::clickhouse_backend::create_client(config).await
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::Notify;

    struct GatedPool;
    #[async_trait::async_trait]
    impl PoolDriver for GatedPool {
        const NAME: &'static str = "test";
        type Config = Arc<Notify>;
        type Client = u32;
        async fn connect(gate: &Self::Config) -> Result<u32> {
            gate.notified().await;
            Ok(42)
        }
    }

    #[tokio::test]
    async fn connection_publishes_before_acknowledgement_and_withdraws_on_stop() {
        let mut runtime = ActonApp::launch_async().await;
        let release = Arc::new(Notify::new());
        let storage = Storage::default();
        let pool = GatedPool::spawn(&mut runtime, release.clone(), Some(storage.clone())).await;

        let mut ready = Box::pin(pool.ask(WaitForPoolReady));
        assert!(futures::poll!(&mut ready).is_pending());
        assert_eq!(
            pool.ask(GetPoolHealth).await.unwrap().status,
            HealthStatus::Connecting
        );
        assert!(storage.read().await.is_none());
        release.notify_one();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), ready)
                .await
                .unwrap()
                .unwrap()
                .status,
            HealthStatus::Healthy
        );
        assert_eq!(*storage.read().await, Some(42));
        assert_eq!(
            pool.ask(WaitForPoolReady).await.unwrap().status,
            HealthStatus::Healthy
        );
        runtime.shutdown_all().await.unwrap();
        assert!(storage.read().await.is_none());
    }

    #[tokio::test]
    async fn stopped_dial_releases_parked_requests() {
        let mut runtime = ActonApp::launch_async().await;
        let pool = GatedPool::spawn(&mut runtime, Arc::new(Notify::new()), None).await;
        let mut ready = Box::pin(pool.ask(WaitForPoolReady));
        assert!(futures::poll!(&mut ready).is_pending());
        assert_eq!(
            pool.ask(GetPoolHealth).await.unwrap().status,
            HealthStatus::Connecting
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            pool.stop().await.unwrap();
            assert_eq!(ready.await.unwrap().status, HealthStatus::Unhealthy);
        })
        .await
        .expect("parked request or connection task outlived the actor");
        runtime.shutdown_all().await.unwrap();
    }
}

#[cfg(all(test, feature = "turso"))]
mod tests {
    use super::*;

    #[cfg(feature = "turso")]
    mod turso_agent_tests {
        use super::*;
        use crate::agents::messages::HealthStatus;
        use crate::config::{TursoConfig, TursoMode};
        use std::path::PathBuf;

        /// Helper to create a temporary database path
        fn temp_db_path(name: &str) -> PathBuf {
            let mut path = std::env::temp_dir();
            path.push(format!(
                "turso_agent_test_{}_{}.db",
                name,
                std::process::id()
            ));
            path
        }

        /// Helper to clean up test database files
        fn cleanup_db(path: &PathBuf) {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(path.with_extension("db-wal"));
            let _ = std::fs::remove_file(path.with_extension("db-shm"));
        }

        #[tokio::test]
        async fn test_turso_agent_spawn_and_connect() {
            let db_path = temp_db_path("agent_spawn");

            let config = TursoConfig {
                mode: TursoMode::Local,
                path: Some(db_path.clone()),
                url: None,
                auth_token: None,
                sync_interval_secs: None,
                encryption_key: None,
                read_your_writes: true,
                max_retries: 0,
                retry_delay_secs: 1,
                optional: false,
                lazy_init: false,
            };

            // Create shared storage
            let shared_db: Storage<Arc<libsql::Database>> = Arc::new(RwLock::new(None));

            // Initialize agent runtime
            let mut runtime = acton_reactive::prelude::ActonApp::launch_async().await;

            // Spawn the agent
            let handle = TursoDbAgent::spawn(&mut runtime, config, Some(shared_db.clone())).await;

            // WaitForPoolReady is the barrier. A plain GetPoolHealth ask here
            // would race the connection: the agent dials on a spawned task, so
            // the result is not in the mailbox yet when spawn() returns, and
            // the ask would answer Connecting.
            let health = handle.ask(WaitForPoolReady).await.expect("readiness ask");
            assert_eq!(health.status, HealthStatus::Healthy, "{}", health.message);

            // Verify the database is available in shared storage
            let db_guard = shared_db.read().await;
            assert!(
                db_guard.is_some(),
                "Database should be available in shared storage"
            );

            // Test that we can use the database
            if let Some(ref db) = *db_guard {
                let conn = db.connect().expect("Failed to connect");
                conn.execute("CREATE TABLE test (id INTEGER PRIMARY KEY)", ())
                    .await
                    .expect("Failed to create table");
            }

            drop(db_guard);

            // Stop the agent
            let _ = handle.stop().await;

            // Shutdown runtime
            runtime
                .shutdown_all()
                .await
                .expect("Failed to shutdown runtime");

            cleanup_db(&db_path);
        }

        #[tokio::test]
        async fn test_turso_agent_graceful_shutdown() {
            let db_path = temp_db_path("agent_shutdown");

            let config = TursoConfig {
                mode: TursoMode::Local,
                path: Some(db_path.clone()),
                url: None,
                auth_token: None,
                sync_interval_secs: None,
                encryption_key: None,
                read_your_writes: true,
                max_retries: 0,
                retry_delay_secs: 1,
                optional: false,
                lazy_init: false,
            };

            let shared_db: Storage<Arc<libsql::Database>> = Arc::new(RwLock::new(None));
            let mut runtime = acton_reactive::prelude::ActonApp::launch_async().await;

            let handle = TursoDbAgent::spawn(&mut runtime, config, Some(shared_db.clone())).await;

            let health = handle.ask(WaitForPoolReady).await.expect("readiness ask");
            assert_eq!(health.status, HealthStatus::Healthy, "{}", health.message);

            // Verify connected
            assert!(shared_db.read().await.is_some());

            // Perform a write operation to ensure file is created (libsql defers file creation)
            {
                let db_guard = shared_db.read().await;
                if let Some(ref db) = *db_guard {
                    let conn = db.connect().expect("Failed to connect");
                    conn.execute("CREATE TABLE IF NOT EXISTS _check (id INTEGER)", ())
                        .await
                        .expect("Failed to create table");
                }
            }

            // Stop the agent gracefully
            let _ = handle.stop().await;

            // Shutdown runtime
            runtime
                .shutdown_all()
                .await
                .expect("Failed to shutdown runtime");

            // The file should still exist (database closed gracefully)
            assert!(
                db_path.exists(),
                "Database file should still exist after graceful shutdown"
            );

            cleanup_db(&db_path);
        }

        #[tokio::test]
        async fn test_turso_agent_without_shared_storage() {
            let db_path = temp_db_path("agent_no_shared");

            let config = TursoConfig {
                mode: TursoMode::Local,
                path: Some(db_path.clone()),
                url: None,
                auth_token: None,
                sync_interval_secs: None,
                encryption_key: None,
                read_your_writes: true,
                max_retries: 0,
                retry_delay_secs: 1,
                optional: false,
                lazy_init: false,
            };

            let mut runtime = acton_reactive::prelude::ActonApp::launch_async().await;

            // Spawn without shared storage (None)
            let handle = TursoDbAgent::spawn(&mut runtime, config, None).await;

            // Still healthy without shared storage; the agent owns the state
            // either way, and the shared handle is only a read-side convenience.
            let health = handle.ask(WaitForPoolReady).await.expect("readiness ask");
            assert_eq!(health.status, HealthStatus::Healthy, "{}", health.message);

            // Agent should still work, just won't update shared storage
            let _ = handle.stop().await;
            runtime
                .shutdown_all()
                .await
                .expect("Failed to shutdown runtime");

            cleanup_db(&db_path);
        }

        #[tokio::test]
        async fn test_turso_agent_missing_config_handling() {
            // Remote mode with missing URL should fail during database creation
            let config = TursoConfig {
                mode: TursoMode::Remote,
                path: None,
                url: None, // Missing required URL for Remote mode
                auth_token: Some("some-token".to_string()),
                sync_interval_secs: None,
                encryption_key: None,
                read_your_writes: true,
                max_retries: 0, // No retries
                retry_delay_secs: 1,
                optional: true, // Mark as optional so it doesn't fail hard
                lazy_init: false,
            };

            let shared_db: Storage<Arc<libsql::Database>> = Arc::new(RwLock::new(None));
            let mut runtime = acton_reactive::prelude::ActonApp::launch_async().await;

            let handle = TursoDbAgent::spawn(&mut runtime, config, Some(shared_db.clone())).await;

            // Waiting on the failure verdict rather than on the clock, and
            // asserting the agent reports *why* it is down.
            let health = handle.ask(WaitForPoolReady).await.expect("readiness ask");
            assert_eq!(health.status, HealthStatus::Unhealthy);
            assert!(
                !health.message.is_empty(),
                "an unhealthy pool should report a reason"
            );

            // Shared storage should remain None due to missing URL
            assert!(
                shared_db.read().await.is_none(),
                "Database should not be available when URL is missing"
            );

            let _ = handle.stop().await;
            runtime
                .shutdown_all()
                .await
                .expect("Failed to shutdown runtime");
        }

        #[tokio::test]
        async fn test_turso_agent_multiple_agents() {
            let db_path1 = temp_db_path("multi_agent_1");
            let db_path2 = temp_db_path("multi_agent_2");

            let config1 = TursoConfig {
                mode: TursoMode::Local,
                path: Some(db_path1.clone()),
                url: None,
                auth_token: None,
                sync_interval_secs: None,
                encryption_key: None,
                read_your_writes: true,
                max_retries: 0,
                retry_delay_secs: 1,
                optional: false,
                lazy_init: false,
            };

            let config2 = TursoConfig {
                mode: TursoMode::Local,
                path: Some(db_path2.clone()),
                url: None,
                auth_token: None,
                sync_interval_secs: None,
                encryption_key: None,
                read_your_writes: true,
                max_retries: 0,
                retry_delay_secs: 1,
                optional: false,
                lazy_init: false,
            };

            let shared_db1: Storage<Arc<libsql::Database>> = Arc::new(RwLock::new(None));
            let shared_db2: Storage<Arc<libsql::Database>> = Arc::new(RwLock::new(None));
            let mut runtime = acton_reactive::prelude::ActonApp::launch_async().await;

            // Spawn two agents
            let handle1 =
                TursoDbAgent::spawn(&mut runtime, config1, Some(shared_db1.clone())).await;

            let handle2 =
                TursoDbAgent::spawn(&mut runtime, config2, Some(shared_db2.clone())).await;

            for (n, h) in [(1, &handle1), (2, &handle2)] {
                let health = h.ask(WaitForPoolReady).await.expect("readiness ask");
                assert_eq!(
                    health.status,
                    HealthStatus::Healthy,
                    "agent {n}: {}",
                    health.message
                );
            }

            // Both should be connected
            assert!(
                shared_db1.read().await.is_some(),
                "First database should be available"
            );
            assert!(
                shared_db2.read().await.is_some(),
                "Second database should be available"
            );

            // Verify they are different databases by creating different tables
            {
                let db1 = shared_db1.read().await;
                let conn1 = db1.as_ref().unwrap().connect().unwrap();
                conn1
                    .execute("CREATE TABLE db1_table (id INTEGER)", ())
                    .await
                    .unwrap();
            }

            {
                let db2 = shared_db2.read().await;
                let conn2 = db2.as_ref().unwrap().connect().unwrap();
                conn2
                    .execute("CREATE TABLE db2_table (id INTEGER)", ())
                    .await
                    .unwrap();
            }

            let _ = handle1.stop().await;
            let _ = handle2.stop().await;
            runtime
                .shutdown_all()
                .await
                .expect("Failed to shutdown runtime");

            cleanup_db(&db_path1);
            cleanup_db(&db_path2);
        }
    }
}

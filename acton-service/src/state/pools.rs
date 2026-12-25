//! The state and service builders share the same client ownership protocol.

use super::{AppState, PoolReader};
use crate::agents::{pool::*, HealthStatus, WaitForPoolReady};
use crate::error::{Error, Result};
use acton_reactive::prelude::{ActorHandle, ActorHandleInterface, ActorRuntime};
use serde::{de::DeserializeOwned, Serialize};
use std::time::Duration;

struct Pending {
    name: &'static str,
    handle: ActorHandle,
    required: bool,
}

impl Pending {
    async fn wait(self) -> Result<()> {
        let Self {
            name,
            handle,
            required,
        } = self;
        let error = match handle
            .ask_with_timeout(WaitForPoolReady, Duration::from_secs(30))
            .await
        {
            Ok(health) if health.status == HealthStatus::Healthy => return Ok(()),
            Ok(health) => health.message,
            Err(error) => error.to_string(),
        };
        if required {
            return Err(Error::Internal(format!(
                "required {name} pool failed to initialize: {error}"
            )));
        }
        tracing::warn!(pool = name, %error, "optional pool unavailable at startup");
        Ok(())
    }
}

impl<T> AppState<T>
where
    T: Serialize + DeserializeOwned + Clone + Default + Send + Sync + 'static,
{
    pub(crate) async fn start_pools(
        &mut self,
        runtime: &mut ActorRuntime,
        rotate: bool,
    ) -> Result<()> {
        let mut pending = Vec::new();
        // Start every dial first, then wait concurrently for the requested
        // barriers. Rotation cannot run without a connected primary database.
        macro_rules! start {
            ($driver:ty, $config:ident, $pool:ident, $primary:expr) => {
                if let Some(config) = &self.config.$config {
                    let name = <$driver>::NAME;
                    if self.$pool.read().await.is_none() {
                        let handle = match self.pool_agents.get(name) {
                            Some(existing) => existing.clone(),
                            None => {
                                let handle = <$driver>::spawn(
                                    runtime,
                                    config.clone(),
                                    Some(self.$pool.storage()),
                                )
                                .await;
                                self.pool_agents.insert(name, handle.clone());
                                handle
                            }
                        };
                        let dependency = rotate && $primary;
                        if !config.lazy_init || dependency {
                            pending.push(Pending {
                                name,
                                handle,
                                required: !config.optional || dependency,
                            });
                        }
                    }
                }
            };
        }
        #[cfg(feature = "database")]
        start!(DatabasePoolAgent, database, db_pool, true);
        #[cfg(feature = "mssql")]
        start!(MssqlPoolAgent, database, mssql_pool, true);
        #[cfg(feature = "turso")]
        start!(TursoDbAgent, turso, turso_db, true);
        #[cfg(feature = "surrealdb")]
        start!(SurrealDbAgent, surrealdb, surrealdb_client, true);
        #[cfg(feature = "cache")]
        start!(RedisPoolAgent, redis, redis_pool, false);
        #[cfg(feature = "events")]
        start!(NatsPoolAgent, nats, nats_client, false);
        #[cfg(feature = "clickhouse")]
        start!(ClickHousePoolAgent, clickhouse, clickhouse_client, false);

        futures::future::try_join_all(pending.into_iter().map(Pending::wait)).await?;
        Ok(())
    }
}

impl<C: Clone> PoolReader<C> {
    pub(crate) fn storage(&self) -> std::sync::Arc<tokio::sync::RwLock<Option<C>>> {
        self.0.clone()
    }
}

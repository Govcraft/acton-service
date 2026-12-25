//! Connection pool health monitoring

use serde::{Deserialize, Serialize};

/// Database connection pool health metrics
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg(feature = "database")]
pub struct DatabasePoolHealth {
    /// Total number of connections in the pool
    pub size: u32,

    /// Number of idle connections available
    pub idle: usize,

    /// Maximum pool size configured
    pub max_size: u32,

    /// Minimum pool size configured
    pub min_size: u32,

    /// Whether the pool is healthy
    pub healthy: bool,

    /// Pool utilization percentage (0-100)
    pub utilization_percent: f32,
}

#[cfg(feature = "database")]
impl DatabasePoolHealth {
    /// Create health metrics from a PostgreSQL pool
    pub fn from_pool(pool: &sqlx::PgPool, config: &crate::config::DatabaseConfig) -> Self {
        let size = pool.size();
        let idle = pool.num_idle();
        let max_size = config.max_connections;
        let min_size = config.min_connections;

        let utilization_percent = if max_size > 0 {
            ((size as f32 / max_size as f32) * 100.0).min(100.0)
        } else {
            0.0
        };

        // Pool is healthy if not at max capacity
        let healthy = size < max_size;

        Self {
            size,
            idle,
            max_size,
            min_size,
            healthy,
            utilization_percent,
        }
    }
}

/// Microsoft SQL Server connection-pool health metrics.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg(feature = "mssql")]
pub struct MssqlPoolHealth {
    pub size: u32,
    pub idle: u32,
    pub max_size: u32,
    pub min_size: u32,
    pub healthy: bool,
    pub utilization_percent: f32,
}
#[cfg(feature = "mssql")]
impl MssqlPoolHealth {
    pub fn from_pool(
        pool: &crate::mssql::MssqlPool,
        config: &crate::config::DatabaseConfig,
    ) -> Self {
        let state = pool.state();
        let utilization_percent = if config.max_connections == 0 {
            0.0
        } else {
            (state.connections as f32 / config.max_connections as f32 * 100.0).min(100.0)
        };
        Self {
            size: state.connections,
            idle: state.idle_connections,
            max_size: config.max_connections,
            min_size: config.min_connections,
            healthy: state.connections < config.max_connections,
            utilization_percent,
        }
    }
}

/// Redis connection pool health metrics
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg(feature = "cache")]
pub struct RedisPoolHealth {
    /// Maximum pool size configured
    pub max_size: usize,

    /// Whether the pool is available
    pub available: bool,

    /// Pool status description
    pub status: String,
}

#[cfg(feature = "cache")]
impl RedisPoolHealth {
    /// Create health metrics from a Redis pool
    pub fn from_pool(pool: &deadpool_redis::Pool, config: &crate::config::RedisConfig) -> Self {
        let max_size = config.max_connections;
        let status = pool.status();

        // Pool is available if it's not closed
        let available = status.size > 0 || status.available > 0;

        Self {
            max_size,
            available,
            status: format!("size={}, available={}", status.size, status.available),
        }
    }
}

/// Turso/libsql database health status
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg(feature = "turso")]
pub struct TursoDbHealth {
    /// Connection mode (local, remote, embedded_replica)
    pub mode: String,

    /// Whether the database is connected
    pub connected: bool,

    /// Local database path (for local/embedded_replica modes)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,

    /// Remote URL (for remote/embedded_replica modes)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
}

#[cfg(feature = "turso")]
impl TursoDbHealth {
    /// Create health status from Turso config (when connected)
    pub fn from_config(config: &crate::config::TursoConfig, connected: bool) -> Self {
        Self {
            mode: format!("{:?}", config.mode).to_lowercase(),
            connected,
            local_path: config.path.as_ref().map(|p| p.display().to_string()),
            remote_url: config.url.clone(),
        }
    }
}

/// SurrealDB database health status
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg(feature = "surrealdb")]
pub struct SurrealDbHealth {
    /// Connection URL (sanitized, no credentials)
    pub url: String,

    /// SurrealDB namespace
    pub namespace: String,

    /// SurrealDB database
    pub database: String,

    /// Whether the database is connected
    pub connected: bool,
}

#[cfg(feature = "surrealdb")]
impl SurrealDbHealth {
    /// Create health status from SurrealDB config (when connected)
    pub fn from_config(config: &crate::config::SurrealDbConfig, connected: bool) -> Self {
        Self {
            url: crate::surrealdb_backend::sanitize_url(&config.url),
            namespace: config.namespace.clone(),
            database: config.database.clone(),
            connected,
        }
    }
}

/// NATS client health status
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg(feature = "events")]
pub struct NatsClientHealth {
    /// Whether the client is connected
    pub connected: bool,

    /// Server URL
    pub server_url: String,

    /// Client name if configured
    pub client_name: Option<String>,
}

#[cfg(feature = "events")]
impl NatsClientHealth {
    /// Create health status from a NATS client
    pub fn from_client(client: &async_nats::Client, config: &crate::config::NatsConfig) -> Self {
        Self {
            connected: client.connection_state() == async_nats::connection::State::Connected,
            server_url: config.url.clone(),
            client_name: config.name.clone(),
        }
    }
}

/// ClickHouse analytical database health status
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg(feature = "clickhouse")]
pub struct ClickHouseHealth {
    /// Connection URL (sanitized, no credentials)
    pub url: String,

    /// Database name
    pub database: String,

    /// Whether the client is connected
    pub connected: bool,
}

#[cfg(feature = "clickhouse")]
impl ClickHouseHealth {
    /// Create health status from ClickHouse config (when connected)
    pub fn from_config(config: &crate::config::ClickHouseConfig, connected: bool) -> Self {
        Self {
            url: crate::clickhouse_backend::sanitize_url(&config.url),
            database: config.database.clone(),
            connected,
        }
    }
}

/// Overall pool health summary
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolHealthSummary {
    /// Connection phase for each configured agent, including pending and failed dials.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub initialization: std::collections::BTreeMap<String, crate::agents::HealthStatus>,
    /// Database pool health
    #[cfg(feature = "database")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<DatabasePoolHealth>,
    #[cfg(feature = "mssql")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mssql: Option<MssqlPoolHealth>,

    /// Redis pool health
    #[cfg(feature = "cache")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redis: Option<RedisPoolHealth>,

    /// NATS client health
    #[cfg(feature = "events")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nats: Option<NatsClientHealth>,

    /// Turso/libsql database health
    #[cfg(feature = "turso")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turso: Option<TursoDbHealth>,

    /// SurrealDB database health
    #[cfg(feature = "surrealdb")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surrealdb: Option<SurrealDbHealth>,

    /// ClickHouse analytical database health
    #[cfg(feature = "clickhouse")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clickhouse: Option<ClickHouseHealth>,

    /// Overall healthy status
    pub healthy: bool,
}

impl PoolHealthSummary {
    /// Create a new pool health summary
    pub fn new() -> Self {
        Self {
            initialization: Default::default(),
            #[cfg(feature = "database")]
            database: None,
            #[cfg(feature = "mssql")]
            mssql: None,
            #[cfg(feature = "cache")]
            redis: None,
            #[cfg(feature = "events")]
            nats: None,
            #[cfg(feature = "turso")]
            turso: None,
            #[cfg(feature = "surrealdb")]
            surrealdb: None,
            #[cfg(feature = "clickhouse")]
            clickhouse: None,
            healthy: true,
        }
    }

    /// Check if all pools are healthy
    pub fn is_healthy(&self) -> bool {
        let database_healthy = {
            #[cfg(feature = "database")]
            {
                self.database.as_ref().is_none_or(|db| db.healthy)
            }
            #[cfg(not(feature = "database"))]
            {
                true
            }
        };
        #[cfg(feature = "mssql")]
        let database_healthy = database_healthy && self.mssql.as_ref().is_none_or(|db| db.healthy);

        let cache_healthy = {
            #[cfg(feature = "cache")]
            {
                self.redis.as_ref().is_none_or(|redis| redis.available)
            }
            #[cfg(not(feature = "cache"))]
            {
                true
            }
        };

        let events_healthy = {
            #[cfg(feature = "events")]
            {
                self.nats.as_ref().is_none_or(|nats| nats.connected)
            }
            #[cfg(not(feature = "events"))]
            {
                true
            }
        };

        let turso_healthy = {
            #[cfg(feature = "turso")]
            {
                self.turso.as_ref().is_none_or(|turso| turso.connected)
            }
            #[cfg(not(feature = "turso"))]
            {
                true
            }
        };

        let surrealdb_healthy = {
            #[cfg(feature = "surrealdb")]
            {
                self.surrealdb.as_ref().is_none_or(|s| s.connected)
            }
            #[cfg(not(feature = "surrealdb"))]
            {
                true
            }
        };

        let clickhouse_healthy = {
            #[cfg(feature = "clickhouse")]
            {
                self.clickhouse.as_ref().is_none_or(|ch| ch.connected)
            }
            #[cfg(not(feature = "clickhouse"))]
            {
                true
            }
        };

        self.initialization.values().all(|phase| {
            matches!(
                phase,
                crate::agents::HealthStatus::Healthy | crate::agents::HealthStatus::Degraded
            )
        }) && database_healthy
            && cache_healthy
            && events_healthy
            && turso_healthy
            && surrealdb_healthy
            && clickhouse_healthy
    }
}

impl Default for PoolHealthSummary {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pool_health_summary_default_is_healthy() {
        let summary = PoolHealthSummary::new();
        assert!(
            summary.is_healthy(),
            "Empty summary with no backends should be healthy"
        );
    }

    #[cfg(feature = "clickhouse")]
    mod clickhouse_health_tests {
        use super::*;
        use crate::config::ClickHouseConfig;

        fn test_config() -> ClickHouseConfig {
            ClickHouseConfig {
                url: "http://admin:secret@ch.internal:8123".to_string(),
                database: "analytics".to_string(),
                username: Some("admin".to_string()),
                password: Some("secret".to_string()),
                max_retries: 5,
                retry_delay_secs: 2,
                optional: false,
                lazy_init: true,
            }
        }

        #[test]
        fn test_clickhouse_health_from_config_connected() {
            let config = test_config();
            let health = ClickHouseHealth::from_config(&config, true);

            assert!(health.connected);
            assert_eq!(health.database, "analytics");
            // URL must be sanitized — credentials must not appear
            assert!(!health.url.contains("admin"));
            assert!(!health.url.contains("secret"));
            assert!(health.url.contains("ch.internal:8123"));
        }

        #[test]
        fn test_clickhouse_health_from_config_disconnected() {
            let config = test_config();
            let health = ClickHouseHealth::from_config(&config, false);

            assert!(!health.connected);
            assert_eq!(health.database, "analytics");
        }

        #[test]
        fn test_clickhouse_health_serializes_to_json() {
            let config = test_config();
            let health = ClickHouseHealth::from_config(&config, true);
            let json = serde_json::to_value(&health).unwrap();

            assert_eq!(json["connected"], true);
            assert_eq!(json["database"], "analytics");
            assert!(json["url"].is_string());
            // Credentials must not appear in serialized output
            let url_str = json["url"].as_str().unwrap();
            assert!(!url_str.contains("admin"));
            assert!(!url_str.contains("secret"));
        }

        #[test]
        fn test_pool_health_summary_unhealthy_when_clickhouse_disconnected() {
            let mut summary = PoolHealthSummary::new();
            summary.clickhouse = Some(ClickHouseHealth {
                url: "http://ch:8123".to_string(),
                database: "default".to_string(),
                connected: false,
            });

            assert!(
                !summary.is_healthy(),
                "Summary should be unhealthy when ClickHouse is disconnected"
            );
        }

        #[test]
        fn test_pool_health_summary_healthy_when_clickhouse_connected() {
            let mut summary = PoolHealthSummary::new();
            summary.clickhouse = Some(ClickHouseHealth {
                url: "http://ch:8123".to_string(),
                database: "default".to_string(),
                connected: true,
            });

            assert!(
                summary.is_healthy(),
                "Summary should be healthy when ClickHouse is connected"
            );
        }

        #[test]
        fn test_pool_health_summary_healthy_when_clickhouse_none() {
            let summary = PoolHealthSummary::new();
            // clickhouse is None — should not affect health
            assert!(summary.is_healthy());
        }
    }
}

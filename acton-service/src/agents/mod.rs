//! Internal agent-based components for acton-service
//!
//! This module provides reactive, actor-based connection pool management
//! using the [`acton_reactive`] framework. Agents are an **internal
//! implementation detail** - users interact with `AppState` and `ServiceBuilder`,
//! not with agents directly.
//!
//! ## How It Works
//!
//! When you call `ServiceBuilder::build()`, the framework:
//!
//! 1. Spawns pool agents internally to manage connections
//! 2. Agents publish connection results and coordinate graceful shutdown
//! 3. Pools are made available via `state.db()`, `state.redis()`, etc.
//!
//! Users don't need to know agents exist - they just work behind the scenes.

mod background_worker;
mod io_context;
mod messages;
#[cfg(any(
    feature = "database",
    feature = "mssql",
    feature = "turso",
    feature = "surrealdb",
    feature = "cache",
    feature = "events",
    feature = "clickhouse"
))]
pub(crate) mod pool;

pub(crate) use io_context::IoContext;

/// A direct `handle.send` routes any reply back into the receiver's own
/// mailbox. Only answer an `ask` or another actor with its own return route.
/// Waiting for space in our own inbox can deadlock a mutating handler.
pub(crate) fn external_reply(
    reply: acton_reactive::prelude::OutboundEnvelope,
) -> Option<acton_reactive::prelude::OutboundEnvelope> {
    (reply.recipient().as_ref() != Some(&reply.reply_to())).then_some(reply)
}

// ============================================================================
// Public exports - types users may actually need
// ============================================================================

// Background worker - users can use this for managed background tasks
pub use background_worker::{
    BackgroundWorker, BackgroundWorkerConfig, TaskStatus, TaskSubmissionError,
};

// Health status types - users may want to check aggregated health
pub use messages::{
    AggregatedHealthResponse, ComponentHealth, GetPoolHealth, HealthStatus, PoolReady,
    WaitForPoolReady,
};

// Task status response and query messages for BackgroundWorker users
pub use messages::{
    CancelTask, CleanupFinishedTasks, GetAllTaskStatuses, GetTaskStatus, TaskStatusResponse,
    WaitForTask,
};

// ============================================================================
// Internal exports - pool agents and shared storage for ServiceBuilder
// ============================================================================

#[cfg(feature = "database")]
pub(crate) type SharedDbPool = std::sync::Arc<tokio::sync::RwLock<Option<sqlx::PgPool>>>;
#[cfg(feature = "mssql")]
pub(crate) type SharedMssqlPool =
    std::sync::Arc<tokio::sync::RwLock<Option<crate::mssql::MssqlPool>>>;
#[cfg(feature = "turso")]
pub(crate) type SharedTursoDb =
    std::sync::Arc<tokio::sync::RwLock<Option<std::sync::Arc<libsql::Database>>>>;
#[cfg(feature = "surrealdb")]
pub(crate) type SharedSurrealDb = std::sync::Arc<
    tokio::sync::RwLock<Option<std::sync::Arc<crate::surrealdb_backend::SurrealClient>>>,
>;
#[cfg(feature = "clickhouse")]
pub(crate) type SharedClickHouseClient =
    std::sync::Arc<tokio::sync::RwLock<Option<clickhouse::Client>>>;
#[cfg(feature = "cache")]
pub(crate) type SharedRedisPool = std::sync::Arc<tokio::sync::RwLock<Option<deadpool_redis::Pool>>>;
#[cfg(feature = "events")]
pub(crate) type SharedNatsClient = std::sync::Arc<tokio::sync::RwLock<Option<async_nats::Client>>>;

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
//! 2. Agents handle reconnection, health monitoring, graceful shutdown
//! 3. Pools are made available via `state.db()`, `state.redis()`, etc.
//!
//! Users don't need to know agents exist - they just work behind the scenes.

mod background_worker;
mod io_context;
mod messages;
mod pool;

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
    AggregatedHealthResponse, ComponentHealth, GetPoolHealth, HealthStatus, WaitForPoolReady,
};

// Task status response and query messages for BackgroundWorker users
pub use messages::{
    CancelTask, CleanupFinishedTasks, GetAllTaskStatuses, GetTaskStatus, TaskStatusResponse,
    WaitForTask,
};

// ============================================================================
// Internal exports - pool agents and shared storage for ServiceBuilder
// ============================================================================

// Pool agents - spawned by ServiceBuilder::build()
#[cfg(feature = "database")]
pub(crate) use pool::{DatabasePoolAgent, SharedDbPool};

#[cfg(feature = "mssql")]
pub(crate) use pool::{MssqlPoolAgent, SharedMssqlPool};

#[cfg(feature = "cache")]
pub(crate) use pool::{RedisPoolAgent, SharedRedisPool};

#[cfg(feature = "events")]
pub(crate) use pool::{NatsPoolAgent, SharedNatsClient};

#[cfg(feature = "turso")]
pub(crate) use pool::{SharedTursoDb, TursoDbAgent};

#[cfg(feature = "surrealdb")]
pub(crate) use pool::{SharedSurrealDb, SurrealDbAgent};

#[cfg(feature = "clickhouse")]
pub(crate) use pool::{ClickHousePoolAgent, SharedClickHouseClient};

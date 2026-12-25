//! Immutable audit logging with SIEM export
//!
//! Provides tamper-evident audit trails using BLAKE3 hash chaining,
//! with export to Syslog (RFC 5424) and optionally OpenTelemetry Logs.
//!
//! # Architecture
//!
//! An acton-reactive actor (`AuditAgent`) processes all audit events sequentially,
//! guaranteeing correct hash chain ordering. Middleware and auth integrations send
//! events through a bounded mailbox. The logger reports admission failures
//! and offers an explicit flush to acknowledge completed writes.
//!
//! # Feature Interactions
//!
//! - `audit` alone: In-memory audit chain + syslog export
//! - `audit` + `database`/`turso`/`surrealdb`: Persistent append-only storage
//! - `audit` + `observability`: OTLP log export
//! - `audit` + `auth`: Automatic auth event emission

pub mod agent;
pub mod alert;
pub mod alert_webhook;
pub mod archive;
pub mod chain;
pub mod config;
pub mod config_audit;
#[cfg(feature = "auth")]
pub mod decorators;
pub mod event;
pub(crate) mod failure_tracker;
pub mod id;
pub mod logger;
pub mod middleware;
pub mod storage;
pub mod syslog;
pub(crate) mod wiring;

#[cfg(feature = "observability")]
pub mod otlp;

pub use agent::AuditAgent;
pub use alert::{AuditAlertEvent, AuditAlertHook};
pub use alert_webhook::WebhookAlertHook;
pub use archive::archive_events;
pub use chain::{verify_chain, AuditChain, ChainVerificationError};
pub use config::{AlertConfig, AuditConfig, SyslogConfig};
pub use config_audit::{
    compute_config_fingerprint, drift_check_handler, redact_config, DriftCheckResult,
};
#[cfg(feature = "oauth")]
pub use decorators::AuditedOAuthProvider;
#[cfg(feature = "auth")]
pub use decorators::{AuditedApiKeyStorage, AuditedRefreshStorage};
pub use event::{AuditEvent, AuditEventKind, AuditSeverity, AuditSource};
pub use id::{AuditEventId, AuditEventIdError};
pub use logger::AuditLogger;
pub use middleware::{audit_layer, AuditRoute};
pub use storage::AuditStorage;

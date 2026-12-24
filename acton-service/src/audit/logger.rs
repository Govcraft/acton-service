//! Nonblocking audit admission and explicit completion barriers.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use acton_reactive::prelude::{runtime, ActorHandle, ActorHandleInterface};
use futures::FutureExt;

use super::agent::FlushAudit;
use super::config::AuditConfig;
use super::event::{AuditEvent, AuditEventKind, AuditSeverity, AuditSource};
use super::failure_tracker::FailureTracker;
use crate::error::Error;

const FLUSH_TIMEOUT: Duration = Duration::from_secs(35);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Admission {
    closed: bool,
    rejected: u64,
}

/// Audit logger for emitting events to the audit trail.
///
/// [`Self::log`] attempts immediate admission. Use [`Self::try_log`] to
/// handle backpressure explicitly and [`Self::flush`] to confirm delivery
/// of previously accepted events. Available via `state.audit_logger()`.
#[derive(Clone)]
pub struct AuditLogger {
    pub(super) handle: ActorHandle,
    service_name: String,
    config: AuditConfig,
    admission: Arc<Mutex<Admission>>,
    tracker: Option<Arc<FailureTracker>>,
    abort: runtime::sync::CancellationToken,
}

impl AuditLogger {
    /// Wrap an existing agent handle. Prefer [`super::AuditAgent::spawn_logger`]
    /// to share overflow alerts between the logger and the agent.
    pub fn new(handle: ActorHandle, service_name: String, config: AuditConfig) -> Self {
        Self::for_agent(
            handle,
            service_name,
            config,
            None,
            runtime::sync::CancellationToken::never(),
        )
    }

    pub(super) fn for_agent(
        handle: ActorHandle,
        service_name: String,
        config: AuditConfig,
        tracker: Option<Arc<FailureTracker>>,
        abort: runtime::sync::CancellationToken,
    ) -> Self {
        Self {
            handle,
            service_name,
            config,
            admission: Arc::default(),
            tracker,
            abort,
        }
    }

    /// Get the audit configuration
    pub fn config(&self) -> &AuditConfig {
        &self.config
    }

    /// Try to enqueue an audit event without waiting for a slow backend.
    ///
    /// The actor holds up to 1,024 pending messages. An error means that
    /// the event was not admitted. Callers that require admission can retain
    /// a copy to retry or apply their own failure policy.
    pub fn try_log(&self, event: AuditEvent) -> Result<(), Error> {
        self.admit(event, false)
    }

    /// Enqueue an event without waiting for storage. Report a full or closed
    /// inbox through tracing and the next flush.
    pub async fn log(&self, event: AuditEvent) {
        self.log_now(event);
    }

    /// Admit synchronously at the source so audit shutdown sees this event.
    pub(crate) fn log_now(&self, event: AuditEvent) {
        if let Err(error) = self.admit(event, true) {
            tracing::error!(audit.severity = "ALERT", %error, "Audit event rejected");
        }
    }

    fn admit(&self, event: AuditEvent, record_rejection: bool) -> Result<(), Error> {
        // A single poll attempts Acton admission. A pending future still
        // owns the envelope, so dropping it on saturation cannot deliver it
        // later. The short gate orders admission against shutdown, without I/O.
        let mut gate = self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if gate.closed {
            return Err(Error::Internal("Audit logger is shutting down".into()));
        }
        let route = self
            .handle
            .create_envelope(Some(self.handle.reply_address()));
        let result = match route.try_send(event).now_or_never() {
            Some(Ok(())) => Ok(()),
            Some(Err(error)) => Err(Error::Internal(format!(
                "Audit mailbox rejected event: {error}"
            ))),
            None => Err(Error::Internal("Audit mailbox is full".into())),
        };
        if result.is_err() && record_rejection {
            gate.rejected = gate.rejected.saturating_add(1);
        }
        drop(gate);
        if let (Err(error), Some(tracker)) = (&result, &self.tracker) {
            tracker.record_failure(&error.to_string());
        }
        result
    }

    /// Wait for all earlier admitted events to finish persistence and export.
    ///
    /// The 35-second deadline covers both entering the queue and receiving
    /// the actor's acknowledgment. A timeout leaves delivery unconfirmed.
    /// The first storage or syslog failure and any rejected convenience
    /// submissions remain visible on subsequent flushes for this logger.
    pub async fn flush(&self) -> Result<(), Error> {
        self.flush_with_timeout(FLUSH_TIMEOUT).await
    }

    async fn flush_with_timeout(&self, timeout: Duration) -> Result<(), Error> {
        let response = self
            .handle
            .ask_with_timeout(FlushAudit, timeout)
            .await
            .map_err(|e| Error::Internal(format!("Failed to flush audit events: {e}")))?;
        if let Some(reason) = response.failure {
            return Err(Error::Internal(reason));
        }
        let rejected = self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rejected;
        if rejected > 0 {
            return Err(Error::Internal(format!(
                "Audit logger rejected {rejected} events"
            )));
        }
        Ok(())
    }

    /// Quiesce every clone, flush the accepted prefix and stop before pools close.
    pub(crate) async fn shutdown(&self) -> Result<(), Error> {
        self.shutdown_with_timeout(FLUSH_TIMEOUT).await
    }

    pub(super) async fn shutdown_with_timeout(&self, timeout: Duration) -> Result<(), Error> {
        self.admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed = true;
        let flushed = self.flush_with_timeout(timeout).await;
        if flushed.is_err() {
            self.abort.cancel();
        }
        runtime::time::timeout(STOP_TIMEOUT, self.handle.stop())
            .await
            .map_err(|_| Error::Internal("Timed out stopping audit delivery".into()))?
            .map_err(|e| Error::Internal(format!("Failed to stop audit delivery: {e}")))?;
        flushed
    }

    /// Log an auth event with source information
    pub async fn log_auth(
        &self,
        kind: AuditEventKind,
        severity: AuditSeverity,
        source: AuditSource,
    ) {
        let event = AuditEvent::new(kind, severity, self.service_name.clone()).with_source(source);
        self.log(event).await;
    }

    /// Log a custom event
    pub async fn log_custom(
        &self,
        name: &str,
        severity: AuditSeverity,
        metadata: Option<serde_json::Value>,
    ) {
        let mut event = AuditEvent::new(
            AuditEventKind::Custom(name.to_string()),
            severity,
            self.service_name.clone(),
        );
        event.metadata = metadata;
        self.log(event).await;
    }

    /// Get the service name
    pub fn service_name(&self) -> &str {
        &self.service_name
    }
}

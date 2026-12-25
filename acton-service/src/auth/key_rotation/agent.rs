//! Ordered checks, forced rotations and cache maintenance for signing keys.
//!
//! An Acton schedule feeds the same mailbox as manual triggers. Each mutable
//! handler directly awaits its storage work and audit notification.

use acton_reactive::prelude::*;
use std::sync::Arc;

use super::config::KeyRotationConfig;
use super::manager::{KeyManager, Maintenance, Outcome};
use crate::agents::IoContext;
use crate::error::Error;

#[cfg(feature = "audit")]
use crate::audit::event::{AuditEvent, AuditEventKind, AuditSeverity};
#[cfg(feature = "audit")]
use crate::audit::logger::AuditLogger;

/// State held by the key rotation agent.
#[derive(Default)]
pub struct KeyRotationAgentState {
    /// Key manager with in-memory cache and storage backend.
    pub key_manager: Option<KeyManager>,
    /// Key rotation configuration.
    pub config: Option<KeyRotationConfig>,
    /// Logger receiving rotation and retirement events.
    #[cfg(feature = "audit")]
    pub audit_logger: Option<AuditLogger>,
    io: IoContext,
}

impl std::fmt::Debug for KeyRotationAgentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyRotationAgentState")
            .field("key_manager", &self.key_manager.is_some())
            .field("config", &self.config.is_some())
            .finish_non_exhaustive()
    }
}

impl KeyRotationAgentState {
    fn run(
        &self,
        operation: Maintenance,
    ) -> impl std::future::Future<Output = Result<Outcome, Error>> + Send + 'static {
        let manager = self.key_manager.clone();
        let io = self.io.clone();
        #[cfg(feature = "audit")]
        let logger = self.audit_logger.clone();

        async move {
            let manager = manager
                .ok_or_else(|| Error::Internal("rotation actor has no key manager".into()))?;
            let result = io.run(manager.apply(operation)).await;
            report(
                manager.service_name(),
                operation,
                &result,
                #[cfg(feature = "audit")]
                logger.as_ref(),
            )
            .await;
            result
        }
    }
}

/// Check for overdue rotations and retire expired keys.
#[derive(Clone, Debug)]
pub struct CheckRotation;

/// Force an immediate key rotation regardless of key age.
#[derive(Clone, Debug)]
pub struct ForceRotation;

/// Serializes key maintenance, including operations requested via [KeyManager].
pub struct KeyRotationAgent;

impl KeyRotationAgent {
    /// Initialize storage, establish a signing key, then start the actor.
    ///
    /// Returns a handle accepting [CheckRotation] and [ForceRotation]. The
    /// manager's asynchronous operations provide acknowledged alternatives.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration, bootstrap, or storage operation
    /// fails, or if another actor has already taken ownership of this manager.
    pub async fn spawn(
        runtime: &mut ActorRuntime,
        key_manager: KeyManager,
        config: KeyRotationConfig,
        #[cfg(feature = "audit")] audit_logger: Option<AuditLogger>,
    ) -> anyhow::Result<ActorHandle> {
        let (handle, _) = Self::start(
            runtime,
            key_manager,
            config,
            #[cfg(feature = "audit")]
            audit_logger,
            None,
        )
        .await?;
        Ok(handle)
    }

    async fn start(
        runtime: &mut ActorRuntime,
        key_manager: KeyManager,
        config: KeyRotationConfig,
        #[cfg(feature = "audit")] audit_logger: Option<AuditLogger>,
        clock: Option<Arc<dyn Clock>>,
    ) -> anyhow::Result<(ActorHandle, ScheduledSend)> {
        let interval = Interval::from_secs(config.check_interval_secs).ok_or_else(|| {
            figment::Error::from("key rotation check_interval_secs must be positive")
        })?;
        let mut owner = key_manager.owner.lock().await;
        if owner.is_some() {
            return Err(Error::Conflict("key manager already has a rotation actor".into()).into());
        }
        let initial = key_manager.initialize(&config).await;
        report(
            key_manager.service_name(),
            Maintenance::Check,
            &initial,
            #[cfg(feature = "audit")]
            audit_logger.as_ref(),
        )
        .await;
        initial?;

        let mut agent = runtime.new_actor::<KeyRotationAgentState>();
        agent.model = KeyRotationAgentState {
            key_manager: Some(key_manager.clone()),
            config: Some(config),
            #[cfg(feature = "audit")]
            audit_logger,
            io: IoContext::capture(),
        };

        agent.mutate_on::<CheckRotation>(|actor, _| {
            let work = actor.model.run(Maintenance::Check);
            Reply::pending(async move {
                // run reports the outcome to tracing and the audit logger.
                let _ = work.await;
            })
        });
        agent.mutate_on::<ForceRotation>(|actor, _| {
            let work = actor.model.run(Maintenance::Force);
            Reply::pending(async move {
                let _ = work.await;
            })
        });
        agent.mutate_on::<Maintenance>(|actor, context| {
            let work = actor.model.run(*context.message());
            let reply = context.reply_envelope();
            Reply::pending(async move {
                reply.send(work.await.map_err(Arc::new)).await;
            })
        });

        let timer_handle = match clock {
            Some(clock) => agent.handle().with_clock(clock),
            None => agent.handle().clone(),
        };
        let schedule = timer_handle.send_every(CheckRotation, interval, Cadence::FixedDelay);
        let cancel = schedule.clone();
        agent.before_stop(move |_| {
            cancel.cancel();
            Reply::ready()
        });
        // A tick already waiting for mailbox capacity cannot finish while
        // before_stop owns that mailbox. Join only after the inbox has closed.
        let stopped = schedule.clone();
        agent.after_stop(move |actor| {
            if let Some(manager) = &actor.model.key_manager {
                if let Err(error) = manager.clear_snapshot() {
                    tracing::error!(%error, "failed to clear signing keys during shutdown");
                }
            }
            let stopped = stopped.clone();
            Reply::pending(async move {
                stopped.outcome().await;
            })
        });
        let handle = agent.start().await;
        *owner = Some(handle.clone());
        Ok((handle, schedule))
    }
}

async fn report(
    service: &str,
    operation: Maintenance,
    result: &Result<Outcome, Error>,
    #[cfg(feature = "audit")] logger: Option<&AuditLogger>,
) {
    let outcome = match result {
        Err(error) => {
            tracing::error!(%error, service, ?operation, "signing key maintenance failed");
            #[cfg(feature = "audit")]
            if let Some(logger) = logger {
                logger
                    .log(
                        AuditEvent::new(
                            AuditEventKind::AuthKeyRotationFailed,
                            AuditSeverity::Error,
                            logger.service_name().to_string(),
                        )
                        .with_metadata(serde_json::json!({
                            "error": error.to_string(),
                            "phase": format!("{operation:?}"),
                            "service": service,
                        })),
                    )
                    .await;
            }
            return;
        }
        Ok(outcome) => outcome,
    };

    if outcome.retired > 0 {
        tracing::info!(
            service,
            count = outcome.retired,
            "retired expired draining keys"
        );
        #[cfg(feature = "audit")]
        if let Some(logger) = logger {
            logger
                .log(
                    AuditEvent::new(
                        AuditEventKind::AuthKeyRetired,
                        AuditSeverity::Informational,
                        logger.service_name().to_string(),
                    )
                    .with_metadata(serde_json::json!({
                        "retired_count": outcome.retired,
                        "service": service,
                    })),
                )
                .await;
        }
    }

    if let Some((old_kid, new_key)) = &outcome.rotated {
        let forced = operation == Maintenance::Force;
        tracing::info!(service, ?old_kid, new_kid = %new_key.kid, forced, "signing key rotated");
        #[cfg(feature = "audit")]
        if let Some(logger) = logger {
            logger
                .log(
                    AuditEvent::new(
                        AuditEventKind::AuthKeyRotated,
                        AuditSeverity::Notice,
                        logger.service_name().to_string(),
                    )
                    .with_metadata(serde_json::json!({
                        "new_kid": new_key.kid,
                        "old_kid": old_kid,
                        "forced": forced,
                        "service": service,
                    })),
                )
                .await;
        }
    }
}

#[cfg(all(test, feature = "turso"))]
mod tests;

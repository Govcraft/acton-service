//! Ordered audit delivery. The Acton inbox bounds both startup buffering and
//! steady-state writes. Each mutation completes its I/O before the next turn.

use acton_reactive::prelude::*;
use futures::FutureExt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use super::alert::AuditAlertHook;
use super::alert_webhook::WebhookAlertHook;
use super::chain::AuditChain;
use super::config::AuditConfig;
use super::event::AuditEvent;
use super::failure_tracker::FailureTracker;
use super::logger::AuditLogger;
use super::storage::AuditStorage;
use super::syslog::SyslogSender;
use crate::agents::IoContext;
use crate::error::Error;

const MAX_PENDING_EVENTS: usize = 1024;
const STORAGE_READY_TIMEOUT: Duration = Duration::from_secs(30);
const STORAGE_READY_POLL_INTERVAL: Duration = Duration::from_millis(250);
const STORAGE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const EXPORT_TIMEOUT: Duration = Duration::from_secs(2);
const CLEANUP_BATCH_SIZE: usize = 10_000;

/// Actor-local handoff between a completed I/O future and the next mutable
/// turn. Acton requires owned handler futures. Only the actor holds this slot
/// and no guard spans I/O or crosses the actor boundary.
#[derive(Default)]
struct Progress {
    cursor: Mutex<Option<AuditChain>>,
    first_failure: OnceLock<String>,
    abort: runtime::sync::CancellationToken,
}

impl Progress {
    fn take_cursor(&self) -> Option<AuditChain> {
        self.cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn commit(&self, chain: AuditChain) {
        *self
            .cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(chain);
    }

    // A shutdown deadline can expire while storage is blocked. Cancel the
    // active operation and skip the remaining queue before pools are released.
    async fn run(&self, work: impl Future<Output = ()>, tracker: Option<&FailureTracker>) {
        tokio::select! {
            biased;
            _ = self.abort.cancelled() => {}
            result = AssertUnwindSafe(work).catch_unwind() => {
                if result.is_err() {
                    self.failed("Audit backend panicked".into(), tracker);
                }
            }
        }
    }

    fn failed(&self, reason: String, tracker: Option<&FailureTracker>) {
        tracing::error!(audit.severity = "ALERT", %reason, "Audit delivery failed");
        if let Some(tracker) = tracker {
            tracker.record_failure(&reason);
        }
        // A later successful write cannot repair an earlier lost event.
        let _ = self.first_failure.set(reason);
    }
}

/// State held exclusively by the audit agent.
#[derive(Default)]
pub struct AuditAgentState {
    /// Initial in-memory chain for services without persistent storage.
    pub chain: Option<AuditChain>,
    /// Persistent storage backend, if configured.
    pub storage: Option<Arc<dyn AuditStorage>>,
    /// Syslog destination, if configured.
    pub syslog: Option<SyslogSender>,
    /// Audit configuration.
    pub config: Option<AuditConfig>,
    failure_tracker: Option<Arc<FailureTracker>>,
    progress: Arc<Progress>,
    cleanup: Option<runtime::task::JoinHandle<()>>,
    schedule: Option<ScheduledSend>,
    io: IoContext,
}

impl std::fmt::Debug for AuditAgentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditAgentState")
            .field("storage", &self.storage.is_some())
            .field("syslog", &self.syslog.is_some())
            .field("failed", &self.progress.first_failure.get().is_some())
            .finish_non_exhaustive()
    }
}

/// A flush is a mutable turn so all previous writes and exports have completed.
#[derive(Clone, Debug)]
pub(super) struct FlushAudit;

impl Request for FlushAudit {
    type Response = FlushResult;
}

#[derive(Clone, Debug)]
pub(super) struct FlushResult {
    pub(super) failure: Option<String>,
}

#[derive(Clone, Debug)]
struct CleanupTrigger;

/// Audit agent that owns the chain and serializes its storage operations.
pub struct AuditAgent;

impl AuditAgent {
    /// Start an audit actor. A bounded inbox accepts events while Acton awaits
    /// chain initialization. A storage read failure never implies an empty log.
    pub async fn spawn(
        runtime: &mut ActorRuntime,
        config: AuditConfig,
        storage: Option<Arc<dyn AuditStorage>>,
        service_name: String,
    ) -> anyhow::Result<ActorHandle> {
        Ok(Self::spawn_logger(runtime, config, storage, service_name)
            .await?
            .handle)
    }

    /// Start the actor together with its logger so admission and storage
    /// share failure tracking and a shutdown deadline.
    pub async fn spawn_logger(
        runtime: &mut ActorRuntime,
        config: AuditConfig,
        storage: Option<Arc<dyn AuditStorage>>,
        service_name: String,
    ) -> anyhow::Result<AuditLogger> {
        Self::spawn_with_pool(runtime, config, storage, service_name, None).await
    }

    pub(crate) async fn spawn_with_pool(
        runtime: &mut ActorRuntime,
        config: AuditConfig,
        storage: Option<Arc<dyn AuditStorage>>,
        service_name: String,
        pool: Option<ActorHandle>,
    ) -> anyhow::Result<AuditLogger> {
        let interval = config
            .retention_days
            .map(|days| {
                retention_cutoff(chrono::Utc::now(), days)?;
                Interval::from_secs(u64::from(config.cleanup_interval_hours) * 3600).ok_or_else(
                    || Error::Internal("Audit cleanup_interval_hours must be positive".into()),
                )
            })
            .transpose()?;
        let syslog = (config.syslog.transport != "none")
            .then(|| SyslogSender::new(&config.syslog))
            .transpose()?;
        let actor_config =
            ActorConfig::new_with_name("audit")?.with_inbox_capacity(MAX_PENDING_EVENTS);
        let mut agent = runtime.new_actor_with_config::<AuditAgentState>(actor_config);
        agent.model.io = IoContext::capture();
        agent.model.syslog = syslog;
        agent.model.failure_tracker = failure_tracker(&config, &service_name);
        agent.model.config = Some(config.clone());
        agent.model.storage = storage;
        if agent.model.storage.is_none() {
            agent.model.chain = Some(AuditChain::new(service_name.clone()));
        }

        let name = service_name.clone();
        agent.after_start(move |actor| {
            let pool = pool.clone();
            let store = actor.model.storage.clone();
            let io = actor.model.io.clone();
            let progress = actor.model.progress.clone();
            let tracker = actor.model.failure_tracker.clone();
            let name = name.clone();
            Reply::pending(async move {
                let Some(store) = store else {
                    return;
                };
                let initialize = async {
                    match initial_chain(store.as_ref(), &name, pool.as_ref()).await {
                        Ok(chain) => progress.commit(chain),
                        Err(error) => progress.failed(error.to_string(), tracker.as_deref()),
                    }
                };
                io.run(progress.run(initialize, tracker.as_deref())).await;
            })
        });

        let delivery = Arc::new(Delivery {
            service_name: service_name.clone(),
            storage: agent.model.storage.clone(),
            syslog: agent.model.syslog.clone(),
            tracker: agent.model.failure_tracker.clone(),
            progress: agent.model.progress.clone(),
            #[cfg(feature = "observability")]
            otlp: config.otlp_logs_enabled,
        });
        agent.mutate_on::<AuditEvent>(move |actor, envelope| {
            let state = &mut actor.model;
            let event = envelope.message().clone();
            let chain = state.chain.take().or_else(|| state.progress.take_cursor());
            let delivery = delivery.clone();
            let io = state.io.clone();
            Reply::pending(async move {
                let write = delivery.write(chain, event);
                io.run(delivery.progress.run(write, delivery.tracker.as_deref()))
                    .await;
            })
        });

        agent.mutate_on::<FlushAudit>(|actor, envelope| {
            let response = FlushResult {
                failure: actor.model.progress.first_failure.get().cloned(),
            };
            let reply = envelope.reply_envelope();
            Reply::pending(async move { reply.send(response).await })
        });

        if let Some(interval) = interval.filter(|_| agent.model.storage.is_some()) {
            configure_retention(&mut agent, interval);
        }

        agent.after_stop(|actor| {
            // The actor tracker joins cancelled work before stop() completes.
            if let Some(task) = &actor.model.cleanup {
                task.abort();
            }
            let tracker = actor.model.failure_tracker.clone();
            let io = actor.model.io.clone();
            Reply::pending(async move {
                if let Some(tracker) = tracker {
                    io.run(tracker.shutdown()).await;
                }
            })
        });

        let tracker = agent.model.failure_tracker.clone();
        let abort = agent.model.progress.abort.clone();
        Ok(AuditLogger::for_agent(
            agent.start().await,
            service_name,
            config,
            tracker,
            abort,
        ))
    }
}

fn failure_tracker(config: &AuditConfig, service_name: &str) -> Option<Arc<FailureTracker>> {
    let settings = config.alerts.as_ref().filter(|settings| settings.enabled)?;
    let hooks = settings
        .webhooks
        .iter()
        .map(|webhook| {
            Arc::new(WebhookAlertHook::new(
                webhook.url.clone(),
                Duration::from_secs(webhook.timeout_secs),
                webhook.headers.clone(),
            )) as Arc<dyn AuditAlertHook>
        })
        .collect();
    Some(Arc::new(FailureTracker::new(
        hooks,
        settings.threshold_secs,
        settings.cooldown_secs,
        settings.notify_recovery,
        service_name.to_owned(),
    )))
}

/// Storage can still be connecting. The outer deadline covers both resolution
/// and the head query, including futures that never return.
async fn initial_chain(
    store: &dyn AuditStorage,
    service: &str,
    pool: Option<&ActorHandle>,
) -> Result<AuditChain, Error> {
    use crate::agents::{HealthStatus, WaitForPoolReady};
    runtime::time::timeout(STORAGE_READY_TIMEOUT, async {
        if let Some(pool) = pool {
            // The pool publishes its client before answering. A terminal dial
            // failure cannot be repaired by repeatedly reading the empty slot.
            let health = pool
                .ask_with_timeout(WaitForPoolReady, STORAGE_READY_TIMEOUT)
                .await
                .map_err(|e| Error::Internal(format!("Audit pool readiness failed: {e}")))?;
            if health.status != HealthStatus::Healthy {
                return Err(Error::Internal(format!(
                    "Audit pool {} failed: {}",
                    health.name, health.message
                )));
            }
            store.ensure_ready().await?;
        } else {
            // Application-supplied storage has no Acton readiness protocol.
            // Preserve its existing bounded retry contract.
            while let Err(error) = store.ensure_ready().await {
                tracing::debug!(%error, "Waiting for audit storage");
                runtime::time::sleep(STORAGE_READY_POLL_INTERVAL).await;
            }
        }
        load_chain(store, service).await
    })
    .await
    .map_err(|_| Error::Internal("Timed out loading the audit chain".into()))?
}

async fn load_chain(store: &dyn AuditStorage, service: &str) -> Result<AuditChain, Error> {
    match store.latest().await? {
        Some(event) => {
            let hash = event.hash.filter(|hash| !hash.is_empty()).ok_or_else(|| {
                Error::Internal("Latest stored audit event has no chain hash".into())
            })?;
            Ok(AuditChain::resume(service.to_owned(), hash, event.sequence))
        }
        None => Ok(AuditChain::new(service.to_owned())),
    }
}

struct Delivery {
    service_name: String,
    storage: Option<Arc<dyn AuditStorage>>,
    syslog: Option<SyslogSender>,
    tracker: Option<Arc<FailureTracker>>,
    progress: Arc<Progress>,
    #[cfg(feature = "observability")]
    otlp: bool,
}

impl Delivery {
    async fn persist(
        &self,
        chain: Option<AuditChain>,
        event: AuditEvent,
    ) -> Result<AuditEvent, Error> {
        let mut chain = match (chain, self.storage.as_deref()) {
            (Some(chain), _) => chain,
            // An append may have succeeded remotely even if its acknowledgement
            // failed. Read the authoritative head again before assigning a sequence.
            (None, Some(store)) => {
                store.ensure_ready().await?;
                load_chain(store, &self.service_name).await?
            }
            (None, None) => return Err(Error::Internal("Missing in-memory audit chain".into())),
        };
        let sealed = chain.seal(event);
        if let Some(store) = &self.storage {
            store.append(&sealed).await?;
        }
        self.progress.commit(chain);
        Ok(sealed)
    }

    async fn write(&self, chain: Option<AuditChain>, event: AuditEvent) {
        let result = runtime::time::timeout(STORAGE_WRITE_TIMEOUT, self.persist(chain, event))
            .await
            .unwrap_or_else(|_| {
                Err(Error::Internal(
                    "Timed out persisting an audit event".into(),
                ))
            });
        let sealed = match result {
            Ok(event) => event,
            Err(error) => {
                self.progress
                    .failed(error.to_string(), self.tracker.as_deref());
                return;
            }
        };
        if let Some(tracker) = &self.tracker {
            tracker.record_success();
        }
        if let Some(sender) = &self.syslog {
            match runtime::time::timeout(EXPORT_TIMEOUT, sender.send(&sealed)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self
                    .progress
                    .failed(format!("Audit syslog delivery failed: {error}"), None),
                Err(_) => self
                    .progress
                    .failed("Audit syslog delivery timed out".into(), None),
            }
        }
        #[cfg(feature = "observability")]
        if self.otlp {
            super::otlp::emit_audit_log(&sealed);
        }
    }
}

fn configure_retention(agent: &mut ManagedActor<Idle, AuditAgentState>, interval: Interval) {
    agent.model.schedule = Some(agent.handle().send_every(
        CleanupTrigger,
        interval,
        Cadence::FixedDelay,
    ));
    agent.mutate_on_sync::<CleanupTrigger>(|actor, _| {
        if actor
            .model
            .cleanup
            .as_ref()
            .is_some_and(|task| !task.is_finished())
            || actor
                .model
                .schedule
                .as_ref()
                .is_none_or(|schedule| schedule.is_settled())
        {
            return;
        }
        let (Some(config), Some(storage)) =
            (actor.model.config.clone(), actor.model.storage.clone())
        else {
            return;
        };
        let io = actor.model.io.clone();
        let tracker = actor.handle().tracker();
        actor.model.cleanup = Some(tracker.spawn(async move {
            if let Err(error) = io.run(run_cleanup(&config, storage.as_ref())).await {
                tracing::error!(%error, "Audit retention cleanup failed");
            }
        }));
    });
    agent.before_stop(|actor| {
        if let Some(schedule) = &actor.model.schedule {
            schedule.cancel();
        }
        Reply::ready()
    });
}

fn retention_cutoff(
    now: chrono::DateTime<chrono::Utc>,
    days: u32,
) -> Result<chrono::DateTime<chrono::Utc>, Error> {
    chrono::Duration::try_days(i64::from(days))
        .and_then(|period| now.checked_sub_signed(period))
        .ok_or_else(|| {
            Error::Internal("Audit retention_days exceeds the supported date range".into())
        })
}

async fn run_cleanup(config: &AuditConfig, storage: &dyn AuditStorage) -> Result<(), Error> {
    let Some(days) = config.retention_days else {
        return Ok(());
    };
    let cutoff = retention_cutoff(chrono::Utc::now(), days)?;
    let mut previous = None;
    loop {
        let events = storage.query_before(cutoff, CLEANUP_BATCH_SIZE).await?;
        let Some(first) = events.first() else {
            break;
        };
        if events.len() > CLEANUP_BATCH_SIZE || events.iter().any(|e| e.timestamp >= cutoff) {
            return Err(Error::Internal("Invalid audit retention batch".into()));
        }
        if previous.as_ref() == Some(&first.id) {
            return Err(Error::Internal("Audit purge made no progress".into()));
        }
        previous = Some(first.id.clone());
        if let Some(directory) = &config.archive_path {
            super::archive::archive_retention_batch(&events, std::path::Path::new(directory))
                .await?;
        }
        let ids = events
            .iter()
            .map(|event| event.id.clone())
            .collect::<Vec<_>>();
        let purged = storage.purge_batch(&ids).await?;
        tracing::info!(
            purged,
            selected = ids.len(),
            "Audit retention batch complete"
        );
        if events.len() < CLEANUP_BATCH_SIZE {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

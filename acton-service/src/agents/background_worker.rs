//! Background Task Management Agent
//!
//! This module provides a managed alternative to ad-hoc `tokio::spawn` calls.
//! The `BackgroundWorker` agent offers:
//!
//! - **Named task tracking**: Each task has a unique ID for monitoring
//! - **Graceful shutdown**: Tasks are cancelled and awaited during agent shutdown
//! - **Status monitoring**: Query task status via message passing
//! - **Cancellation support**: Individual tasks can be cancelled on demand
//! - **Concurrency limiting**: Optional semaphore-based backpressure
//! - **Periodic cleanup**: Automatic removal of finished tasks
//!
//! # Architecture
//!
//! The actor reserves an ID and starts a tracked runner in the same mailbox
//! turn. A successful admission reply gives the caller a single-use ticket
//! for handing the runner its job. This lets the caller wait for capacity
//! without blocking the actor or requiring a cloneable user future.
//!
//! The actor owns all task records. Runners report start and completion to
//! it, and cancellation also interrupts a runner waiting for mailbox space.
//! Shutdown therefore never needs a free inbox slot to finish a task.
//!
//! # Example
//!
//! ```rust,ignore
//! use acton_service::agents::{BackgroundWorker, BackgroundWorkerConfig};
//! use acton_reactive::prelude::ActonApp;
//!
//! let mut runtime = ActonApp::launch_async().await;
//! let config = BackgroundWorkerConfig { enabled: true, ..Default::default() };
//! let worker = BackgroundWorker::spawn(&mut runtime, &config).await?;
//! worker.try_submit("my-task", || async { Ok(()) }).await?;
//! let status = worker.wait_for_task("my-task").await?;
//! runtime.shutdown_all().await?;
//! ```

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use acton_reactive::prelude::*;
use acton_reactive::runtime::{
    sync::{oneshot, CancellationToken},
    task::JoinHandle,
};
use futures::{
    future::{join_all, BoxFuture, Shared},
    FutureExt,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use super::messages::{
    CancelTask, CleanupFinishedTasks, GetAllTaskStatuses, GetTaskStatus, TaskStatusResponse,
    WaitForTask,
};
use super::{external_reply, IoContext};

fn default_task_shutdown_timeout_secs() -> u64 {
    5
}

/// Configuration for the background worker agent
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundWorkerConfig {
    /// Whether the background worker is enabled
    #[serde(default)]
    pub enabled: bool,
    /// Maximum number of concurrent tasks (0 = unlimited)
    #[serde(default)]
    pub max_concurrent_tasks: usize,
    /// Timeout in seconds for individual task shutdown during cancellation
    #[serde(default = "default_task_shutdown_timeout_secs")]
    pub task_shutdown_timeout_secs: u64,
    /// Interval in seconds for automatic cleanup of finished tasks (0 = disabled)
    #[serde(default)]
    pub cleanup_interval_secs: u64,
}

impl Default for BackgroundWorkerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_concurrent_tasks: 0,
            task_shutdown_timeout_secs: 5,
            cleanup_interval_secs: 0,
        }
    }
}

/// Status of a background task
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TaskStatus {
    /// Task is queued but not yet started
    #[default]
    Pending,
    /// Task is currently running
    Running,
    /// Task completed successfully
    Completed,
    /// Task failed with an error
    Failed(String),
    /// Task was cancelled
    Cancelled,
}

impl TaskStatus {
    /// Whether the task has reached a state it will not leave.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed(_) | Self::Cancelled)
    }
}

/// Why a background task could not be submitted.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TaskSubmissionError {
    /// The ID is still in the registry, including completed tasks awaiting cleanup.
    DuplicateId(String),
    /// The worker has stopped accepting tasks.
    Stopped,
    /// The pending task was cancelled before the caller could start it.
    Cancelled,
    /// The admission request could not be completed.
    Admission(AskError),
}

impl fmt::Display for TaskSubmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateId(id) => write!(f, "background task {id:?} is already tracked"),
            Self::Stopped => f.write_str("background worker has stopped"),
            Self::Cancelled => f.write_str("background task was cancelled before it started"),
            Self::Admission(err) => write!(f, "background task admission failed: {err}"),
        }
    }
}

impl std::error::Error for TaskSubmissionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Admission(err) => Some(err),
            _ => None,
        }
    }
}

type Job = BoxFuture<'static, anyhow::Result<()>>;
type Runner = Shared<JoinHandle<Option<TaskStatus>>>;

#[derive(Debug, Clone)]
struct Admission {
    // Acton replies must be cloneable. All copies can transfer just one job.
    start: Arc<oneshot::Sender<Job>>,
    cancellation: CancellationToken,
}

#[derive(Debug, Clone)]
struct RegisterTask(String);

impl Request for RegisterTask {
    type Response = Result<Admission, TaskSubmissionError>;
}

#[derive(Debug, Clone)]
struct TaskStarted(String);

#[derive(Debug, Clone)]
struct TaskCompleted {
    task_id: String,
    // A dropped submission withdraws its reservation without running work.
    status: Option<TaskStatus>,
}

#[derive(Debug, Clone)]
struct CancelAndWait(String);

impl Request for CancelAndWait {
    type Response = Option<TaskStatusResponse>;
}

#[derive(Debug, Clone)]
struct CleanupTick;

#[derive(Debug)]
struct TaskRecord {
    cancellation: CancellationToken,
    status: TaskStatus,
    // A stop can interrupt the completion message. Keep the runner's real
    // result for those waiters until the actor has handled its delivery.
    runner: Option<Runner>,
    waiters: Vec<OutboundEnvelope>,
}

/// The worker actor exclusively owns task admission, status and waiters.
#[derive(Debug, Default)]
pub struct BackgroundWorkerState {
    tasks: HashMap<String, TaskRecord>,
    stopping: CancellationToken,
    semaphore: Option<Arc<Semaphore>>,
    cleanup: Option<ScheduledSend>,
    io: IoContext,
}

impl BackgroundWorkerState {
    fn register(
        &mut self,
        task_id: &str,
        actor: ActorHandle,
    ) -> Result<Admission, TaskSubmissionError> {
        if self.stopping.is_cancelled() {
            return Err(TaskSubmissionError::Stopped);
        }
        if self.tasks.contains_key(task_id) {
            return Err(TaskSubmissionError::DuplicateId(task_id.to_owned()));
        }

        let cancellation = self.stopping.child_token();
        let (start, job) = oneshot::channel();
        let runner = actor.tracker().spawn(run_task(
            task_id.to_owned(),
            actor,
            job,
            self.io.clone(),
            cancellation.clone(),
            self.stopping.clone(),
        ));
        self.tasks.insert(
            task_id.to_owned(),
            TaskRecord {
                status: TaskStatus::Pending,
                cancellation: cancellation.clone(),
                runner: Some(runner.shared()),
                waiters: Vec::new(),
            },
        );
        Ok(Admission {
            start: Arc::new(start),
            cancellation,
        })
    }

    fn wait_for(
        &mut self,
        task_id: &str,
        reply: OutboundEnvelope,
        cancel: bool,
    ) -> BoxFuture<'static, ()> {
        let response = match self.tasks.get_mut(task_id) {
            None => None,
            Some(record) if record.status.is_terminal() => Some(TaskStatusResponse {
                task_id: task_id.to_owned(),
                status: record.status.clone(),
            }),
            Some(record) => {
                if cancel {
                    record.cancellation.cancel();
                }
                record.waiters.push(reply);
                return Reply::ready();
            }
        };
        Reply::pending(async move { reply.send(response).await })
    }

    fn cleanup_finished(&mut self) -> usize {
        let before = self.tasks.len();
        self.tasks.retain(|_, record| !record.status.is_terminal());
        before - self.tasks.len()
    }

    fn request_stop(&self) {
        self.stopping.cancel();
        if let Some(semaphore) = &self.semaphore {
            semaphore.close();
        }
        if let Some(cleanup) = &self.cleanup {
            cleanup.cancel();
        }
    }
}

async fn run_task(
    task_id: String,
    actor: ActorHandle,
    job: oneshot::Receiver<Job>,
    io: IoContext,
    cancellation: CancellationToken,
    stopping: CancellationToken,
) -> Option<TaskStatus> {
    // Catch failures both while constructing the user future and while
    // polling it. Drop the future (and its permit) before reporting status.
    let run = async {
        let Some(work) = job.await else {
            // Dropping the ticket can race the cancellation branch below.
            return cancellation.is_cancelled().then_some(TaskStatus::Cancelled);
        };
        actor.send(TaskStarted(task_id.clone())).await;
        if cancellation.is_cancelled() {
            return Some(TaskStatus::Cancelled);
        }
        Some(match io.run(work).await {
            Ok(()) => TaskStatus::Completed,
            Err(err) => TaskStatus::Failed(err.to_string()),
        })
    };
    let status = AssertUnwindSafe(async {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Some(TaskStatus::Cancelled),
            status = run => status,
        }
    })
    .catch_unwind()
    .await
    .unwrap_or_else(|_| {
        tracing::error!(%task_id, "Background task panicked");
        Some(TaskStatus::Failed("background task panicked".to_owned()))
    });

    // A full inbox must never keep a terminating worker waiting for itself.
    tokio::select! {
        biased;
        () = stopping.cancelled() => {},
        () = actor.send(TaskCompleted { task_id, status: status.clone() }) => {},
    }
    status
}

async fn release_waiters(
    waiters: Vec<OutboundEnvelope>,
    task_id: String,
    status: Option<TaskStatus>,
) {
    let response = status.map(|status| TaskStatusResponse { task_id, status });
    for waiter in waiters {
        waiter.send(response.clone()).await;
    }
}

fn schedule_cleanup(handle: &ActorHandle, seconds: u64) -> Option<ScheduledSend> {
    Interval::from_secs(seconds)
        .map(|interval| handle.send_every(CleanupTick, interval, Cadence::FixedRate))
}

/// Service wrapper for the background worker agent.
///
/// Every query goes through the actor, which owns the task registry.
#[derive(Clone)]
pub struct BackgroundWorker {
    agent_handle: ActorHandle,
    stopping: CancellationToken,
    semaphore: Option<Arc<Semaphore>>,
    shutdown_timeout: Duration,
}

impl BackgroundWorker {
    /// Spawn a new background worker agent.
    ///
    /// # Errors
    ///
    /// Returns an error when the concurrency limit exceeds the semaphore's capacity.
    pub async fn spawn(
        runtime: &mut ActorRuntime,
        config: &BackgroundWorkerConfig,
    ) -> anyhow::Result<Self> {
        Self::start(runtime.new_actor::<BackgroundWorkerState>(), config).await
    }

    async fn start(
        mut agent: ManagedActor<Idle, BackgroundWorkerState>,
        config: &BackgroundWorkerConfig,
    ) -> anyhow::Result<Self> {
        if config.max_concurrent_tasks > Semaphore::MAX_PERMITS {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "background worker concurrency exceeds the maximum number of permits",
            )
            .into());
        }
        let semaphore = (config.max_concurrent_tasks > 0)
            .then(|| Arc::new(Semaphore::new(config.max_concurrent_tasks)));
        let shutdown_timeout = Duration::from_secs(config.task_shutdown_timeout_secs);
        let stopping = agent.model.stopping.clone();
        agent.model.io = IoContext::capture();
        agent.model.semaphore.clone_from(&semaphore);
        agent.model.cleanup = schedule_cleanup(agent.handle(), config.cleanup_interval_secs);

        agent.mutate_on::<RegisterTask>(|agent, envelope| {
            let handle = agent.handle().clone();
            let result = agent.model.register(&envelope.message().0, handle);
            let reply = envelope.reply_envelope();
            Reply::pending(async move { reply.send(result).await })
        });

        agent.mutate_on_sync::<TaskStarted>(|agent, envelope| {
            if let Some(record) = agent.model.tasks.get_mut(&envelope.message().0) {
                record.status = TaskStatus::Running;
            }
        });

        agent.mutate_on::<TaskCompleted>(|agent, envelope| {
            let msg = envelope.message();
            let Some(record) = agent.model.tasks.get_mut(&msg.task_id) else {
                return Reply::ready();
            };
            let waiters = std::mem::take(&mut record.waiters);
            if let Some(status) = &msg.status {
                record.status = status.clone();
                record.runner = None;
            } else {
                agent.model.tasks.remove(&msg.task_id);
            }
            Reply::pending(release_waiters(
                waiters,
                msg.task_id.clone(),
                msg.status.clone(),
            ))
        });

        agent.mutate_on_sync::<CancelTask>(|agent, envelope| {
            if let Some(record) = agent.model.tasks.get(&envelope.message().task_id) {
                record.cancellation.cancel();
            }
        });

        agent.mutate_on::<CancelAndWait>(|agent, envelope| {
            agent
                .model
                .wait_for(&envelope.message().0, envelope.reply_envelope(), true)
        });

        agent.mutate_on::<WaitForTask>(|agent, envelope| {
            let Some(reply) = external_reply(envelope.reply_envelope()) else {
                return Reply::ready();
            };
            agent
                .model
                .wait_for(&envelope.message().task_id, reply, false)
        });

        agent.act_on::<GetTaskStatus>(|agent, envelope| {
            let Some(reply) = external_reply(envelope.reply_envelope()) else {
                return Reply::ready();
            };
            let task_id = envelope.message().task_id.clone();
            let response = agent
                .model
                .tasks
                .get(&task_id)
                .map(|record| TaskStatusResponse {
                    task_id,
                    status: record.status.clone(),
                });
            Reply::pending(async move { reply.send(response).await })
        });

        agent.act_on::<GetAllTaskStatuses>(|agent, envelope| {
            let Some(reply) = external_reply(envelope.reply_envelope()) else {
                return Reply::ready();
            };
            let statuses: Vec<TaskStatusResponse> = agent
                .model
                .tasks
                .iter()
                .map(|(task_id, record)| TaskStatusResponse {
                    task_id: task_id.clone(),
                    status: record.status.clone(),
                })
                .collect();
            Reply::pending(async move { reply.send(statuses).await })
        });

        agent.mutate_on::<CleanupFinishedTasks>(|agent, envelope| {
            let removed = agent.model.cleanup_finished();
            let Some(reply) = external_reply(envelope.reply_envelope()) else {
                return Reply::ready();
            };
            Reply::pending(async move { reply.send(removed).await })
        });

        // Timer messages have no caller and must not reply into their own inbox.
        agent.mutate_on_sync::<CleanupTick>(|agent, _| {
            agent.model.cleanup_finished();
        });

        agent.before_stop(|agent| {
            agent.model.request_stop();
            Reply::ready()
        });

        agent.after_stop(move |agent| {
            // Forced shutdown can skip before_stop. A graceful shutdown also
            // delivers any already-buffered requests between these two hooks.
            agent.model.request_stop();
            // The actor's own tracker includes this hook. Wait only for
            // the runners, whose final sends no longer need inbox capacity.
            let cleanup = agent.model.cleanup.clone();
            let remaining = agent
                .model
                .tasks
                .iter()
                .filter_map(|(id, record)| {
                    let runner = record.runner.clone()?;
                    let waiters = record.waiters.clone();
                    let id = id.clone();
                    Some(async move {
                        let status = runner.await.unwrap_or_else(|err| {
                            Some(if err.is_cancelled() {
                                TaskStatus::Cancelled
                            } else {
                                TaskStatus::Failed(err.to_string())
                            })
                        });
                        release_waiters(waiters, id, status).await;
                    })
                })
                .collect::<Vec<_>>();
            Reply::pending(async move {
                // Only wait for the schedule once the inbox has closed. A
                // delivery already in flight can still be awaiting capacity.
                if let Some(schedule) = cleanup {
                    schedule.outcome().await;
                }
                if runtime::time::timeout(shutdown_timeout, join_all(remaining))
                    .await
                    .is_err()
                {
                    tracing::warn!("Background tasks did not stop within the shutdown timeout");
                }
            })
        });

        Ok(Self {
            agent_handle: agent.start().await,
            stopping,
            semaphore,
            shutdown_timeout,
        })
    }

    /// Submit a new background task, logging any rejection.
    ///
    /// When a concurrency limit is configured this waits for a free slot.
    /// Use [`Self::try_submit`] to handle duplicate IDs or shutdown explicitly.
    pub async fn submit<F, Fut>(&self, task_id: impl Into<String>, work: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let task_id = task_id.into();
        if let Err(error) = self.try_submit(task_id.clone(), work).await {
            tracing::warn!(%task_id, %error, "Background task rejected");
        }
    }

    /// Reserve a task ID and wait for a concurrency slot before handing off work.
    ///
    /// The task is [`TaskStatus::Pending`] while waiting. Cancelling it also
    /// interrupts the wait. Dropping this future before handoff withdraws the
    /// reservation. Once accepted, the task runs independently of this caller.
    ///
    /// # Errors
    ///
    /// Returns [`TaskSubmissionError`] if admission fails, the worker closes,
    /// the waiting task is cancelled, or its ID is still tracked. Remove
    /// terminal records with [`Self::cleanup_finished_tasks`] before reusing IDs.
    pub async fn try_submit<F, Fut>(
        &self,
        task_id: impl Into<String>,
        work: F,
    ) -> Result<(), TaskSubmissionError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        if self.stopping.is_cancelled() {
            return Err(TaskSubmissionError::Stopped);
        }
        let admission = self
            .agent_handle
            .ask(RegisterTask(task_id.into()))
            .await
            .map_err(|err| match err {
                AskError::Undeliverable | AskError::Cancelled => TaskSubmissionError::Stopped,
                _ => TaskSubmissionError::Admission(err),
            })??;
        let cancelled = || {
            if self.stopping.is_cancelled() {
                TaskSubmissionError::Stopped
            } else {
                TaskSubmissionError::Cancelled
            }
        };
        let permit = if let Some(semaphore) = &self.semaphore {
            tokio::select! {
                biased;
                () = admission.cancellation.cancelled() => return Err(cancelled()),
                permit = semaphore.clone().acquire_owned() =>
                    Some(permit.map_err(|_| TaskSubmissionError::Stopped)?),
            }
        } else {
            None
        };

        if admission.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        admission
            .start
            .send(Box::pin(async move {
                let _permit = permit;
                work().await
            }))
            .map_err(|_| cancelled())
    }

    /// Cancel a task and wait for it to stop.
    ///
    /// The same mailbox turn records cancellation and registers the waiter.
    /// Returns the task's final status, or `None` if no such task is tracked.
    ///
    /// # Errors
    ///
    /// Returns [`AskError`] if the actor cannot be reached or does not answer
    /// within the configured shutdown timeout.
    pub async fn cancel(&self, task_id: impl Into<String>) -> Result<Option<TaskStatus>, AskError> {
        let response = self
            .agent_handle
            .ask_with_timeout(CancelAndWait(task_id.into()), self.shutdown_timeout)
            .await?;
        Ok(response.map(|r| r.status))
    }

    /// Wait for a task to reach a terminal state, returning its final status
    ///
    /// Returns `None` if no such task is tracked. Answers immediately for a
    /// task that has already finished.
    ///
    /// # Errors
    ///
    /// Returns [`AskError`] if the agent cannot be reached or does not answer.
    pub async fn wait_for_task(
        &self,
        task_id: impl Into<String>,
    ) -> Result<Option<TaskStatus>, AskError> {
        let response = self
            .agent_handle
            .ask(WaitForTask {
                task_id: task_id.into(),
            })
            .await?;
        Ok(response.map(|r| r.status))
    }

    /// Get the status of a specific task, or `None` if it is not tracked
    ///
    /// # Errors
    ///
    /// Returns [`AskError`] if the agent cannot be reached or does not answer.
    pub async fn task_status(
        &self,
        task_id: impl Into<String>,
    ) -> Result<Option<TaskStatus>, AskError> {
        let response = self
            .agent_handle
            .ask(GetTaskStatus {
                task_id: task_id.into(),
            })
            .await?;
        Ok(response.map(|r| r.status))
    }

    /// Get the status of every tracked task
    ///
    /// # Errors
    ///
    /// Returns [`AskError`] if the agent cannot be reached or does not answer.
    pub async fn all_task_statuses(&self) -> Result<Vec<TaskStatusResponse>, AskError> {
        self.agent_handle.ask(GetAllTaskStatuses).await
    }

    /// Get the count of tracked tasks
    ///
    /// # Errors
    ///
    /// Returns [`AskError`] if the agent cannot be reached or does not answer.
    pub async fn task_count(&self) -> Result<usize, AskError> {
        Ok(self.all_task_statuses().await?.len())
    }

    /// Get the count of running tasks. Pending reservations are excluded.
    ///
    /// # Errors
    ///
    /// Returns [`AskError`] if the agent cannot be reached or does not answer.
    pub async fn running_task_count(&self) -> Result<usize, AskError> {
        Ok(self
            .all_task_statuses()
            .await?
            .into_iter()
            .filter(|r| r.status == TaskStatus::Running)
            .count())
    }

    /// Check if a task is tracked
    ///
    /// # Errors
    ///
    /// Returns [`AskError`] if the agent cannot be reached or does not answer.
    pub async fn has_task(&self, task_id: impl Into<String>) -> Result<bool, AskError> {
        Ok(self.task_status(task_id).await?.is_some())
    }

    /// Remove completed, failed and cancelled tasks from tracking
    ///
    /// Returns how many records were dropped.
    ///
    /// # Errors
    ///
    /// Returns [`AskError`] if the agent cannot be reached or does not answer.
    pub async fn cleanup_finished_tasks(&self) -> Result<usize, AskError> {
        self.agent_handle.ask(CleanupFinishedTasks).await
    }

    /// Get the agent handle for direct message sending
    #[must_use]
    pub fn handle(&self) -> &ActorHandle {
        &self.agent_handle
    }

    /// Get the configured shutdown timeout
    #[must_use]
    pub fn shutdown_timeout(&self) -> Duration {
        self.shutdown_timeout
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_defaults() {
        let config = BackgroundWorkerConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.max_concurrent_tasks, 0);
        assert_eq!(config.task_shutdown_timeout_secs, 5);
        assert_eq!(config.cleanup_interval_secs, 0);
    }

    #[test]
    fn test_config_serde_empty_object() {
        let config: BackgroundWorkerConfig = serde_json::from_str("{}").unwrap();
        assert!(!config.enabled);
        assert_eq!(config.max_concurrent_tasks, 0);
        assert_eq!(config.task_shutdown_timeout_secs, 5);
        assert_eq!(config.cleanup_interval_secs, 0);
    }

    #[test]
    fn test_config_serde_partial() {
        let config: BackgroundWorkerConfig =
            serde_json::from_str(r#"{"enabled": true, "max_concurrent_tasks": 10}"#).unwrap();
        assert!(config.enabled);
        assert_eq!(config.max_concurrent_tasks, 10);
        assert_eq!(config.task_shutdown_timeout_secs, 5);
        assert_eq!(config.cleanup_interval_secs, 0);
    }

    #[test]
    fn terminal_statuses_are_classified() {
        assert!(TaskStatus::Completed.is_terminal());
        assert!(TaskStatus::Cancelled.is_terminal());
        assert!(TaskStatus::Failed("boom".into()).is_terminal());
        assert!(!TaskStatus::Running.is_terminal());
        assert!(!TaskStatus::Pending.is_terminal());
    }

    async fn worker_with(config: BackgroundWorkerConfig) -> (ActorRuntime, BackgroundWorker) {
        let mut runtime = ActonApp::launch_async().await;
        let worker = BackgroundWorker::spawn(&mut runtime, &config)
            .await
            .unwrap();
        (runtime, worker)
    }

    #[tokio::test]
    async fn completed_task_reports_its_own_outcome() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig::default()).await;

        worker.submit("job", || async { Ok(()) }).await;

        // wait_for_task is the barrier: the agent answers it only once the
        // spawned task has reported completion.
        let status = worker.wait_for_task("job").await.unwrap();
        assert_eq!(status, Some(TaskStatus::Completed));

        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn failing_task_records_its_error() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig::default()).await;

        worker
            .submit("doomed", || async { Err(anyhow::anyhow!("kaboom")) })
            .await;

        let status = worker.wait_for_task("doomed").await.unwrap();
        assert_eq!(status, Some(TaskStatus::Failed("kaboom".into())));

        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn unknown_task_is_reported_as_absent() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig::default()).await;

        assert_eq!(worker.task_status("nope").await.unwrap(), None);
        assert!(!worker.has_task("nope").await.unwrap());

        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_stops_a_running_task_and_waits_for_it() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig::default()).await;

        // A task that never finishes on its own, so only cancellation can end it.
        worker
            .submit("forever", || async {
                std::future::pending::<()>().await;
                Ok(())
            })
            .await;

        let status = worker.cancel("forever").await.unwrap();
        assert_eq!(
            status,
            Some(TaskStatus::Cancelled),
            "cancel should not return until the task has actually stopped"
        );

        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_an_unknown_task_reports_absence() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig::default()).await;

        assert_eq!(worker.cancel("ghost").await.unwrap(), None);

        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn cleanup_drops_only_finished_tasks() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig::default()).await;

        for i in 0..3 {
            worker
                .submit(format!("done-{i}"), || async { Ok(()) })
                .await;
        }
        worker
            .submit("still-running", || async {
                std::future::pending::<()>().await;
                Ok(())
            })
            .await;

        for i in 0..3 {
            worker.wait_for_task(format!("done-{i}")).await.unwrap();
        }

        assert_eq!(worker.task_count().await.unwrap(), 4);
        assert_eq!(worker.cleanup_finished_tasks().await.unwrap(), 3);
        assert_eq!(worker.task_count().await.unwrap(), 1);
        assert!(
            worker.has_task("still-running").await.unwrap(),
            "a running task must survive cleanup"
        );

        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn semaphore_caps_concurrent_tasks() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig {
            enabled: true,
            max_concurrent_tasks: 2,
            task_shutdown_timeout_secs: 5,
            cleanup_interval_secs: 0,
        })
        .await;

        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_observed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Semaphore::new(0));

        // Submit concurrently, since the third job needs a permit held by the first two.
        let mut submissions = tokio::task::JoinSet::new();
        for i in 0..4 {
            let rx = release_rx.clone();
            let running = running.clone();
            let max_observed = max_observed.clone();
            let started = started.clone();
            let worker = worker.clone();
            submissions.spawn(async move {
                worker
                    .try_submit(format!("task-{i}"), move || async move {
                        let current = running.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        max_observed.fetch_max(current, std::sync::atomic::Ordering::SeqCst);
                        started.add_permits(1);

                        let mut rx = rx;
                        let _ = rx.wait_for(|v| *v).await;

                        running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    })
                    .await
            });
        }

        // Wait until the cap's worth of tasks are actually inside their bodies.
        // This is the barrier that makes the assertion meaningful rather than
        // merely early: two are running and the rest cannot start.
        let _ = started.acquire_many(2).await.unwrap();
        assert_eq!(
            max_observed.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "at most max_concurrent_tasks should run at once"
        );

        release_tx.send(true).unwrap();
        while let Some(result) = submissions.join_next().await {
            result.unwrap().unwrap();
        }
        for i in 0..4 {
            assert_eq!(
                worker.wait_for_task(format!("task-{i}")).await.unwrap(),
                Some(TaskStatus::Completed)
            );
        }
        assert_eq!(
            max_observed.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the cap should hold for the whole run, not just at the start"
        );

        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn test_configurable_shutdown_timeout() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig {
            enabled: true,
            max_concurrent_tasks: 0,
            task_shutdown_timeout_secs: 10,
            cleanup_interval_secs: 0,
        })
        .await;

        assert_eq!(worker.shutdown_timeout(), Duration::from_secs(10));

        runtime.shutdown_all().await.unwrap();
    }

    const LIMIT: Duration = Duration::from_secs(3);

    fn single_slot() -> BackgroundWorkerConfig {
        BackgroundWorkerConfig {
            max_concurrent_tasks: 1,
            ..Default::default()
        }
    }

    async fn worker_at_capacity() -> (ActorRuntime, BackgroundWorker) {
        let (runtime, worker) = worker_with(single_slot()).await;
        let (started, waiting) = tokio::sync::oneshot::channel();
        worker
            .try_submit("first", || async move {
                started.send(()).unwrap();
                std::future::pending().await
            })
            .await
            .unwrap();
        tokio::time::timeout(LIMIT, waiting).await.unwrap().unwrap();
        assert_eq!(
            worker.task_status("first").await.unwrap(),
            Some(TaskStatus::Running)
        );
        (runtime, worker)
    }

    #[tokio::test]
    async fn invalid_concurrency_returns_an_error_before_startup() {
        let mut runtime = ActonApp::launch_async().await;
        let count = runtime.actor_count();
        let config = BackgroundWorkerConfig {
            max_concurrent_tasks: Semaphore::MAX_PERMITS + 1,
            ..Default::default()
        };
        assert!(BackgroundWorker::spawn(&mut runtime, &config)
            .await
            .is_err());
        assert_eq!(runtime.actor_count(), count);
        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_drops_the_running_job_before_releasing_waiters() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig::default()).await;
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (guard, mut dropped) = tokio::sync::oneshot::channel::<()>();
        worker
            .try_submit("job", || async move {
                let _guard = guard;
                started.send(()).unwrap();
                std::future::pending().await
            })
            .await
            .unwrap();
        tokio::time::timeout(LIMIT, waiting).await.unwrap().unwrap();

        assert_eq!(
            worker.task_status("job").await.unwrap(),
            Some(TaskStatus::Running)
        );
        let mut waiter = Box::pin(worker.wait_for_task("job"));
        assert!(futures::poll!(&mut waiter).is_pending());
        runtime.shutdown_all().await.unwrap();

        assert_eq!(waiter.await.unwrap(), Some(TaskStatus::Cancelled));
        assert_eq!(
            dropped.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
    }

    #[tokio::test]
    async fn stopped_idle_worker_rejects_late_work_and_cancels_cleanup() {
        let mut runtime = ActonApp::launch_async().await;
        let mut agent = runtime.new_actor::<BackgroundWorkerState>();
        let receipt = Arc::new(std::sync::OnceLock::new());
        let capture = receipt.clone();
        agent.before_start(move |actor| {
            capture.set(actor.model.cleanup.clone().unwrap()).unwrap();
            Reply::ready()
        });
        let worker = BackgroundWorker::start(
            agent,
            &BackgroundWorkerConfig {
                cleanup_interval_secs: 3600,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        runtime.shutdown_all().await.unwrap();

        assert!(matches!(
            receipt.get().unwrap().settled(),
            Some(ScheduledSendOutcome::Cancelled | ScheduledSendOutcome::Abandoned)
        ));
        let (ran, signalled) = tokio::sync::oneshot::channel();
        let result = worker
            .try_submit("late", || async move {
                ran.send(()).unwrap();
                Ok(())
            })
            .await;
        assert_eq!(result, Err(TaskSubmissionError::Stopped));
        assert!(signalled.await.is_err());

        let (ran, signalled) = tokio::sync::oneshot::channel();
        worker
            .submit("late-legacy", || async move {
                ran.send(()).unwrap();
                Ok(())
            })
            .await;
        assert!(signalled.await.is_err());
        assert!(worker.task_count().await.is_err());
    }

    #[tokio::test]
    async fn one_way_requests_do_not_reply_to_the_workers_own_inbox() {
        let mut runtime = ActonApp::launch_async().await;
        let mut agent = runtime.new_actor::<BackgroundWorkerState>();
        // Count any accidental self-deliveries without relying on a race
        // between a reply and another sender filling the last inbox slot.
        let replies = Arc::new(Semaphore::new(0));
        let cleanup_replies = replies.clone();
        agent.mutate_on_sync::<usize>(move |_, _| cleanup_replies.add_permits(1));
        let waiter_replies = replies.clone();
        agent.mutate_on_sync::<Option<TaskStatusResponse>>(move |_, _| {
            waiter_replies.add_permits(1);
        });
        let worker = BackgroundWorker::start(agent, &BackgroundWorkerConfig::default())
            .await
            .unwrap();
        worker.try_submit("job", || async { Ok(()) }).await.unwrap();
        assert_eq!(
            worker.wait_for_task("job").await.unwrap(),
            Some(TaskStatus::Completed)
        );

        worker
            .handle()
            .send(WaitForTask {
                task_id: "job".into(),
            })
            .await;
        worker.handle().send(CleanupFinishedTasks).await;
        assert_eq!(worker.task_count().await.unwrap(), 0);
        assert_eq!(worker.cleanup_finished_tasks().await.unwrap(), 0);
        assert_eq!(replies.available_permits(), 0);
        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_drains_more_jobs_than_inbox_slots() {
        let mut runtime = ActonApp::launch_async().await;
        let config = ActorConfig::new_with_name("small-worker")
            .unwrap()
            .with_inbox_capacity(1);
        let agent = runtime.new_actor_with_config::<BackgroundWorkerState>(config);
        let worker = BackgroundWorker::start(
            agent,
            &BackgroundWorkerConfig {
                task_shutdown_timeout_secs: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let started = Arc::new(Semaphore::new(0));
        let mut guards = Vec::new();
        for index in 0..16 {
            let signal = started.clone();
            let (guard, dropped) = tokio::sync::oneshot::channel::<()>();
            guards.push(dropped);
            worker
                .try_submit(index.to_string(), || async move {
                    let _guard = guard;
                    signal.add_permits(1);
                    std::future::pending().await
                })
                .await
                .unwrap();
        }
        tokio::time::timeout(LIMIT, started.acquire_many(16))
            .await
            .unwrap()
            .unwrap()
            .forget();
        tokio::time::timeout(LIMIT, worker.handle().stop())
            .await
            .unwrap()
            .unwrap();
        for mut guard in guards {
            assert_eq!(
                guard.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            );
        }
        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_preserves_completed_results_blocked_behind_stop() {
        #[derive(Clone, Debug)]
        struct Pause;
        let mut runtime = ActonApp::launch_async().await;
        let config = ActorConfig::new_with_name("busy-worker")
            .unwrap()
            .with_inbox_capacity(1);
        let mut agent = runtime.new_actor_with_config::<BackgroundWorkerState>(config);
        let paused = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let pause_signal = paused.clone();
        let resume_signal = resume.clone();
        agent.mutate_on::<Pause>(move |_, _| {
            pause_signal.notify_one();
            let resume = resume_signal.clone();
            Reply::pending(async move { resume.notified().await })
        });
        let worker = BackgroundWorker::start(agent, &BackgroundWorkerConfig::default())
            .await
            .unwrap();

        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, waiting) = tokio::sync::oneshot::channel();
        let (done, finished) = tokio::sync::oneshot::channel();
        worker
            .try_submit("job", || async move {
                started.send(()).unwrap();
                waiting.await?;
                done.send(()).unwrap();
                Ok(())
            })
            .await
            .unwrap();
        tokio::time::timeout(LIMIT, ready).await.unwrap().unwrap();
        // Ensure TaskStarted has freed the only slot before polling the
        // waiter once. The paused actor cannot admit a blocked send.
        assert_eq!(
            worker.task_status("job").await.unwrap(),
            Some(TaskStatus::Running)
        );

        let mut waiter = Box::pin(worker.wait_for_task("job"));
        assert!(futures::poll!(&mut waiter).is_pending());
        worker.handle().send(Pause).await;
        tokio::time::timeout(LIMIT, paused.notified())
            .await
            .unwrap();
        // Put the stop signal in the only available slot before the work
        // finishes, so the runner cannot deliver the result as a message.
        let mut stop = Box::pin(worker.handle().stop());
        assert!(futures::poll!(&mut stop).is_pending());
        release.send(()).unwrap();
        tokio::time::timeout(LIMIT, finished)
            .await
            .unwrap()
            .unwrap();
        resume.notify_one();

        tokio::time::timeout(LIMIT, stop).await.unwrap().unwrap();
        assert_eq!(waiter.await.unwrap(), Some(TaskStatus::Completed));
        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn duplicate_ids_are_rejected_even_at_capacity_until_cleanup() {
        let (mut runtime, worker) = worker_with(single_slot()).await;
        worker
            .try_submit("same", std::future::pending)
            .await
            .unwrap();

        let duplicate = TaskSubmissionError::DuplicateId("same".to_owned());
        let second = worker.try_submit("same", || async { Ok(()) });
        assert_eq!(
            tokio::time::timeout(LIMIT, second).await.unwrap(),
            Err(duplicate.clone())
        );
        assert_eq!(
            worker.cancel("same").await.unwrap(),
            Some(TaskStatus::Cancelled)
        );
        assert_eq!(
            worker.try_submit("same", || async { Ok(()) }).await,
            Err(duplicate)
        );
        assert_eq!(worker.cleanup_finished_tasks().await.unwrap(), 1);
        worker
            .try_submit("same", || async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(
            worker.wait_for_task("same").await.unwrap(),
            Some(TaskStatus::Completed)
        );
        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_submissions_of_one_id_grant_one_ticket() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig::default()).await;
        let pair = tokio::join!(
            worker.try_submit("one", std::future::pending),
            worker.try_submit("one", std::future::pending)
        );
        let duplicate = Err(TaskSubmissionError::DuplicateId("one".to_owned()));
        assert!(pair == (Ok(()), duplicate.clone()) || pair == (duplicate, Ok(())));
        assert_eq!(worker.task_count().await.unwrap(), 1);
        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn pending_submission_can_be_cancelled_without_a_free_slot() {
        let (mut runtime, worker) = worker_at_capacity().await;
        let (ran, signal) = tokio::sync::oneshot::channel();
        let mut pending = Box::pin(worker.try_submit("second", || async move {
            ran.send(()).unwrap();
            Ok(())
        }));
        assert!(futures::poll!(&mut pending).is_pending());
        assert_eq!(
            worker.task_status("second").await.unwrap(),
            Some(TaskStatus::Pending)
        );
        assert_eq!(
            worker.cancel("second").await.unwrap(),
            Some(TaskStatus::Cancelled)
        );
        assert_eq!(pending.await, Err(TaskSubmissionError::Cancelled));
        assert!(signal.await.is_err());
        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn dropping_a_pending_submission_frees_its_id() {
        let (mut runtime, worker) = worker_at_capacity().await;
        let mut pending = Box::pin(worker.try_submit("second", std::future::pending));
        assert!(futures::poll!(&mut pending).is_pending());
        assert_eq!(
            worker.task_status("second").await.unwrap(),
            Some(TaskStatus::Pending)
        );
        drop(pending);
        assert!(worker.wait_for_task("second").await.unwrap().is_none());
        assert_eq!(worker.task_count().await.unwrap(), 1);
        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_unblocks_pending_submission_without_running_it() {
        let (mut runtime, worker) = worker_at_capacity().await;
        let (ran, signal) = tokio::sync::oneshot::channel();
        let mut pending = Box::pin(worker.try_submit("second", || async move {
            ran.send(()).unwrap();
            Ok(())
        }));
        assert!(futures::poll!(&mut pending).is_pending());
        assert_eq!(
            worker.task_status("second").await.unwrap(),
            Some(TaskStatus::Pending)
        );
        runtime.shutdown_all().await.unwrap();
        assert_eq!(pending.await, Err(TaskSubmissionError::Stopped));
        assert!(signal.await.is_err());
    }

    #[tokio::test]
    async fn panics_on_creation_and_poll_release_the_permit_and_fail_the_task() {
        let (mut runtime, worker) = worker_with(single_slot()).await;
        worker
            .try_submit("creation", || -> std::future::Ready<anyhow::Result<()>> {
                panic!("panic during future construction")
            })
            .await
            .unwrap();
        let second = worker.try_submit("poll", || async { panic!("panic during poll") });
        tokio::time::timeout(LIMIT, second).await.unwrap().unwrap();
        for task in ["creation", "poll"] {
            let status = tokio::time::timeout(LIMIT, worker.wait_for_task(task))
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(status, Some(TaskStatus::Failed(_))));
        }
        assert_eq!(worker.cleanup_finished_tasks().await.unwrap(), 2);
        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn job_can_use_its_tokio_drivers_and_a_send_only_future() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig::default()).await;
        let io = tokio::runtime::Handle::current().id();
        let count = std::cell::Cell::new(2_u32);
        worker
            .try_submit("io", move || async move {
                tokio::time::sleep(Duration::ZERO).await;
                assert_eq!(tokio::runtime::Handle::current().id(), io);
                assert_eq!(count.get(), 2);
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(
            worker.wait_for_task("io").await.unwrap(),
            Some(TaskStatus::Completed)
        );
        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn periodic_tick_drops_only_terminal_records() {
        let (mut runtime, worker) = worker_with(BackgroundWorkerConfig::default()).await;
        let clock = Arc::new(ManualClock::new());
        let handle = worker.handle().with_clock(clock.clone());
        let timer = schedule_cleanup(&handle, 5).unwrap();
        worker
            .try_submit("done", || async { Ok(()) })
            .await
            .unwrap();
        worker
            .try_submit("active", std::future::pending)
            .await
            .unwrap();
        assert_eq!(
            worker.wait_for_task("done").await.unwrap(),
            Some(TaskStatus::Completed)
        );
        assert_eq!(worker.task_count().await.unwrap(), 2);
        clock.advance(Duration::from_secs(5));
        assert_eq!(
            tokio::time::timeout(LIMIT, timer.wait_for_deliveries(1))
                .await
                .unwrap(),
            1
        );
        assert!(!worker.has_task("done").await.unwrap());
        assert!(worker.has_task("active").await.unwrap());
        timer.cancel();
        runtime.shutdown_all().await.unwrap();
    }
}

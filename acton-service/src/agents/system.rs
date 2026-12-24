//! A service owns its Acton executor for exactly as long as its actors.
//! Tokio continues to drive sockets and other third-party async libraries.

use crate::{
    error::{Error, Result},
    extensions::ActorExtensions,
};
use acton_reactive::{prelude::*, runtime};
use std::{sync::Arc, time::Duration};

/// Bound shutdown even when a user-supplied lifecycle hook does not return.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct ActorSystem {
    executor: Arc<runtime::Runtime>,
    pub(crate) runtime: ActorRuntime,
    pub(crate) producers: Vec<ActorHandle>,
    pub(crate) extensions: Option<(SupervisorHandle, ActorExtensions)>,
    #[cfg(feature = "audit")]
    pub(crate) audit: Option<crate::audit::AuditLogger>,
    // Keep externally shared pool actors available through the final
    // audit write, including when the serving future is cancelled.
    shared_pools: Option<Arc<Self>>,
    stopping: bool,
}

impl ActorSystem {
    pub(crate) async fn launch() -> Result<Self> {
        let io = tokio::runtime::Handle::try_current()
            .map_err(|e| Error::Internal(format!("actor I/O requires a Tokio runtime: {e}")))?;
        let executor = runtime::Builder::new_multi_thread()
            .thread_name("acton-service")
            .worker_threads(2)
            .thread_context(acton_tokio::TokioContext::new(io))
            .build()
            .map_err(|e| Error::Internal(format!("cannot start the actor executor: {e}")))?;
        // launch_async records the current Acton executor. Calling this from
        // the Tokio thread would silently select the process-global executor.
        let runtime = executor
            .spawn(ActonApp::launch_async())
            .await
            .map_err(|e| Error::Internal(format!("cannot start the actor runtime: {e}")))?;
        Ok(Self {
            executor: Arc::new(executor),
            runtime,
            producers: Vec::new(),
            extensions: None,
            #[cfg(feature = "audit")]
            audit: None,
            shared_pools: None,
            stopping: false,
        })
    }

    /// Adopt a standalone state's pool system when the builder owns its
    /// last state clone. Other callers may still need shared pools, so in
    /// that case only the new service actors get a separate lifetime.
    pub(crate) async fn for_service(owner: &mut Option<Arc<Self>>) -> Result<Self> {
        if let Some(pools) = owner.take() {
            match Arc::try_unwrap(pools) {
                Ok(system) => return Ok(system),
                Err(shared) => *owner = Some(shared),
            }
        }
        let mut system = Self::launch().await?;
        system.shared_pools.clone_from(owner);
        Ok(system)
    }

    /// Once scheduled, teardown must survive cancellation of the serving task.
    fn start_shutdown(&mut self) -> runtime::task::JoinHandle<Result<()>> {
        self.stopping = true;
        let executor = self.executor.clone();
        let mut runtime = self.runtime.clone();
        let producers = std::mem::take(&mut self.producers);
        let extensions = self.extensions.take();
        let shared_pools = self.shared_pools.take();
        #[cfg(feature = "audit")]
        let audit = self.audit.take();
        self.executor.spawn(async move {
            // Retain the driver even when the caller drops its join handle.
            let _executor = executor;
            let _shared_pools = shared_pools;
            let flushed = bounded("broker flush", async {
                runtime
                    .broker()
                    .ask(FlushBroadcasts)
                    .await
                    .map(|BroadcastsFlushed| ())
                    .map_err(|e| Error::Internal(format!("broker flush failed: {e}")))
            })
            .await;
            // A cascade closes the supervisor inbox before its children can
            // report termination. Retire their slots while it can still reply.
            let retired = bounded("extension shutdown", async {
                if let Some((supervisor, children)) = extensions {
                    children.retire(&supervisor).await?;
                }
                Ok(())
            })
            .await;
            // Always stop the other producers, even after an earlier failure.
            let stopped = bounded("producer shutdown", async {
                for result in futures::future::join_all(producers.iter().map(|p| p.stop())).await {
                    result.map_err(|e| Error::Internal(format!("actor stop failed: {e}")))?;
                }
                Ok(())
            })
            .await;
            let result = flushed.and(retired).and(stopped);
            #[cfg(feature = "audit")]
            let result = match audit {
                Some(logger) => result.and(logger.shutdown().await),
                None => result,
            };
            let stopped = bounded("actor runtime shutdown", async {
                runtime
                    .shutdown_all()
                    .await
                    .map_err(|e| Error::Internal(format!("actor shutdown failed: {e}")))
            })
            .await;
            result.and(stopped)
        })
    }

    pub(crate) async fn shutdown_all(&mut self) -> Result<()> {
        if self.stopping {
            return Ok(());
        }
        self.start_shutdown()
            .await
            .map_err(|e| Error::Internal(format!("actor teardown task failed: {e}")))?
    }
}

async fn bounded(
    operation: &'static str,
    work: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    runtime::time::timeout(STOP_TIMEOUT, work)
        .await
        .map_err(|_| Error::Internal(format!("{operation} timed out")))?
}

impl Drop for ActorSystem {
    fn drop(&mut self) {
        if self.stopping {
            return;
        }
        // Failed builds/binds and abandoned services also own live actors.
        // A single-thread Tokio driver or an Acton worker cannot block on its
        // own progress. In those cases the shutdown task keeps the driver alive.
        let task = self.start_shutdown();
        if runtime::Handle::try_current().is_some()
            || tokio::runtime::Handle::try_current()
                .is_ok_and(|io| io.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread)
        {
            return;
        }
        tokio::task::block_in_place(|| match self.executor.block_on(task) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(%error, "actor shutdown failed on drop"),
            Err(error) => tracing::error!(%error, "actor teardown task failed on drop"),
        });
    }
}

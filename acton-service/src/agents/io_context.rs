//! Bridge for individual agents launched by callers with their own Acton runtime.
//!
//! ServiceBuilder installs Tokio's drivers on the Acton executor. A standalone
//! agent may instead start from a Tokio task on Acton's shared executor. Enter
//! the captured driver only for the duration of each poll in that case.

use std::future::Future;
use tokio::runtime::Handle;

#[derive(Clone, Debug, Default)]
pub(crate) struct IoContext(Option<Handle>);

impl IoContext {
    pub(crate) fn capture() -> Self {
        Self(Handle::try_current().ok())
    }

    pub(crate) async fn run<F: Future>(&self, work: F) -> F::Output {
        match &self.0 {
            Some(handle) => tokio_util::context::TokioContext::new(work, handle.clone()).await,
            None => work.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn standalone_actor_work_can_use_the_callers_drivers() {
        let id = Handle::current().id();
        let io = IoContext::capture();
        let task = acton_reactive::runtime::spawn(async move {
            io.run(async {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                Handle::current().id()
            })
            .await
        });
        assert_eq!(task.await.unwrap(), id);
    }
}

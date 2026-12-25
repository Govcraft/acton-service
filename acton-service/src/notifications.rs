//! Optional application callbacks are independent consumers. Each has a
//! single bounded queue shared across clones, isolating slow handlers while
//! keeping delivery in admission order. Audit admission is synchronous.

use crate::agents::IoContext;
use acton_reactive::runtime::{self, mpsc, task::JoinHandle};
use futures::FutureExt;
use std::{future::Future, panic::AssertUnwindSafe, sync::Arc, time::Duration};

const CAPACITY: usize = 64;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub(crate) struct Notification<E>(Arc<Delivery<E>>);

enum Delivery<E> {
    Queued(Queue<E>),
    #[cfg(all(
        feature = "audit",
        any(feature = "accounts", feature = "login-lockout")
    ))]
    Immediate(Box<dyn Fn(E) + Send + Sync>),
}

struct Queue<E> {
    events: mpsc::Sender<(IoContext, E)>,
    task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl<E> Drop for Queue<E> {
    fn drop(&mut self) {
        if let Some(task) = self.task.get_mut() {
            task.abort();
        }
    }
}

impl<E: Send + 'static> Notification<E> {
    pub(crate) fn queued<F, Fut>(deliver: F) -> Self
    where
        F: Fn(E) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (events, mut receiver) = mpsc::channel::<(IoContext, E)>(CAPACITY);
        let task = runtime::spawn(async move {
            while let Some((io, event)) = receiver.recv().await {
                let work = io.run(async { deliver(event).await });
                if AssertUnwindSafe(work).catch_unwind().await.is_err() {
                    tracing::error!("notification handler panicked");
                }
            }
        });
        Self(Arc::new(Delivery::Queued(Queue {
            events,
            task: tokio::sync::Mutex::new(Some(task)),
        })))
    }

    #[cfg(all(
        feature = "audit",
        any(feature = "accounts", feature = "login-lockout")
    ))]
    pub(crate) fn immediate(deliver: impl Fn(E) + Send + Sync + 'static) -> Self {
        Self(Arc::new(Delivery::Immediate(Box::new(deliver))))
    }

    pub(crate) fn dispatch(&self, event: E) -> bool {
        match self.0.as_ref() {
            Delivery::Queued(queue) => {
                if queue
                    .events
                    .try_send((IoContext::capture(), event))
                    .is_err()
                {
                    tracing::warn!(
                        event_type = std::any::type_name::<E>(),
                        "notification queue full or closed, skipping newest event"
                    );
                    return false;
                }
            }
            #[cfg(all(
                feature = "audit",
                any(feature = "accounts", feature = "login-lockout")
            ))]
            Delivery::Immediate(deliver) => deliver(event),
        }
        true
    }

    /// Close admission on all clones, then drain in parallel across handlers.
    pub(crate) async fn shutdown_all(hooks: &[Self]) {
        futures::future::join_all(hooks.iter().map(|hook| async move {
            match hook.0.as_ref() {
                Delivery::Queued(queue) => {
                    queue.events.close();
                    let mut slot = queue.task.lock().await;
                    if let Some(task) = slot.as_mut() {
                        match runtime::time::timeout(DRAIN_TIMEOUT, &mut *task).await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => tracing::error!(%error, "notification task failed"),
                            Err(_) => {
                                tracing::warn!("notification drain timed out, cancelling handler");
                                task.abort();
                                let _ = task.await;
                            }
                        }
                        *slot = None;
                    }
                }
                #[cfg(all(
                    feature = "audit",
                    any(feature = "accounts", feature = "login-lockout")
                ))]
                Delivery::Immediate(_) => {}
            }
        }))
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn pending_callbacks_are_bounded_ordered_and_drained() {
        let values = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let hook = Notification::queued({
            let entered = entered.clone();
            let release = release.clone();
            let values = values.clone();
            move |value: usize| {
                let (entered, release, values) = (entered.clone(), release.clone(), values.clone());
                async move {
                    if value == 0 {
                        entered.notify_one();
                        release.notified().await;
                    }
                    values.lock().unwrap().push(value);
                }
            }
        });
        let other = hook.clone();
        assert!(hook.dispatch(0));
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        for i in 1..=CAPACITY {
            assert!(other.dispatch(i));
        }
        assert!(!hook.dispatch(CAPACITY + 1));
        release.notify_one();
        Notification::shutdown_all(&[hook]).await;
        assert_eq!(*values.lock().unwrap(), (0..=CAPACITY).collect::<Vec<_>>());
        assert!(!other.dispatch(0));
    }
}

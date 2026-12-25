---
title: Background Worker
nextjs:
  metadata:
    title: Background Worker
    description: Submit work with an explicit admission result, monitor progress and handle cancellation.
---

Use the service's `BackgroundWorker` to run named jobs, limit concurrency, cancel pending or running tasks, and wait for a terminal result. The worker holds its registry in memory. Jobs that must survive a process restart need durable storage.

## Quick Start

Enable the worker in `config.toml`.

```toml
[background_worker]
enabled = true
max_concurrent_tasks = 4
task_shutdown_timeout_secs = 5
cleanup_interval_secs = 300
```

Use `try_submit` when the handler needs to report whether the worker accepted a task. This example treats an existing ID as a conflict.

```rust
use acton_service::prelude::*;

async fn start_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> StatusCode {
    let Some(worker) = state.background_worker() else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };

    match worker.try_submit(id, || async {
        // Replace this operation with the job's asynchronous work.
        tokio::task::yield_now().await;
        Ok(())
    }).await {
        Ok(()) => StatusCode::ACCEPTED,
        Err(TaskSubmissionError::DuplicateId(_)) => StatusCode::CONFLICT,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}
```

`try_submit` waits for a concurrency slot when a limit applies. Success means the worker accepted the job. Use `wait_for_task` to learn its outcome. The compatibility method `submit` logs rejections and returns `()`.

Run the example with `cargo run -p acton-service --example background-worker`.

## Startup Tasks

`service.state()` is available after construction. Submit work before serving when the job may run alongside new requests. If a warm-up is essential for serving, wait for the specific job and check its result first.

```rust
let service = ServiceBuilder::new().with_config(config).try_build()?;
if let Some(worker) = service.state().background_worker() {
    worker.try_submit("warm-cache", || async {
        warm_cache().await?;
        Ok(())
    }).await?;
    let result = worker.wait_for_task("warm-cache").await?;
    anyhow::ensure!(result == Some(TaskStatus::Completed), "Cache warm-up failed");
}
service.serve().await?;
```

## Configuration

| Field | Default | Effect |
| --- | --- | --- |
| `enabled` | `false` | Start the worker during service construction |
| `max_concurrent_tasks` | `0` | Limit running tasks. Zero means no limit |
| `task_shutdown_timeout_secs` | `5` | Bound the wait for outstanding runners during shutdown |
| `cleanup_interval_secs` | `0` | Schedule periodic removal of terminal records. Zero disables it |

The running-task limit does not bound the number of callers waiting for admission. Apply your own request limits where needed.

## Task Lifecycle

| State | What it means |
| --- | --- |
| `Pending` | The actor reserved the ID. The caller may be waiting for a slot |
| `Running` | The worker has started the job |
| `Completed` | The job returned `Ok(())` |
| `Failed(String)` | The job returned an error or panicked |
| `Cancelled` | Cancellation won before the job finished |

An ID remains reserved until its terminal record is removed. This prevents a late completion from overwriting a newer job. Choose a separate ID per job if callers need to retain results.

## Monitoring Tasks

The actor responds to typed queries. All queries can return an Acton `AskError` if the worker is unavailable or the deadline expires.

```rust
let status = worker.task_status("sync").await?;
let total = worker.task_count().await?;
let running = worker.running_task_count().await?;
let snapshot = worker.all_task_statuses().await?;
```

`task_status` and `wait_for_task` return `None` for an unknown or cleaned-up ID. A timeout leaves the outcome unknown. Query the same ID before deciding whether to try the work again.

## Cancelling Tasks

`worker.cancel("sync").await?` asks the actor to cancel the job and report its final state. It can return a completed or failed result if the job finished first. Pending jobs waiting for a slot can also be cancelled.

The runner drops the work future when cancellation wins. Yield in long loops and keep blocking work off executor threads. A cancelled future cannot undo external writes that already committed.

## Cleanup

`worker.cleanup_finished_tasks().await?` returns the number of terminal records removed. A positive `cleanup_interval_secs` schedules the same operation through Acton's recurring messages. Cleanup preserves pending and running jobs.

## Graceful Shutdown

The service closes admission, wakes callers waiting for capacity, cancels unfinished work and waits for the runners together. Completion no longer requires a free slot in the worker's own mailbox during shutdown. A cloned worker rejects new submissions after stop.

See [Reactive Architecture](/docs/reactive-architecture) for the service shutdown sequence and [Actor Extensions](/docs/actor-extensions) for handling application messages.

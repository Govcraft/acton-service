//! Background Worker Example
//!
//! Demonstrates how to use the `BackgroundWorker` agent for managed background
//! task execution with tracking, cancellation, and graceful shutdown.
//!
//! This example shows two patterns:
//! 1. Submit startup work between `try_build()` and `serve()`
//!    via `service.state().background_worker()`
//! 2. Accept work from route handlers
//!    via `state.background_worker()`
//!
//! Run with:
//! ```bash
//! cargo run --example background-worker
//! ```

use std::time::Duration;

use acton_service::prelude::*;

async fn hello() -> &'static str {
    "Hello from background-worker example!"
}

/// Return the task ID only after admission.
async fn start_task(
    State(state): State<AppState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let worker = state
        .background_worker()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let task_id = uuid::Uuid::now_v7().to_string();
    worker
        .try_submit(task_id.clone(), || async {
            tracing::info!("Handler-submitted task running");
            tokio::time::sleep(Duration::from_secs(2)).await;
            tracing::info!("Handler-submitted task completed");
            Ok(())
        })
        .await
        .map_err(|error| match error {
            TaskSubmissionError::DuplicateId(_) => StatusCode::CONFLICT,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        })?;

    Ok(Json(
        serde_json::json!({ "status": "accepted", "task_id": task_id }),
    ))
}

/// Handler that checks task status by name
async fn check_status(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let worker = state
        .background_worker()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    // The status lives in the worker actor, so reading it is an `ask`. `None`
    // means the worker has no record of that task at all.
    let status = worker
        .task_status(&task_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    let status_str = match &status {
        None => "unknown",
        Some(TaskStatus::Pending) => "pending",
        Some(TaskStatus::Running) => "running",
        Some(TaskStatus::Completed) => "completed",
        Some(TaskStatus::Failed(_)) => "failed",
        Some(TaskStatus::Cancelled) => "cancelled",
    };

    Ok(Json(
        serde_json::json!({ "task_id": task_id, "status": status_str }),
    ))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Build versioned routes
    let routes = VersionedApiBuilder::new()
        .add_version(ApiVersion::V1, |router| {
            router
                .route("/hello", get(hello))
                .route("/tasks/start", post(start_task))
                .route("/tasks/{task_id}/status", get(check_status))
        })
        .build_routes();

    let mut config = Config::<()> {
        background_worker: Some(BackgroundWorkerConfig {
            enabled: true,
            max_concurrent_tasks: 4,
            cleanup_interval_secs: 300,
            ..Default::default()
        }),
        ..Default::default()
    };
    config.service.bind = [127, 0, 0, 1].into();
    let service = ServiceBuilder::new()
        .with_config(config)
        .with_routes(routes)
        .try_build()?;

    // Submit startup tasks between build() and serve().
    // This is useful for cache warming, data sync, migrations, etc.
    if let Some(worker) = service.state().background_worker() {
        worker
            .try_submit("startup-cache-warm", || async {
                tracing::info!("Warming caches at startup...");
                tokio::time::sleep(Duration::from_secs(1)).await;
                tracing::info!("Cache warming complete");
                Ok(())
            })
            .await?;

        worker
            .try_submit("startup-data-sync", || async {
                tracing::info!("Syncing data at startup...");
                tokio::time::sleep(Duration::from_secs(2)).await;
                tracing::info!("Data sync complete");
                Ok(())
            })
            .await?;

        tracing::info!("Submitted {} startup tasks", worker.task_count().await?);
    }

    // The two startup tasks can continue while the server accepts requests.
    service.serve().await?;

    Ok(())
}

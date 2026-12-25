//! Check the public service lifecycle with live actors and local I/O only.
use acton_service::prelude::*;
use std::time::Duration;
use tokio::{net::TcpListener, time::timeout};

const LIMIT: Duration = Duration::from_secs(3);

fn config() -> Config<()> {
    let defaults = Config::<()>::default();
    Config {
        service: acton_service::config::ServiceConfig {
            port: 0,
            bind: [127, 0, 0, 1].into(),
            ..defaults.service
        },
        #[cfg(feature = "audit")]
        audit: Some(acton_service::audit::AuditConfig {
            enabled: false,
            ..Default::default()
        }),
        ..defaults
    }
}

fn worker_config() -> Config<()> {
    Config {
        background_worker: Some(BackgroundWorkerConfig {
            enabled: true,
            ..Default::default()
        }),
        ..config()
    }
}

#[derive(Debug, Default)]
struct Listener(usize);

#[derive(Debug, Clone)]
struct Event;

#[derive(Debug, Clone)]
struct Count;
impl ActorRequest for Count {
    type Response = usize;
}

impl ActorExtension for Listener {
    fn configure(actor: &mut ManagedActor<Idle, Self>) {
        actor.after_start(|actor| {
            let handle = actor.handle().clone();
            Reply::pending(async move {
                // Tokio I/O must remain available on the Acton executor.
                let _listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                handle.subscribe::<Event>().await;
            })
        });
        actor.mutate_on_sync::<Event>(|actor, _| actor.model.0 += 1);
        actor.act_on::<Count>(|actor, ctx| {
            let count = actor.model.0;
            let reply = ctx.reply_envelope();
            Reply::pending(async move { reply.send(count).await })
        });
    }
}

#[test]
fn requested_extensions_need_a_host_runtime() {
    let result = ServiceBuilder::new()
        .with_config(config())
        .with_actor::<Listener>()
        .try_build();
    assert!(matches!(result, Err(error) if error.to_string().contains("actor extensions")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_registrations_are_rejected_before_startup() {
    #[derive(Debug, Default)]
    struct Duplicate;
    impl ActorExtension for Duplicate {
        fn configure(_: &mut ManagedActor<Idle, Self>) {
            panic!("duplicate registrations must be rejected before configure");
        }
    }
    let result = ServiceBuilder::new()
        .with_config(config())
        .with_actor::<Duplicate>()
        .with_actor::<Duplicate>()
        .try_build();
    assert!(matches!(result, Err(error) if error.to_string().contains("duplicate actor")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supplied_state_retains_wiring_and_observes_the_first_broadcast() {
    let service = ServiceBuilder::new()
        .with_state(AppState::new(worker_config()))
        .with_actor::<Listener>()
        .with_shutdown(async {})
        .try_build()
        .unwrap();
    let state = service.state();
    let child = state.actor::<Listener>().unwrap();
    let broker = state.broker().unwrap();
    broker.broadcast(Event).await;
    broker.ask(FlushBroadcasts).await.unwrap();
    assert_eq!(child.ask(Count).await.unwrap(), 1);
    let worker = state.background_worker().unwrap().clone();
    let host = tokio::runtime::Handle::current().id();
    worker
        .try_submit("loopback", move || async move {
            assert_eq!(tokio::runtime::Handle::current().id(), host);
            let _socket = TcpListener::bind("127.0.0.1:0").await?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        worker.wait_for_task("loopback").await.unwrap(),
        Some(TaskStatus::Completed)
    );
    service.serve().await.unwrap();
    assert_stopped(&worker).await;
    assert!(timeout(LIMIT, child.ask(Count)).await.unwrap().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_retires_the_current_extension_after_a_restart() {
    let service = ServiceBuilder::new()
        .with_config(config())
        .with_actor::<Listener>()
        .with_shutdown(async {})
        .try_build()
        .unwrap();
    let state = service.state().clone();
    let mut child = state.supervised_actor::<Listener>().unwrap().clone();
    child.current().unwrap().stop().await.unwrap();
    let restarted = timeout(
        LIMIT,
        child.wait_generation(RestartGeneration::FIRST.next()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(restarted.ask(Count).await.unwrap(), 0);

    service.serve().await.unwrap();
    assert_eq!(child.status().state(), SupervisionState::Retired);
    assert!(state.actor::<Listener>().is_none());
    assert!(timeout(LIMIT, restarted.ask(Count)).await.unwrap().is_err());
}

async fn assert_stopped(worker: &BackgroundWorker) {
    assert!(timeout(LIMIT, worker.task_count())
        .await
        .expect("the worker did not close its inbox")
        .is_err());
    assert!(matches!(
        worker.try_submit("late", || async { Ok(()) }).await,
        Err(TaskSubmissionError::Stopped)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_bind_stops_the_worker() {
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = worker_config();
    config.service.port = occupied.local_addr().unwrap().port();
    let service = ServiceBuilder::new()
        .with_config(config)
        .try_build()
        .unwrap();
    let worker = service.state().background_worker().unwrap().clone();
    assert!(service.bind().await.is_err());
    assert_stopped(&worker).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_bound_service_stops_the_worker() {
    let bound = ServiceBuilder::new()
        .with_config(worker_config())
        .try_build()
        .unwrap()
        .bind()
        .await
        .unwrap();
    let worker = bound.state().background_worker().unwrap().clone();
    drop(bound);
    assert_stopped(&worker).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_serve_stops_the_worker() {
    let (started, wait) = tokio::sync::oneshot::channel();
    let bound = ServiceBuilder::new()
        .with_config(worker_config())
        .with_shutdown(async move {
            let _ = started.send(());
            std::future::pending().await
        })
        .try_build()
        .unwrap()
        .bind()
        .await
        .unwrap();
    let worker = bound.state().background_worker().unwrap().clone();
    let mut serving = Box::pin(bound.serve());
    tokio::select! {
        started = timeout(LIMIT, wait) => started.unwrap().unwrap(),
        result = &mut serving => panic!("server exited unexpectedly: {result:?}"),
    }
    drop(serving);
    assert_stopped(&worker).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_configuration_error_stops_already_started_extensions() {
    use acton_service::config::{RevocationBackend, RevocationConfig};
    use std::sync::atomic::{AtomicBool, Ordering};
    static STARTED: AtomicBool = AtomicBool::new(false);
    static STOPPED: AtomicBool = AtomicBool::new(false);
    #[derive(Debug, Default)]
    struct Witness;
    impl ActorExtension for Witness {
        fn configure(actor: &mut ManagedActor<Idle, Self>) {
            actor.after_start(|_| {
                STARTED.store(true, Ordering::Release);
                Reply::ready()
            });
            actor.after_stop(|_| {
                STOPPED.store(true, Ordering::Release);
                Reply::ready()
            });
        }
    }
    let config = Config {
        revocation: Some(RevocationConfig {
            backend: RevocationBackend::Turso,
            namespace: "lifecycle".into(),
        }),
        ..config()
    };
    let result = ServiceBuilder::new()
        .with_config(config)
        .with_actor::<Witness>()
        .try_build();
    assert!(result.is_err());
    assert!(STARTED.load(Ordering::Acquire));
    assert!(STOPPED.load(Ordering::Acquire));
}

#[cfg(feature = "websocket")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn room_management_obeys_both_enable_flags() {
    for (enabled, rooms) in [(true, true), (true, false), (false, true)] {
        let config = Config {
            websocket: Some(WebSocketConfig {
                enabled,
                rooms: RoomConfig {
                    enabled: rooms,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..config()
        };
        let service = ServiceBuilder::new()
            .with_config(config)
            .try_build()
            .unwrap();
        let handle = service.state().room_manager().cloned();
        assert_eq!(handle.is_some(), enabled && rooms);
        if let Some(handle) = handle {
            assert!(!handle.ask(GetRoomInfo::new("empty")).await.unwrap().exists);
            drop(service);
            assert!(timeout(LIMIT, handle.ask(GetRoomInfo::new("empty")))
                .await
                .unwrap()
                .is_err());
        }
    }
}

#[cfg(feature = "auth")]
fn rotation_config() -> Config<()> {
    use acton_service::auth::{AuthConfig, KeyRotationConfig};
    Config {
        auth: Some(AuthConfig {
            key_rotation: Some(KeyRotationConfig {
                enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..config()
    }
}

#[cfg(feature = "auth")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotation_fails_startup_without_storage() {
    let result = ServiceBuilder::new()
        .with_config(rotation_config())
        .try_build();
    assert!(matches!(result, Err(error) if error.to_string().contains("key rotation")));
}

#[cfg(all(feature = "turso", feature = "auth"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotation_waits_for_the_database_and_bootstraps_before_serving() {
    for lazy in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            turso: Some(
                serde_json::from_value(serde_json::json!({
                    "mode": "local",
                    "path": dir.path().join("rotation.db"),
                    "lazy_init": lazy,
                    "optional": false,
                    "max_retries": 0
                }))
                .unwrap(),
            ),
            ..rotation_config()
        };
        let service = ServiceBuilder::new()
            .with_config(config)
            .with_shutdown(async {})
            .try_build()
            .unwrap();
        let state = service.state().clone();
        let connection = state.turso().await.unwrap().connect().unwrap();
        let mut rows = connection.query("SELECT 1", ()).await.unwrap();
        assert!(rows.next().await.unwrap().is_some());
        assert!(state
            .key_manager()
            .unwrap()
            .cached_signing_key()
            .unwrap()
            .is_some());
        service.serve().await.unwrap();
        assert!(state.turso().await.is_none());
    }
}

#[cfg(all(feature = "audit", feature = "database"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_gets_the_terminal_outcome_of_a_lazy_database_dial() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = Config {
        database: Some(
            serde_json::from_value(serde_json::json!({
                "url": format!("postgres://guest@{}/audit?sslmode=disable", listener.local_addr().unwrap()),
                "connection_timeout_secs": 1,
                "max_retries": 0,
                "lazy_init": true
            }))
            .unwrap(),
        ),
        audit: Some(AuditConfig {
            enabled: true,
            audit_config_events: false,
            ..Default::default()
        }),
        ..config()
    };
    let service = ServiceBuilder::new()
        .with_config(cfg)
        .with_shutdown(async {})
        .try_build()
        .unwrap();
    let (pending, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
    drop(listener);
    drop(pending);
    let error = timeout(LIMIT, service.serve())
        .await
        .expect("a failed dial should resolve parked audit startup immediately")
        .unwrap_err();
    assert!(
        error.to_string().contains("Audit pool database failed"),
        "{error}"
    );
}

#[cfg(all(feature = "audit", feature = "turso"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lazy_pool_publication_precedes_the_first_audit_write() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        turso: Some(
            serde_json::from_value(serde_json::json!({
                "mode": "local",
                "path": dir.path().join("audit.db"),
                "max_retries": 0,
                "lazy_init": true
            }))
            .unwrap(),
        ),
        audit: Some(AuditConfig {
            enabled: true,
            audit_config_events: false,
            ..Default::default()
        }),
        ..config()
    };
    let event = AuditEvent::new(
        AuditEventKind::HttpRequest,
        AuditSeverity::Informational,
        cfg.service.name.clone(),
    );
    let service = ServiceBuilder::new()
        .with_config(cfg)
        .with_shutdown(async {})
        .try_build()
        .unwrap();
    let logger = service.state().audit_logger().unwrap();
    logger.try_log(event.clone()).unwrap();
    timeout(LIMIT, logger.flush()).await.unwrap().unwrap();
    let storage = service.state().audit_storage().unwrap();
    assert_eq!(storage.latest().await.unwrap().unwrap().id, event.id);
    service.serve().await.unwrap();
}

#[cfg(feature = "cache")]
fn redis_config(listener: &TcpListener, lazy: bool, optional: bool) -> Config<()> {
    Config {
        redis: Some(acton_service::config::RedisConfig {
            url: format!("redis://{}", listener.local_addr().unwrap()),
            max_connections: 1,
            connection_timeout_secs: if lazy { 30 } else { 1 },
            max_retries: 0,
            retry_delay_secs: 1,
            optional,
            lazy_init: lazy,
        }),
        ..config()
    }
}

#[cfg(feature = "cache")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn required_eager_redis_failure_aborts_startup() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = redis_config(&listener, false, false);
    let build =
        tokio::task::spawn_blocking(move || ServiceBuilder::new().with_config(config).try_build());
    let (_pending, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
    let result = timeout(LIMIT, build)
        .await
        .expect("Redis connection timeout must apply")
        .unwrap();
    assert!(matches!(result, Err(error) if error.to_string().contains("required cache pool")));
}

#[cfg(feature = "cache")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lazy_redis_appearance_in_health_and_cancellable_shutdown() {
    for optional in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = ServiceBuilder::new()
            .with_config(redis_config(&listener, true, optional))
            .with_shutdown(async {})
            .try_build()
            .unwrap();
        let (_pending, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
        let state = service.state().clone();
        let summary = state.pool_health().await;
        assert!(summary.redis.is_none());
        assert_eq!(summary.healthy, optional);
        assert_eq!(
            summary.initialization["cache"],
            if optional {
                HealthStatus::Degraded
            } else {
                HealthStatus::Connecting
            }
        );
        let status = if optional {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        assert_eq!(
            acton_service::health::pool_metrics(State(state.clone()))
                .await
                .into_response()
                .status(),
            status
        );
        assert_eq!(
            acton_service::health::readiness(State(state))
                .await
                .unwrap()
                .into_response()
                .status(),
            status
        );
        timeout(LIMIT, service.serve())
            .await
            .expect("shutdown waited for the Redis peer")
            .unwrap();
    }
}

#[cfg(feature = "turso")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supplied_pool_is_reused_and_closed_only_by_its_last_owner() {
    for shared in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            turso: Some(
                serde_json::from_value(serde_json::json!({
                    "mode": "local", "path": dir.path().join("existing.db"),
                    "lazy_init": false, "max_retries": 0
                }))
                .unwrap(),
            ),
            ..worker_config()
        };
        let state = AppState::builder()
            .config(config)
            .without_tracing()
            .build()
            .await
            .unwrap();
        let client = state.turso().await.unwrap();
        let reader = state.turso_lock().clone();
        let external = shared.then(|| state.clone());
        let service = ServiceBuilder::new()
            .with_state(state)
            .with_shutdown(async {})
            .try_build()
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &client,
            &service.state().turso().await.unwrap()
        ));
        let worker = service.state().background_worker().unwrap().clone();
        service.serve().await.unwrap();
        assert_stopped(&worker).await;
        assert_eq!(reader.read().await.is_some(), shared);
        drop(external);
        assert!(reader.read().await.is_none());
    }
}

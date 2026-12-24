use super::*;
use crate::audit::{AuditEventId, AuditEventKind, AuditSeverity, SyslogConfig};
use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
    started: AtomicBool,
}

impl Gate {
    async fn block_once(&self) {
        if !self.started.swap(true, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
    }

    async fn wait(&self) {
        timeout(LIMIT, self.entered.notified())
            .await
            .expect("storage reached the gate");
    }
}

#[derive(Default)]
struct TestStorage {
    events: Mutex<Vec<AuditEvent>>,
    load: Option<Gate>,
    append: Option<Gate>,
    cleanup: Option<Gate>,
    missing_head: bool,
    fail_next_append: AtomicBool,
    lose_acknowledgement: AtomicBool,
    late_arrival: AtomicBool,
    fail_next_purge: AtomicBool,
}

impl TestStorage {
    fn sequences(&self) -> Vec<u64> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|event| event.sequence)
            .collect()
    }
}

#[async_trait]
impl AuditStorage for TestStorage {
    async fn append(&self, event: &AuditEvent) -> Result<(), Error> {
        if let Some(gate) = &self.append {
            gate.block_once().await;
        }
        if self.fail_next_append.swap(false, Ordering::SeqCst) {
            return Err(Error::Internal("simulated storage write failure".into()));
        }
        self.events.lock().unwrap().push(event.clone());
        if self.lose_acknowledgement.swap(false, Ordering::SeqCst) {
            return Err(Error::Internal("simulated lost acknowledgement".into()));
        }
        Ok(())
    }

    async fn latest(&self) -> Result<Option<AuditEvent>, Error> {
        if let Some(gate) = &self.load {
            gate.block_once().await;
        }
        if self.missing_head {
            return Err(Error::Internal("simulated storage read failure".into()));
        }
        Ok(self.events.lock().unwrap().last().cloned())
    }

    async fn query_range(
        &self,
        _from: chrono::DateTime<chrono::Utc>,
        _to: chrono::DateTime<chrono::Utc>,
        _limit: usize,
    ) -> Result<Vec<AuditEvent>, Error> {
        Ok(Vec::new())
    }

    async fn verify_chain(&self, _from_sequence: u64) -> Result<Option<u64>, Error> {
        Ok(None)
    }

    async fn query_before(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        limit: usize,
    ) -> Result<Vec<AuditEvent>, Error> {
        if let Some(gate) = &self.cleanup {
            gate.block_once().await;
        }
        Ok(self
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.timestamp < cutoff)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn purge_batch(&self, ids: &[AuditEventId]) -> Result<u64, Error> {
        if self.fail_next_purge.swap(false, Ordering::SeqCst) {
            return Err(Error::Internal("simulated purge failure".into()));
        }
        let mut events = self.events.lock().unwrap();
        if self.late_arrival.swap(false, Ordering::SeqCst) {
            events.push(expired(2));
        }
        let before = events.len();
        events.retain(|e| !ids.contains(&e.id));
        Ok((before - events.len()) as u64)
    }
}

fn test_config() -> AuditConfig {
    AuditConfig {
        syslog: SyslogConfig {
            transport: "none".into(),
            ..SyslogConfig::default()
        },
        ..AuditConfig::default()
    }
}

fn event(name: &str) -> AuditEvent {
    AuditEvent::new(
        AuditEventKind::Custom(name.to_owned()),
        AuditSeverity::Informational,
        "test-svc".into(),
    )
}

fn expired(n: u64) -> AuditEvent {
    let mut event = event("expired");
    event.timestamp = chrono::Utc::now() - chrono::Duration::days(31);
    event.sequence = n;
    event
}

async fn spawn(storage: Arc<TestStorage>) -> (ActorRuntime, AuditLogger) {
    let mut runtime = ActonApp::launch_async().await;
    let logger = AuditAgent::spawn_logger(
        &mut runtime,
        test_config(),
        Some(storage),
        "test-svc".into(),
    )
    .await
    .unwrap();
    (runtime, logger)
}

#[tokio::test]
async fn startup_preserves_order_and_resumes_the_persisted_sequence() {
    let prior = AuditChain::new("test-svc".into()).seal(event("prior"));
    let storage = Arc::new(TestStorage {
        load: Some(Gate::default()),
        events: Mutex::new(vec![prior.clone()]),
        ..Default::default()
    });
    let (mut runtime, logger) = spawn(storage.clone()).await;
    let gate = storage.load.as_ref().unwrap();
    gate.wait().await;
    for name in ["first", "second", "third"] {
        logger.try_log(event(name)).unwrap();
    }
    gate.release.notify_one();
    timeout(LIMIT, logger.flush()).await.unwrap().unwrap();
    logger.try_log(event("late")).unwrap();
    logger.shutdown().await.unwrap();
    let events = storage.events.lock().unwrap().clone();
    assert_eq!(events[1].previous_hash, prior.hash);
    assert_eq!(storage.sequences(), vec![1, 2, 3, 4, 5]);
    for (actual, expected) in events
        .iter()
        .zip(["prior", "first", "second", "third", "late"])
    {
        assert_eq!(actual.kind, AuditEventKind::Custom(expected.into()));
    }
    assert!(logger.try_log(event("after shutdown")).is_err());
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn runtime_shutdown_drains_an_event_queued_during_initialization() {
    let storage = Arc::new(TestStorage {
        load: Some(Gate::default()),
        ..Default::default()
    });
    let (mut runtime, logger) = spawn(storage.clone()).await;
    let gate = storage.load.as_ref().unwrap();
    gate.wait().await;
    logger.try_log(event("early")).unwrap();
    let mut shutdown = Box::pin(runtime.shutdown_all());
    assert!(timeout(Duration::from_millis(100), shutdown.as_mut())
        .await
        .is_err());
    gate.release.notify_one();
    timeout(LIMIT, shutdown).await.unwrap().unwrap();
    assert_eq!(storage.sequences(), vec![1]);
}

#[tokio::test]
async fn shutdown_waits_for_a_blocked_append_and_every_earlier_submission() {
    let storage = Arc::new(TestStorage {
        append: Some(Gate::default()),
        ..Default::default()
    });
    let (mut runtime, logger) = spawn(storage.clone()).await;
    let gate = storage.append.as_ref().unwrap();
    logger.try_log(event("blocked")).unwrap();
    gate.wait().await;
    logger.try_log(event("queued")).unwrap();
    let mut shutdown = Box::pin(logger.shutdown());
    assert!(timeout(Duration::from_millis(100), shutdown.as_mut())
        .await
        .is_err());
    assert!(logger.clone().try_log(event("too late")).is_err());
    assert!(storage.sequences().is_empty());
    gate.release.notify_one();
    timeout(LIMIT, shutdown).await.unwrap().unwrap();
    assert_eq!(storage.sequences(), vec![1, 2]);
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn shutdown_deadline_cancels_stalled_storage_and_releases_the_entire_queue() {
    let storage = Arc::new(TestStorage {
        append: Some(Gate::default()),
        ..Default::default()
    });
    let (mut runtime, logger) = spawn(storage.clone()).await;
    logger.try_log(event("stalled")).unwrap();
    storage.append.as_ref().unwrap().wait().await;
    for _ in 0..MAX_PENDING_EVENTS {
        logger.try_log(event("pending")).unwrap();
    }
    let stopped = logger.shutdown_with_timeout(Duration::from_millis(75));
    let error = timeout(LIMIT, stopped).await.unwrap().unwrap_err();
    assert!(error.to_string().contains("Failed to flush"));
    assert!(storage.sequences().is_empty());
    runtime.shutdown_all().await.unwrap();
    assert_eq!(Arc::strong_count(&storage), 1);
}

#[tokio::test]
async fn runtime_shutdown_drains_blocked_and_buffered_appends() {
    let storage = Arc::new(TestStorage {
        append: Some(Gate::default()),
        ..Default::default()
    });
    let (mut runtime, logger) = spawn(storage.clone()).await;
    let gate = storage.append.as_ref().unwrap();
    logger.try_log(event("blocked")).unwrap();
    gate.wait().await;
    logger.try_log(event("buffered")).unwrap();
    let mut shutdown = Box::pin(runtime.shutdown_all());
    assert!(timeout(Duration::from_millis(100), shutdown.as_mut())
        .await
        .is_err());
    gate.release.notify_one();
    timeout(LIMIT, shutdown).await.unwrap().unwrap();
    assert_eq!(storage.sequences(), vec![1, 2]);
}

#[tokio::test]
async fn saturation_is_reported_and_the_admitted_prefix_is_preserved() {
    let storage = Arc::new(TestStorage {
        load: Some(Gate::default()),
        ..Default::default()
    });
    let (mut runtime, logger) = spawn(storage.clone()).await;
    let gate = storage.load.as_ref().unwrap();
    gate.wait().await;
    for _ in 0..MAX_PENDING_EVENTS {
        logger.try_log(event("accepted")).unwrap();
    }
    let error = logger.try_log(event("overflow")).unwrap_err();
    assert!(error.to_string().contains("full"));
    logger
        .log(event("report rejected convenience submission"))
        .await;
    gate.release.notify_one();
    let error = timeout(LIMIT, logger.flush()).await.unwrap().unwrap_err();
    assert!(error.to_string().contains("rejected 1"));
    assert_eq!(
        storage.sequences(),
        (1..=MAX_PENDING_EVENTS as u64).collect::<Vec<_>>()
    );
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn an_unreadable_history_never_restarts_from_genesis() {
    let storage = Arc::new(TestStorage {
        missing_head: true,
        ..Default::default()
    });
    let (mut runtime, logger) = spawn(storage.clone()).await;
    logger.try_log(event("with unknown predecessor")).unwrap();
    let error = logger.shutdown().await.unwrap_err();
    assert!(error.to_string().contains("storage read failure"));
    assert!(storage.sequences().is_empty());
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn missing_persisted_hash_is_an_error_even_when_the_database_is_reachable() {
    let storage = Arc::new(TestStorage {
        events: Mutex::new(vec![expired(1)]),
        ..Default::default()
    });
    let (mut runtime, logger) = spawn(storage.clone()).await;
    logger.try_log(event("unknown predecessor")).unwrap();
    let error = logger.shutdown().await.unwrap_err();
    assert!(error.to_string().contains("no chain hash"));
    assert_eq!(storage.sequences(), vec![1]);
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn flush_reports_a_failed_syslog_delivery_without_storage() {
    let mut runtime = ActonApp::launch_async().await;
    let config = AuditConfig {
        syslog: SyslogConfig {
            transport: "tcp".into(),
            address: "127.0.0.1:0".into(),
            ..SyslogConfig::default()
        },
        ..test_config()
    };
    let logger = AuditAgent::spawn_logger(&mut runtime, config, None, "test".into())
        .await
        .unwrap();
    logger.try_log(event("only output unavailable")).unwrap();
    let error = timeout(LIMIT, logger.shutdown())
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("syslog delivery"));
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn an_append_error_requires_resumption_and_remains_visible_at_the_barrier() {
    let storage = Arc::new(TestStorage {
        fail_next_append: AtomicBool::new(true),
        ..Default::default()
    });
    let (mut runtime, logger) = spawn(storage.clone()).await;
    logger.try_log(event("lost")).unwrap();
    logger.try_log(event("stored")).unwrap();
    assert!(logger
        .flush()
        .await
        .unwrap_err()
        .to_string()
        .contains("storage write failure"));
    assert_eq!(storage.sequences(), vec![1]);
    assert_eq!(storage.events.lock().unwrap()[0].previous_hash, None);
    assert!(logger.shutdown().await.is_err());
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn a_lost_acknowledgement_resumes_the_committed_event_without_reusing_its_sequence() {
    let storage = Arc::new(TestStorage {
        lose_acknowledgement: AtomicBool::new(true),
        ..Default::default()
    });
    let (mut runtime, logger) = spawn(storage.clone()).await;
    logger.try_log(event("committed")).unwrap();
    logger.try_log(event("next")).unwrap();
    let error = logger.shutdown().await.unwrap_err();
    assert!(error.to_string().contains("lost acknowledgement"));
    assert_eq!(storage.sequences(), vec![1, 2]);
    let events = storage.events.lock().unwrap().clone();
    assert_eq!(events[1].previous_hash, events[0].hash);
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn zero_cleanup_period_fails_before_the_agent_starts() {
    let mut runtime = ActonApp::launch_async().await;
    let config = AuditConfig {
        retention_days: Some(30),
        cleanup_interval_hours: 0,
        ..test_config()
    };
    assert!(AuditAgent::spawn(&mut runtime, config, None, "test".into())
        .await
        .is_err());
    runtime.shutdown_all().await.unwrap();
}

#[tokio::test]
async fn maintenance_does_not_block_delivery_and_stops_with_the_actor() {
    let mut runtime = ActonApp::launch_async().await;
    let config = AuditConfig {
        retention_days: Some(30),
        ..test_config()
    };
    let storage = Arc::new(TestStorage {
        cleanup: Some(Gate::default()),
        ..Default::default()
    });
    let handle = AuditAgent::spawn(
        &mut runtime,
        config.clone(),
        Some(storage.clone()),
        "test".into(),
    )
    .await
    .unwrap();
    handle.send(CleanupTrigger).await;
    storage.cleanup.as_ref().unwrap().wait().await;
    let logger = AuditLogger::new(handle, "test".into(), config);
    logger.try_log(event("during cleanup")).unwrap();
    timeout(LIMIT, logger.shutdown()).await.unwrap().unwrap();
    assert_eq!(storage.sequences(), vec![1]);
    runtime.shutdown_all().await.unwrap();
    assert_eq!(
        Arc::strong_count(&storage),
        1,
        "cleanup task released its backend"
    );
}

#[tokio::test]
async fn purge_excludes_expired_rows_that_arrive_after_the_archive_query() {
    let dir = tempfile::tempdir().unwrap();
    let storage = TestStorage {
        events: Mutex::new(vec![expired(1)]),
        late_arrival: AtomicBool::new(true),
        ..Default::default()
    };
    let config = AuditConfig {
        archive_path: Some(dir.path().to_string_lossy().into_owned()),
        retention_days: Some(30),
        ..test_config()
    };
    run_cleanup(&config, &storage).await.unwrap();
    assert_eq!(storage.sequences(), vec![2]);
    let archive = std::fs::read_dir(dir.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let copy: AuditEvent = serde_json::from_slice(&std::fs::read(archive.path()).unwrap()).unwrap();
    assert_eq!(copy.sequence, 1);
}

#[tokio::test]
async fn retry_after_failed_purge_requires_a_byte_identical_archive() {
    let dir = tempfile::tempdir().unwrap();
    let storage = TestStorage {
        events: Mutex::new(vec![expired(1), expired(2)]),
        fail_next_purge: AtomicBool::new(true),
        ..Default::default()
    };
    let config = AuditConfig {
        archive_path: Some(dir.path().to_string_lossy().into_owned()),
        retention_days: Some(30),
        ..test_config()
    };
    let error = run_cleanup(&config, &storage).await.unwrap_err();
    assert!(error.to_string().contains("purge failure"));
    let path = std::fs::read_dir(dir.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let contents = std::fs::read(&path).unwrap();
    let mut altered = contents.clone();
    altered[0] = b'!';
    std::fs::write(&path, &altered).unwrap();
    assert!(run_cleanup(&config, &storage).await.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), altered);
    assert_eq!(storage.sequences(), vec![1, 2]);
    std::fs::write(&path, &contents).unwrap();
    run_cleanup(&config, &storage).await.unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert_eq!(std::fs::read(path).unwrap(), contents);
    assert!(storage.sequences().is_empty());
}

#[tokio::test]
async fn archive_failure_preserves_the_entire_batch() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let storage = TestStorage {
        events: Mutex::new(vec![expired(1)]),
        ..Default::default()
    };
    let config = AuditConfig {
        archive_path: Some(file.path().to_string_lossy().into_owned()),
        retention_days: Some(30),
        ..test_config()
    };
    assert!(run_cleanup(&config, &storage).await.is_err());
    assert_eq!(storage.sequences(), vec![1]);
}

#[cfg(feature = "turso")]
#[tokio::test]
async fn turso_archives_and_deletes_exact_batches_across_the_page_boundary() {
    use crate::audit::storage::turso::TursoAuditStorage;
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        libsql::Builder::new_local(dir.path().join("audit.db"))
            .build()
            .await
            .unwrap(),
    );
    let store = TursoAuditStorage::new(db.clone());
    store.initialize().await.unwrap();
    let conn = db.connect().unwrap();
    let total = CLEANUP_BATCH_SIZE + 1;
    let inserted = conn
        .execute(
            r#"WITH RECURSIVE ctr(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ctr WHERE n < ?1)
           INSERT INTO audit_events(id, timestamp, kind, severity, service_name, hash, sequence)
           SELECT printf('00000000-0000-0000-0000-%012d', n), '2021-01-01T00:00:00+00:00',
                  'http.request', 6, 'test-svc', 'sample', n FROM ctr"#,
            libsql::params![total as i64],
        )
        .await
        .unwrap();
    assert_eq!(inserted, total as u64);
    let archives = dir.path().join("archives");
    let config = AuditConfig {
        retention_days: Some(30),
        archive_path: Some(archives.to_string_lossy().into_owned()),
        ..test_config()
    };
    run_cleanup(&config, &store).await.unwrap();
    let mut sequences = Vec::new();
    for file in std::fs::read_dir(&archives).unwrap() {
        let data = std::fs::read_to_string(file.unwrap().path()).unwrap();
        sequences.extend(
            data.lines()
                .map(|line| serde_json::from_str::<AuditEvent>(line).unwrap().sequence),
        );
    }
    sequences.sort_unstable();
    assert_eq!(sequences, (1..=total as u64).collect::<Vec<_>>());
    assert!(store.latest().await.unwrap().is_none());
    let retained = AuditChain::new("new".into()).seal(event("retained"));
    store.append(&retained).await.unwrap();
    assert!(conn.execute("DELETE FROM audit_events", ()).await.is_err());
}

async fn service_with_storage(storage: Arc<TestStorage>) -> crate::service_builder::ActonService {
    let mut config = crate::config::Config::<()> {
        audit: Some(AuditConfig {
            audit_config_events: false,
            ..test_config()
        }),
        ..Default::default()
    };
    config.service.port = 0;
    config.service.bind = [127, 0, 0, 1].into();
    let state = crate::state::AppState::builder()
        .without_tracing()
        .config(config)
        .audit_storage(storage)
        .build()
        .await
        .unwrap();
    crate::service_builder::ServiceBuilder::new()
        .with_state(state)
        .with_shutdown(async {})
        .try_build()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_shutdown_waits_for_supplied_audit_storage_and_closes_admission() {
    let storage = Arc::new(TestStorage {
        append: Some(Gate::default()),
        ..Default::default()
    });
    let service = service_with_storage(storage.clone()).await;
    let logger = service.state().audit_logger().unwrap().clone();
    logger.try_log(event("first")).unwrap();
    let gate = storage.append.as_ref().unwrap();
    gate.wait().await;
    logger.try_log(event("second")).unwrap();
    let mut serving = Box::pin(service.serve());
    assert!(futures::poll!(&mut serving).is_pending());
    gate.release.notify_one();
    timeout(LIMIT, serving).await.unwrap().unwrap();
    assert_eq!(storage.sequences(), vec![1, 2]);
    assert!(logger.try_log(event("after-stop")).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_shutdown_propagates_persistence_errors() {
    let storage = Arc::new(TestStorage {
        fail_next_append: AtomicBool::new(true),
        ..Default::default()
    });
    let service = service_with_storage(storage).await;
    service
        .state()
        .audit_logger()
        .unwrap()
        .try_log(event("failed"))
        .unwrap();
    let error = timeout(LIMIT, service.serve()).await.unwrap().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("simulated storage write failure"),
        "{error}"
    );
}

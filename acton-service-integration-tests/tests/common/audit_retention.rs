//! The first two events qualify for retention, but only one made the archive.

use acton_service::audit::{AuditEvent, AuditStorage};

pub async fn assert_exact_batch(storage: &dyn AuditStorage, events: &[AuditEvent]) {
    let cutoff = events[2].timestamp;
    let selected = storage.query_before(cutoff, 1).await.unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id, events[0].id);
    storage
        .purge_batch(std::slice::from_ref(&selected[0].id))
        .await
        .expect("delete only the archived batch");
    let remaining = storage.query_before(cutoff, 10).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, events[1].id);
}

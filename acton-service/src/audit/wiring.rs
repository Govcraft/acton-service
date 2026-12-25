//! Audit storage backend selection
//!
//! Chooses which [`AuditStorage`] implementation to attach to the audit agent based
//! on the enabled database features and the pool handles the builder created.
//!
//! Pool agents may finish after the builder returns. Bind storage to the shared
//! client slot so a pending connection does not disable persistence (issue #34).

use std::sync::Arc;

use super::storage::AuditStorage;

/// Shared slots for configured or caller-supplied connections.
///
/// A missing slot means the service has no client for that backend.
#[derive(Default)]
pub(crate) struct AuditStorageHandles {
    #[cfg(feature = "database")]
    pub db_pool: Option<crate::agents::SharedDbPool>,
    #[cfg(feature = "mssql")]
    pub mssql_pool: Option<crate::agents::SharedMssqlPool>,
    #[cfg(feature = "turso")]
    pub turso_db: Option<crate::agents::SharedTursoDb>,
    #[cfg(feature = "surrealdb")]
    pub surrealdb_client: Option<crate::agents::SharedSurrealDb>,
    #[cfg(feature = "clickhouse")]
    pub clickhouse_client: Option<crate::agents::SharedClickHouseClient>,
}

/// Pair the selected backend with the name of its own pool actor. ClickHouse
/// is a fallback when there is no primary database.
pub(crate) fn select_audit_storage(
    _handles: &AuditStorageHandles,
) -> Option<(&'static str, Arc<dyn AuditStorage>)> {
    #[cfg(feature = "database")]
    if let Some(shared) = &_handles.db_pool {
        use crate::agents::pool::{DatabasePoolAgent, PoolDriver};
        let store =
            super::storage::lazy::LazyAuditStorage::<super::storage::pg::PgAuditStorage>::new(
                shared.clone(),
            );
        return Some((DatabasePoolAgent::NAME, Arc::new(store)));
    }
    #[cfg(feature = "mssql")]
    if let Some(shared) = &_handles.mssql_pool {
        use crate::agents::pool::{MssqlPoolAgent, PoolDriver};
        let store = super::storage::lazy::LazyAuditStorage::<
            super::storage::mssql::MssqlAuditStorage,
        >::new(shared.clone());
        return Some((MssqlPoolAgent::NAME, Arc::new(store)));
    }
    #[cfg(feature = "turso")]
    if let Some(shared) = &_handles.turso_db {
        use crate::agents::pool::{PoolDriver, TursoDbAgent};
        let store = super::storage::lazy::LazyAuditStorage::<
            super::storage::turso::TursoAuditStorage,
        >::new(shared.clone());
        return Some((TursoDbAgent::NAME, Arc::new(store)));
    }
    #[cfg(feature = "surrealdb")]
    if let Some(shared) = &_handles.surrealdb_client {
        use crate::agents::pool::{PoolDriver, SurrealDbAgent};
        let store = super::storage::lazy::LazyAuditStorage::<
            super::storage::surrealdb_impl::SurrealAuditStorage,
        >::new(shared.clone());
        return Some((SurrealDbAgent::NAME, Arc::new(store)));
    }
    #[cfg(feature = "clickhouse")]
    if let Some(shared) = &_handles.clickhouse_client {
        use crate::agents::pool::{ClickHousePoolAgent, PoolDriver};
        let store = super::storage::lazy::LazyAuditStorage::<
            super::storage::clickhouse_impl::ClickHouseAuditStorage,
        >::new(shared.clone());
        return Some((ClickHousePoolAgent::NAME, Arc::new(store)));
    }
    tracing::warn!(
        "No audit database configured. Events will only go to the configured exporters."
    );
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_pools_yields_no_storage() {
        let handles = AuditStorageHandles::default();
        assert!(
            select_audit_storage(&handles).is_none(),
            "without any pool handle there is nothing to persist to"
        );
    }

    /// Regression test for issue #34: the builder previously hardcoded
    /// `storage = None`, so a service with `audit` + a database feature silently
    /// got tracing-only auditing. Storage must be attached even though the pool
    /// has not connected yet — that is the whole point of resolving lazily.
    #[cfg(feature = "database")]
    #[test]
    fn database_pool_attaches_storage_before_the_pool_connects() {
        let handles = AuditStorageHandles {
            // Exactly what the builder holds at audit-init time: allocated, unconnected.
            db_pool: Some(Arc::new(tokio::sync::RwLock::new(None))),
            #[cfg(feature = "turso")]
            turso_db: None,
            #[cfg(feature = "surrealdb")]
            surrealdb_client: None,
            #[cfg(feature = "clickhouse")]
            clickhouse_client: None,
        };

        assert!(
            select_audit_storage(&handles).is_some(),
            "audit storage must be attached from an unconnected pool handle"
        );
    }

    /// The selected backend must stay unresolved (and therefore retryable) rather
    /// than erroring out permanently while the pool is still connecting.
    #[cfg(feature = "database")]
    #[tokio::test]
    async fn selected_storage_is_retryable_until_the_pool_connects() {
        let shared: crate::agents::SharedDbPool = Arc::new(tokio::sync::RwLock::new(None));
        let handles = AuditStorageHandles {
            db_pool: Some(shared),
            #[cfg(feature = "turso")]
            turso_db: None,
            #[cfg(feature = "surrealdb")]
            surrealdb_client: None,
            #[cfg(feature = "clickhouse")]
            clickhouse_client: None,
        };

        let (name, storage) = select_audit_storage(&handles).expect("storage should be selected");
        assert_eq!(name, "database");
        let err = storage.ensure_ready().await.unwrap_err();
        assert!(
            err.to_string().contains("PostgreSQL"),
            "error should name the backend awaiting connection, got: {err}"
        );
    }
}

//! Startup is one transaction. Partial systems are owned until they stop.

use super::{runtime_supports_block_in_place, AppState};
use crate::{
    agents::{ActorSystem, BackgroundWorker},
    error::{Error, Result},
    extensions::{ActorExtensionSpawner, ActorExtensions, ExtensionsSupervisorState},
};
use acton_reactive::prelude::*;
use serde::{de::DeserializeOwned, Serialize};
use std::collections::HashSet;

pub(super) fn start<T>(
    state: &mut AppState<T>,
    extensions: Vec<Box<dyn ActorExtensionSpawner>>,
) -> Result<Option<ActorSystem>>
where
    T: Serialize + DeserializeOwned + Clone + Default + Send + Sync + 'static,
{
    let config = state.config();
    let mut types = HashSet::new();
    for entry in &extensions {
        let (id, name) = entry.identity();
        if !types.insert(id) {
            return Err(Error::Internal(format!(
                "duplicate actor extension: {name}"
            )));
        }
    }

    let mut requested = Vec::new();
    if state.has_pool_config() {
        requested.push("connection pools");
    }
    #[cfg(feature = "audit")]
    if config.audit.as_ref().is_none_or(|cfg| cfg.enabled) {
        requested.push("audit logging");
    }
    #[cfg(feature = "auth")]
    let rotate = config
        .auth
        .as_ref()
        .and_then(|cfg| cfg.key_rotation.as_ref())
        .is_some_and(|cfg| cfg.enabled);
    #[cfg(not(feature = "auth"))]
    let rotate = false;
    if rotate {
        #[cfg(feature = "auth")]
        validate_rotation_format(config.token.as_ref())?;
        requested.push("key rotation");
    }
    if config
        .background_worker
        .as_ref()
        .is_some_and(|cfg| cfg.enabled)
    {
        requested.push("background worker");
    }
    #[cfg(feature = "websocket")]
    let rooms = config
        .websocket
        .as_ref()
        .filter(|ws| ws.enabled && ws.rooms.enabled)
        .map(|ws| ws.rooms.clone());
    #[cfg(feature = "websocket")]
    if rooms.is_some() {
        requested.push("WebSocket rooms");
    }
    if !extensions.is_empty() {
        requested.push("actor extensions");
    }
    if requested.is_empty() {
        return Ok(None);
    }
    if runtime_supports_block_in_place() != Some(true) {
        return Err(Error::Internal(format!(
            "ServiceBuilder::build() requires a multi-threaded Tokio runtime for {}",
            requested.join(", ")
        )));
    }

    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async {
            let mut system = ActorSystem::for_service(&mut state.pool_owner).await?;
            state.set_broker(system.runtime.broker());
            if !extensions.is_empty() {
                let supervisor = system
                    .runtime
                    .new_supervisor::<ExtensionsSupervisorState>(SupervisionStrategy::OneForOne)
                    .start()
                    .await;
                system.producers.push(supervisor.clone().into());
                let (supervisor, children) = system
                    .extensions
                    .insert((supervisor, ActorExtensions::default()));
                for (index, entry) in extensions.iter().enumerate() {
                    let start = async {
                        let (id, child) = entry.spawn(supervisor, &system.runtime, index).await?;
                        children.register(id, child).await
                    };
                    start.await.map_err(|e| {
                        Error::Internal(format!(
                            "actor extension {} failed: {e}",
                            entry.identity().1
                        ))
                    })?;
                }
                state.set_actor_extensions(children.clone());
            }

            #[cfg(any(
                feature = "database",
                feature = "mssql",
                feature = "turso",
                feature = "surrealdb",
                feature = "cache",
                feature = "events",
                feature = "clickhouse"
            ))]
            state.start_pools(&mut system.runtime, rotate).await?;
            #[cfg(feature = "audit")]
            start_audit(state, &mut system).await?;
            #[cfg(feature = "auth")]
            if rotate {
                start_rotation(state, &mut system).await?;
            }
            if let Some(worker) = state
                .config()
                .background_worker
                .as_ref()
                .filter(|cfg| cfg.enabled)
            {
                let worker = BackgroundWorker::spawn(&mut system.runtime, worker)
                    .await
                    .map_err(|e| {
                        Error::Internal(format!("background worker failed to start: {e}"))
                    })?;
                system.producers.push(worker.handle().clone());
                state.set_background_worker(worker);
            }
            #[cfg(feature = "websocket")]
            if let Some(config) = rooms {
                let handle = crate::websocket::RoomManager::spawn(&mut system.runtime, config)
                    .await
                    .map_err(|e| Error::Internal(format!("room manager failed to start: {e}")))?;
                system.producers.push(handle.clone());
                state.room_manager = Some(handle);
            }
            Ok(Some(system))
        })
    })
}

#[cfg(feature = "audit")]
async fn start_audit<T>(state: &mut AppState<T>, system: &mut ActorSystem) -> Result<()>
where
    T: Serialize + DeserializeOwned + Clone + Default + Send + Sync + 'static,
{
    use crate::audit::{config_audit, wiring, AuditAgent};
    let config = state.config();
    let audit = config.audit.clone().unwrap_or_default();
    if !audit.enabled {
        return Ok(());
    }
    let (storage, pool) = if let Some(storage) = state.audit_storage() {
        (Some(storage.clone()), None)
    } else {
        wiring::select_audit_storage(&wiring::AuditStorageHandles {
            #[cfg(feature = "database")]
            // A caller can inject a connected PostgreSQL pool without putting
            // its credentials in the service configuration. Configured lazy
            // pools still need the shared slot before they have connected.
            db_pool: (config.database.is_some()
                || state.db_lock().try_read().is_ok_and(|pool| pool.is_some()))
            .then(|| state.db_lock().storage()),
            #[cfg(feature = "mssql")]
            mssql_pool: config
                .database
                .as_ref()
                .map(|_| state.mssql_lock().storage()),
            #[cfg(feature = "turso")]
            turso_db: config.turso.as_ref().map(|_| state.turso_lock().storage()),
            #[cfg(feature = "surrealdb")]
            surrealdb_client: config
                .surrealdb
                .as_ref()
                .map(|_| state.surrealdb_lock().storage()),
            #[cfg(feature = "clickhouse")]
            clickhouse_client: config
                .clickhouse
                .as_ref()
                .map(|_| state.clickhouse_lock().storage()),
        })
        .map(|(name, store)| (Some(store), state.pool_agent(name)))
        .unwrap_or_default()
    };
    let name = config.service.name.clone();
    let logger =
        AuditAgent::spawn_with_pool(&mut system.runtime, audit, storage.clone(), name, pool)
            .await
            .map_err(|e| Error::Internal(format!("audit agent failed to start: {e}")))?;
    system.audit = Some(logger.clone());
    if logger.config().audit_config_events {
        match serde_json::to_value(config) {
            Ok(value) => {
                let redacted = config_audit::redact_config(&value);
                let fingerprint = config_audit::compute_config_fingerprint(&redacted);
                let event = config_audit::build_config_loaded_event(
                    &config.service.name,
                    &fingerprint,
                    &redacted,
                    &config.service.environment,
                );
                logger.log(event).await;
                state.set_config_fingerprint(fingerprint);
            }
            Err(error) => tracing::warn!(%error, "could not fingerprint service configuration"),
        }
    }
    state.set_audit_logger(logger);
    if let Some(storage) = storage {
        state.set_audit_storage(storage);
    }
    Ok(())
}

#[cfg(feature = "auth")]
fn validate_rotation_format(token: Option<&crate::config::TokenConfig>) -> Result<()> {
    use crate::config::TokenConfig;
    match token {
        Some(TokenConfig::Paseto(cfg)) if cfg.version != "v4" || cfg.purpose != "local" => {
            Err(figment::Error::from("PASETO key rotation requires a v4.local validator").into())
        }
        #[cfg(feature = "jwt")]
        Some(TokenConfig::Jwt(cfg)) if !cfg.algorithm.eq_ignore_ascii_case("HS256") => {
            Err(figment::Error::from("JWT key rotation requires an HS256 validator").into())
        }
        _ => Ok(()),
    }
}

#[cfg(feature = "auth")]
async fn start_rotation<T>(state: &mut AppState<T>, system: &mut ActorSystem) -> Result<()>
where
    T: Serialize + DeserializeOwned + Clone + Default + Send + Sync + 'static,
{
    use crate::auth::key_rotation::{KeyManager, KeyRotationAgent};
    use std::sync::Arc;
    let config = state.config();
    let Some((auth, rotation)) = config
        .auth
        .as_ref()
        .and_then(|a| a.key_rotation.as_ref().map(|r| (a, r)))
    else {
        return Ok(());
    };
    let storage = rotation_storage(state).await.ok_or_else(|| {
        Error::Internal("key rotation requires a connected primary database".into())
    })?;
    let manager = KeyManager::from_auth_config(storage, config.service.name.clone(), auth)?;
    let handle = KeyRotationAgent::spawn(
        &mut system.runtime,
        manager.clone(),
        rotation.clone(),
        #[cfg(feature = "audit")]
        state.audit_logger().cloned(),
    )
    .await
    .map_err(|e| Error::Internal(format!("key rotation failed to start: {e}")))?;
    system.producers.push(handle);
    state.set_key_manager(Arc::new(manager));
    Ok(())
}

#[cfg(feature = "auth")]
async fn rotation_storage<T>(
    _state: &AppState<T>,
) -> Option<std::sync::Arc<dyn crate::auth::key_rotation::KeyRotationStorage>>
where
    T: Serialize + DeserializeOwned + Clone + Default + Send + Sync + 'static,
{
    #[cfg(feature = "database")]
    if let Some(pool) = _state.db().await {
        return Some(std::sync::Arc::new(
            crate::auth::key_rotation::PgKeyRotationStorage::new(pool),
        ));
    }
    #[cfg(feature = "mssql")]
    if let Some(pool) = _state.mssql().await {
        return Some(std::sync::Arc::new(
            crate::auth::key_rotation::MssqlKeyRotationStorage::new(pool),
        ));
    }
    #[cfg(feature = "turso")]
    if let Some(db) = _state.turso().await {
        return Some(std::sync::Arc::new(
            crate::auth::key_rotation::TursoKeyRotationStorage::new(db),
        ));
    }
    #[cfg(feature = "surrealdb")]
    if let Some(client) = _state.surrealdb().await {
        return Some(std::sync::Arc::new(
            crate::auth::key_rotation::SurrealKeyRotationStorage::new(client),
        ));
    }
    None
}

---
title: Reactive Architecture
nextjs:
  metadata:
    title: Reactive Architecture
    description: Learn when acton-service starts actors, how it exposes connections and what shutdown waits for.
---

Acton Reactive 12 manages ordered work such as pool initialization, background jobs, audit writes, key rotation and WebSocket membership. HTTP and gRPC handlers can use a connected client directly. Each service that needs actors owns an Acton executor and uses its host Tokio runtime for networking and other Tokio-based libraries.

## How It Works

Build inside `#[tokio::main]` with the multi-threaded scheduler. `ServiceBuilder::try_build()` reports startup errors before the server binds. If your application calls `build()`, `bind()` and `serve()` also surface startup errors.

```rust
use acton_service::prelude::*;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let service = ServiceBuilder::new()
        .with_config(Config::<()>::default())
        .try_build()?;
    service.serve().await?;
    Ok(())
}
```

The builder registers [actor extensions](/docs/actor-extensions) under a one-for-one supervisor. It waits for their startup hooks before starting pool connections. Register each extension type once. With `with_state(state)`, the service keeps supplied clients and storage, then installs its own actors on the state exposed to handlers. An explicit `with_config` takes precedence over the state's configuration.

## Pool Agents

Each configured backend has an independent agent. It starts a cancellable connection task and can still answer health requests while the driver connects. After a successful connection, the agent publishes the client, broadcasts `PoolReady` and answers callers waiting for startup. A failure records an unhealthy state. The driver controls connection retries.

| Configuration | What `try_build()` waits for | When the client is unavailable |
| --- | --- | --- |
| `lazy_init = true` | The agent starts | Handlers receive `None` until connection succeeds |
| `lazy_init = false` | The initial connection outcome, up to 30 seconds | A required pool fails startup. An optional pool logs a warning |
| Key rotation enabled | A primary database connection and initial signing key | Startup fails even if the database is configured as lazy or optional |

The service initiates connections before waiting for the eager pools together. Lazy initialization starts in the background during construction. A first HTTP request does not trigger a new connection attempt.

## Using Pools in Handlers

A client accessor returns an owned snapshot. The short read lock ends before a handler runs a query. A caller that needs to distinguish connection phases can also inspect `state.pool_health().await`.

```rust
use acton_service::prelude::*;

async fn ping(State(state): State<AppState>) -> StatusCode {
    let Some(pool) = state.db().await else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    match sqlx::query("SELECT 1").execute(&pool).await {
        Ok(_) => StatusCode::OK,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}
```

| Feature | Accessor | Initialization key |
| --- | --- | --- |
| `database` | `db()` | `database` |
| `mssql` | `mssql()` | `mssql` |
| `turso` | `turso()` | `turso` |
| `surrealdb` | `surrealdb()` | `surrealdb` |
| `cache` | `redis()` | `cache` |
| `events` | `nats()` | `events` |
| `clickhouse` | `clickhouse()` | `clickhouse` |

In 0.48, accessors such as `db_lock()` return a read-only `PoolReader`. `read().await` returns an owned `Option<Client>`. Use the state builder's injection methods for caller-owned clients. A standalone `AppStateBuilder` keeps its own connection actors alive until the last state clone drops.

## Health Monitoring

`/health` checks liveness. `/ready` probes configured dependencies and any application readiness checks. An unavailable required connection produces `503`. An unavailable optional connection is visible without blocking readiness.

`PoolHealthSummary::initialization` tracks startup independently of the per-driver metrics. A required pool can be `connecting` or `unhealthy` even when no client exists to measure. An unavailable optional pool reports `degraded`. Once connected, a startup status of `healthy` records that initial publication succeeded. Use `/ready` to check current availability.

## Event Broker

An extension can react to a connection published by a service-owned pool agent. Subscribe inside `configure` so supervision repeats the subscription on restart.

```rust
use acton_service::prelude::*;

#[acton_actor]
struct PoolObserver;

impl ActorExtension for PoolObserver {
    fn configure(actor: &mut ManagedActor<Idle, Self>) {
        actor.act_on_sync::<PoolReady>(|_, ctx| {
            tracing::info!(pool = ctx.message().name, "Client available");
        });
        actor.after_start(|actor| {
            let handle = actor.handle().clone();
            Reply::pending(async move { handle.subscribe::<PoolReady>().await })
        });
    }
}
```

Broadcasts have no replay. A preconnected client may have been available before a subscriber started. Read the current state when an operation requires a client.

## Graceful Shutdown

When serving ends, the service asks the broker to finish dispatching prior broadcasts. It then stops extensions, the [background worker](/docs/background-worker), rotation and room management. The [audit writer](/docs/audit) drains accepted events while its storage is still available. Finally the runtime stops the pool agents, cancels unfinished dials and withdraws service-owned clients.

A failed build, failed bind, dropped bound service or cancelled serving task also triggers cleanup. Await `serve()` to observe reported shutdown errors. Dropping a cloned Acton handle alone leaves the owner running.

## Troubleshooting

- If startup reports that a multi-threaded Tokio runtime is required, call `try_build` from `#[tokio::main]` or a multi-threaded test. Check the enabled subsystems named in the error, including audit logging.
- If a handler sees `None` during startup, inspect `initialization` and the connection logs. Set `lazy_init = false` for a required pool that must be available before listening.
- If a supervised actor is restarting, resolve `state.actor::<A>()` again when you are ready to send. A previously cached handle still points to the stopped actor.

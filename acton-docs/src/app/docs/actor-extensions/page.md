---
title: Actor Extensions
nextjs:
  metadata:
    title: Actor Extensions
    description: Register supervised actors, use typed requests and await startup subscriptions.
---

Use an extension when one component needs to own state and order updates from many requests. For example, a counter can subscribe to events from HTTP handlers and answer queries about the current total. The service supplies the Acton Reactive 12 runtime and supervisor.

## Quick Start

Define the actor, its messages and the type of answer a reader should expect. This example uses only the service prelude. `ActorRequest` is Acton's `Request` trait under a name that also works with gRPC enabled.

```rust
use acton_service::prelude::*;

#[acton_actor]
struct Counter {
    value: u64,
}

#[derive(Clone, Debug)]
struct Increment;

#[derive(Clone, Debug)]
struct ReadCount;

impl ActorRequest for ReadCount {
    type Response = u64;
}

impl ActorExtension for Counter {
    fn configure(actor: &mut ManagedActor<Idle, Self>) {
        actor.mutate_on_sync::<Increment>(|actor, _| {
            actor.model.value += 1;
        });
        actor.act_on::<ReadCount>(|actor, ctx| {
            let count = actor.model.value;
            let reply = ctx.reply_envelope();
            Reply::pending(async move { reply.send(count).await })
        });
        actor.after_start(|actor| {
            let handle = actor.handle().clone();
            Reply::pending(async move { handle.subscribe::<Increment>().await })
        });
    }
}
```

Register each type once. Call `try_build` inside a multi-threaded Tokio runtime. The service waits for a first mailbox turn after the startup hook finishes. An awaited subscription is in place before you publish the first event.

```rust
let service = ServiceBuilder::new()
    .with_config(Config::<()>::default())
    .with_actor::<Counter>()
    .with_routes(routes)
    .try_build()?;

if let Some(broker) = service.state().broker() {
    broker.broadcast(Increment).await;
    broker.ask(FlushBroadcasts).await?;
}

service.serve().await?;
```

Resolve the current handle for every operation. If the supervisor is replacing the actor, the handler can return `503` and let the caller retry.

```rust
async fn count(State(state): State<AppState>) -> std::result::Result<Json<u64>, StatusCode> {
    let counter = state.actor::<Counter>().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    counter.ask(ReadCount).await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
```

Run the complete example from the repository.

```bash
cargo run -p acton-service --example actor-extensions
```

## Handler Types

Choose a handler by its access to the model and the ordering the operation needs. Both asynchronous variants can send a typed answer.

| Handler | Model | When the work finishes |
| --- | --- | --- |
| `mutate_on_sync` | Mutable | In the current mailbox turn |
| `act_on_sync` | Shared | In the current mailbox turn |
| `mutate_on` | Mutable | The actor awaits the returned future before taking another message |
| `act_on` | Shared | Read futures may overlap within a batch. The actor drains the batch before a mutation |

For a change the caller must observe, make the command a request. Send the answer after the effect you want to confirm.

```rust
#[derive(Clone, Debug)]
struct Add(u64);

impl ActorRequest for Add {
    type Response = u64;
}

// Register inside Counter::configure.
actor.mutate_on::<Add>(|actor, ctx| {
    actor.model.value += ctx.message().0;
    let value = actor.model.value;
    let reply = ctx.reply_envelope();
    Reply::pending(async move { reply.send(value).await })
});
```

Use `counter.ask(Add(3)).await?` to observe the updated total. A timed-out request may already have changed state. Give non-idempotent commands a stable operation ID before adding retries.

Avoid awaiting a reply that requires another turn of the same actor. Even a read-only batch can hold up a later message. For a long job, register it and report completion separately or use the [background worker](/docs/background-worker).

## Supervision

The service creates a `OneForOne` supervisor for extensions. When one child stops, its restart policy applies independently of its siblings.

| Policy | When Acton restarts the child |
| --- | --- |
| `Permanent` (default) | After a normal or abnormal exit while the supervisor is running |
| `Transient` | After an abnormal exit |
| `Temporary` | Never |

Override `fn restart_policy() -> RestartPolicy` in your `ActorExtension` implementation to choose a different policy. `state.supervised_actor::<Counter>()` exposes the child's status. A restart creates a new handle and runs `configure` again on a default model. Restore any durable state the actor needs and subscribe again in `after_start`.

During shutdown the service retires each extension before stopping its supervisor. Even a `Permanent` extension stays stopped. If you keep a clone of the application state, `state.actor::<Counter>()` returns `None` after retirement and the supervised child's status is `Retired`.

## Broker Subscriptions

`broadcast` sends an event to the broker. `broker.ask(FlushBroadcasts)` waits for earlier broadcasts to reach subscriber inboxes. To check processing, follow the flush with a request to the subscriber, as the counter example does. A detached task launched from `after_start` needs its own readiness signal.

## Lifecycle Hooks

Use a scheduled message for periodic work. Keep the returned schedule and cancel it during shutdown. This example registers a reset in `Counter::configure`.

```rust
#[derive(Clone, Debug)]
struct Reset;

actor.mutate_on_sync::<Reset>(|actor, _| actor.model.value = 0);
if let Some(interval) = Interval::from_secs(60) {
    let reset = actor.handle().send_every(Reset, interval, Cadence::FixedDelay);
    actor.after_stop(move |_| {
        reset.cancel();
        Reply::ready()
    });
}
```

Place graceful stop requests in `before_stop`. Use `after_stop` for final cleanup that also needs to run after a panic. For a connection pool or other shared client, prefer the framework's [read-only snapshots](/docs/reactive-architecture) when you only need to run independent queries.

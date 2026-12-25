//! Run with `cargo run -p acton-service --example actor-extensions`.
//! The first event is safe to publish as soon as the builder returns.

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

async fn count(State(state): State<AppState>) -> std::result::Result<Json<u64>, StatusCode> {
    let counter = state
        .actor::<Counter>()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    counter
        .ask(ReadCount)
        .await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let routes = VersionedApiBuilder::new()
        .add_version(ApiVersion::V1, |router| router.route("/count", get(count)))
        .build_routes();
    let mut config = Config::<()>::default();
    config.service.bind = [127, 0, 0, 1].into();
    let service = ServiceBuilder::new()
        .with_config(config)
        .with_actor::<Counter>()
        .with_routes(routes)
        .try_build()?;
    if let Some(broker) = service.state().broker() {
        broker.broadcast(Increment).await;
        broker.ask(FlushBroadcasts).await?;
    }
    service.serve().await?;
    Ok(())
}

//! WebSocket Chat Server Example
//!
//! Demonstrates:
//! - WebSocket upgrades from HTTP
//! - Room-based chat functionality
//! - Broadcasting messages to room members
//! - Typed actor requests and bounded per-connection delivery
//!
//! ## Running
//!
//! ```bash
//! cargo run --example chat-server --features websocket
//! ```
//!
//! ## Testing
//!
//! You can use `websocat` or a browser-based WebSocket client:
//!
//! ```bash
//! # Install websocat: cargo install websocat
//! websocat ws://localhost:8080/api/v1/ws
//! ```
//!
//! Then send JSON messages:
//! ```json
//! {"type": "join", "room": "general"}
//! {"type": "message", "room": "general", "content": "Hello everyone!"}
//! {"type": "leave", "room": "general"}
//! ```

use acton_service::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tokio::sync::mpsc;

/// Chat message types that clients can send
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum IncomingMessage {
    /// Join a chat room
    Join { room: String },
    /// Leave a chat room
    Leave { room: String },
    /// Send a message to a room
    Message { room: String, content: String },
}

/// Messages sent from server to clients
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OutgoingMessage {
    /// Confirmation of joining a room
    Joined { room: String },
    /// Confirmation of leaving a room
    Left { room: String },
    /// A chat message from another user
    Message {
        room: String,
        content: String,
        from: String,
    },
    /// An error occurred
    Error { message: String },
    /// System notification
    System { message: String },
}

impl OutgoingMessage {
    fn encode(&self) -> serde_json::Result<WsMessage> {
        serde_json::to_string(self).map(|s| WsMessage::Text(s.into()))
    }
}

async fn ws_handler(State(state): State<AppState>, ws: WebSocketUpgrade) -> impl IntoResponse {
    let Some(rooms) = state.room_manager().cloned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.on_upgrade(move |socket| handle_socket(socket, rooms))
        .into_response()
}

async fn handle_socket(mut socket: WebSocket, rooms: ActorHandle) {
    let id = ConnectionId::new();
    let (tx, mut rx) = mpsc::channel(32);
    let member = RoomMember::new(id.clone(), tx);
    let mut joined = HashSet::new();
    let welcome = OutgoingMessage::System {
        message: format!("Welcome! Your connection ID is {id}"),
    };
    let Ok(welcome) = welcome.encode() else {
        return;
    };
    if socket.send(welcome).await.is_err() {
        return;
    }

    // One connection owns both streams. If it falls behind, the room
    // manager can still deliver to other members and process disconnects.
    loop {
        let outbound = tokio::select! {
            Some(message) = rx.recv() => message,
            frame = socket.recv() => match frame {
                Some(Ok(WsMessage::Text(text))) => {
                    let result = handle_message(&text, &rooms, &member, &mut joined).await;
                    let reply = match result {
                        Ok(Some(message)) => message,
                        Ok(None) => continue,
                        Err(error) => OutgoingMessage::Error { message: error.to_string() },
                    };
                    let Ok(message) = reply.encode() else { break };
                    message
                }
                Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => continue,
            }
        };
        if socket.send(outbound).await.is_err() {
            break;
        }
    }
    rooms.send(ConnectionDisconnected::new(id)).await;
}

async fn handle_message(
    text: &str,
    rooms: &ActorHandle,
    member: &RoomMember,
    joined: &mut HashSet<String>,
) -> anyhow::Result<Option<OutgoingMessage>> {
    let id = &member.connection_id;
    match serde_json::from_str::<IncomingMessage>(text)? {
        IncomingMessage::Join { room } => {
            rooms
                .ask(JoinRoomRequest::new(room.clone(), member.clone()))
                .await?
                .map_err(|e| anyhow::anyhow!("Room join refused: {e:?}"))?;
            joined.insert(room.clone());
            Ok(Some(OutgoingMessage::Joined { room }))
        }
        IncomingMessage::Leave { room } => {
            let removed = rooms
                .ask(LeaveRoomRequest::new(room.clone(), id.clone()))
                .await?;
            joined.remove(&room);
            anyhow::ensure!(removed, "You are not in this room");
            Ok(Some(OutgoingMessage::Left { room }))
        }
        IncomingMessage::Message { room, content } => {
            anyhow::ensure!(
                joined.contains(&room),
                "Join this room before sending messages"
            );
            let message = OutgoingMessage::Message {
                room: room.clone(),
                content,
                from: id.to_string(),
            }
            .encode()?;
            let delivery = rooms.ask(BroadcastToRoom::new(room, message)).await?;
            if delivery.full > 0 {
                tracing::debug!(skipped = delivery.full, "Slow WebSocket recipients");
            }
            // The sender is a room member and receives the same single copy.
            Ok(None)
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Initialize tracing
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();

    let routes = VersionedApiBuilder::new()
        .with_base_path("/api")
        .add_version(ApiVersion::V1, |router| {
            router.route("/ws", get(ws_handler))
        })
        .build_routes();

    // Build and configure the service
    let mut config = Config::<()>::default();
    config.service.name = "chat-server".to_string();
    config.service.bind = [127, 0, 0, 1].into();
    config.service.port = 8080;
    config.websocket = Some(WebSocketConfig::default());

    tracing::info!("Starting chat server on http://localhost:8080");
    tracing::info!("Connect via WebSocket at ws://localhost:8080/api/v1/ws");

    // Build and serve
    ServiceBuilder::new()
        .with_config(config)
        .with_routes(routes)
        .try_build()?
        .serve()
        .await?;

    Ok(())
}

//! Room/channel management using acton-reactive actors
//!
//! This module provides actor-based room management for WebSocket connections.
//! Rooms allow connections to be grouped for targeted message broadcasting.

use std::collections::{HashMap, HashSet};
use std::fmt;

use super::messages::{JoinRoomError, JoinRoomResult, RoomDelivery};
use acton_reactive::prelude::*;
use axum::extract::ws::Message;
use chrono::{DateTime, Utc};
use tokio::sync::mpsc;

use super::config::RoomConfig;
use super::handler::ConnectionId;
use super::messages::{
    BroadcastToRoom, ConnectionDisconnected, GetRoomInfo, JoinRoomRequest, LeaveRoomRequest,
    RoomInfoResponse,
};

/// Unique identifier for a room
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RoomId(String);

impl RoomId {
    /// Create a new room ID
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Get the room ID as a string slice
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RoomId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<String> for RoomId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for RoomId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

/// A member of a room
#[derive(Debug, Clone)]
pub struct RoomMember {
    /// The connection ID
    pub connection_id: ConnectionId,
    /// Channel for sending messages to this member
    pub sender: mpsc::Sender<Message>,
    /// Optional user ID if authenticated
    pub user_id: Option<String>,
    /// When the member joined
    pub joined_at: DateTime<Utc>,
}

impl RoomMember {
    /// Create a new room member
    #[must_use]
    pub fn new(connection_id: ConnectionId, sender: mpsc::Sender<Message>) -> Self {
        Self {
            connection_id,
            sender,
            user_id: None,
            joined_at: Utc::now(),
        }
    }

    /// Create an authenticated room member
    #[must_use]
    pub fn authenticated(
        connection_id: ConnectionId,
        sender: mpsc::Sender<Message>,
        user_id: String,
    ) -> Self {
        Self {
            connection_id,
            sender,
            user_id: Some(user_id),
            joined_at: Utc::now(),
        }
    }
}

/// A chat room / channel
#[derive(Debug)]
pub struct Room {
    /// Room identifier
    pub id: RoomId,
    /// Members currently in the room
    pub members: HashMap<ConnectionId, RoomMember>,
    /// When the room was created
    pub created_at: DateTime<Utc>,
    /// Last activity time (for idle cleanup)
    pub last_activity: DateTime<Utc>,
    /// Optional metadata
    pub metadata: HashMap<String, String>,
}

impl Room {
    /// Create a new empty room
    #[must_use]
    pub fn new(id: RoomId) -> Self {
        let now = Utc::now();
        Self {
            id,
            members: HashMap::new(),
            created_at: now,
            last_activity: now,
            metadata: HashMap::new(),
        }
    }

    /// Get the number of members in the room
    #[must_use]
    pub fn member_count(&self) -> usize {
        self.members.len()
    }

    /// Check if the room is empty
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// Update the last activity timestamp
    pub fn touch(&mut self) {
        self.last_activity = Utc::now();
    }
}

/// State for the room manager actor
#[derive(Debug, Default)]
pub struct RoomManagerState {
    /// All rooms indexed by ID
    rooms: HashMap<RoomId, Room>,
    /// Rooms each connection is a member of (for cleanup on disconnect)
    connection_rooms: HashMap<ConnectionId, HashSet<RoomId>>,
    /// Maximum members per room
    max_members_per_room: usize,
    /// Maximum rooms per connection
    max_rooms_per_connection: usize,
}

/// Acton handles already share the underlying mailbox.
pub type SharedRoomManager = ActorHandle;

#[derive(Clone, Debug)]
struct SweepDisconnected;

impl RoomManagerState {
    fn join(&mut self, request: &JoinRoomRequest) -> Result<JoinRoomResult, JoinRoomError> {
        let id = &request.member.connection_id;
        let room_id = &request.room_id;
        if request.member.sender.is_closed() {
            return Err(JoinRoomError::Disconnected);
        }
        let joined = self.connection_rooms.get(id);
        let existing = joined.is_some_and(|ids| ids.contains(room_id));
        if !existing {
            if joined.map_or(0, HashSet::len) >= self.max_rooms_per_connection {
                return Err(JoinRoomError::ConnectionLimit);
            }
            if self.rooms.get(room_id).map_or(0, Room::member_count) >= self.max_members_per_room {
                return Err(JoinRoomError::RoomFull);
            }
        }

        let room = self
            .rooms
            .entry(room_id.clone())
            .or_insert_with(|| Room::new(room_id.clone()));
        room.members.insert(id.clone(), request.member.clone());
        room.touch();
        self.connection_rooms
            .entry(id.clone())
            .or_default()
            .insert(room_id.clone());
        Ok(if existing {
            JoinRoomResult::AlreadyJoined
        } else {
            JoinRoomResult::Joined
        })
    }

    fn leave(&mut self, request: &LeaveRoomRequest) -> bool {
        let id = &request.connection_id;
        let room_id = &request.room_id;
        let Some(room) = self.rooms.get_mut(room_id) else {
            return false;
        };
        if room.members.remove(id).is_none() {
            return false;
        }
        if room.is_empty() {
            self.rooms.remove(room_id);
        } else {
            room.touch();
        }
        if let Some(rooms) = self.connection_rooms.get_mut(id) {
            rooms.remove(room_id);
            if rooms.is_empty() {
                self.connection_rooms.remove(id);
            }
        }
        true
    }

    fn disconnect(&mut self, id: &ConnectionId) {
        if let Some(room_ids) = self.connection_rooms.remove(id) {
            for room_id in room_ids {
                if let Some(room) = self.rooms.get_mut(&room_id) {
                    room.members.remove(id);
                    if room.is_empty() {
                        self.rooms.remove(&room_id);
                    }
                }
            }
        }
    }

    fn sweep(&mut self) {
        let closed: HashSet<_> = self
            .rooms
            .values()
            .flat_map(|room| room.members.values())
            .filter(|member| member.sender.is_closed())
            .map(|member| member.connection_id.clone())
            .collect();
        for id in closed {
            self.disconnect(&id);
        }
    }

    fn broadcast(&mut self, request: &BroadcastToRoom) -> RoomDelivery {
        let mut result = RoomDelivery::default();
        let Some(room) = self.rooms.get_mut(&request.room_id) else {
            return result;
        };
        room.touch();
        let mut closed = Vec::new();
        for member in room.members.values() {
            if request.exclude_sender.as_ref() == Some(&member.connection_id) {
                continue;
            }
            match member.sender.try_send(request.message.clone()) {
                Ok(()) => result.sent += 1,
                Err(mpsc::error::TrySendError::Full(_)) => result.full += 1,
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    closed.push(member.connection_id.clone())
                }
            }
        }
        result.closed = closed.len();
        for id in closed {
            self.disconnect(&id);
        }
        if result.full != 0 {
            tracing::debug!(room = %request.room_id, skipped = result.full, "WebSocket queues full");
        }
        result
    }
}

// Preserve fire-and-forget sends. A direct send has no external reply
// address and must never enqueue an unused reply to its own full mailbox.
async fn respond(reply: OutboundEnvelope, result: impl ActonMessage + 'static) {
    if let Some(reply) = crate::agents::external_reply(reply) {
        reply.send(result).await;
    }
}

/// Serializes membership changes and room delivery decisions.
pub struct RoomManager;

impl RoomManager {
    /// Start room management. The service builder calls this for enabled
    /// WebSocket rooms and publishes the handle on AppState.
    pub async fn spawn(
        runtime: &mut ActorRuntime,
        config: RoomConfig,
    ) -> anyhow::Result<ActorHandle> {
        if !config.enabled {
            return Err(
                crate::error::Error::Internal("WebSocket rooms are disabled".into()).into(),
            );
        }
        let mut agent = runtime.new_actor::<RoomManagerState>();
        agent.model.max_members_per_room = config.max_members;
        agent.model.max_rooms_per_connection = config.max_rooms_per_connection;

        agent.mutate_on::<JoinRoomRequest>(|actor, ctx| {
            let result = actor.model.join(ctx.message());
            if let Err(reason) = &result {
                tracing::debug!(?reason, room = %ctx.message().room_id, "room join rejected");
            }
            Reply::pending(respond(ctx.reply_envelope(), result))
        });
        agent.mutate_on::<LeaveRoomRequest>(|actor, ctx| {
            let removed = actor.model.leave(ctx.message());
            Reply::pending(respond(ctx.reply_envelope(), removed))
        });
        agent.mutate_on::<BroadcastToRoom>(|actor, ctx| {
            let result = actor.model.broadcast(ctx.message());
            Reply::pending(respond(ctx.reply_envelope(), result))
        });
        agent.mutate_on_sync::<ConnectionDisconnected>(|actor, ctx| {
            actor.model.disconnect(&ctx.message().connection_id);
        });
        agent.act_on::<GetRoomInfo>(|actor, ctx| {
            let room_id = &ctx.message().room_id;
            let room = actor.model.rooms.get(room_id);
            let info = RoomInfoResponse {
                room_id: room_id.clone(),
                member_count: room.map_or(0, Room::member_count),
                exists: room.is_some(),
            };
            Reply::pending(respond(ctx.reply_envelope(), info))
        });

        // Normal disconnects remove empty rooms immediately. Reclaim stale
        // entries even if a socket task was cancelled before it could notify us.
        agent.mutate_on_sync::<SweepDisconnected>(|actor, _| actor.model.sweep());
        if let Some(interval) = Interval::from_secs(config.idle_timeout_secs) {
            let sweep = agent
                .handle()
                .send_every(SweepDisconnected, interval, Cadence::FixedDelay);
            agent.before_stop(move |_| {
                sweep.cancel();
                Reply::ready()
            });
        }
        Ok(agent.start().await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_room_id_from_string() {
        let id: RoomId = "test-room".into();
        assert_eq!(id.as_str(), "test-room");
    }

    #[test]
    fn test_room_creation() {
        let room = Room::new("test".into());
        assert!(room.is_empty());
        assert_eq!(room.member_count(), 0);
    }

    #[tokio::test]
    async fn test_room_member_creation() {
        let (tx, _rx) = mpsc::channel(32);
        let member = RoomMember::new(ConnectionId::new(), tx);
        assert!(member.user_id.is_none());
    }

    #[tokio::test]
    async fn test_authenticated_member() {
        let (tx, _rx) = mpsc::channel(32);
        let member = RoomMember::authenticated(ConnectionId::new(), tx, "user123".to_string());
        assert_eq!(member.user_id, Some("user123".to_string()));
    }

    #[tokio::test]
    async fn full_or_closed_recipients_do_not_block_delivery_or_disconnects() {
        let mut runtime = ActonApp::launch_async().await;
        let handle = RoomManager::spawn(&mut runtime, RoomConfig::default())
            .await
            .unwrap();
        let (slow, mut buffered) = mpsc::channel(1);
        slow.try_send(Message::Text("old".into())).unwrap();
        let (fast, mut received) = mpsc::channel(1);
        let (gone, closed) = mpsc::channel(1);
        let fast_id = ConnectionId::new();
        let slow_id = ConnectionId::new();
        for (id, tx) in [
            (slow_id.clone(), slow),
            (fast_id.clone(), fast),
            (ConnectionId::new(), gone),
        ] {
            let member = RoomMember::new(id, tx);
            for room in ["first", "second"] {
                assert_eq!(
                    handle
                        .ask(JoinRoomRequest::new(room, member.clone()))
                        .await
                        .unwrap(),
                    Ok(JoinRoomResult::Joined)
                );
            }
        }
        drop(closed);

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let frame = Message::Text("new".into());
            let delivery = handle
                .ask(BroadcastToRoom::new("first", frame.clone()))
                .await
                .unwrap();
            assert_eq!(
                delivery,
                RoomDelivery {
                    sent: 1,
                    full: 1,
                    closed: 1
                }
            );
            assert_eq!(received.recv().await, Some(frame));
            assert_eq!(
                handle
                    .ask(GetRoomInfo::new("second"))
                    .await
                    .unwrap()
                    .member_count,
                2
            );
            handle.send(ConnectionDisconnected::new(slow_id)).await;
            assert_eq!(
                handle
                    .ask(GetRoomInfo::new("first"))
                    .await
                    .unwrap()
                    .member_count,
                1
            );
            handle.send(ConnectionDisconnected::new(fast_id)).await;
            assert!(!handle.ask(GetRoomInfo::new("second")).await.unwrap().exists);
        })
        .await
        .expect("a full queue must never block the room actor");
        assert_eq!(buffered.recv().await, Some(Message::Text("old".into())));
        runtime.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn admissions_report_limits_and_cleanup_updates_both_indexes() {
        let mut runtime = ActonApp::launch_async().await;
        let config = RoomConfig {
            max_rooms_per_connection: 1,
            max_members: 1,
            ..RoomConfig::default()
        };
        let handle = RoomManager::spawn(&mut runtime, config).await.unwrap();
        let (tx, rx) = mpsc::channel(1);
        let member = RoomMember::new(ConnectionId::new(), tx);
        let (other, _rx) = mpsc::channel(1);
        let other = RoomMember::new(ConnectionId::new(), other);
        let join = |room: &'static str, member: &RoomMember| {
            handle.ask(JoinRoomRequest::new(room, member.clone()))
        };
        assert_eq!(
            join("a", &member).await.unwrap(),
            Ok(JoinRoomResult::Joined)
        );
        assert_eq!(
            join("a", &member).await.unwrap(),
            Ok(JoinRoomResult::AlreadyJoined)
        );
        assert_eq!(
            join("b", &member).await.unwrap(),
            Err(JoinRoomError::ConnectionLimit)
        );
        assert_eq!(
            join("a", &other).await.unwrap(),
            Err(JoinRoomError::RoomFull)
        );
        assert!(!handle.ask(GetRoomInfo::new("b")).await.unwrap().exists);
        let leave = LeaveRoomRequest::new("a", member.connection_id.clone());
        assert!(handle.ask(leave.clone()).await.unwrap());
        assert!(!handle.ask(leave).await.unwrap());
        assert_eq!(
            join("b", &member).await.unwrap(),
            Ok(JoinRoomResult::Joined)
        );
        drop(rx);
        handle.send(SweepDisconnected).await;
        assert!(!handle.ask(GetRoomInfo::new("b")).await.unwrap().exists);
        assert_eq!(
            join("b", &member).await.unwrap(),
            Err(JoinRoomError::Disconnected)
        );
        assert_eq!(join("b", &other).await.unwrap(), Ok(JoinRoomResult::Joined));
        runtime.shutdown_all().await.unwrap();
    }
}

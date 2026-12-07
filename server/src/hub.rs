use crate::{auth, db, AppState};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use skypeline_shared::{OnlineUser, PresenceStatus, VoiceParticipant, WsClientMsg, WsServerMsg};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

/// Max base64 payload sizes accepted for relay (defensive limits).
const MAX_VOICE_B64: usize = 8 * 1024;
const MAX_FRAME_B64: usize = 2 * 1024 * 1024;

/// Who should receive a relayed payload.
pub enum Scope {
    All,
    Room(String),
    Users(Vec<i64>),
}

pub struct Relay {
    pub scope: Scope,
    pub exclude: Option<i64>,
    pub json: String,
}

#[derive(Clone)]
pub struct CallMeta {
    pub channel_id: i64,
    pub starter_user_id: i64,
    pub starter_username: String,
    pub started_at: i64,
    pub peak_participants: usize,
}

/// Centralized, strictly NON-P2P relay hub.
/// Every chat message, presence event, Opus voice packet, and screen frame is
/// relayed exclusively through this server; peer IP addresses are never shared.
pub struct RelayHub {
    tx: broadcast::Sender<Arc<Relay>>,
    pub online_users: DashMap<i64, OnlineUser>,
    /// room name -> (user_id -> participant)
    pub voice_rooms: DashMap<String, DashMap<i64, VoiceParticipant>>,
    /// user_id -> voice room they are currently in
    pub user_rooms: DashMap<i64, String>,
    /// room name -> authorized channel member IDs so peers see when someone is alone in a call
    pub room_watchers: DashMap<String, Vec<i64>>,
    /// room name -> metadata for posting DM call started / ended / missed notifications
    pub call_meta: DashMap<String, CallMeta>,
    /// user_id -> accepted friend ids whose presence may be shown to them
    pub friend_cache: DashMap<i64, Vec<i64>>,
}

impl RelayHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(1024);
        let rooms = DashMap::new();
        rooms.insert("General Voice".to_string(), DashMap::new());
        Self {
            tx,
            online_users: DashMap::new(),
            voice_rooms: rooms,
            user_rooms: DashMap::new(),
            room_watchers: DashMap::new(),
            call_meta: DashMap::new(),
            friend_cache: DashMap::new(),
        }
    }

    /// Replaces the cached accepted-friend list for a user.
    pub fn refresh_friends(&self, user_id: i64, friends: Vec<i64>) {
        self.friend_cache.insert(user_id, friends);
    }

    /// The viewer always sees themselves, plus accepted friends only.
    pub fn visible_users_for(&self, viewer: i64) -> Vec<i64> {
        let mut ids = vec![viewer];
        if let Some(friends) = self.friend_cache.get(&viewer) {
            for id in friends.value() {
                if *id != viewer && !ids.contains(id) {
                    ids.push(*id);
                }
            }
        }
        ids
    }

    pub fn send(&self, scope: Scope, exclude: Option<i64>, msg: &WsServerMsg) {
        if let Ok(json) = serde_json::to_string(msg) {
            let _ = self.tx.send(Arc::new(Relay {
                scope,
                exclude,
                json,
            }));
        }
    }

    fn should_deliver(&self, relay: &Relay, user_id: i64) -> bool {
        if relay.exclude == Some(user_id) {
            return false;
        }
        match &relay.scope {
            Scope::All => true,
            Scope::Users(ids) => ids.contains(&user_id),
            Scope::Room(room) => self
                .user_rooms
                .get(&user_id)
                .is_some_and(|r| r.as_str() == room),
        }
    }

    fn presence_msg(&self, viewer: i64) -> WsServerMsg {
        let mut users: Vec<OnlineUser> = self
            .visible_users_for(viewer)
            .into_iter()
            .filter_map(|id| {
                self.online_users
                    .get(&id)
                    .map(|entry| entry.value().clone())
            })
            .collect();
        users.sort_by_key(|user| user.user_id);
        WsServerMsg::PresenceSnapshot { users }
    }

    pub fn broadcast_presence(&self) {
        let viewers: Vec<i64> = self.online_users.iter().map(|entry| *entry.key()).collect();
        for viewer in viewers {
            self.send(Scope::Users(vec![viewer]), None, &self.presence_msg(viewer));
        }
    }

    fn voice_room_msg(&self, room: &str) -> WsServerMsg {
        let participants = self
            .voice_rooms
            .get(room)
            .map(|m| m.iter().map(|e| e.value().clone()).collect())
            .unwrap_or_default();
        WsServerMsg::VoiceState {
            room: room.to_string(),
            participants,
        }
    }

    pub fn broadcast_voice_room(&self, room: &str) {
        let watchers = self.room_watchers.get(room).map(|w| w.clone());
        let msg = self.voice_room_msg(room);
        if let Some(ids) = watchers.filter(|v| !v.is_empty()) {
            self.send(Scope::Users(ids), None, &msg);
        } else {
            self.send(Scope::Room(room.to_string()), None, &msg);
        }
    }

    /// Removes `user_id` from their active voice room. If the room becomes empty,
    /// returns the completed `CallMeta` so a summary notification can be posted in the DM.
    pub fn leave_voice(&self, user_id: i64) -> Option<CallMeta> {
        let (_, room) = self.user_rooms.remove(&user_id)?;
        let (was_sharing, remaining) = self
            .voice_rooms
            .get(&room)
            .map(|m| {
                let sharing = m.remove(&user_id).is_some_and(|(_, p)| p.sharing_screen);
                (sharing, m.len())
            })
            .unwrap_or((false, 0));
        if was_sharing {
            self.send(
                Scope::Room(room.clone()),
                None,
                &WsServerMsg::ScreenShareStopped {
                    room: room.clone(),
                    from_user_id: user_id,
                },
            );
        }
        self.broadcast_voice_room(&room);
        if remaining == 0 {
            self.room_watchers.remove(&room);
            self.call_meta.remove(&room).map(|(_, meta)| meta)
        } else {
            None
        }
    }
}

async fn post_call_ended_log(state: &AppState, meta: CallMeta) {
    let Some(scope) = channel_scope(state, meta.starter_user_id, meta.channel_id).await else {
        return;
    };
    let content = if meta.peak_participants >= 2 {
        let secs = (auth::unix_now() - meta.started_at).max(1);
        format!("[[call:ended:{:02}:{:02}]]", secs / 60, secs % 60)
    } else {
        "[[call:missed]]".to_string()
    };
    if let Ok(saved) = db::insert_message(
        &state.db,
        meta.channel_id,
        meta.starter_user_id,
        &meta.starter_username,
        &content,
        None,
        None,
    )
    .await
    {
        state
            .hub
            .send(scope, None, &WsServerMsg::NewMessage { message: saved });
    }
}

#[derive(Deserialize)]
pub struct WsQuery {
    #[serde(default)]
    pub ticket: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
}

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<WsQuery>,
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let claims = if let Some(ticket_id) = query.ticket.as_deref().filter(|s| !s.is_empty()) {
        let Some((_, entry)) = state.ws_tickets.remove(ticket_id) else {
            return Err((StatusCode::UNAUTHORIZED, "invalid or expired ws ticket".to_string()));
        };
        if entry.expires_at < auth::unix_now() {
            return Err((StatusCode::UNAUTHORIZED, "expired ws ticket".to_string()));
        }
        entry.claims
    } else if let Some(token) = query.token.as_deref().filter(|s| !s.is_empty()) {
        auth::verify_jwt(&state.jwt_secret, token)
            .map_err(|_| (StatusCode::UNAUTHORIZED, "invalid ws token".to_string()))?
    } else {
        return Err((StatusCode::UNAUTHORIZED, "missing ws ticket".to_string()));
    };

    auth::verify_ip_binding(&claims, &headers, Some(peer), &state.jwt_secret)?;
    if state.revoked_users.contains_key(&claims.sub) {
        return Err((StatusCode::UNAUTHORIZED, "account no longer exists".to_string()));
    }
    match db::user_exists(&state.db, claims.sub).await {
        Ok(true) => {}
        Ok(false) => {
            state.revoked_users.insert(claims.sub, auth::unix_now());
            return Err((StatusCode::UNAUTHORIZED, "account no longer exists".to_string()));
        }
        Err(e) => {
            tracing::warn!("ws user check failed: {e}");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error".to_string(),
            ));
        }
    }

    Ok(ws
        .max_message_size(4 * 1024 * 1024)
        .on_upgrade(move |socket| handle_socket(socket, state, claims)))
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>, claims: auth::Claims) {
    let user_id = claims.sub;
    let username = claims.username.clone();
    let hub = &state.hub;

    let (mut sender, mut receiver) = socket.split();
    let mut rx = hub.tx.subscribe();

    hub.online_users.insert(
        user_id,
        OnlineUser {
            user_id,
            username: username.clone(),
            status: PresenceStatus::Online,
        },
    );

    // Refresh the privacy cache on connect, then send a personalized snapshot.
    if let Ok(ids) = db::accepted_friend_ids(&state.db, user_id).await {
        hub.refresh_friends(user_id, ids);
    }

    let mut initial = vec![hub.presence_msg(user_id)];
    // Send active call states for any of this user's DMs/groups so they see friends already in a call.
    let mut sent_rooms: Vec<String> = Vec::new();
    if let Some(room) = hub.user_rooms.get(&user_id).map(|entry| entry.clone()) {
        if hub.voice_rooms.contains_key(room.as_str()) {
            initial.push(hub.voice_room_msg(&room));
            sent_rooms.push(room);
        }
    }
    if let Ok(channels) = db::list_channels_for_user(&state.db, user_id).await {
        for ch in channels {
            let room = format!("channel:{}", ch.id);
            if sent_rooms.contains(&room) {
                continue;
            }
            let active = hub
                .voice_rooms
                .get(&room)
                .is_some_and(|m| !m.is_empty());
            if active {
                initial.push(hub.voice_room_msg(&room));
                sent_rooms.push(room);
            }
        }
    }
    for msg in initial {
        if let Ok(json) = serde_json::to_string(&msg) {
            if sender.send(Message::Text(json.into())).await.is_err() {
                hub.online_users.remove(&user_id);
                return;
            }
        }
    }
    hub.broadcast_presence();

    let state_for_send = state.clone();
    let send_task = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(relay) => {
                    if state_for_send.revoked_users.contains_key(&user_id) {
                        break;
                    }
                    if !state_for_send.hub.should_deliver(&relay, user_id) {
                        continue;
                    }
                    if sender
                        .send(Message::Text(relay.json.clone().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                // Slow client: skip dropped frames instead of disconnecting.
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        if state.revoked_users.contains_key(&user_id) {
            break;
        }
        let text = match msg {
            Message::Text(t) => t,
            Message::Close(_) => break,
            _ => continue,
        };
        let Ok(client_msg) = serde_json::from_str::<WsClientMsg>(&text) else {
            continue;
        };
        handle_client_msg(&state, user_id, &username, client_msg).await;
    }

    send_task.abort();
    if let Some(ended) = hub.leave_voice(user_id) {
        post_call_ended_log(&state, ended).await;
    }
    hub.online_users.remove(&user_id);
    hub.broadcast_presence();
}

/// Resolves the relay `Scope` for a channel if `user_id` is authorized to
/// access it (accepted friends for DMs, active member for groups).
pub async fn channel_scope(state: &AppState, user_id: i64, channel_id: i64) -> Option<Scope> {
    let channel = db::get_channel(&state.db, channel_id).await.ok()??;
    match channel.kind.as_str() {
        "dm" => {
            let (a, b) = db::dm_members(&channel.name)?;
            if a != user_id && b != user_id {
                return None;
            }
            match db::are_friends(&state.db, a, b).await {
                Ok(true) => Some(Scope::Users(vec![a, b])),
                _ => None,
            }
        }
        "group" => match db::is_channel_member(&state.db, channel.id, user_id).await {
            Ok(true) => db::channel_member_ids(&state.db, channel.id)
                .await
                .ok()
                .map(Scope::Users),
            _ => None,
        },
        _ => None,
    }
}

async fn handle_client_msg(state: &Arc<AppState>, user_id: i64, username: &str, msg: WsClientMsg) {
    let hub = &state.hub;
    match msg {
        WsClientMsg::SendMessage {
            channel_id,
            content,
            reply_to_id,
            image_id,
        } => {
            let trimmed = content.trim();
            let Some(scope) = channel_scope(state, user_id, channel_id).await else {
                return;
            };

            // Images are referenced by an opaque id issued by `/api/images`, so
            // clients can never inject arbitrary URLs (tracking pixels/phishing).
            let image = match image_id.as_deref() {
                Some(id) => match db::take_image_upload(&state.db, user_id, id).await {
                    Ok(Some(image)) => Some(image),
                    Ok(None) => {
                        tracing::warn!("rejected message with unknown/used image id {id}");
                        return;
                    }
                    Err(e) => {
                        tracing::warn!("image upload lookup failed: {e}");
                        return;
                    }
                },
                None => None,
            };

            if (trimmed.is_empty() && image.is_none()) || trimmed.len() > 4000 {
                return;
            }

            match db::insert_message(
                &state.db,
                channel_id,
                user_id,
                username,
                trimmed,
                reply_to_id,
                image.as_ref(),
            )
            .await
            {
                Ok(saved) => {
                    if let Some(id) = image_id.as_deref() {
                        if let Err(e) = db::mark_image_upload_used(&state.db, id, saved.id).await {
                            tracing::warn!("could not mark image upload used: {e}");
                        }
                    }
                    hub.send(scope, None, &WsServerMsg::NewMessage { message: saved })
                }
                Err(e) => tracing::warn!("message insert failed: {e}"),
            }
        }
        WsClientMsg::ToggleReaction {
            channel_id,
            message_id,
            emoji,
        } => {
            let emoji = emoji.trim();
            if emoji.is_empty() || emoji.len() > 32 {
                return;
            }
            let Some(scope) = channel_scope(state, user_id, channel_id).await else {
                return;
            };
            match db::toggle_reaction(&state.db, message_id, channel_id, user_id, emoji).await {
                Ok(Some(added)) => hub.send(
                    scope,
                    None,
                    &WsServerMsg::ReactionUpdated {
                        channel_id,
                        message_id,
                        emoji: emoji.to_string(),
                        user_id,
                        added,
                    },
                ),
                Ok(None) => return,
                Err(e) => tracing::warn!("toggle reaction failed: {e}"),
            }
        }
        WsClientMsg::Typing { channel_id } => {
            let Some(scope) = channel_scope(state, user_id, channel_id).await else {
                return;
            };
            hub.send(
                scope,
                Some(user_id),
                &WsServerMsg::Typing {
                    channel_id,
                    user_id,
                    username: username.to_string(),
                },
            );
        }
        WsClientMsg::SetPresence { status } => {
            hub.online_users.insert(
                user_id,
                OnlineUser {
                    user_id,
                    username: username.to_string(),
                    status,
                },
            );
            hub.broadcast_presence();
        }
        WsClientMsg::JoinVoice { room } => {
            let channel_id: Option<i64> = room
                .strip_prefix("channel:")
                .and_then(|value| value.parse::<i64>().ok())
                .or_else(|| {
                    room.strip_prefix("dm-channel:")
                        .and_then(|value| value.parse::<i64>().ok())
                });
            let mut notify_peer: Option<i64> = None;
            let mut watcher_ids: Vec<i64> = vec![user_id];
            let room = if let Some(channel_id) = channel_id {
                let channel = match db::get_channel(&state.db, channel_id).await {
                    Ok(Some(channel)) => channel,
                    _ => return,
                };
                match channel.kind.as_str() {
                    "dm" => {
                        let Some((a, b)) = db::dm_members(&channel.name) else {
                            return;
                        };
                        if a != user_id && b != user_id {
                            return;
                        }
                        match db::are_friends(&state.db, a, b).await {
                            Ok(true) => {
                                notify_peer = Some(if a == user_id { b } else { a });
                                watcher_ids = vec![a, b];
                            }
                            _ => return,
                        }
                    }
                    "group" => match db::is_channel_member(&state.db, channel_id, user_id).await {
                        Ok(true) => {
                            if let Ok(mids) = db::channel_member_ids(&state.db, channel_id).await {
                                watcher_ids = mids;
                            }
                        }
                        _ => return,
                    },
                    _ => return,
                }
                format!("channel:{channel_id}")
            } else {
                return;
            };
            if !hub.voice_rooms.contains_key(&room) {
                hub.voice_rooms.insert(room.clone(), DashMap::new());
            }
            if let Some(ended) = hub.leave_voice(user_id) {
                post_call_ended_log(state, ended).await;
            }
            hub.room_watchers.insert(room.clone(), watcher_ids);
            let (was_empty, new_count) = if let Some(members) = hub.voice_rooms.get(&room) {
                let empty = members.is_empty();
                members.insert(
                    user_id,
                    VoiceParticipant {
                        user_id,
                        username: username.to_string(),
                        muted: false,
                        deafened: false,
                        speaking: false,
                        sharing_screen: false,
                    },
                );
                (empty, members.len())
            } else {
                (false, 0)
            };
            hub.user_rooms.insert(user_id, room.clone());
            if let Some(ch_id) = channel_id {
                if was_empty {
                    hub.call_meta.insert(
                        room.clone(),
                        CallMeta {
                            channel_id: ch_id,
                            starter_user_id: user_id,
                            starter_username: username.to_string(),
                            started_at: auth::unix_now(),
                            peak_participants: new_count.max(1),
                        },
                    );
                    if let Some(scope) = channel_scope(state, user_id, ch_id).await {
                        if let Ok(saved) = db::insert_message(
                            &state.db,
                            ch_id,
                            user_id,
                            username,
                            "[[call:started]]",
                            None,
                            None,
                        )
                        .await
                        {
                            hub.send(scope, None, &WsServerMsg::NewMessage { message: saved });
                        }
                    }
                } else if let Some(mut meta) = hub.call_meta.get_mut(&room) {
                    meta.peak_participants = meta.peak_participants.max(new_count);
                }
            }
            hub.broadcast_voice_room(&room);
            // Ring the DM peer if they aren't in the call yet so they get an incoming call alert.
            if let Some(peer_id) = notify_peer {
                let peer_in_room = hub
                    .user_rooms
                    .get(&peer_id)
                    .is_some_and(|r| r.as_str() == room);
                if !peer_in_room {
                    hub.send(
                        Scope::Users(vec![peer_id]),
                        None,
                        &hub.voice_room_msg(&room),
                    );
                }
            }
        }
        WsClientMsg::LeaveVoice => {
            if let Some(ended) = hub.leave_voice(user_id) {
                post_call_ended_log(state, ended).await;
            }
        }
        WsClientMsg::SetVoiceState {
            muted,
            deafened,
            speaking,
        } => {
            let Some(room) = hub.user_rooms.get(&user_id).map(|r| r.clone()) else {
                return;
            };
            let mut changed = false;
            if let Some(members) = hub.voice_rooms.get(&room) {
                if let Some(mut p) = members.get_mut(&user_id) {
                    let speaking = speaking && !muted;
                    changed = p.muted != muted || p.deafened != deafened || p.speaking != speaking;
                    p.muted = muted;
                    p.deafened = deafened;
                    p.speaking = speaking;
                }
            }
            if changed {
                hub.broadcast_voice_room(&room);
            }
        }
        WsClientMsg::VoicePacket { opus_b64, .. } => {
            // Always relay into the sender's ACTUAL room (ignore client-supplied room).
            let Some(room) = hub.user_rooms.get(&user_id).map(|r| r.clone()) else {
                return;
            };
            if opus_b64.len() > MAX_VOICE_B64 {
                return;
            }
            hub.send(
                Scope::Room(room.clone()),
                Some(user_id),
                &WsServerMsg::VoicePacket {
                    room,
                    from_user_id: user_id,
                    opus_b64,
                },
            );
        }
        WsClientMsg::SetScreenShare { active, .. } => {
            let Some(room) = hub.user_rooms.get(&user_id).map(|r| r.clone()) else {
                return;
            };
            if let Some(members) = hub.voice_rooms.get(&room) {
                if let Some(mut p) = members.get_mut(&user_id) {
                    p.sharing_screen = active;
                }
            }
            if !active {
                hub.send(
                    Scope::Room(room.clone()),
                    None,
                    &WsServerMsg::ScreenShareStopped {
                        room: room.clone(),
                        from_user_id: user_id,
                    },
                );
            }
            hub.broadcast_voice_room(&room);
        }
        WsClientMsg::ScreenFrame {
            width,
            height,
            jpeg_b64,
            ..
        } => {
            let Some(room) = hub.user_rooms.get(&user_id).map(|r| r.clone()) else {
                return;
            };
            if jpeg_b64.len() > MAX_FRAME_B64 || width > 1920 || height > 1080 {
                return;
            }
            hub.send(
                Scope::Room(room.clone()),
                Some(user_id),
                &WsServerMsg::ScreenFrame {
                    room,
                    from_user_id: user_id,
                    from_username: username.to_string(),
                    width,
                    height,
                    jpeg_b64,
                },
            );
        }
        // Keepalive only: intentional no-op so idle hosts stay awake.
        WsClientMsg::Ping => {}
    }
}

#[cfg(test)]
mod tests {
    use skypeline_shared::{MessageDto, WsClientMsg, WsServerMsg};

    #[test]
    fn message_dto_deserializes_without_edited_at() {
        let json = r#"{
            "id": 1,
            "channel_id": 2,
            "user_id": 3,
            "username": "alice",
            "content": "hello",
            "created_at": 1700000000
        }"#;
        let dto: MessageDto = serde_json::from_str(json).expect("deserialize MessageDto");
        assert_eq!(dto.edited_at, None);
        assert_eq!(dto.content, "hello");
    }

    #[test]
    fn ws_protocol_round_trip_new_variants() {
        let client_msg = WsClientMsg::Typing { channel_id: 42 };
        let raw = serde_json::to_string(&client_msg).expect("serialize WsClientMsg");
        match serde_json::from_str::<WsClientMsg>(&raw).expect("deserialize WsClientMsg") {
            WsClientMsg::Typing { channel_id } => assert_eq!(channel_id, 42),
            other => panic!("unexpected variant: {other:?}"),
        }

        let server_msg = WsServerMsg::MessageEdited {
            channel_id: 42,
            message_id: 99,
            content: "updated".into(),
            edited_at: 1700000100,
        };
        let raw = serde_json::to_string(&server_msg).expect("serialize WsServerMsg");
        match serde_json::from_str::<WsServerMsg>(&raw).expect("deserialize WsServerMsg") {
            WsServerMsg::MessageEdited {
                channel_id,
                message_id,
                content,
                edited_at,
            } => {
                assert_eq!(channel_id, 42);
                assert_eq!(message_id, 99);
                assert_eq!(content, "updated");
                assert_eq!(edited_at, 1700000100);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }
}

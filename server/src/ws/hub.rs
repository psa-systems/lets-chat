use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use dashmap::DashMap;
use tokio::sync::broadcast;

use crate::ws::events::ChatEvent;

/// One pending DM call. Held in `Hub::ringing` keyed by DM `room_id` so a
/// glare-resolution decision is identical for every connection of both peers,
/// regardless of which page each one is on. Cleared on accept/reject/cancel/
/// hangup or by the 60s timeout task spawned alongside the slot.
#[derive(Debug, Clone)]
pub struct RingingSlot {
    pub caller_id: String,
    pub from_name: String,
    /// The invite payload (`"audio"` or `"video"`) - replayed verbatim if a
    /// glare loser has to be re-delivered the winner's invite.
    pub payload: Option<String>,
    pub started: Instant,
}

/// Outcome of `Hub::try_start_ringing`. Lets the caller decide whether to
/// relay the new invite, drop it, or replay the existing winner's invite
/// back to the second caller (the glare loser).
pub enum RingingResult {
    /// Slot was vacant and we now own it.
    Started,
    /// Same caller already has the slot - drop the duplicate.
    DuplicateSelf,
    /// The peer is already calling us. The new invite must NOT be relayed;
    /// the existing winner's invite should be replayed to the second caller
    /// so their UI flips from outgoing to incoming.
    Glare {
        winner_id: String,
        from_name: String,
        payload: Option<String>,
    },
}

/// How long a ringing slot is allowed to live before the server gives up and
/// clears it. Caps damage when a client dies mid-call without sending the
/// terminating signal that would normally release the slot.
const RINGING_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Unique identifier for a WebSocket connection.
pub type ConnId = u64;

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_conn_id() -> ConnId {
    NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed)
}

/// A connected user's handle.
struct Connection {
    user_id: String,
    username: String,
    tx: broadcast::Sender<ChatEvent>,
}

/// Global hub managing room subscriptions and event fan-out.
pub struct Hub {
    /// conn_id -> Connection
    connections: DashMap<ConnId, Connection>,
    /// room_id -> set of conn_ids subscribed
    rooms: DashMap<i64, HashSet<ConnId>>,
    /// typed topic string ("enclave:5", "user:abc", "admin") -> set of
    /// conn_ids subscribed. Parallel to `rooms` so room fan-out is unchanged;
    /// this carries the non-room live-update channels. Subscription is
    /// authorized per topic kind at subscribe time (see ws.rs).
    topics: DashMap<String, HashSet<ConnId>>,
    /// user_id -> set of conn_ids (a user may have multiple tabs)
    user_conns: DashMap<String, HashSet<ConnId>>,
    /// (room_id, user_id) -> last typing Instant (ephemeral, no DB)
    typing: DashMap<(i64, String), std::time::Instant>,
    /// (room_id, parent_id, user_id) -> last typing Instant for thread typing.
    /// Kept separate from `typing` so room-composer typing and thread-composer
    /// typing don't bleed into each other's UI surfaces.
    thread_typing: DashMap<(i64, i64, String), std::time::Instant>,
    /// (room_id, user_id) -> last "editing the wiki" Instant. Ephemeral
    /// presence like `typing` (no DB); drives the "X is editing the wiki" banner
    /// on the room About page. This is the presence-only slice of live wiki
    /// co-editing - true concurrent editing (CRDT/OT) is deferred.
    wiki_editing: DashMap<(i64, String), std::time::Instant>,
    /// room_id -> conn_ids currently joined to that enclave voice channel.
    /// Ephemeral presence, like `typing` - never persisted to the DB.
    voice_rooms: DashMap<i64, HashSet<ConnId>>,
    /// conn_id -> the voice channel it joined, for O(1) cleanup on leave or
    /// disconnect. A connection is in at most one voice channel.
    voice_conn: DashMap<ConnId, i64>,
    /// room_id -> the `voice_calls` row the room's current huddle
    /// opened, so the leave that empties it closes that exact call.
    voice_calls: DashMap<i64, i64>,
    /// DM `room_id` -> the single pending 1:1 call. Holds the caller's id so
    /// a second simultaneous invite for the same DM (the classic SIP "glare"
    /// race) is resolved server-side: the first invite wins, the second is
    /// converted into an incoming UI for its sender by replaying the winner.
    ringing: DashMap<i64, RingingSlot>,
    /// ephemeral "stage" control-plane state per room (speaker/listener
    /// roles + raised hands). Keyed by `room_id`; participants are keyed by
    /// user_id (a person is on stage regardless of how many tabs they have).
    /// No media here - the audio transport lands in the SFU follow-up.
    stages: DashMap<i64, StageState>,
    /// room_id -> user_ids currently announcing a live screen share in
    /// that huddle/voice channel. Ephemeral like `voice_rooms` - fed by the
    /// `voice_screen` frame, cleared on the matching `sharing: false`, on
    /// voice-leave, and on disconnect. The huddle remote-control relay uses it
    /// to route a control request to the sharer, so it is authoritative enough
    /// to fail closed on: an empty or ambiguous set refuses the request.
    voice_screens: DashMap<i64, HashSet<String>>,
    /// room_id -> user_ids with a raised hand, in RAISE ORDER (the
    /// speaking queue). Ephemeral like `voice_screens` - set by the `voice_hand`
    /// frame, cleared on lower, on moderator lower / lower-all, on voice-leave,
    /// and on disconnect. A Vec (not a set) so the order who-raised-first is the
    /// host's queue.
    voice_hands: DashMap<i64, Vec<String>>,
    /// room_id -> the user_ids a host has force-muted for the whole
    /// call. Ephemeral like `voice_hands`: set by `voice_force_mute` (moderator
    /// only), cleared on `voice_force_unmute`, and on the target's voice-leave /
    /// disconnect so a fresh rejoin is not stale. Mesh has no server media, so
    /// this flag drives client enforcement (every receiver silences the target)
    /// rather than a server-side track stop; a joiner is seeded from it.
    voice_force_muted: DashMap<i64, Vec<String>>,
    /// room_id -> the single pending remote-control request for that
    /// huddle (requester waiting on the sharer's Allow/Deny). One slot per
    /// room, never a queue: a second request while one is pending is refused
    /// as busy. Entries expire after [`CONTROL_PENDING_TTL`] so an abandoned
    /// prompt (sharer closed the tab mid-prompt) cannot wedge the room.
    control_pending: DashMap<i64, ControlPending>,
    /// room_id -> the open transcript session whose server-side
    /// transcription AGENT is live. Set when the agent dispatch
    /// succeeds, cleared when the session finalizes. Present clients learn of it
    /// through the TranscriptAgentActive broadcast; late joiners read it via
    /// GET .../transcript/active. Either way they suppress their own per-client
    /// clip capture, since the agent already transcribes every track (without it
    /// the browser and the agent both run whisper on the same speaker).
    transcript_agents: DashMap<i64, i64>,
    /// room_id -> the transcript_id of the session currently open for
    /// that room (`None` once it has finalized), set when a session starts and
    /// cleared (or advanced to the next session) when it finalizes.
    /// `set_transcript_agent` checks this before writing so a dispatch
    /// confirmation that resolves after its own session already ended - and
    /// after a later session has opened in the same room - cannot stamp
    /// `transcript_agents` with a transcript id that no longer owns the room.
    /// A room absent from this map (never routed through `start`) is untracked
    /// rather than closed, so it is not guarded; every real call always calls
    /// `set_open_transcript` before a dispatch can be confirmed.
    open_transcripts: DashMap<i64, Option<i64>>,
    /// transcript_id -> (user_id -> resolved display label), scoped to
    /// one call session so a speaker's label is looked up at most once per
    /// session instead of once per live caption. Cleared when the session
    /// finalizes (mirrors `transcript_agents`'s lifetime).
    speaker_labels: DashMap<i64, HashMap<String, String>>,
    /// (room_id, user_id) -> (remembered queue index, hold expiry)
    /// for a hand that was raised when its owner's last connection dropped.
    /// `handle_voice_leave` populates this instead of lowering the hand
    /// outright on a `"dropped"` departure; a reconnect within
    /// [`VOICE_HAND_HOLD_GRACE`] restores the hand at that index via
    /// `restore_or_raise_voice_hand` rather than appending to the back of the
    /// queue. Absent on an explicit `"left"` departure, which lowers the hand
    /// immediately with no grace window.
    voice_hand_holds: DashMap<(i64, String), (usize, Instant)>,
}

/// How long a dropped connection's raised-hand queue position is
/// held before it is actually lowered, giving a reconnect (mobile network
/// handoff, Wi-Fi blip, backgrounded tab) time to restore it in place. Matches
/// the reconnect gap the mic/screen re-assertion on `htmx:wsOpen` already assumes.
pub const VOICE_HAND_HOLD_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// one pending huddle control request (see `Hub::control_pending`).
struct ControlPending {
    requester_id: String,
    /// the sharer this request was aimed at, so the slot can be
    /// released precisely when THAT sharer stops sharing, not merely when the
    /// room has no sharers left.
    sharer_id: String,
    at: std::time::Instant,
}

/// how long a pending control request stays claimable. Longer than the
/// client's ~12s request timeout and ~30s prompt auto-deny, so the server slot
/// outlives every legitimate answer window but still self-clears.
const CONTROL_PENDING_TTL: std::time::Duration = std::time::Duration::from_secs(45);

/// the live roster of one stage room. `participants` is everyone on the
/// stage (speakers + listeners); `speakers` is the subset granted the floor;
/// `hands` is listeners who requested to speak.
#[derive(Default, Clone)]
pub struct StageState {
    pub participants: HashSet<String>,
    pub speakers: HashSet<String>,
    pub hands: HashSet<String>,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    pub fn new() -> Self {
        Self {
            connections: DashMap::new(),
            rooms: DashMap::new(),
            topics: DashMap::new(),
            user_conns: DashMap::new(),
            typing: DashMap::new(),
            thread_typing: DashMap::new(),
            wiki_editing: DashMap::new(),
            voice_rooms: DashMap::new(),
            voice_conn: DashMap::new(),
            voice_calls: DashMap::new(),
            ringing: DashMap::new(),
            stages: DashMap::new(),
            voice_screens: DashMap::new(),
            voice_hands: DashMap::new(),
            voice_force_muted: DashMap::new(),
            control_pending: DashMap::new(),
            transcript_agents: DashMap::new(),
            open_transcripts: DashMap::new(),
            speaker_labels: DashMap::new(),
            voice_hand_holds: DashMap::new(),
        }
    }

    /// Try to claim the per-DM ringing slot for `room_id` on behalf of
    /// `caller_id`. Returns one of:
    ///
    /// - `Started`: slot was vacant; the caller now owns it. The caller
    ///   should relay the invite to the peer.
    /// - `DuplicateSelf`: the same user already holds the slot (a retry, or
    ///   a second tab inviting at the same time). Drop the new invite.
    /// - `Glare { winner_id, .. }`: the peer is already ringing us; the new
    ///   invite must not be relayed. Replay the stored invite (the fields
    ///   returned here) back to the new caller so its UI flips to incoming.
    pub fn try_start_ringing(
        self: &Arc<Self>,
        room_id: i64,
        caller_id: &str,
        from_name: &str,
        payload: Option<String>,
    ) -> RingingResult {
        use dashmap::mapref::entry::Entry;
        match self.ringing.entry(room_id) {
            Entry::Occupied(slot) => {
                let existing = slot.get();
                // A stale slot whose lifetime has passed gets evicted in place
                // so a fresh invite from either party can claim it. Mirrors
                // what the spawned timeout task would have done shortly.
                if existing.started.elapsed() >= RINGING_TTL {
                    slot.remove();
                    let new_slot = RingingSlot {
                        caller_id: caller_id.to_string(),
                        from_name: from_name.to_string(),
                        payload,
                        started: Instant::now(),
                    };
                    self.ringing.insert(room_id, new_slot);
                    self.spawn_ringing_ttl(room_id);
                    return RingingResult::Started;
                }
                if existing.caller_id == caller_id {
                    return RingingResult::DuplicateSelf;
                }
                RingingResult::Glare {
                    winner_id: existing.caller_id.clone(),
                    from_name: existing.from_name.clone(),
                    payload: existing.payload.clone(),
                }
            }
            Entry::Vacant(slot) => {
                slot.insert(RingingSlot {
                    caller_id: caller_id.to_string(),
                    from_name: from_name.to_string(),
                    payload,
                    started: Instant::now(),
                });
                self.spawn_ringing_ttl(room_id);
                RingingResult::Started
            }
        }
    }

    /// Release the ringing slot for `room_id`. Called when either party
    /// emits a terminating signal (`accept`/`reject`/`cancel`/`hangup`) so
    /// the next invite for that DM can claim a fresh slot immediately.
    pub fn clear_ringing(&self, room_id: i64) {
        self.ringing.remove(&room_id);
    }

    /// Spawn a one-shot task that evicts the ringing slot for `room_id`
    /// after `RINGING_TTL`, but only if the slot still matches the moment
    /// this task was spawned (so a quick clear+reclaim does not orphan a
    /// kill-switch from an earlier call).
    fn spawn_ringing_ttl(self: &Arc<Self>, room_id: i64) {
        let hub = self.clone();
        let started_at = self
            .ringing
            .get(&room_id)
            .map(|s| s.started)
            .unwrap_or_else(Instant::now);
        tokio::spawn(async move {
            tokio::time::sleep(RINGING_TTL).await;
            if let Some(slot) = hub.ringing.get(&room_id) {
                if slot.started == started_at {
                    drop(slot);
                    hub.ringing.remove(&room_id);
                }
            }
        });
    }

    /// Join `conn_id` to voice channel `room_id`. Returns the
    /// `(user_id, username)` of every connection already in the channel so
    /// the joiner can open a peer connection to each. A connection may be in
    /// at most one voice channel; any prior membership is dropped silently.
    pub fn voice_join(&self, conn_id: ConnId, room_id: i64) -> Vec<(String, String)> {
        if let Some((_, old)) = self.voice_conn.remove(&conn_id) {
            if let Some(mut set) = self.voice_rooms.get_mut(&old) {
                set.remove(&conn_id);
            }
        }
        let existing: Vec<(String, String)> = self
            .voice_rooms
            .get(&room_id)
            .map(|set| {
                set.iter()
                    .filter_map(|c| {
                        self.connections
                            .get(c)
                            .map(|conn| (conn.user_id.clone(), conn.username.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.voice_rooms.entry(room_id).or_default().insert(conn_id);
        self.voice_conn.insert(conn_id, room_id);
        existing
    }

    /// Remove `conn_id` from whatever voice channel it was in. Returns
    /// `(room_id, user_id, username)` when it was in one so the caller can
    /// broadcast a `VoiceLeft`. Must be called while the connection still
    /// exists in `connections` - i.e. before `disconnect`.
    pub fn voice_leave(&self, conn_id: ConnId) -> Option<(i64, String, String)> {
        let (_, room_id) = self.voice_conn.remove(&conn_id)?;
        if let Some(mut set) = self.voice_rooms.get_mut(&room_id) {
            set.remove(&conn_id);
        }
        self.voice_rooms
            .remove_if(&room_id, |_, set| set.is_empty());
        let conn = self.connections.get(&conn_id)?;
        Some((room_id, conn.user_id.clone(), conn.username.clone()))
    }

    /// record the call `room_id`'s huddle opened.
    pub fn set_voice_call(&self, room_id: i64, call_id: i64) {
        self.voice_calls.insert(room_id, call_id);
    }

    /// remove and return the call recorded for `room_id`, if any.
    pub fn take_voice_call(&self, room_id: i64) -> Option<i64> {
        self.voice_calls.remove(&room_id).map(|(_, id)| id)
    }

    /// The deduped user_ids currently in voice channel `room_id`.
    pub fn voice_room_users(&self, room_id: i64) -> Vec<String> {
        let mut seen = HashSet::new();
        self.voice_rooms
            .get(&room_id)
            .map(|set| {
                set.iter()
                    .filter_map(|c| self.connections.get(c).map(|conn| conn.user_id.clone()))
                    .filter(|uid| seen.insert(uid.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The voice (huddle) and stage room ids `user_id` currently occupies, read
    /// without mutating so a ban can name the LiveKit rooms to evict them from.
    pub fn media_rooms_of_user(&self, user_id: &str) -> (Vec<i64>, Vec<i64>) {
        let voice = self
            .voice_rooms
            .iter()
            .filter(|e| {
                e.value().iter().any(|c| {
                    self.connections
                        .get(c)
                        .is_some_and(|conn| conn.user_id == user_id)
                })
            })
            .map(|e| *e.key())
            .collect();
        let stage = self
            .stages
            .iter()
            .filter(|s| s.participants.contains(user_id))
            .map(|s| *s.key())
            .collect();
        (voice, stage)
    }

    /// True when `conn_id` is currently joined to voice channel `room_id`.
    pub fn is_in_voice_room(&self, conn_id: ConnId, room_id: i64) -> bool {
        self.voice_conn
            .get(&conn_id)
            .map(|r| *r == room_id)
            .unwrap_or(false)
    }

    // ---- huddle remote-control state ---------------------------

    /// Record (or clear) `user_id`'s screen-share announcement for `room_id`.
    pub fn set_voice_screen(&self, room_id: i64, user_id: &str, sharing: bool) {
        if sharing {
            self.voice_screens
                .entry(room_id)
                .or_default()
                .insert(user_id.to_string());
        } else {
            if let Some(mut set) = self.voice_screens.get_mut(&room_id) {
                set.remove(user_id);
            }
            self.voice_screens
                .remove_if(&room_id, |_, set| set.is_empty());
        }
    }

    /// The user_ids currently announcing a screen share in `room_id`.
    pub fn voice_screen_sharers(&self, room_id: i64) -> Vec<String> {
        self.voice_screens
            .get(&room_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// raise or lower `user_id`'s hand in `room_id`. Returns true when
    /// the state actually changed (so the caller only broadcasts a real toggle,
    /// not a no-op re-raise). Raising appends to the end of the queue; it never
    /// reorders an already-raised hand.
    pub fn set_voice_hand(&self, room_id: i64, user_id: &str, raised: bool) -> bool {
        if raised {
            let mut q = self.voice_hands.entry(room_id).or_default();
            if q.iter().any(|u| u == user_id) {
                return false;
            }
            q.push(user_id.to_string());
            true
        } else {
            let mut changed = false;
            if let Some(mut q) = self.voice_hands.get_mut(&room_id) {
                let before = q.len();
                q.retain(|u| u != user_id);
                changed = q.len() != before;
            }
            self.voice_hands.remove_if(&room_id, |_, q| q.is_empty());
            changed
        }
    }

    /// lower every raised hand in `room_id` (moderator "lower all").
    /// Returns the user_ids whose hands were lowered, so the caller can announce
    /// each one. Also clears any mid-grace-window holds for the room, so a
    /// user dropped (but not yet expired) at the moment of a lower-all
    /// cannot restore their hand on a later reconnect.
    pub fn clear_voice_hands(&self, room_id: i64) -> Vec<String> {
        let mut lowered = self
            .voice_hands
            .get(&room_id)
            .map(|q| q.clone())
            .unwrap_or_default();
        self.voice_hands.remove(&room_id);
        let held: Vec<String> = self
            .voice_hand_holds
            .iter()
            .filter(|e| e.key().0 == room_id)
            .map(|e| e.key().1.clone())
            .collect();
        for user_id in &held {
            self.voice_hand_holds.remove(&(room_id, user_id.clone()));
        }
        lowered.extend(held);
        lowered
    }

    /// the user_ids with a raised hand in `room_id`, in raise order.
    pub fn voice_hands(&self, room_id: i64) -> Vec<String> {
        self.voice_hands
            .get(&room_id)
            .map(|q| q.clone())
            .unwrap_or_default()
    }

    /// set (or clear) a host force-mute for `user_id` in `room_id`.
    /// Returns whether the state actually changed, so the caller only
    /// broadcasts a real toggle (not a no-op re-mute of someone already muted).
    pub fn set_voice_force_mute(&self, room_id: i64, user_id: &str, muted: bool) -> bool {
        if muted {
            let mut set = self.voice_force_muted.entry(room_id).or_default();
            if set.iter().any(|u| u == user_id) {
                return false;
            }
            set.push(user_id.to_string());
            true
        } else {
            let mut changed = false;
            if let Some(mut set) = self.voice_force_muted.get_mut(&room_id) {
                let before = set.len();
                set.retain(|u| u != user_id);
                changed = set.len() != before;
            }
            self.voice_force_muted
                .remove_if(&room_id, |_, s| s.is_empty());
            changed
        }
    }

    /// the user_ids a host has force-muted in `room_id`, so a joiner
    /// can be seeded with the current state (the same way a joiner is seeded
    /// with the raised-hands queue).
    pub fn voice_force_muted(&self, room_id: i64) -> Vec<String> {
        self.voice_force_muted
            .get(&room_id)
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// `user_id`'s last connection in `room_id` just dropped. If
    /// their hand was raised, remove it from the queue and remember its index
    /// under a grace-window hold instead of broadcasting a lower - a
    /// reconnect within the window restores it via
    /// `restore_or_raise_voice_hand`. Returns `true` when a hold was actually
    /// recorded (hand was raised); the caller only needs to schedule the
    /// expiry task in that case.
    pub fn hold_voice_hand(&self, room_id: i64, user_id: &str) -> bool {
        let idx = {
            let Some(mut q) = self.voice_hands.get_mut(&room_id) else {
                return false;
            };
            let Some(idx) = q.iter().position(|u| u == user_id) else {
                return false;
            };
            q.remove(idx);
            idx
        };
        self.voice_hands.remove_if(&room_id, |_, q| q.is_empty());
        self.voice_hand_holds.insert(
            (room_id, user_id.to_string()),
            (idx, Instant::now() + VOICE_HAND_HOLD_GRACE),
        );
        true
    }

    /// Raise `user_id`'s hand in `room_id`, restoring it at its held
    /// index if a grace-window hold from a recent drop is still live (an
    /// expired hold is treated the same as no hold). Otherwise behaves like
    /// `set_voice_hand(room_id, user_id, true)` (appends to the back).
    /// Returns whether the hand ended up raised when it was not already
    /// (same "did state change" contract as `set_voice_hand`).
    pub fn restore_or_raise_voice_hand(&self, room_id: i64, user_id: &str) -> bool {
        if let Some((_, (idx, expiry))) = self
            .voice_hand_holds
            .remove(&(room_id, user_id.to_string()))
        {
            if Instant::now() < expiry {
                let mut q = self.voice_hands.entry(room_id).or_default();
                if q.iter().any(|u| u == user_id) {
                    return false;
                }
                let idx = idx.min(q.len());
                q.insert(idx, user_id.to_string());
                return true;
            }
        }
        self.set_voice_hand(room_id, user_id, true)
    }

    /// Called after `VOICE_HAND_HOLD_GRACE` elapses on a held hand.
    /// If the hold is still present (no reconnect restored or otherwise
    /// cleared it), consumes it and returns `true` so the caller broadcasts
    /// the hand as lowered; otherwise returns `false` (nothing to do).
    pub fn expire_voice_hand_hold(&self, room_id: i64, user_id: &str) -> bool {
        self.voice_hand_holds
            .remove(&(room_id, user_id.to_string()))
            .is_some()
    }

    /// Removes `user_id`'s mid-grace-window hold in `room_id`, if any,
    /// without touching the live queue. Used by `VoiceLowerHand` so a
    /// moderator lowering a hand that dropped moments ago (held, not in the
    /// live queue) actually lowers it instead of silently no-opping, leaving
    /// it to reappear if the user reconnects within the window.
    pub fn clear_voice_hand_hold(&self, room_id: i64, user_id: &str) -> bool {
        self.voice_hand_holds
            .remove(&(room_id, user_id.to_string()))
            .is_some()
    }

    // ---- transcription-agent presence --------------------------

    /// Mark `room_id`'s server-side transcription agent live for `transcript_id`.
    /// a no-op if `room_id` has a tracked open transcript (see
    /// `open_transcripts`) and it is not `transcript_id` - guards against a
    /// dispatch confirmation that resolves after its own session ended (and
    /// possibly after a later session has already opened in the same room)
    /// from re-arming the marker for a session it was never dispatched for.
    /// A room with no tracked entry at all is not guarded (untracked, not
    /// closed); every real call path always tracks the room via
    /// `set_open_transcript` before a dispatch can be confirmed.
    pub fn set_transcript_agent(&self, room_id: i64, transcript_id: i64) {
        if let Some(open) = self.open_transcripts.get(&room_id) {
            if *open != Some(transcript_id) {
                return;
            }
        }
        self.transcript_agents.insert(room_id, transcript_id);
    }

    /// Clear any transcription-agent marker for `room_id` (on session finalize).
    pub fn clear_transcript_agent(&self, room_id: i64) {
        self.transcript_agents.remove(&room_id);
    }

    /// Whether a server-side transcription agent is live for `room_id`. Clients
    /// use it to suppress their own per-client capture (the agent covers them).
    pub fn transcript_agent_active(&self, room_id: i64) -> bool {
        self.transcript_agents.contains_key(&room_id)
    }

    /// record that `transcript_id` is now the open session for
    /// `room_id`. Called when a session starts (including a re-hit `start`
    /// that joins the already-open session, which is idempotent here).
    pub fn set_open_transcript(&self, room_id: i64, transcript_id: i64) {
        self.open_transcripts.insert(room_id, Some(transcript_id));
    }

    /// the transcript session currently open for `room_id`, if any.
    /// `None` when transcription is not running for the room's call. Used to
    /// mirror typed in-call chat into the running transcript.
    pub fn open_transcript(&self, room_id: i64) -> Option<i64> {
        self.open_transcripts.get(&room_id).and_then(|o| *o)
    }

    /// mark `room_id` as having no open transcript, but only if
    /// `transcript_id` is still the one on record. Called on finalize; the
    /// guard means a finalize call for a session that has already been
    /// superseded by a newer one (finalize is also called from backstops that
    /// can race a fresh `start`) leaves the newer session's marker alone
    /// instead of wiping it.
    pub fn clear_open_transcript(&self, room_id: i64, transcript_id: i64) {
        if let Some(mut open) = self.open_transcripts.get_mut(&room_id) {
            if *open == Some(transcript_id) {
                *open = None;
            }
        }
    }

    /// The cached display label for `user_id` in call session `transcript_id`,
    /// if this session has already resolved one.
    pub fn cached_speaker_label(&self, transcript_id: i64, user_id: &str) -> Option<String> {
        self.speaker_labels
            .get(&transcript_id)
            .and_then(|labels| labels.get(user_id).cloned())
    }

    /// Cache `label` as `user_id`'s resolved display label for the rest of
    /// call session `transcript_id`.
    pub fn cache_speaker_label(&self, transcript_id: i64, user_id: &str, label: String) {
        self.speaker_labels
            .entry(transcript_id)
            .or_default()
            .insert(user_id.to_string(), label);
    }

    /// Drop the cached speaker labels for `transcript_id` (on session finalize).
    pub fn clear_speaker_labels(&self, transcript_id: i64) {
        self.speaker_labels.remove(&transcript_id);
    }

    /// Claim the room's pending-request slot for `requester_id`, aimed at
    /// `sharer_id`. Returns false when an unexpired request already holds it
    /// (one at a time, no queue).
    pub fn set_control_pending(&self, room_id: i64, requester_id: &str, sharer_id: &str) -> bool {
        if self.control_pending_active(room_id) {
            return false;
        }
        self.control_pending.insert(
            room_id,
            ControlPending {
                requester_id: requester_id.to_string(),
                sharer_id: sharer_id.to_string(),
                at: std::time::Instant::now(),
            },
        );
        true
    }

    /// True when an unexpired control request is pending for `room_id`.
    /// An expired entry is dropped on the way (lazy expiry - nothing polls).
    pub fn control_pending_active(&self, room_id: i64) -> bool {
        let expired = match self.control_pending.get(&room_id) {
            Some(p) => p.at.elapsed() > CONTROL_PENDING_TTL,
            None => return false,
        };
        if expired {
            self.control_pending.remove(&room_id);
            return false;
        }
        true
    }

    /// Consume the room's pending request only if it was aimed at
    /// `sharer_id`, returning the requester it belonged to. `None` when nothing
    /// (unexpired) is pending or it is addressed to a different sharer, which
    /// leaves that request intact.
    pub fn take_control_pending_for_sharer(&self, room_id: i64, sharer_id: &str) -> Option<String> {
        if !self.control_pending_active(room_id) {
            return None;
        }
        self.control_pending
            .remove_if(&room_id, |_, p| p.sharer_id == sharer_id)
            .map(|(_, p)| p.requester_id)
    }

    /// Drop the pending request if `user_id` owns it (requester left the
    /// huddle or disconnected mid-prompt).
    pub fn clear_control_pending_for(&self, room_id: i64, user_id: &str) {
        self.control_pending
            .remove_if(&room_id, |_, p| p.requester_id == user_id);
    }

    /// Release the pending request aimed at `sharer_id`, if any, and return
    /// the requester it belonged to. Unlike `clear_control_pending_for`, this
    /// is keyed on the ANSWERING side: `sharer_id` stopping their share means
    /// the request can no longer be answered, regardless of how many other
    /// sharers remain in the room.
    pub fn clear_control_pending_for_sharer(
        &self,
        room_id: i64,
        sharer_id: &str,
    ) -> Option<String> {
        self.control_pending
            .remove_if(&room_id, |_, p| p.sharer_id == sharer_id)
            .map(|(_, p)| p.requester_id)
    }

    // ---- stage control plane -----------------------------------

    /// Join `user_id` to stage `room_id` as a listener (idempotent).
    pub fn stage_join(&self, room_id: i64, user_id: &str) {
        self.stages
            .entry(room_id)
            .or_default()
            .participants
            .insert(user_id.to_string());
    }

    /// Remove `user_id` from stage `room_id` entirely (leave / disconnect).
    /// Drops the room entry once empty so an idle stage holds no state.
    pub fn stage_leave(&self, room_id: i64, user_id: &str) {
        if let Some(mut s) = self.stages.get_mut(&room_id) {
            s.participants.remove(user_id);
            s.speakers.remove(user_id);
            s.hands.remove(user_id);
        }
        self.stages
            .remove_if(&room_id, |_, s| s.participants.is_empty());
    }

    /// Remove `user_id` from every stage they are in. Called on the user's last
    /// disconnect (a person leaves the stage when their final tab closes).
    /// Returns the room ids they were removed from so the caller can broadcast a
    /// `StageChanged` to each.
    pub fn stage_leave_all(&self, user_id: &str) -> Vec<i64> {
        let mut affected = Vec::new();
        for mut s in self.stages.iter_mut() {
            if s.participants.remove(user_id) {
                affected.push(*s.key());
            }
            s.speakers.remove(user_id);
            s.hands.remove(user_id);
        }
        self.stages.retain(|_, s| !s.participants.is_empty());
        affected
    }

    /// Listener requests the floor. No-op if not a participant or already a
    /// speaker. Returns true if a hand was newly raised.
    pub fn stage_raise_hand(&self, room_id: i64, user_id: &str) -> bool {
        if let Some(mut s) = self.stages.get_mut(&room_id) {
            if s.participants.contains(user_id) && !s.speakers.contains(user_id) {
                return s.hands.insert(user_id.to_string());
            }
        }
        false
    }

    /// Withdraw a raised hand (idempotent).
    pub fn stage_lower_hand(&self, room_id: i64, user_id: &str) {
        if let Some(mut s) = self.stages.get_mut(&room_id) {
            s.hands.remove(user_id);
        }
    }

    /// Grant the floor (host action). Promotes a participant to speaker and
    /// clears any raised hand. No-op if they are not on the stage.
    pub fn stage_promote(&self, room_id: i64, user_id: &str) {
        if let Some(mut s) = self.stages.get_mut(&room_id) {
            if s.participants.contains(user_id) {
                s.speakers.insert(user_id.to_string());
                s.hands.remove(user_id);
            }
        }
    }

    /// Revoke the floor (host action, or a speaker stepping down): back to
    /// listener.
    pub fn stage_demote(&self, room_id: i64, user_id: &str) {
        if let Some(mut s) = self.stages.get_mut(&room_id) {
            s.speakers.remove(user_id);
        }
    }

    /// True when `user_id` is currently on stage `room_id`.
    pub fn stage_has_participant(&self, room_id: i64, user_id: &str) -> bool {
        self.stages
            .get(&room_id)
            .map(|s| s.participants.contains(user_id))
            .unwrap_or(false)
    }

    /// Snapshot of stage `room_id`'s roster, or `None` if no one is on it.
    pub fn stage_roster(&self, room_id: i64) -> Option<StageState> {
        self.stages.get(&room_id).map(|s| s.clone())
    }

    /// Register a new connection. Returns (conn_id, broadcast::Receiver,
    /// `is_first_for_user`). The boolean lets the caller broadcast a
    /// presence-change event when the user transitions from no live tabs to
    /// at least one without forcing the hub to know about persisted status.
    pub fn connect(
        &self,
        user_id: &str,
        username: &str,
    ) -> (ConnId, broadcast::Receiver<ChatEvent>, bool) {
        let id = next_conn_id();
        // per-connection live-event queue. A receiver that falls more
        // than this many events behind gets `Lagged` and loses the skipped events;
        // the send task then asks the client to resync (ws.rs). 64 was small
        // enough that an ordinary burst (a busy room, a reaction/typing flurry, a
        // slow per-event render, or a briefly slow client) overflowed it and
        // silently dropped messages, so it is raised to make lag rare. The resync
        // path is the correctness backstop; this just lowers how often it fires.
        let (tx, rx) = broadcast::channel(256);
        self.connections.insert(
            id,
            Connection {
                user_id: user_id.to_string(),
                username: username.to_string(),
                tx,
            },
        );
        let mut entry = self.user_conns.entry(user_id.to_string()).or_default();
        let is_first = entry.is_empty();
        entry.insert(id);
        (id, rx, is_first)
    }

    /// Unregister a connection and remove from all rooms. Returns the user_id
    /// when this disconnect removed the user's last live connection so the
    /// caller can broadcast an offline presence event.
    pub fn disconnect(&self, conn_id: ConnId) -> Option<String> {
        let (_, conn) = self.connections.remove(&conn_id)?;
        let mut became_offline: Option<String> = None;
        if let Some(mut conns) = self.user_conns.get_mut(&conn.user_id) {
            conns.remove(&conn_id);
            if conns.is_empty() {
                became_offline = Some(conn.user_id.clone());
                drop(conns);
                self.user_conns.remove(&conn.user_id);
            }
        }
        self.rooms.iter_mut().for_each(|mut entry| {
            entry.value_mut().remove(&conn_id);
        });
        self.rooms.retain(|_, conns| !conns.is_empty());
        self.topics.iter_mut().for_each(|mut entry| {
            entry.value_mut().remove(&conn_id);
        });
        self.topics.retain(|_, conns| !conns.is_empty());
        became_offline
    }

    /// Subscribe a connection to a room.
    pub fn subscribe(&self, conn_id: ConnId, room_id: i64) {
        self.rooms.entry(room_id).or_default().insert(conn_id);
    }

    /// Unsubscribe a connection from a room.
    pub fn unsubscribe(&self, conn_id: ConnId, room_id: i64) {
        if let Some(mut conns) = self.rooms.get_mut(&room_id) {
            conns.remove(&conn_id);
        }
    }

    /// subscribe a connection to a typed topic (caller authorizes
    /// first). Re-subscribing is idempotent (the set dedups).
    pub fn subscribe_topic(&self, conn_id: ConnId, topic: &str) {
        self.topics
            .entry(topic.to_string())
            .or_default()
            .insert(conn_id);
    }

    /// unsubscribe a single connection from a typed topic. Idempotent.
    pub fn unsubscribe_topic(&self, conn_id: ConnId, topic: &str) {
        if let Some(mut conns) = self.topics.get_mut(topic) {
            conns.remove(&conn_id);
        }
    }

    /// drop every one of a user's connections from `topic`, so a user
    /// who just lost access (kicked from / left / had-deleted an enclave) stops
    /// receiving that topic's events immediately instead of leaking updates
    /// until they happen to navigate. No-op if the user has no live
    /// connections. Connection ids are collected before mutating `topics` so no
    /// `user_conns` borrow is held across the topic update.
    pub fn unsubscribe_user_from_topic(&self, user_id: &str, topic: &str) {
        let conn_ids: Vec<ConnId> = self
            .user_conns
            .get(user_id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        for conn_id in conn_ids {
            self.unsubscribe_topic(conn_id, topic);
        }
    }

    /// Drop every one of a user's connections from every topic whose key starts
    /// with `prefix`, sweeping a whole family of topics in one call instead of a
    /// per-topic call. Used on role demotion: `"enclave:"` drops the god-mode
    /// enclave grants across every enclave the demoted admin held, and
    /// `"call_diag:"` drops the per-room diagnostics topics whose gate is checked
    /// only at subscribe time. No-op if the user has no live
    /// connections; connection ids are collected before mutating `topics` so no
    /// `user_conns` borrow is held across the topic update.
    pub fn unsubscribe_user_from_topic_prefix(&self, user_id: &str, prefix: &str) {
        let conn_ids: Vec<ConnId> = self
            .user_conns
            .get(user_id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        if conn_ids.is_empty() {
            return;
        }
        let topics: Vec<String> = self
            .topics
            .iter()
            .filter(|entry| entry.key().starts_with(prefix))
            .map(|entry| entry.key().clone())
            .collect();
        for topic in topics {
            for &conn_id in &conn_ids {
                self.unsubscribe_topic(conn_id, &topic);
            }
        }
    }

    /// drop every one of a user's connections from a room subscription
    /// that only exists because of the site-admin god-mode grant
    /// (`is_room_accessible`'s `is_site_admin` branch). Called from `post_role`
    /// right after a demotion so a non-member admin's open tab stops receiving
    /// that room's live messages/reactions/polls immediately, instead of
    /// leaking them until the tab happens to navigate and re-run the access
    /// check. A room the user is still legitimately a member of (or still
    /// admin for) is left alone: `is_room_accessible` is re-checked per room
    /// with `is_site_admin=false`, so only rooms that would fail without the
    /// grant are dropped.
    pub async fn unsubscribe_user_from_non_member_rooms(
        &self,
        user_id: &str,
        chat_pool: &sqlx::SqlitePool,
    ) {
        let conn_ids: Vec<ConnId> = self
            .user_conns
            .get(user_id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        if conn_ids.is_empty() {
            return;
        }
        let conn_id_set: HashSet<ConnId> = conn_ids.iter().copied().collect();
        let room_ids: Vec<i64> = self
            .rooms
            .iter()
            .filter(|e| e.value().iter().any(|c| conn_id_set.contains(c)))
            .map(|e| *e.key())
            .collect();
        for room_id in room_ids {
            let accessible =
                crate::db::chat::is_room_accessible(chat_pool, room_id, user_id, false)
                    .await
                    .unwrap_or(false);
            if !accessible {
                for &conn_id in &conn_ids {
                    self.unsubscribe(conn_id, room_id);
                }
            }
        }
    }

    /// broadcast an event to every connection subscribed to `topic`.
    pub fn broadcast_to_topic(&self, topic: &str, event: &ChatEvent) {
        if let Some(conns) = self.topics.get(topic) {
            for &conn_id in conns.iter() {
                if let Some(conn) = self.connections.get(&conn_id) {
                    let _ = conn.tx.send(event.clone());
                }
            }
        }
    }

    /// Broadcast an event to all connections subscribed to a room.
    pub fn broadcast_to_room(&self, room_id: i64, event: &ChatEvent) {
        if let Some(conns) = self.rooms.get(&room_id) {
            for &conn_id in conns.iter() {
                if let Some(conn) = self.connections.get(&conn_id) {
                    let _ = conn.tx.send(event.clone());
                }
            }
        }
    }

    /// Broadcast an event to all room subscribers except one connection (the sender).
    pub fn broadcast_to_room_except(
        &self,
        room_id: i64,
        event: &ChatEvent,
        except_conn_id: ConnId,
    ) {
        if let Some(conns) = self.rooms.get(&room_id) {
            for &conn_id in conns.iter() {
                if conn_id == except_conn_id {
                    continue;
                }
                if let Some(conn) = self.connections.get(&conn_id) {
                    let _ = conn.tx.send(event.clone());
                }
            }
        }
    }

    /// Broadcast an event to ALL connected users (for global mod events like ban/mute).
    pub fn broadcast_global(&self, event: &ChatEvent) {
        for entry in self.connections.iter() {
            let _ = entry.value().tx.send(event.clone());
        }
    }

    /// Return the user_ids of every connected user (deduped). Used to fan out
    /// public-room sidebar updates to all live sessions.
    pub fn list_connected_users(&self) -> Vec<String> {
        self.user_conns.iter().map(|e| e.key().clone()).collect()
    }

    /// True when `user_id` has at least one open WebSocket. Used by view
    /// loaders to render an "offline" status circle for users with no live
    /// session, regardless of their persisted status enum.
    pub fn is_user_connected(&self, user_id: &str) -> bool {
        self.user_conns.get(user_id).is_some_and(|c| !c.is_empty())
    }

    /// Broadcast to a specific user's connections (all their tabs/devices).
    pub fn broadcast_to_user(&self, user_id: &str, event: &ChatEvent) {
        if let Some(conns) = self.user_conns.get(user_id) {
            for &conn_id in conns.iter() {
                if let Some(conn) = self.connections.get(&conn_id) {
                    let _ = conn.tx.send(event.clone());
                }
            }
        }
    }

    /// a rename reached the live record; keep this connection's copy
    /// of the display label (read by the typing, wiki-editing and voice roster
    /// paths) in step with it. No-op for an unknown id.
    pub fn set_username(&self, conn_id: ConnId, username: &str) {
        if let Some(mut conn) = self.connections.get_mut(&conn_id) {
            conn.username = username.to_string();
        }
    }

    /// The display label a connection was registered (or last renamed) with.
    pub fn username_of(&self, conn_id: ConnId) -> Option<String> {
        self.connections.get(&conn_id).map(|c| c.username.clone())
    }

    /// deliver `event` to exactly one connection. For state that is
    /// per-connection rather than per-user (which page a tab is on), a
    /// `broadcast_to_user` would make every other tab of the same user
    /// re-render for a move it did not make. No-op for an unknown id.
    pub fn send_to_conn(&self, conn_id: ConnId, event: &ChatEvent) {
        if let Some(conn) = self.connections.get(&conn_id) {
            let _ = conn.tx.send(event.clone());
        }
    }

    /// Record a typing event for a connection. Broadcasts UserTyping to the room
    /// (excluding the sender) on the first frame of a new typing session, then
    /// spawns an eviction task that sends UserStoppedTyping after 5s of silence.
    pub fn notify_typing(self: &Arc<Self>, conn_id: ConnId, room_id: i64) {
        let (user_id, username) = match self.connections.get(&conn_id) {
            Some(c) => (c.user_id.clone(), c.username.clone()),
            None => return,
        };

        let key = (room_id, user_id.clone());
        let is_new = !self.typing.contains_key(&key);
        self.typing.insert(key.clone(), std::time::Instant::now());

        // Only broadcast on the first frame of a new typing session.
        if is_new {
            let event = ChatEvent::UserTyping {
                room_id,
                user_id: user_id.clone(),
                username,
            };
            self.broadcast_to_room_except(room_id, &event, conn_id);
        }

        // Spawn eviction task: after 5s check if the user has gone silent.
        let hub = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            if let Some(entry) = hub.typing.get(&key) {
                if entry.elapsed() >= std::time::Duration::from_secs(5) {
                    drop(entry);
                    hub.stop_typing(room_id, &user_id);
                }
            }
        });
    }

    /// Remove a user's typing state for a room and broadcast UserStoppedTyping.
    pub fn stop_typing(&self, room_id: i64, user_id: &str) {
        let key = (room_id, user_id.to_string());
        if self.typing.remove(&key).is_some() {
            let event = ChatEvent::UserStoppedTyping {
                room_id,
                user_id: user_id.to_string(),
            };
            self.broadcast_to_room(room_id, &event);
        }
    }

    /// record a "editing the wiki" heartbeat for a connection. Mirrors
    /// `notify_typing`: broadcasts `WikiEditing` to the room (excluding the
    /// editor) on the first frame, then evicts after 5s of silence. The client
    /// heartbeats every ~3s while the wiki editor is focused, so the banner
    /// stays up through reading/thinking pauses and clears shortly after the
    /// editor blurs, saves, or navigates away.
    pub fn notify_wiki_editing(self: &Arc<Self>, conn_id: ConnId, room_id: i64) {
        let (user_id, username) = match self.connections.get(&conn_id) {
            Some(c) => (c.user_id.clone(), c.username.clone()),
            None => return,
        };

        let key = (room_id, user_id.clone());
        let is_new = !self.wiki_editing.contains_key(&key);
        self.wiki_editing
            .insert(key.clone(), std::time::Instant::now());

        if is_new {
            let event = ChatEvent::WikiEditing {
                room_id,
                user_id: user_id.clone(),
                username,
            };
            self.broadcast_to_room_except(room_id, &event, conn_id);
        }

        let hub = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            if let Some(entry) = hub.wiki_editing.get(&key) {
                if entry.elapsed() >= std::time::Duration::from_secs(5) {
                    drop(entry);
                    hub.stop_wiki_editing(room_id, &user_id);
                }
            }
        });
    }

    /// Remove a user's wiki-editing state for a room and broadcast
    /// `WikiStoppedEditing` so viewers clear the banner.
    pub fn stop_wiki_editing(&self, room_id: i64, user_id: &str) {
        let key = (room_id, user_id.to_string());
        if self.wiki_editing.remove(&key).is_some() {
            let event = ChatEvent::WikiStoppedEditing {
                room_id,
                user_id: user_id.to_string(),
            };
            self.broadcast_to_room(room_id, &event);
        }
    }

    /// Thread-scoped typing. Mirrors `notify_typing` but keys on parent_id so
    /// the thread panel and room composer have distinct indicator state.
    pub fn notify_thread_typing(self: &Arc<Self>, conn_id: ConnId, room_id: i64, parent_id: i64) {
        let (user_id, username) = match self.connections.get(&conn_id) {
            Some(c) => (c.user_id.clone(), c.username.clone()),
            None => return,
        };

        let key = (room_id, parent_id, user_id.clone());
        let is_new = !self.thread_typing.contains_key(&key);
        self.thread_typing
            .insert(key.clone(), std::time::Instant::now());

        if is_new {
            let event = ChatEvent::ThreadTyping {
                room_id,
                parent_id,
                user_id: user_id.clone(),
                username,
            };
            self.broadcast_to_room_except(room_id, &event, conn_id);
        }

        let hub = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            if let Some(entry) = hub.thread_typing.get(&key) {
                if entry.elapsed() >= std::time::Duration::from_secs(5) {
                    drop(entry);
                    hub.stop_thread_typing(room_id, parent_id, &user_id);
                }
            }
        });
    }

    pub fn stop_thread_typing(&self, room_id: i64, parent_id: i64, user_id: &str) {
        let key = (room_id, parent_id, user_id.to_string());
        if self.thread_typing.remove(&key).is_some() {
            let event = ChatEvent::ThreadStoppedTyping {
                room_id,
                parent_id,
                user_id: user_id.to_string(),
            };
            self.broadcast_to_room(room_id, &event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a grant/deny only resolves a request addressed to the caller.
    #[test]
    fn take_control_pending_is_bound_to_the_recorded_sharer() {
        let hub = Hub::new();
        assert!(hub.set_control_pending(1, "req", "sharer_a"));

        assert_eq!(hub.take_control_pending_for_sharer(1, "sharer_b"), None);
        assert!(
            hub.control_pending_active(1),
            "a mismatched sharer must leave the request intact"
        );
        assert_eq!(
            hub.take_control_pending_for_sharer(1, "sharer_a"),
            Some("req".to_string())
        );
        assert!(!hub.control_pending_active(1));
    }

    // raise-hand state is an ordered per-room queue. Raising appends
    // (preserving who-raised-first), re-raising is a no-op, lowering removes just
    // that one, lower-all clears and reports who was lowered, and rooms are
    // independent. set_voice_hand returns whether it actually changed state so
    // the handler only broadcasts a real toggle.
    #[test]
    fn voice_hands_are_an_ordered_queue() {
        let hub = Hub::new();
        let q = |h: &Hub| h.voice_hands(7).join(",");
        assert!(hub.set_voice_hand(7, "alice", true));
        assert!(hub.set_voice_hand(7, "bob", true));
        assert!(hub.set_voice_hand(7, "carol", true));
        assert_eq!(q(&hub), "alice,bob,carol");
        // Re-raising an already-raised hand never reorders or duplicates.
        assert!(!hub.set_voice_hand(7, "bob", true));
        assert_eq!(q(&hub), "alice,bob,carol");
        // Lowering removes only that one, order preserved.
        assert!(hub.set_voice_hand(7, "bob", false));
        assert_eq!(q(&hub), "alice,carol");
        // Lowering an unraised hand is a no-op.
        assert!(!hub.set_voice_hand(7, "bob", false));
        // Lower-all clears the room and reports who was lowered.
        assert_eq!(hub.clear_voice_hands(7).join(","), "alice,carol");
        assert!(hub.voice_hands(7).is_empty());
        // Rooms are independent.
        hub.set_voice_hand(1, "x", true);
        hub.set_voice_hand(2, "y", true);
        assert_eq!(hub.voice_hands(1).join(","), "x");
        assert_eq!(hub.voice_hands(2).join(","), "y");
    }

    // Lowering a room's last raised hand prunes that room's map entry outright
    // (keyed removal), while a sibling room that still has a raised hand keeps
    // its entry untouched. Guards the switch from a whole-map retain to a
    // keyed remove_if: a single-room mutation must not depend on, or disturb,
    // any other room's entry.
    #[test]
    fn lowering_the_last_hand_prunes_only_that_room_entry() {
        let hub = Hub::new();
        assert!(hub.set_voice_hand(7, "alice", true));
        assert!(hub.set_voice_hand(9, "bob", true));
        assert!(hub.voice_hands.contains_key(&7));
        assert!(hub.voice_hands.contains_key(&9));

        // Lowering room 7's only hand empties it: the entry is dropped, not
        // left behind as an empty queue.
        assert!(hub.set_voice_hand(7, "alice", false));
        assert!(
            !hub.voice_hands.contains_key(&7),
            "an emptied room must leave no voice_hands entry behind"
        );
        // Room 9 is untouched by room 7's prune.
        assert!(hub.voice_hands.contains_key(&9));
        assert_eq!(hub.voice_hands(9).join(","), "bob");
    }

    // A reconnect within the grace window restores a held hand at its
    // original index instead of appending it to the back of the queue, so a
    // dropped connection (mobile network handoff, Wi-Fi blip, backgrounded
    // tab) does not cost its owner their place in line.
    #[test]
    fn restore_or_raise_voice_hand_keeps_queue_position_across_a_held_drop() {
        let hub = Hub::new();
        let q = |h: &Hub| h.voice_hands(7).join(",");
        assert!(hub.set_voice_hand(7, "alice", true));
        assert!(hub.set_voice_hand(7, "bob", true));
        assert!(hub.set_voice_hand(7, "carol", true));
        assert_eq!(q(&hub), "alice,bob,carol");

        // alice's last connection drops: her hand leaves the live queue, but
        // the hold remembers her index (0) under a grace window rather than
        // broadcasting a lower.
        assert!(hub.hold_voice_hand(7, "alice"));
        assert_eq!(q(&hub), "bob,carol");

        // Reconnecting within the window restores her at index 0, ahead of
        // bob and carol who kept raising/queueing while she was dropped -
        // never a bare append to the back.
        assert!(hub.restore_or_raise_voice_hand(7, "alice"));
        assert_eq!(q(&hub), "alice,bob,carol");

        // The hold is consumed by the restore, so a later expiry check for
        // the same user is a no-op (nothing left to lower).
        assert!(!hub.expire_voice_hand_hold(7, "alice"));
    }

    // A dropped connection whose hold is never reclaimed by a reconnect
    // within the grace window still ends up lowered once the window expires
    // (modeled here by directly calling the expiry check the leave handler's
    // spawned task uses), so a genuine departure does not leave a
    // permanently stale raised hand.
    #[test]
    fn expired_voice_hand_hold_lowers_for_real() {
        let hub = Hub::new();
        assert!(hub.set_voice_hand(7, "alice", true));
        assert!(hub.set_voice_hand(7, "bob", true));

        assert!(hub.hold_voice_hand(7, "alice"));
        assert_eq!(hub.voice_hands(7).join(","), "bob");

        // No reconnect arrives before the window elapses: the hold fires
        // once and reports that the caller should broadcast a lower.
        assert!(hub.expire_voice_hand_hold(7, "alice"));
        assert_eq!(hub.voice_hands(7).join(","), "bob");
        // A second expiry check for the same hold is a no-op.
        assert!(!hub.expire_voice_hand_hold(7, "alice"));

        // A later raise with no live hold behaves like a fresh raise: append
        // to the back, not a restore.
        assert!(hub.restore_or_raise_voice_hand(7, "alice"));
        assert_eq!(hub.voice_hands(7).join(","), "bob,alice");
    }

    // Lowering a single hand must also clear a mid-grace-window hold
    // for that user, or the moderator's lower is a silent no-op (the user is
    // already out of the live queue while held) and the hand reappears if
    // they reconnect within the window.
    #[test]
    fn clear_voice_hand_hold_lets_a_moderator_lower_a_held_hand() {
        let hub = Hub::new();
        assert!(hub.set_voice_hand(7, "alice", true));
        assert!(hub.set_voice_hand(7, "bob", true));

        // alice drops and is held, not in the live queue.
        assert!(hub.hold_voice_hand(7, "alice"));
        assert_eq!(hub.voice_hands(7).join(","), "bob");
        // A moderator lowering her hand while she's held must actually clear
        // the hold, not silently no-op on the empty live-queue check.
        assert!(hub.clear_voice_hand_hold(7, "alice"));
        // A later reconnect-triggered raise no longer finds a hold to
        // restore from, so it behaves like a fresh raise (back of the queue).
        assert!(!hub.expire_voice_hand_hold(7, "alice"));
        assert!(hub.restore_or_raise_voice_hand(7, "alice"));
        assert_eq!(hub.voice_hands(7).join(","), "bob,alice");
    }

    // A moderator "lower all" must also clear any mid-grace-window
    // holds for the room, or a user dropped moments before the lower-all can
    // still restore their hand on a later reconnect, defeating the lower-all.
    #[test]
    fn clear_voice_hands_also_clears_held_hands_in_the_room() {
        let hub = Hub::new();
        assert!(hub.set_voice_hand(7, "alice", true));
        assert!(hub.set_voice_hand(7, "bob", true));
        assert!(hub.set_voice_hand(7, "carol", true));

        // bob drops and is held just before the moderator lowers all hands.
        assert!(hub.hold_voice_hand(7, "bob"));
        assert_eq!(hub.voice_hands(7).join(","), "alice,carol");

        let mut lowered = hub.clear_voice_hands(7);
        lowered.sort();
        assert_eq!(lowered, vec!["alice", "bob", "carol"]);
        assert!(hub.voice_hands(7).is_empty());

        // bob's hold is gone too: reconnecting now behaves like a fresh
        // raise, not a restore into a position that was supposedly cleared.
        assert!(!hub.expire_voice_hand_hold(7, "bob"));
        assert!(hub.restore_or_raise_voice_hand(7, "bob"));
        assert_eq!(hub.voice_hands(7).join(","), "bob");
    }

    // a user dropped from a topic stops receiving its events on every
    // one of their connections, while other users on the topic are unaffected.
    #[test]
    fn unsubscribe_user_from_topic_stops_delivery_for_that_user_only() {
        let hub = Hub::new();
        let (c1, mut rx1, _) = hub.connect("u1", "u1");
        let (c2, mut rx2, _) = hub.connect("u1", "u1"); // u1's second tab
        let (c3, mut rx3, _) = hub.connect("u2", "u2");
        let topic = "enclave:5";
        hub.subscribe_topic(c1, topic);
        hub.subscribe_topic(c2, topic);
        hub.subscribe_topic(c3, topic);
        let evt = ChatEvent::EnclaveMemberRemoved {
            enclave_id: 5,
            user_id: "x".into(),
        };

        hub.broadcast_to_topic(topic, &evt);
        assert!(rx1.try_recv().is_ok());
        assert!(rx2.try_recv().is_ok());
        assert!(rx3.try_recv().is_ok());

        hub.unsubscribe_user_from_topic("u1", topic);
        hub.broadcast_to_topic(topic, &evt);
        assert!(
            rx1.try_recv().is_err(),
            "u1 tab 1 must not receive after unsubscribe"
        );
        assert!(
            rx2.try_recv().is_err(),
            "u1 tab 2 must not receive after unsubscribe"
        );
        assert!(rx3.try_recv().is_ok(), "u2 stays subscribed");
    }

    // a demoted/banned/deleted admin is dropped from `admin` and gets
    // no further frames, while remaining admins keep receiving them.
    #[test]
    fn unsubscribe_from_admin_topic_stops_frames_for_revoked_user() {
        let hub = Hub::new();
        let (c1, mut rx1, _) = hub.connect("demoted", "demoted");
        let (c2, mut rx2, _) = hub.connect("admin2", "admin2");
        hub.subscribe_topic(c1, "admin");
        hub.subscribe_topic(c2, "admin");
        let evt = ChatEvent::AdminUserChanged {
            user_id: "x".into(),
            removed: true,
        };
        hub.unsubscribe_user_from_topic("demoted", "admin");
        hub.broadcast_to_topic("admin", &evt);
        assert!(rx1.try_recv().is_err());
        assert!(rx2.try_recv().is_ok());
    }

    // a demoted admin's god-mode `enclave:*` subscriptions are
    // dropped across every enclave at once, on every tab, while an unrelated
    // topic and other users are unaffected.
    #[test]
    fn unsubscribe_user_from_topic_prefix_drops_every_matching_topic_for_that_user() {
        let hub = Hub::new();
        let (c1, mut rx1, _) = hub.connect("demoted", "demoted");
        let (c2, mut rx2, _) = hub.connect("demoted", "demoted"); // second tab
        let (c3, mut rx3, _) = hub.connect("other", "other");
        hub.subscribe_topic(c1, "enclave:5");
        hub.subscribe_topic(c2, "enclave:5");
        hub.subscribe_topic(c1, "enclave:9");
        hub.subscribe_topic(c3, "enclave:5");
        hub.subscribe_topic(c1, "admin");

        hub.unsubscribe_user_from_topic_prefix("demoted", "enclave:");

        let enclave5 = ChatEvent::EnclaveMemberRemoved {
            enclave_id: 5,
            user_id: "x".into(),
        };
        let enclave9 = ChatEvent::EnclaveMemberRemoved {
            enclave_id: 9,
            user_id: "x".into(),
        };
        let admin_evt = ChatEvent::AdminUserChanged {
            user_id: "x".into(),
            removed: true,
        };
        hub.broadcast_to_topic("enclave:5", &enclave5);
        hub.broadcast_to_topic("enclave:9", &enclave9);
        hub.broadcast_to_topic("admin", &admin_evt);

        assert!(rx2.try_recv().is_err(), "demoted tab 2 drops enclave:5");
        assert!(rx3.try_recv().is_ok(), "other user keeps enclave:5");
        assert!(
            matches!(rx1.try_recv(), Ok(ChatEvent::AdminUserChanged { .. })),
            "demoted tab 1 still receives admin (prefix is enclave-only), not enclave:5/9"
        );
        assert!(
            rx1.try_recv().is_err(),
            "demoted tab 1 got nothing else queued (enclave:5/enclave:9 were dropped)"
        );
    }

    // a demoted admin is dropped from every call_diag:* topic across
    // rooms, while another admin subscribed to the same topics is unaffected.
    #[test]
    fn unsubscribe_user_from_topic_prefix_stops_delivery_for_that_user_only() {
        let hub = Hub::new();
        let (c1, mut rx1, _) = hub.connect("demoted", "demoted");
        let (c2, mut rx2, _) = hub.connect("admin2", "admin2");
        hub.subscribe_topic(c1, "call_diag:1");
        hub.subscribe_topic(c1, "call_diag:2");
        hub.subscribe_topic(c2, "call_diag:1");
        hub.subscribe_topic(c2, "call_diag:2");

        hub.unsubscribe_user_from_topic_prefix("demoted", "call_diag:");

        let evt = ChatEvent::CallDiag {
            room_id: 1,
            user_label: "x".into(),
            kind: "connect".into(),
            detail: None,
        };
        hub.broadcast_to_topic("call_diag:1", &evt);
        hub.broadcast_to_topic("call_diag:2", &evt);
        assert!(
            rx1.try_recv().is_err(),
            "demoted user must not receive call_diag:1 after prefix unsubscribe"
        );
        assert!(
            rx2.try_recv().is_ok(),
            "admin2 stays subscribed to call_diag:1"
        );
        assert!(
            rx2.try_recv().is_ok(),
            "admin2 stays subscribed to call_diag:2"
        );
    }

    #[test]
    fn unsubscribe_user_from_topic_is_noop_for_unknown_user() {
        let hub = Hub::new();
        // No connections / no subscription; must not panic.
        hub.unsubscribe_user_from_topic("ghost", "enclave:1");
    }

    // a demoted admin's connections are dropped from every
    // call_diag:* topic, while another admin's subscriptions are unaffected.
    #[test]
    fn unsubscribe_user_from_topic_prefix_drops_only_matching_topics_for_that_user() {
        let hub = Hub::new();
        let (c1, mut rx1, _) = hub.connect("demoted", "demoted");
        let (c2, mut rx2, _) = hub.connect("admin2", "admin2");
        hub.subscribe_topic(c1, "call_diag:1");
        hub.subscribe_topic(c1, "call_diag:2");
        hub.subscribe_topic(c2, "call_diag:1");
        hub.subscribe_topic(c2, "call_diag:2");
        let evt1 = ChatEvent::CallDiag {
            room_id: 1,
            user_label: "x".into(),
            kind: "connect".into(),
            detail: None,
        };
        let evt2 = ChatEvent::CallDiag {
            room_id: 2,
            user_label: "x".into(),
            kind: "connect".into(),
            detail: None,
        };

        hub.unsubscribe_user_from_topic_prefix("demoted", "call_diag:");
        hub.broadcast_to_topic("call_diag:1", &evt1);
        hub.broadcast_to_topic("call_diag:2", &evt2);

        assert!(
            rx1.try_recv().is_err(),
            "demoted admin must not receive call_diag:1"
        );
        assert!(
            rx2.try_recv().is_ok(),
            "admin2 must still receive call_diag:1"
        );
        assert!(
            rx1.try_recv().is_err(),
            "demoted admin must not receive call_diag:2"
        );
        assert!(
            rx2.try_recv().is_ok(),
            "admin2 must still receive call_diag:2"
        );
    }

    #[test]
    fn unsubscribe_user_from_topic_prefix_is_noop_for_unknown_user() {
        let hub = Hub::new();
        // No connections / no subscription; must not panic.
        hub.unsubscribe_user_from_topic_prefix("ghost", "call_diag:");
    }

    // the transcription-agent marker a late joiner reads to decide
    // whether to suppress its own per-client capture.
    #[test]
    fn transcript_agent_marker_is_set_and_cleared_per_room() {
        let hub = Hub::new();
        assert!(!hub.transcript_agent_active(7), "unset by default");

        hub.set_transcript_agent(7, 100);
        assert!(
            hub.transcript_agent_active(7),
            "set after a confirmed dispatch"
        );
        assert!(
            !hub.transcript_agent_active(8),
            "other rooms are unaffected"
        );

        hub.clear_transcript_agent(7);
        assert!(
            !hub.transcript_agent_active(7),
            "cleared when the session finalizes"
        );
    }

    // host force-mute flag - set/clear reports a real change only, and
    // the per-room list seeds a joiner.
    #[test]
    fn voice_force_mute_tracks_per_room_and_reports_changes() {
        let hub = Hub::new();
        assert!(hub.voice_force_muted(7).is_empty(), "none by default");

        assert!(
            hub.set_voice_force_mute(7, "alice", true),
            "first mute changes"
        );
        assert!(
            !hub.set_voice_force_mute(7, "alice", true),
            "re-muting is a no-op"
        );
        assert!(
            hub.set_voice_force_mute(7, "bob", true),
            "a second target changes"
        );
        assert_eq!(
            hub.voice_force_muted(7),
            vec!["alice", "bob"],
            "both seed a joiner"
        );
        assert!(
            hub.voice_force_muted(8).is_empty(),
            "other rooms unaffected"
        );

        assert!(
            hub.set_voice_force_mute(7, "alice", false),
            "lifting changes"
        );
        assert!(
            !hub.set_voice_force_mute(7, "alice", false),
            "lifting again is a no-op"
        );
        assert_eq!(
            hub.voice_force_muted(7),
            vec!["bob"],
            "only alice was lifted"
        );
    }

    // a dispatch confirmation for a session that has already ended -
    // and possibly been superseded by a new session in the same room - must
    // not re-arm the agent marker on that later session's behalf.
    #[test]
    fn stale_dispatch_confirmation_for_a_closed_session_is_a_noop() {
        let hub = Hub::new();
        // Session A opens (transcript 100) and finalizes before its dispatch
        // confirmation resolves.
        hub.set_open_transcript(7, 100);
        hub.clear_open_transcript(7, 100);
        // Session B then opens in the same room (transcript 200).
        hub.set_open_transcript(7, 200);

        // A's dispatch confirmation resolves late and tries to arm the marker
        // with A's id: must be a no-op, not a re-arm of the room.
        hub.set_transcript_agent(7, 100);
        assert!(
            !hub.transcript_agent_active(7),
            "a stale confirmation for a closed session must not set the marker"
        );

        // B's own confirmation still works normally.
        hub.set_transcript_agent(7, 200);
        assert!(
            hub.transcript_agent_active(7),
            "the current session's own confirmation must still take effect"
        );
    }

    // `clear_open_transcript` only clears the marker it names -
    // finalize backstops racing a fresh `start` must not wipe a newer
    // session's own open-transcript marker.
    #[test]
    fn clear_open_transcript_leaves_a_newer_sessions_marker_alone() {
        let hub = Hub::new();
        hub.set_open_transcript(7, 100);
        hub.set_open_transcript(7, 200); // session B has already opened
        hub.clear_open_transcript(7, 100); // stale finalize for session A

        // B's own confirmation must still take effect.
        hub.set_transcript_agent(7, 200);
        assert!(
            hub.transcript_agent_active(7),
            "a stale finalize for a superseded session must not block the current session"
        );
    }

    // a wiki-editing heartbeat broadcasts WikiEditing to the room except
    // the editor's own connection; stop_wiki_editing broadcasts WikiStoppedEditing
    // to everyone (incl. the editor) and is idempotent.
    #[tokio::test]
    async fn wiki_editing_presence_excludes_editor_and_clears() {
        let hub = std::sync::Arc::new(Hub::new());
        let (editor, mut editor_rx, _) = hub.connect("u1", "alice");
        let (viewer, mut viewer_rx, _) = hub.connect("u2", "bob");
        hub.subscribe(editor, 7);
        hub.subscribe(viewer, 7);

        hub.notify_wiki_editing(editor, 7);
        // Viewer sees the banner event; editor does not (except-self).
        assert!(
            matches!(
                viewer_rx.try_recv(),
                Ok(ChatEvent::WikiEditing { room_id: 7, .. })
            ),
            "viewer receives WikiEditing"
        );
        assert!(
            editor_rx.try_recv().is_err(),
            "editor must not receive its own WikiEditing"
        );

        // A second heartbeat is not a new session, so no duplicate broadcast.
        hub.notify_wiki_editing(editor, 7);
        assert!(
            viewer_rx.try_recv().is_err(),
            "no re-broadcast while the session is already live"
        );

        hub.stop_wiki_editing(7, "u1");
        assert!(
            matches!(
                viewer_rx.try_recv(),
                Ok(ChatEvent::WikiStoppedEditing { room_id: 7, .. })
            ),
            "viewer receives WikiStoppedEditing"
        );
        assert!(
            matches!(
                editor_rx.try_recv(),
                Ok(ChatEvent::WikiStoppedEditing { room_id: 7, .. })
            ),
            "stop is broadcast to the whole room incl. the editor"
        );

        // Idempotent: a second stop with no live session broadcasts nothing.
        hub.stop_wiki_editing(7, "u1");
        assert!(viewer_rx.try_recv().is_err());
    }
}

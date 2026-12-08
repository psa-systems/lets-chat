use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use askama::Template;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;

use crate::auth::OptionalUser;
use crate::db;
use crate::models::{self, User};
use crate::routes::render_context::{
    warn_default, EditedMessageContext, NewMessageContext, ThreadReplyContext,
};
use crate::state::AppState;
use crate::views::render_template;
use crate::views::room::ReplyCountFragment;
use crate::views::room::{MessageView, ReactionView};
use crate::views::ws_fragments::{
    render_event, AckUpdateFragment, CallSignalFragment, EditedMessageFragment, HuddleRingFragment,
    InCallBadgeFragment, MentionClearedFragment, MentionedFragment, NewMessageFragment,
    ReminderFragment, SeenIndicatorFragment, SidebarUpdateFragment, SwitcherUpdateFragment,
    ThreadReplyOobFragment, TranscriptControlFragment, TranscriptSegmentFragment,
    UnreadBadgeFragment, VoiceEventFragment,
};
use crate::ws::events::ChatEvent;
use crate::ws::hub::{ConnId, RingingResult};

/// LC-1093: every broadcast-render helper below returns `Option<String>` and
/// used to fold a DB `Err` into a plain `None` via `.ok()?` / `.ok()??`,
/// which reads identically to "nothing to render" - the failure left no
/// trace. These two macros keep that early-return shape but log the `Err`
/// case at `warn` with whatever id fields the call site passes, before
/// returning `None`. `log_db!` is for `Result<T, E>`, `log_db_opt!` for
/// `Result<Option<T>, E>` (a missing row is NOT an error and stays silent).
macro_rules! log_db {
    ($result:expr, $($field:tt)*) => {
        match $result {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(error = %e, $($field)*);
                None
            }
        }
    };
}
macro_rules! log_db_opt {
    ($result:expr, $($field:tt)*) => {
        match $result {
            Ok(Some(v)) => Some(v),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(error = %e, $($field)*);
                None
            }
        }
    };
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClientFrame {
    #[serde(rename = "subscribe")]
    Subscribe { room_id: i64 },
    /// LC-160: subscribe to a typed live-update topic ("enclave:{id}",
    /// "user:{id}", "admin"). Authorized per kind before the connection joins
    /// the topic's fan-out set.
    #[serde(rename = "subscribe_topic")]
    SubscribeTopic { topic: String },
    /// LC-834: the page this connection is now showing. Sent on connect and on
    /// every navigation, and it REPLACES the connection's page-scoped state
    /// rather than adding to it (see [`apply_page_context`]).
    #[serde(rename = "page_context")]
    PageContext(PageContext),
    /// LC-1057: the browser saw real input (presence.js, throttled to one per
    /// minute while the page is visible). The only client signal that keeps a
    /// user `active`; a socket that is merely open goes idle.
    #[serde(rename = "activity")]
    Activity,
    /// LC-1057: reply to the server's `<!-- ping -->`. Carries nothing; any
    /// inbound frame resets the read timeout that drops half-open sockets.
    #[serde(rename = "pong")]
    Pong,
    #[serde(rename = "typing")]
    Typing { room_id: i64 },
    #[serde(rename = "thread_typing")]
    ThreadTyping { room_id: i64, parent_id: i64 },
    /// LC-498: heartbeat sent while a user has the room wiki editor focused.
    /// Drives the "X is editing the wiki" presence banner (mirrors `typing`).
    #[serde(rename = "wiki_editing")]
    WikiEditing { room_id: i64 },
    /// WebRTC 1:1 call signaling. Relayed verbatim to the other member of
    /// the DM room; the server validates membership and never inspects
    /// `payload`. See [`ChatEvent::CallSignal`].
    #[serde(rename = "call_signal")]
    CallSignal {
        room_id: i64,
        kind: String,
        #[serde(default)]
        payload: Option<String>,
    },
    /// LC-183: remote-control consent handshake. `kind` is
    /// request/grant/deny/revoke; relayed to the DM peer after the
    /// verified-email + block gate. No payload (input rides a data channel).
    #[serde(rename = "remote_control_signal")]
    RemoteControlSignal { room_id: i64, kind: String },
    /// Join an enclave voice channel (`room_type = 'voice'`).
    #[serde(rename = "voice_join")]
    VoiceJoin { room_id: i64 },
    /// Leave the voice channel this connection is in.
    #[serde(rename = "voice_leave")]
    VoiceLeave { room_id: i64 },
    /// Mesh signaling to a specific peer in a voice channel. See
    /// [`ChatEvent::VoiceSignal`].
    #[serde(rename = "voice_signal")]
    VoiceSignal {
        room_id: i64,
        target_user_id: String,
        kind: String,
        #[serde(default)]
        payload: Option<String>,
    },
    /// LC-402: a voice participant toggled their mic; broadcast to the channel
    /// so peers can show the mute indicator on that participant's tile.
    #[serde(rename = "voice_mute")]
    VoiceMute { room_id: i64, muted: bool },
    /// LC-408: a voice participant started/stopped screen-sharing; broadcast so
    /// peers can pin that participant's tile to the stage.
    #[serde(rename = "voice_screen")]
    VoiceScreen { room_id: i64, sharing: bool },
    /// LC-825: a participant fired a floating reaction; fanned out to the
    /// call's participants as [`ChatEvent::VoiceReaction`]. Never stored.
    #[serde(rename = "voice_reaction")]
    VoiceReaction { room_id: i64, emoji: String },
    /// LC-1232: a participant raised or lowered their OWN hand; broadcast as
    /// [`ChatEvent::VoiceHandChanged`] so every tile + the host queue update.
    #[serde(rename = "voice_hand")]
    VoiceHand { room_id: i64, raised: bool },
    /// LC-1232: a moderator lowers one participant's hand. Gated on
    /// `is_room_moderator`.
    #[serde(rename = "voice_lower_hand")]
    VoiceLowerHand {
        room_id: i64,
        target_user_id: String,
    },
    /// LC-1232: a moderator lowers EVERY raised hand in the room ("lower all").
    #[serde(rename = "voice_lower_all_hands")]
    VoiceLowerAllHands { room_id: i64 },
    /// LC-1246: a moderator force-mutes a participant for the whole call. Gated
    /// on `is_room_moderator`; broadcast as [`ChatEvent::VoiceForceMuteChanged`].
    #[serde(rename = "voice_force_mute")]
    VoiceForceMute {
        room_id: i64,
        target_user_id: String,
    },
    /// LC-1246: a moderator lifts a force-mute. Drops the enforcement; does not
    /// re-enable the target's mic.
    #[serde(rename = "voice_force_unmute")]
    VoiceForceUnmute {
        room_id: i64,
        target_user_id: String,
    },
    /// LC-1246: a moderator asks a (self-muted) participant to unmute. Transient
    /// prompt only; never changes the target's mic.
    #[serde(rename = "voice_unmute_request")]
    VoiceUnmuteRequest {
        room_id: i64,
        target_user_id: String,
    },
    /// LC-869: the browser observed a voice connection error the server cannot
    /// see on its own (ICE reaching 'failed', a getUserMedia/track error while
    /// establishing audio). Logged to `voice_events` as kind `error` so it
    /// lands in the same /admin/voice-log an admin reads during a call. Gated
    /// to a current participant of the room; `detail` is length-bounded.
    #[serde(rename = "voice_diag")]
    VoiceDiag {
        room_id: i64,
        detail: String,
        /// LC-1114: `"diag"` for an informational signal (e.g. the selected ICE
        /// route host/srflx/relay), anything else - including absent - for a
        /// failure. Decides the voice_events `kind` so the admin view does not
        /// badge a normal route as an error. Old clients omit it (=> error).
        #[serde(default)]
        level: Option<String>,
    },
    /// LC-494: stage control plane. Join/leave as a listener, request or
    /// withdraw the floor, step down from speaking, and (host-only) grant or
    /// revoke another participant's floor. Each mutates the ephemeral hub
    /// roster and broadcasts a `StageChanged` to the room.
    #[serde(rename = "stage_join")]
    StageJoin { room_id: i64 },
    #[serde(rename = "stage_leave")]
    StageLeave { room_id: i64 },
    #[serde(rename = "stage_raise_hand")]
    StageRaiseHand { room_id: i64 },
    #[serde(rename = "stage_lower_hand")]
    StageLowerHand { room_id: i64 },
    #[serde(rename = "stage_step_down")]
    StageStepDown { room_id: i64 },
    #[serde(rename = "stage_promote")]
    StagePromote { room_id: i64, user_id: String },
    #[serde(rename = "stage_demote")]
    StageDemote { room_id: i64, user_id: String },
}

/// LC-834: which page a connection's client is currently showing, as the client
/// reports it. Both fields are explicit `Option`s and both are always present on
/// the wire: absence of an enclave has to mean "this page is not in an enclave",
/// not "this page never said", because one socket now serves many pages.
#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageContext {
    /// The room whose live updates this page renders, or `None` off a room
    /// (Home, settings, the enclave landing).
    #[serde(default)]
    pub room_id: Option<i64>,
    /// The enclave this page belongs to, or `None` on Home and DM pages.
    #[serde(default)]
    pub enclave_id: Option<i64>,
}

/// LC-834/LC-836: the page-scoped state of one connection: everything that
/// describes the page the client is showing rather than the connection itself.
/// `handle_socket` owns one per socket; the `page_context` frame rebuilds it
/// through [`apply_page_context`], which is the only place all four move
/// together.
#[derive(Clone, Default)]
pub struct PageScope {
    /// The rooms this connection receives live events for.
    pub subscribed: Arc<Mutex<HashSet<i64>>>,
    /// Which own-authored DM message carries the "Seen HH:MM" caption, per room.
    pub dm_seen_msg: Arc<Mutex<HashMap<i64, i64>>>,
    /// LC-337: the enclave the page is in, `None` on Home and DM pages.
    pub current_enclave: Arc<Mutex<Option<i64>>>,
    /// LC-836: the authorized page after the last frame, `None` until one
    /// arrives. Its room is the sidebar's active row.
    pub page: Arc<Mutex<Option<PageContext>>>,
}

/// Recognized `kind` discriminators for a call signal. Anything else is
/// dropped before relay so a malformed client cannot inject arbitrary
/// values into a peer's call state machine.
const CALL_SIGNAL_KINDS: &[&str] = &[
    "invite", "offer", "answer", "ice", "accept", "reject", "cancel", "hangup",
    // LC-1063: an ephemeral floating emoji reaction in a 1-1 call. The glyph
    // rides in `payload`; it is relayed to the peer only (no self-echo) and,
    // being non-terminal, neither posts a system message nor touches the
    // ringing slot.
    "react",
];

/// Recognized `kind` discriminators for a voice-channel mesh signal.
/// LC-1138: `renegotiate` is an ephemeral, payload-less request from a viewer
/// whose screen-share tile is black to the sharer, asking it to tear down and
/// rebuild just that peer connection (the scoped screen-blackout recovery). It
/// is relayed to the target like the SDP signals and is never recorded as a
/// voice_event (it carries no diagnostic of its own).
const VOICE_SIGNAL_KINDS: &[&str] = &["offer", "answer", "ice", "renegotiate"];

/// LC-183: recognized `kind`s for the remote-control consent handshake.
const REMOTE_CONTROL_KINDS: &[&str] = &["request", "grant", "deny", "revoke"];

/// LC-186: per-requester cap on remote-control `request` signals per minute.
const REMOTE_CONTROL_REQUEST_CAP: u32 = 10;

/// LC-853: settings key for the workspace-wide remote-control switch. Absent -
/// or any value other than `"true"` - means OFF, so a deployment that never
/// touches it has the whole surface (1:1 DM calls AND huddles) disabled.
/// `deny`/`revoke` stay relayed even when off: an in-flight session must
/// always be endable (fail closed means fail toward *revoked*, not stuck).
pub const REMOTE_CONTROL_ENABLED_KEY: &str = "remote_control_enabled";

/// Upper bound on a relayed signaling payload. An SDP blob is a few KiB;
/// 64 KiB leaves generous headroom while bounding what one peer can push
/// through the relay in a single frame.
const MAX_CALL_PAYLOAD: usize = 64 * 1024;

/// LC-160: authorize a typed-topic subscription. `admin` requires the admin
/// role; `enclave:{id}` requires membership of that enclave; `user:{id}`
/// requires the id to be the caller's own (so a tab only subscribes to its own
/// per-user channel). Unknown / malformed topics are denied.
pub async fn topic_subscribe_allowed(state: &AppState, user: &User, topic: &str) -> bool {
    if topic == "admin" {
        return user.role == "admin";
    }
    match topic.split_once(':') {
        // Site admins get the same god-mode read of an enclave's member/room
        // lists over the topic that `get_landing` already grants them on the
        // page (LC-170), so a non-member admin viewing the landing still sees
        // live updates rather than a silently static list.
        Some(("enclave", id)) => match id.parse::<i64>() {
            Ok(eid) => {
                user.role == "admin"
                    || db::enclave::is_enclave_member(&state.chat, eid, &user.id)
                        .await
                        .unwrap_or(false)
            }
            Err(_) => false,
        },
        Some(("user", id)) => id == user.id,
        // LC-1118: the in-call live diagnostics feed for a voice room. Admin
        // only, only when the call-diagnostics flag is on, and only for a room
        // the admin can access - so a non-admin or a flag-off workspace never
        // joins the fan-out and never receives a call's diagnostics.
        Some(("call_diag", id)) => match id.parse::<i64>() {
            Ok(room_id) => {
                user.role == "admin"
                    && super::feature_flags::rollout(state, &super::feature_flags::CALL_DIAGNOSTICS)
                        .await
                        .is_on()
                    && db::chat::is_room_accessible(&state.chat, room_id, &user.id, true)
                        .await
                        .unwrap_or(false)
            }
            Err(_) => false,
        },
        _ => false,
    }
}

/// LC-838: the user record a live connection authorizes and renders with.
///
/// `handle_socket` takes a `User` from the HTTP upgrade, and until LC-837 that
/// snapshot lived as long as a page: every navigation opened a fresh socket
/// with a fresh record. Now the socket outlives navigation, so the snapshot is
/// re-read at the same point a fresh socket would have taken it (see
/// [`refresh_account`]), and every decision reads the CURRENT snapshot: the
/// receive loop takes one per frame, the send task one per event. Both are
/// `Arc<User>` clones of the inner value, so a refresh is one pointer swap and
/// a read is one refcount bump; neither loop holds the lock across an await.
pub type Account = Arc<Mutex<Arc<User>>>;

/// LC-838: re-read this connection's user record and make it the snapshot both
/// loops will consult from now on.
///
/// Trigger: the `page_context` frame, which the client sends on connect and on
/// every navigation. That restores exactly the freshness the codebase had
/// before LC-837 (one read per page move) rather than inventing a stronger
/// guarantee (a read per frame, on the hot path) or a weaker one (a socket that
/// never re-reads). A user demoted while sitting still on a page keeps their
/// rights until their next page move, as they did before; the alternatives are
/// recorded on LC-838.
///
/// Returns the fresh snapshot, or `None` when the record is gone (the account
/// was deleted) or the account is banned (LC-979), in which case the caller closes the socket: there is no user
/// left to authorize. A transient database error keeps the previous snapshot,
/// because dropping a live call over a hiccup is worse than one stale read.
///
/// `Hub::connections` carries its own copy of the display label (typing,
/// wiki-editing and voice rosters read it), so a rename is pushed there too.
pub async fn refresh_account(
    state: &AppState,
    conn_id: ConnId,
    account: &Account,
) -> Option<Arc<User>> {
    let prev = account.lock().unwrap().clone();
    let fresh: Arc<User> = match db::auth::find_user_by_id(&state.auth, &prev.id).await {
        Ok(Some(rec)) if rec.is_banned => return None,
        Ok(Some(rec)) => Arc::new(rec.into()),
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!(error = %e, user_id = %prev.id, "account refresh failed; keeping the previous snapshot");
            return Some(prev);
        }
    };
    if fresh.display_label() != prev.display_label() {
        state.hub.set_username(conn_id, fresh.display_label());
    }
    *account.lock().unwrap() = fresh.clone();
    Some(fresh)
}

/// LC-1021: a lagged receiver's `RecvError::Lagged` arm cannot see what events
/// it skipped, so a `UserBanned` broadcast dropped in the gap would otherwise
/// go unnoticed until the `refresh_account` backstop next runs, on the
/// connection's next `PageContext` frame. Query the user's current ban status
/// directly so the close-on-ban guarantee does not depend on having received
/// the event at all.
pub async fn user_is_currently_banned(state: &AppState, user_id: &str) -> bool {
    matches!(
        db::auth::find_user_by_id(&state.auth, user_id).await,
        Ok(Some(rec)) if rec.is_banned
    )
}

/// LC-834: rebuild this connection's page-scoped state for the page the client
/// has just landed on.
///
/// The contract is fresh-socket equivalence: afterwards the connection holds
/// exactly what a socket opened from scratch on `ctx`'s page would hold. That is
/// also why this is safe to land ahead of LC-837, where a fresh socket is still
/// what every navigation produces.
///
/// The audit outcome per piece of state:
///
/// - `subscribed` (and the hub's mirror) drops every room but the destination's.
///   A retained room is not inert - `render_new_message_or_bump` reads it as
///   "open in the foreground", so it would advance the read watermark, clear
///   mentions and broadcast a `DmRead` receipt for a room the user has left, and
///   push its messages into the `#messages` list of the room they are on.
/// - `current_enclave` is replaced, `None` included, and the old `enclave:{id}`
///   topic is left. This is the frame's reason for existing: absence cannot mean
///   "left the enclave" while Home and DM pages have always sent nothing.
/// - `dm_seen_msg` is cleared, a fresh socket's caption map being empty. Kept
///   otherwise, so a same-page re-assert (LC-318's reconnect soft-refresh) is a
///   no-op in every respect.
///
/// `admin` / `user:{id}` topics are untouched: not page-scoped. LC-726's rail
/// tile joins `admin` on every page, so keeping it IS the equivalence.
///
/// LC-836: `page` records the authorized destination and the return value says
/// whether this frame MOVED the connection: a previous frame existed and named
/// a different room or enclave. The connect frame (no previous page) and a
/// same-page re-assert both return `false`; the caller pushes a sidebar
/// refresh to this connection only on `true`, because the sidebar sits
/// outside the `#main` swap target and is otherwise left showing the page
/// the tab came from.
pub async fn apply_page_context(
    state: &AppState,
    user: &User,
    conn_id: ConnId,
    scope: &PageScope,
    ctx: PageContext,
) -> bool {
    // Authorize the destination with the same predicates the additive
    // `subscribe` / `subscribe_topic` frames use, so this frame can never grant
    // what those would refuse. A refused id is treated as absent rather than
    // ignored, so the stale page's state still gets torn down.
    let next_room = match ctx.room_id {
        Some(id)
            if db::chat::is_room_accessible(&state.chat, id, &user.id, user.role == "admin")
                .await
                .unwrap_or(false) =>
        {
            Some(id)
        }
        _ => None,
    };
    let next_enclave = match ctx.enclave_id {
        Some(id) if topic_subscribe_allowed(state, user, &format!("enclave:{id}")).await => {
            Some(id)
        }
        _ => None,
    };

    let dropped_rooms: Vec<i64> = {
        let mut set = scope.subscribed.lock().unwrap();
        let stale: Vec<i64> = set
            .iter()
            .copied()
            .filter(|room_id| Some(*room_id) != next_room)
            .collect();
        for room_id in &stale {
            set.remove(room_id);
        }
        if let Some(room_id) = next_room {
            set.insert(room_id);
        }
        stale
    };
    for room_id in &dropped_rooms {
        state.hub.unsubscribe(conn_id, *room_id);
    }
    if let Some(room_id) = next_room {
        state.hub.subscribe(conn_id, room_id);
    }

    let prev_enclave = {
        let mut cur = scope.current_enclave.lock().unwrap();
        std::mem::replace(&mut *cur, next_enclave)
    };
    if prev_enclave != next_enclave {
        if let Some(prev) = prev_enclave {
            state
                .hub
                .unsubscribe_topic(conn_id, &format!("enclave:{prev}"));
        }
    }
    if let Some(eid) = next_enclave {
        state
            .hub
            .subscribe_topic(conn_id, &format!("enclave:{eid}"));
    }

    if !dropped_rooms.is_empty() || prev_enclave != next_enclave {
        scope.dm_seen_msg.lock().unwrap().clear();
    }

    let next = PageContext {
        room_id: next_room,
        enclave_id: next_enclave,
    };
    let prev = scope.page.lock().unwrap().replace(next);
    matches!(prev, Some(p) if p != next)
}

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    OptionalUser(user): OptionalUser,
) -> impl IntoResponse {
    let Some(user) = user else {
        return (http::StatusCode::UNAUTHORIZED, "no session").into_response();
    };
    ws.on_upgrade(move |socket| handle_socket(socket, state, user))
}

async fn handle_socket(socket: WebSocket, state: AppState, user: User) {
    let username = user.display_label().to_string();
    let (conn_id, mut rx, is_first_conn) = state.hub.connect(&user.id, &username);
    if is_first_conn {
        // Re-fetch so the broadcast carries the freshest persisted status,
        // not the snapshot the inject_user middleware took at HTTP time.
        if let Ok(Some(rec)) = db::auth::find_user_by_id(&state.auth, &user.id).await {
            state.hub.broadcast_global(&ChatEvent::UserStatusChanged {
                user_id: rec.id,
                status: rec.status,
                custom_status: rec.custom_status,
            });
        }
    }
    // LC-1057: no activity touch here. A reconnect (network blip, watchdog,
    // laptop wake) is not the person coming back; presence.js sends an
    // `activity` frame on open when the page is actually visible and focused.
    // Record that the in-app notification surface is alive for this user.
    // Bumped again, throttled, on each outbound Mentioned frame in the send
    // task below. Consumed by the email-digest "missed" predicate alongside
    // `last_active_at`; does not influence idle-flip.
    db::auth::bump_last_ws_seen(&state.auth, &user.id).await;
    // LC-838: the user record both loops authorize and render with. `user` is
    // moved in here; from now on each frame and each event takes its own
    // snapshot (the `let user` / `let send_user` shadows below), and the
    // `page_context` frame refreshes it (see `refresh_account`).
    let account: Account = Arc::new(Mutex::new(Arc::new(user)));
    // LC-834: the three bindings below are this connection's PAGE-SCOPED state -
    // they describe the page the client is showing, not the connection itself.
    // They are kept current by the `page_context` frame, which the client sends
    // on connect and on every navigation and which rebuilds all three to what a
    // socket freshly opened on the destination page would hold (see
    // `apply_page_context`). Since LC-837 a nav-panel navigation swaps #main
    // over the live socket, so the frame is what keeps these correct; a link
    // inside #main is still a full page load (a fresh socket) until boosting
    // is widened to it.
    let subscribed: Arc<Mutex<HashSet<i64>>> = Arc::new(Mutex::new(HashSet::new()));
    // Per-connection memory of which own-authored DM message currently shows
    // the "Seen HH:MM" caption, keyed by room_id. Used to clear the previous
    // slot when the peer reads further.
    let dm_seen_msg: Arc<Mutex<HashMap<i64, i64>>> = Arc::new(Mutex::new(HashMap::new()));
    // LC-337: the enclave this connection's page is currently viewing. Learned
    // from the `enclave:{id}` SubscribeTopic frame every enclave page (room,
    // landing, settings) sends on open, and from LC-834's `page_context` frame,
    // which alone can also clear it: absence of an enclave topic cannot mean
    // "left the enclave" while it is also how Home and DM pages have always
    // looked. `render_sidebar` reads it so a whole-sidebar OOB refresh renders
    // the recipient's real context instead of the DM-only shape, which would
    // otherwise clobber the enclave sidebar (blank categories + enclave rooms)
    // on mark-all-read / mute / notify-prefs / room-membership events.
    let current_enclave: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
    // LC-836: the page the last `page_context` frame put this connection on,
    // after authorization; `None` until the first frame. `render_sidebar`
    // reads its room so an OOB sidebar highlights the row this tab is actually
    // on, and `apply_page_context` compares against it to tell a real move
    // (which pushes a sidebar refresh to this one connection) from the connect
    // frame and from LC-318's same-url re-assert, neither of which may.
    let page: Arc<Mutex<Option<PageContext>>> = Arc::new(Mutex::new(None));
    let scope = PageScope {
        subscribed: subscribed.clone(),
        dm_seen_msg: dm_seen_msg.clone(),
        current_enclave: current_enclave.clone(),
        page: page.clone(),
    };
    let (mut tx, mut rx_ws) = socket.split();
    // LC-1208: when this connection started, and (in ms since then) when the send
    // task last wrote a frame. The close log compares the latter with the last
    // inbound frame, which tells a stalled server loop (nothing sent for a long
    // time) from frames lost between server and browser (sent, never received).
    let opened_at = Instant::now();
    let last_out_ms = Arc::new(AtomicU64::new(0));
    let send_last_out = last_out_ms.clone();

    let send_state = state.clone();
    let send_account = account.clone();
    let send_subscribed = subscribed.clone();
    let send_dm_seen = dm_seen_msg.clone();
    let send_current_enclave = current_enclave.clone();
    let send_page = page.clone();
    let mut send = tokio::spawn(async move {
        let mut ping = tokio::time::interval(Duration::from_secs(30));
        ping.tick().await;
        // Per-connection throttle for `last_ws_seen_at` bumps. The
        // connection-open bump just happened in the parent handler, so the
        // next bump is allowed in WS_BUMP_THROTTLE from now.
        const WS_BUMP_THROTTLE: Duration = Duration::from_secs(300);
        let mut last_ws_bump: std::time::Instant = std::time::Instant::now();
        // LC-1208: cap how long a single event render may hold this select loop.
        // Each render awaits DB + template work; under DB/pool contention one can
        // stall, and because the 30s keepalive ping shares this loop, a stalled
        // render starves the ping. Clients pong only in reply to that ping, so a
        // starved ping stops their pongs and the 90s read timeout reaps the
        // (healthy) connection - which, across a global stall, reaps many at once
        // and triggers a reconnect/#main-refetch storm that overloads the host.
        // Bounding the render keeps the ping punctual; a render over budget is
        // skipped and the LC-1200 resync catches that connection up.
        const RENDER_BUDGET: Duration = Duration::from_secs(10);
        let mark_sent =
            || send_last_out.store(opened_at.elapsed().as_millis() as u64, Ordering::Relaxed);
        // LC-1208: the loop's value is why the send task ended, for the close log.
        loop {
            tokio::select! {
                evt = rx.recv() => {
                    match evt {
                        Ok(e) => {
                            // LC-838: the current user record for this event.
                            let send_user: Arc<User> = send_account.lock().unwrap().clone();
                            // LC-979: a ban of this user ends the socket now.
                            if matches!(&e, ChatEvent::UserBanned { user_id } if user_id == &send_user.id) {
                                let _ = tx.send(Message::Close(None)).await;
                                break "user banned";
                            }
                            // LC-337: snapshot this connection's current enclave
                            // (Copy) so the guard is not held across the awaits
                            // in the arms below. Read fresh each event because
                            // the value changes after connect: the first
                            // SubscribeTopic frame sets it, and LC-834's
                            // `page_context` frame replaces it on every move.
                            let cur_enclave = *send_current_enclave.lock().unwrap();
                            // LC-836: same snapshot discipline for the page's
                            // room, which the sidebar renders as the active row.
                            let cur_room = send_page.lock().unwrap().and_then(|p| p.room_id);
                            let rendered = match tokio::time::timeout(RENDER_BUDGET, async { match &e {
                                ChatEvent::NewMessage {
                                    message,
                                    client_id,
                                    render,
                                    ..
                                } => {
                                    render_new_message_or_bump(
                                        &send_state,
                                        message,
                                        render,
                                        client_id.as_deref(),
                                        &send_user,
                                        &send_subscribed,
                                    )
                                    .await
                                }
                                ChatEvent::MessageEdited { render, .. }
                                | ChatEvent::MessageRegrouped { render, .. }
                                | ChatEvent::VoiceTranscribed { render, .. }
                                | ChatEvent::AttachmentAltChanged { render, .. } => {
                                    render_edited_message(&send_state, render, &send_user).await
                                }
                                ChatEvent::ReactionAdded { render, .. }
                                | ChatEvent::ReactionRemoved { render, .. } => {
                                    render_reaction_bar(&send_state, render, &send_user.id).await
                                }
                                ChatEvent::Acknowledged { message_id, .. } => {
                                    render_ack_bar(&send_state, *message_id, &send_user.id).await
                                }
                                ChatEvent::AckRequiredChanged { render, .. } => {
                                    render_ack_required(&send_state, &send_user, render).await
                                }
                                ChatEvent::PollUpdated { message_id, .. } => {
                                    render_poll(&send_state, *message_id, &send_user.id).await
                                }
                                ChatEvent::FollowUpUpdated { message_id, .. } => {
                                    render_follow_up(&send_state, *message_id, &send_user.id).await
                                }
                                ChatEvent::DmRead { user_id, room_id, last_read_message_id, read_at } => {
                                    render_dm_read(
                                        &send_state,
                                        &send_user,
                                        *room_id,
                                        user_id,
                                        *last_read_message_id,
                                        read_at,
                                        &send_dm_seen,
                                    )
                                    .await
                                }
                                ChatEvent::RoomMemberAdded { user_id, .. }
                                | ChatEvent::RoomMemberRemoved { user_id, .. } => {
                                    if user_id == &send_user.id {
                                        render_sidebar(&send_state, &send_user, cur_enclave, cur_room).await
                                    } else {
                                        None
                                    }
                                }
                                // LC-161: the invitations page updates live.
                                // Both events broadcast_to_user, so this conn
                                // only receives them when send_user is the
                                // invitee; render the fresh list OOB.
                                ChatEvent::EnclaveInvitationCreated { invitee_id }
                                | ChatEvent::EnclaveInvitationResolved { invitee_id }
                                    if invitee_id == &send_user.id =>
                                {
                                    // LC-769: also refresh the global #sidebar so
                                    // the invitations indicator (banner + Home
                                    // rail badge) appears and clears live, not
                                    // only the invitations page the recipient is
                                    // almost never looking at.
                                    render_invitation_change(
                                        &send_state,
                                        &send_user,
                                        cur_enclave,
                                        cur_room,
                                    )
                                    .await
                                }
                                // LC-172: enclave member list changed. Broadcast
                                // on the enclave:{id} topic, so only connections
                                // subscribed to that enclave reach here. Renders
                                // the per-viewer settings members list OOB
                                // (#lc-enclave-settings-members); dropped on tabs
                                // not on that enclave's settings page.
                                ChatEvent::EnclaveMemberAdded { enclave_id, .. }
                                | ChatEvent::EnclaveMemberRemoved { enclave_id, .. }
                                | ChatEvent::EnclaveMemberRoleChanged { enclave_id, .. } => {
                                    render_enclave_members(&send_state, &send_user, *enclave_id)
                                        .await
                                }
                                // LC-174: an enclave's room set changed. Refresh
                                // the enclave-keyed sidebar nav (#sidebar-nav-{eid}),
                                // rendered per recipient; htmx applies it only on
                                // connections whose current page is that enclave.
                                ChatEvent::EnclaveRoomAdded { enclave_id, .. }
                                | ChatEvent::EnclaveRoomRemoved { enclave_id, .. } => {
                                    render_enclave_sidebar_nav(
                                        &send_state,
                                        &send_user,
                                        *enclave_id,
                                    )
                                    .await
                                }
                                // LC-173: the editor's own profile changed.
                                // broadcast_to_user fans to all their tabs;
                                // refresh the sidebar self block OOB. Gated to
                                // the editor (defensive; the event is only ever
                                // routed to them via broadcast_to_user).
                                ChatEvent::UserProfileChanged { user_id }
                                    if user_id == &send_user.id =>
                                {
                                    render_own_profile(&send_state, &send_user.id).await
                                }
                                // LC-178: the viewer's saved set changed.
                                // broadcast_to_user fans to all their tabs;
                                // refresh the /saved list OOB (dropped on tabs
                                // not on /saved). Gated to the owner (defensive).
                                ChatEvent::SavedChanged { user_id }
                                    if user_id == &send_user.id =>
                                {
                                    render_saved_list(&send_state, &send_user).await
                                }
                                // LC-250: the viewer marked everything read.
                                // broadcast_to_user fans to all their tabs;
                                // re-render the sidebar so cleared badges land
                                // live. Gated to the owner (defensive).
                                // LC-836: `PageChanged` is this connection's
                                // own move to another page over a live socket.
                                // The sidebar sits outside the `#main` swap
                                // target, so it is the one part of the shell a
                                // navigation leaves behind: re-render it whole
                                // for the destination (active row, the badge
                                // the page GET just cleared, enclave-keyed nav)
                                // through the same OOB path mark-all-read uses.
                                ChatEvent::ReadAllChanged { user_id }
                                | ChatEvent::PageChanged { user_id }
                                    if user_id == &send_user.id =>
                                {
                                    render_sidebar(&send_state, &send_user, cur_enclave, cur_room).await
                                }
                                // LC-239: the viewer saved or cleared a draft.
                                // broadcast_to_user fans to all their tabs;
                                // swap the sidebar draft badge OOB
                                // (#lc-draft-{room_id}). Tabs whose current page
                                // lacks that sidebar row drop the swap. Gated to
                                // the owner (defensive; the event is only ever
                                // routed to them via broadcast_to_user). No DB
                                // read: the event already carries the new state.
                                ChatEvent::DraftChanged {
                                    user_id,
                                    room_id,
                                    has_draft,
                                } if user_id == &send_user.id => {
                                    crate::views::ws_fragments::DraftBadgeFragment {
                                        room_id: *room_id,
                                        has_draft: *has_draft,
                                    }
                                    .render()
                                    .ok()
                                }
                                // LC-175: a user's admin-list row changed.
                                // Broadcast on the `admin` topic (only admins
                                // can subscribe), so every admin's open user
                                // list updates the row OOB. Same row for all
                                // admins; one render serves every recipient.
                                // Standalone-only: the admin routes module (and
                                // its row builder) is #[cfg(standalone)]; in
                                // saas this event is never broadcast and falls
                                // through to render_event (None).
                                #[cfg(feature = "standalone")]
                                ChatEvent::AdminUserChanged { user_id, removed } => {
                                    render_admin_user_row(&send_state, user_id, *removed).await
                                }
                                // LC-177: admin room-list row changed. Same
                                // admin-topic / standalone-only shape as the
                                // user row above.
                                #[cfg(feature = "standalone")]
                                ChatEvent::AdminRoomChanged { room_id, removed } => {
                                    render_admin_room_row(&send_state, *room_id, *removed).await
                                }
                                // LC-334: the open report set changed. Re-query +
                                // render the queue list + nav badge OOB for every
                                // admin (same fragment for all; one render serves
                                // every recipient). Standalone-only: the admin
                                // queue is #[cfg(standalone)]; in saas this event
                                // is never broadcast and falls through to
                                // render_event (None).
                                #[cfg(feature = "standalone")]
                                ChatEvent::AdminReportChanged => {
                                    render_admin_reports(&send_state).await
                                }
                                #[cfg(feature = "standalone")]
                                ChatEvent::AdminSupportChanged => {
                                    render_admin_support(&send_state).await
                                }
                                // LC-859: a voice-call event was logged. Re-query
                                // + render the log list OOB for every admin (same
                                // fragment for all). Standalone-only, like the
                                // report/support queues; in saas this event is
                                // never rendered and falls through to
                                // render_event (None).
                                #[cfg(feature = "standalone")]
                                ChatEvent::AdminVoiceLogChanged => {
                                    render_admin_voice_log(&send_state).await
                                }
                                // LC-719: support-bubble panel push. Rendered per
                                // recipient (only the addressed user's connections
                                // receive it via broadcast_to_user) as an OOB swap
                                // into #lc-support-thread. Both build modes.
                                ChatEvent::SupportThreadChanged { user_id }
                                    if user_id == &send_user.id =>
                                {
                                    crate::routes::support_panel::render_thread_oob(
                                        &send_state,
                                        &send_user,
                                    )
                                    .await
                                }
                                ChatEvent::ThreadReply {
                                    parent_id,
                                    message,
                                    render,
                                } => {
                                    render_thread_reply(
                                        &send_state,
                                        *parent_id,
                                        message,
                                        render,
                                        &send_user,
                                    )
                                    .await
                                }
                                ChatEvent::Mentioned {
                                    mentioned_user_id,
                                    room_id,
                                    ..
                                } if mentioned_user_id == &send_user.id => {
                                    // `MuteMode::All` suppresses the event
                                    // entirely for both room and DM kinds.
                                    // `ExceptMentions` falls through to render;
                                    // it is unreachable for DM rooms via the
                                    // API (`set_dm_mute` only writes None/All)
                                    // but a corrupt row would render rather
                                    // than crash.
                                    let allow = db::notifications::room_mute_mode(
                                        &send_state.chat,
                                        &send_user.id,
                                        *room_id,
                                    )
                                    .await
                                    .unwrap_or(db::notifications::MuteMode::None)
                                    .allows_room_mention();
                                    let notify = if allow {
                                        // The in-app surface is about to fire
                                        // for this user. Record it for the
                                        // digest, throttled per-connection so
                                        // bursty rooms do not amplify writes.
                                        if last_ws_bump.elapsed() >= WS_BUMP_THROTTLE {
                                            db::auth::bump_last_ws_seen(
                                                &send_state.auth,
                                                &send_user.id,
                                            )
                                            .await;
                                            last_ws_bump = std::time::Instant::now();
                                        }
                                        render_mentioned(&e)
                                    } else {
                                        None
                                    };
                                    // LC-179: a new mention also enters the
                                    // /activity feed, so reveal that page's
                                    // refresh bar regardless of toast-mute. The
                                    // #lc-activity-refresh id exists only on
                                    // /activity, so other connections drop it.
                                    let mut out = notify.unwrap_or_default();
                                    if let Ok(bar) =
                                        crate::views::ws_fragments::ActivityRefreshFragment.render()
                                    {
                                        out.push_str(&bar);
                                    }
                                    if out.is_empty() {
                                        None
                                    } else {
                                        Some(out)
                                    }
                                }
                                ChatEvent::MentionCleared {
                                    mentioned_user_id, ..
                                } if mentioned_user_id == &send_user.id => {
                                    render_mention_cleared(&e)
                                }
                                // LC-63: reminder toast. No mute check - the
                                // user explicitly asked to be pinged.
                                ChatEvent::Reminder { user_id, .. }
                                    if user_id == &send_user.id =>
                                {
                                    render_reminder(&e)
                                }
                                ChatEvent::RoomNotifyPrefsChanged { user_id, .. }
                                    if user_id == &send_user.id =>
                                {
                                    render_sidebar(&send_state, &send_user, cur_enclave, cur_room).await
                                }
                                ChatEvent::DmMuteChanged { .. } => {
                                    // Routed only via
                                    // `Hub::broadcast_to_user(muter_id, ...)`,
                                    // so reaching this arm already implies
                                    // the recipient is the muter. Re-render
                                    // the sidebar OOB so the peer row's
                                    // greyed-link class and unread-badge
                                    // visibility flip in this tab.
                                    render_sidebar(&send_state, &send_user, cur_enclave, cur_room).await
                                }
                                ChatEvent::SidebarCategoriesChanged { enclave_id } => {
                                    // LC-331: shared category state changed in
                                    // an enclave this user is a member of
                                    // (add / delete / rename / reorder / a
                                    // chat moved between categories). Re-render
                                    // the enclave-keyed sidebar nav so members
                                    // viewing that enclave pick up the change
                                    // in place. This MUST use the
                                    // `#sidebar-nav-{enclave_id}` fragment (not
                                    // the whole-sidebar DM-only shape from
                                    // `render_sidebar`): the DM-only shape has
                                    // no categories or enclave rooms, so
                                    // swapping it over `#sidebar` blanked the
                                    // chat list on add/delete and reverted a
                                    // just-completed chat move. The enclave-id
                                    // target is self-limiting, so a connection
                                    // on Home / a different enclave / a stale
                                    // subscription drops the swap.
                                    render_enclave_sidebar_nav(
                                        &send_state,
                                        &send_user,
                                        *enclave_id,
                                    )
                                    .await
                                }
                                ChatEvent::MessagePinned { render, .. } => {
                                    // Fan out: re-render this viewer's
                                    // bubble OOB (so its hover menu flips
                                    // Pin -> Unpin) and the pinned-strip
                                    // OOB. Per-viewer because can_edit/
                                    // can_delete and the strip's "See all"
                                    // URL depend on identity.
                                    render_pin_event(&send_state, &send_user, render).await
                                }
                                ChatEvent::MessageUnpinned { render, .. } => {
                                    render_pin_event(&send_state, &send_user, render).await
                                }
                                ChatEvent::CallSignal { to_user_id, .. }
                                    if to_user_id == &send_user.id =>
                                {
                                    render_call_signal(&e)
                                }
                                // LC-183: remote-control consent signal, gated +
                                // relayed to this user by relay_control_signal.
                                ChatEvent::RemoteControlSignal { to_user_id, .. }
                                    if to_user_id == &send_user.id =>
                                {
                                    render_control_signal(&e)
                                }
                                ChatEvent::VoiceJoined { .. }
                                | ChatEvent::VoiceLeft { .. }
                                | ChatEvent::VoiceMuteChanged { .. }
                                | ChatEvent::VoiceScreenChanged { .. }
                                | ChatEvent::VoiceControlChanged { .. }
                                | ChatEvent::VoiceHandChanged { .. }
                                | ChatEvent::VoiceForceMuteChanged { .. }
                                | ChatEvent::VoiceUnmuteRequested { .. }
                                | ChatEvent::VoiceReaction { .. } => render_voice_event(&e),
                                // LC-494: re-render the stage roster per viewer
                                // (host controls + own-state differ per viewer).
                                ChatEvent::StageChanged { room_id } => {
                                    super::stage::render_panel(&send_state, &send_user, *room_id)
                                        .await
                                }
                                ChatEvent::VoiceRoster { to_user_id, .. }
                                | ChatEvent::VoiceSignal { to_user_id, .. }
                                    if to_user_id == &send_user.id =>
                                {
                                    render_voice_event(&e)
                                }
                                // LC-611: huddle ring, addressed to one member.
                                ChatEvent::HuddleStarted { to_user_id, .. }
                                    if to_user_id == &send_user.id =>
                                {
                                    render_huddle_ring(&e)
                                }
                                // LC-612: sidebar in-call indicator, per member.
                                ChatEvent::HuddlePresence { to_user_id, .. }
                                    if to_user_id == &send_user.id =>
                                {
                                    render_incall_badge(&e)
                                }
                                // LC-393: call-transcription control + captions,
                                // per-recipient like the call/voice signals.
                                ChatEvent::TranscriptStarted { to_user_id, .. }
                                | ChatEvent::TranscriptEnded { to_user_id, .. }
                                | ChatEvent::TranscriptAgentActive { to_user_id, .. }
                                    if to_user_id == &send_user.id =>
                                {
                                    render_transcript_control(&e)
                                }
                                ChatEvent::TranscriptSegment { to_user_id, .. }
                                    if to_user_id == &send_user.id =>
                                {
                                    render_transcript_segment(&e)
                                }
                                // LC-1118: in-call diagnostics row, delivered to
                                // whoever is subscribed to call_diag:{room}.
                                // LC-1147 made `post_role` drop that subscription
                                // on every live connection the instant a role
                                // change takes the user off `admin`, so no
                                // per-recipient role check is needed here either:
                                // a demoted admin's socket is already off the
                                // topic by the time this fires.
                                ChatEvent::CallDiag { .. } => render_call_diag(&e),
                                _ => render_event(&e),
                            } }).await {
                                Ok(r) => r,
                                // LC-1208: render stalled past the budget. Skip this
                                // event (the LC-1200 resync recovers it) so the loop
                                // returns to the select and the keepalive ping fires.
                                Err(_) => {
                                    tracing::warn!(user = %send_user.id, "ws event render exceeded budget; skipped to keep the keepalive ping punctual");
                                    None
                                }
                            };
                            if let Some(html) = rendered {
                                if tx.send(Message::Text(html.into())).await.is_err() {
                                    break "event write failed";
                                }
                                mark_sent();
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            // LC-1021: the skipped events may have included this
                            // user's UserBanned close signal, which the match
                            // above would never see. Check directly rather than
                            // waiting for the PageContext backstop.
                            let send_user: Arc<User> = send_account.lock().unwrap().clone();
                            if user_is_currently_banned(&send_state, &send_user.id).await {
                                let _ = tx.send(Message::Close(None)).await;
                                break "user banned";
                            }
                            // LC-1200: this connection fell behind and `skipped`
                            // live events were dropped from its queue - the cause
                            // of a teammate's message silently not arriving. Log it
                            // (previously invisible), then ask the client to resync:
                            // a `<!-- resync -->` comment frame is a no-op swap (like
                            // the ping) that layout.html recognises and answers with
                            // the same soft-refresh of #main it runs on reconnect,
                            // so the dropped messages are caught up instead of lost.
                            tracing::warn!(
                                user = %send_user.id,
                                skipped,
                                "ws connection lagged; events dropped, requesting client resync"
                            );
                            if tx
                                .send(Message::Text("<!-- resync -->".into()))
                                .await
                                .is_err()
                            {
                                break "resync write failed";
                            }
                            mark_sent();
                            continue;
                        }
                        Err(_) => {
                            // LC-1200: the sender was dropped (hub teardown / server
                            // shutdown); the loop is ending for this connection.
                            tracing::debug!(
                                user = %send_account.lock().unwrap().id,
                                "ws send loop: broadcast channel closed"
                            );
                            break "broadcast channel closed";
                        }
                    }
                }
                _ = ping.tick() => {
                    // Send an HTML-comment text frame as the heartbeat. The
                    // client uses any inbound `htmx:wsAfterMessage` to reset its
                    // half-open watchdog. Comments are not `fragment.children`
                    // for `htmx-ext-ws`, so the swap path renders a no-op.
                    if tx.send(Message::Text("<!-- ping -->".into())).await.is_err() {
                        break "ping write failed";
                    }
                    mark_sent();
                }
            }
        }
    });

    // LC-979: also stop reading when the send task ends (a ban closes it).
    // LC-1057: a connection that sends nothing for READ_TIMEOUT (three missed
    // pongs to the 30s ping) is half-open or abandoned; drop it so it stops
    // counting as online. The send-side ping only notices a dead socket when
    // the kernel finally fails the write, which can take many minutes.
    const READ_TIMEOUT: Duration = Duration::from_secs(90);
    // LC-1208: why the read loop ended. Every exit sets it and the connection's
    // close is logged once below, so a "kicked out" drop always leaves a line.
    let mut close_code: Option<u16> = None;
    let mut close_text = String::new();
    let mut last_in = opened_at;
    let mut frames_in: u64 = 0;
    let mut send_finished = false;
    let end_reason: String = loop {
        let next = tokio::select! {
            joined = &mut send => {
                send_finished = true;
                break match joined {
                    Ok(why) => format!("send task ended: {why}"),
                    Err(e) => format!("send task failed: {e}"),
                };
            }
            m = tokio::time::timeout(READ_TIMEOUT, rx_ws.next()) => m,
        };
        let msg = match next {
            Err(_) => {
                // LC-1057: half-open / abandoned. LC-1200: info-level (was debug) with
                // the user, so the "kicked out" disconnects show up in production logs.
                tracing::info!(
                    conn_id,
                    user = %account.lock().unwrap().id,
                    "ws read timeout (no inbound for 90s); closing connection"
                );
                break "read timeout".into();
            }
            // The peer or something between (a proxy, the network) dropped the
            // TCP connection without a WebSocket close frame.
            Ok(None) => {
                break "stream ended without a close frame".into();
            }
            Ok(Some(Err(e))) => {
                break format!("socket error: {e}");
            }
            Ok(Some(Ok(m))) => m,
        };
        last_in = Instant::now();
        frames_in += 1;
        match msg {
            Message::Text(text) => {
                if let Ok(frame) = serde_json::from_str::<ClientFrame>(text.as_str()) {
                    // LC-838: the current user record for this frame, and the
                    // display label the call / voice paths attach to it.
                    let user: Arc<User> = account.lock().unwrap().clone();
                    let username = user.display_label().to_string();
                    match frame {
                        ClientFrame::Subscribe { room_id } => {
                            // LC-637: authorize the subscribe frame with the SAME
                            // predicate as the HTTP room handler. The old match
                            // special-cased dm/private and treated every other
                            // room_type (public, etc.) as globally open, so a
                            // non-member of an enclave could join a public room's
                            // fan-out set and receive its live message bodies.
                            // is_room_accessible covers all three room types plus
                            // the site-admin god-mode that topic_subscribe_allowed
                            // also grants, so the dm/private branches are subsumed.
                            let is_admin = user.role == "admin";
                            let allowed = db::chat::is_room_accessible(
                                &state.chat,
                                room_id,
                                &user.id,
                                is_admin,
                            )
                            .await
                            .unwrap_or(false);
                            if allowed {
                                state.hub.subscribe(conn_id, room_id);
                                subscribed.lock().unwrap().insert(room_id);
                            }
                        }
                        ClientFrame::SubscribeTopic { topic } => {
                            // LC-160: authorize per topic kind before joining
                            // the fan-out set. Unauthorized subscribes are
                            // silently dropped (the client simply gets no
                            // updates for a topic it cannot see).
                            if topic_subscribe_allowed(&state, &user, &topic).await {
                                state.hub.subscribe_topic(conn_id, &topic);
                                // LC-337: remember the page's enclave so a
                                // whole-sidebar OOB refresh (render_sidebar)
                                // renders this recipient's real context instead
                                // of the DM-only shape. Only `enclave:{id}`
                                // topics set it; `user:{id}` / `admin` do not.
                                if let Some(eid) = topic
                                    .strip_prefix("enclave:")
                                    .and_then(|s| s.parse::<i64>().ok())
                                {
                                    *current_enclave.lock().unwrap() = Some(eid);
                                }
                            }
                        }
                        ClientFrame::PageContext(ctx) => {
                            // LC-838: a page move is where a fresh socket used
                            // to re-read the user; re-read here, BEFORE the
                            // destination is authorized, so a demoted admin
                            // is refused the enclave they no longer belong to.
                            // A deleted account closes the socket.
                            let user = match refresh_account(&state, conn_id, &account).await {
                                Some(u) => u,
                                None => {
                                    break "account no longer exists".into();
                                }
                            };
                            let moved =
                                apply_page_context(&state, &user, conn_id, &scope, ctx).await;
                            // LC-836: a real move (not the connect frame, not
                            // a same-page re-assert) re-renders this one
                            // connection's sidebar for the destination. The
                            // page GET already marked the room read, but its
                            // `DmRead` fans out to the room's subscribers, and
                            // this connection was not one of them yet; the
                            // active row is per page and nothing else sets it.
                            if moved {
                                state.hub.send_to_conn(
                                    conn_id,
                                    &ChatEvent::PageChanged {
                                        user_id: user.id.clone(),
                                    },
                                );
                            }
                        }
                        ClientFrame::Activity => {
                            super::touch_user_and_maybe_broadcast(&state, &user.id).await;
                        }
                        ClientFrame::Pong => {}
                        ClientFrame::Typing { room_id } => {
                            if subscribed.lock().unwrap().contains(&room_id) {
                                state.hub.notify_typing(conn_id, room_id);
                                super::touch_user_and_maybe_broadcast(&state, &user.id).await;
                            }
                        }
                        ClientFrame::ThreadTyping { room_id, parent_id } => {
                            if subscribed.lock().unwrap().contains(&room_id) {
                                state.hub.notify_thread_typing(conn_id, room_id, parent_id);
                                super::touch_user_and_maybe_broadcast(&state, &user.id).await;
                            }
                        }
                        ClientFrame::WikiEditing { room_id } => {
                            if subscribed.lock().unwrap().contains(&room_id) {
                                state.hub.notify_wiki_editing(conn_id, room_id);
                                super::touch_user_and_maybe_broadcast(&state, &user.id).await;
                            }
                        }
                        ClientFrame::CallSignal {
                            room_id,
                            kind,
                            payload,
                        } => {
                            relay_call_signal(&state, &user, &username, room_id, &kind, payload)
                                .await;
                        }
                        ClientFrame::RemoteControlSignal { room_id, kind } => {
                            relay_control_signal(&state, &user, &username, room_id, &kind).await;
                        }
                        ClientFrame::VoiceJoin { room_id } => {
                            handle_voice_join(&state, &user, &username, conn_id, room_id).await;
                        }
                        ClientFrame::VoiceLeave { room_id } => {
                            let _ = room_id;
                            handle_voice_leave(&state, conn_id, "left");
                        }
                        ClientFrame::VoiceSignal {
                            room_id,
                            target_user_id,
                            kind,
                            payload,
                        } => {
                            relay_voice_signal(
                                &state,
                                &user,
                                &username,
                                conn_id,
                                room_id,
                                &target_user_id,
                                &kind,
                                payload,
                            );
                        }
                        ClientFrame::VoiceMute { room_id, muted } => {
                            // Only a participant of the channel may announce mute
                            // state, and only to that channel's subscribers.
                            // LC-984: over-limit frames are dropped silently, before
                            // the broadcast and the log write.
                            if state.hub.is_in_voice_room(conn_id, room_id)
                                && matches!(
                                    state.rate_limits.check(
                                        crate::rate_limit::RateLimitKind::VoiceMute,
                                        &user.id,
                                        VOICE_MUTE_PER_MINUTE,
                                    ),
                                    crate::rate_limit::Outcome::Allow
                                )
                            {
                                state.hub.broadcast_to_room(
                                    room_id,
                                    &ChatEvent::VoiceMuteChanged {
                                        room_id,
                                        user_id: user.id.clone(),
                                        muted,
                                    },
                                );
                                // LC-859: log the mute broadcast so LC-764-style
                                // mute divergence is visible in the record.
                                // LC-1122: no just-opened call id in hand here, so
                                // this is the one query site needs to stamp the
                                // event with its call.
                                let call_id = db::voice_calls::open_id(&state.chat, room_id)
                                    .await
                                    .unwrap_or(None);
                                record_voice_event(
                                    &state,
                                    room_id,
                                    &user.id,
                                    &username,
                                    if muted { "mute" } else { "unmute" },
                                    None,
                                    call_id,
                                )
                                .await;
                            }
                        }
                        ClientFrame::VoiceScreen { room_id, sharing } => {
                            // Same gate as mute: only a channel participant may
                            // announce, and only to that channel's subscribers.
                            if state.hub.is_in_voice_room(conn_id, room_id) {
                                // LC-853: the hub tracks who shares so the
                                // remote-control relay can route a request to
                                // the sharer; a stop auto-revokes any control
                                // session on the vanished surface.
                                state.hub.set_voice_screen(room_id, &user.id, sharing);
                                if !sharing {
                                    end_control_on_share_stop(&state, room_id, &user.id).await;
                                }
                                state.hub.broadcast_to_room(
                                    room_id,
                                    &ChatEvent::VoiceScreenChanged {
                                        room_id,
                                        user_id: user.id.clone(),
                                        sharing,
                                    },
                                );
                            }
                        }
                        ClientFrame::VoiceReaction { room_id, emoji } => {
                            // LC-825: an ephemeral floating reaction. Same
                            // participant gate as mute/screen; the glyph is
                            // validated so the wire only ever carries one emoji;
                            // a per-user rate limit drops the excess of a spam
                            // burst silently (no error frame - a burst should feel
                            // free, and the client caps what it animates anyway).
                            // Fans out to the CALL's participants, not everyone
                            // reading the room. Nothing is stored: no message
                            // row, no call-event notice, no transcript entry.
                            if state.hub.is_in_voice_room(conn_id, room_id) {
                                if let Some(emoji) = validate_reaction_emoji(&emoji) {
                                    let allowed = matches!(
                                        state.rate_limits.check(
                                            crate::rate_limit::RateLimitKind::CallReaction,
                                            &user.id,
                                            CALL_REACTIONS_PER_MINUTE,
                                        ),
                                        crate::rate_limit::Outcome::Allow
                                    );
                                    if allowed {
                                        let event = ChatEvent::VoiceReaction {
                                            room_id,
                                            user_id: user.id.clone(),
                                            username: user.display_label().to_string(),
                                            emoji,
                                        };
                                        for uid in state.hub.voice_room_users(room_id) {
                                            state.hub.broadcast_to_user(&uid, &event);
                                        }
                                    }
                                }
                            }
                        }
                        ClientFrame::VoiceHand { room_id, raised } => {
                            // LC-1232: self raise/lower. Same participant gate as
                            // mute/screen; broadcast only a real state change.
                            // A raise restores a held queue position from a
                            // recent reconnect instead of always appending to
                            // the back.
                            let changed = state.hub.is_in_voice_room(conn_id, room_id)
                                && if raised {
                                    state.hub.restore_or_raise_voice_hand(room_id, &user.id)
                                } else {
                                    state.hub.set_voice_hand(room_id, &user.id, raised)
                                };
                            if changed {
                                state.hub.broadcast_to_room(
                                    room_id,
                                    &ChatEvent::VoiceHandChanged {
                                        room_id,
                                        user_id: user.id.clone(),
                                        raised,
                                    },
                                );
                            }
                        }
                        ClientFrame::VoiceLowerHand {
                            room_id,
                            target_user_id,
                        } => {
                            // LC-1232: a moderator lowers one hand. Participant
                            // gate + the room-moderator gate (fail closed on a DB
                            // error). Broadcast only when it was actually raised.
                            // A target mid-grace-window (dropped but not yet
                            // expired) is held, not in the live queue, so also
                            // clear their hold or the lower would silently
                            // no-op and the hand would reappear on reconnect.
                            if state.hub.is_in_voice_room(conn_id, room_id)
                                && db::room_rbac::is_room_moderator(
                                    &state.chat,
                                    room_id,
                                    &user.id,
                                    &user.role,
                                )
                                .await
                                .unwrap_or(false)
                                && {
                                    let was_live =
                                        state.hub.set_voice_hand(room_id, &target_user_id, false);
                                    let was_held =
                                        state.hub.clear_voice_hand_hold(room_id, &target_user_id);
                                    was_live || was_held
                                }
                            {
                                state.hub.broadcast_to_room(
                                    room_id,
                                    &ChatEvent::VoiceHandChanged {
                                        room_id,
                                        user_id: target_user_id,
                                        raised: false,
                                    },
                                );
                            }
                        }
                        ClientFrame::VoiceLowerAllHands { room_id } => {
                            // LC-1232: a moderator lowers every raised hand.
                            if state.hub.is_in_voice_room(conn_id, room_id)
                                && db::room_rbac::is_room_moderator(
                                    &state.chat,
                                    room_id,
                                    &user.id,
                                    &user.role,
                                )
                                .await
                                .unwrap_or(false)
                            {
                                for uid in state.hub.clear_voice_hands(room_id) {
                                    state.hub.broadcast_to_room(
                                        room_id,
                                        &ChatEvent::VoiceHandChanged {
                                            room_id,
                                            user_id: uid,
                                            raised: false,
                                        },
                                    );
                                }
                            }
                        }
                        ClientFrame::VoiceForceMute {
                            room_id,
                            target_user_id,
                        } => {
                            // LC-1246: a moderator force-mutes a participant for
                            // the whole call. Participant gate + room-moderator
                            // gate (fail closed on a DB error). Broadcast only a
                            // real state change; `by` is the actor's display name.
                            if state.hub.is_in_voice_room(conn_id, room_id)
                                && db::room_rbac::is_room_moderator(
                                    &state.chat,
                                    room_id,
                                    &user.id,
                                    &user.role,
                                )
                                .await
                                .unwrap_or(false)
                                && state
                                    .hub
                                    .set_voice_force_mute(room_id, &target_user_id, true)
                            {
                                state.hub.broadcast_to_room(
                                    room_id,
                                    &ChatEvent::VoiceForceMuteChanged {
                                        room_id,
                                        user_id: target_user_id,
                                        muted: true,
                                        by: username.clone(),
                                    },
                                );
                            }
                        }
                        ClientFrame::VoiceForceUnmute {
                            room_id,
                            target_user_id,
                        } => {
                            // LC-1246: a moderator lifts a force-mute. Same gates;
                            // broadcast only when it was actually set. The target
                            // client drops the enforcement but leaves the mic off.
                            if state.hub.is_in_voice_room(conn_id, room_id)
                                && db::room_rbac::is_room_moderator(
                                    &state.chat,
                                    room_id,
                                    &user.id,
                                    &user.role,
                                )
                                .await
                                .unwrap_or(false)
                                && state
                                    .hub
                                    .set_voice_force_mute(room_id, &target_user_id, false)
                            {
                                state.hub.broadcast_to_room(
                                    room_id,
                                    &ChatEvent::VoiceForceMuteChanged {
                                        room_id,
                                        user_id: target_user_id,
                                        muted: false,
                                        by: username.clone(),
                                    },
                                );
                            }
                        }
                        ClientFrame::VoiceUnmuteRequest {
                            room_id,
                            target_user_id,
                        } => {
                            // LC-1246: a moderator asks a self-muted participant
                            // to unmute. Transient prompt; never touches the mic,
                            // sets no flag. Same participant + moderator gates.
                            if state.hub.is_in_voice_room(conn_id, room_id)
                                && db::room_rbac::is_room_moderator(
                                    &state.chat,
                                    room_id,
                                    &user.id,
                                    &user.role,
                                )
                                .await
                                .unwrap_or(false)
                            {
                                state.hub.broadcast_to_room(
                                    room_id,
                                    &ChatEvent::VoiceUnmuteRequested {
                                        room_id,
                                        user_id: target_user_id,
                                        by: username.clone(),
                                    },
                                );
                            }
                        }
                        ClientFrame::VoiceDiag {
                            room_id,
                            detail,
                            level,
                        } => {
                            handle_voice_diag(
                                &state, &user, &username, conn_id, room_id, detail, level,
                            )
                            .await;
                        }
                        // LC-494: stage control plane. Self-actions require room
                        // access + stage mode; promote/demote additionally
                        // require host. Every mutation broadcasts StageChanged.
                        ClientFrame::StageJoin { room_id } => {
                            handle_stage_self(&state, &user, room_id, StageAction::Join).await;
                        }
                        ClientFrame::StageLeave { room_id } => {
                            handle_stage_self(&state, &user, room_id, StageAction::Leave).await;
                        }
                        ClientFrame::StageRaiseHand { room_id } => {
                            handle_stage_self(&state, &user, room_id, StageAction::RaiseHand).await;
                        }
                        ClientFrame::StageLowerHand { room_id } => {
                            handle_stage_self(&state, &user, room_id, StageAction::LowerHand).await;
                        }
                        ClientFrame::StageStepDown { room_id } => {
                            handle_stage_self(&state, &user, room_id, StageAction::StepDown).await;
                        }
                        ClientFrame::StagePromote { room_id, user_id } => {
                            handle_stage_host(&state, &user, room_id, &user_id, true).await;
                        }
                        ClientFrame::StageDemote { room_id, user_id } => {
                            handle_stage_host(&state, &user, room_id, &user_id, false).await;
                        }
                    }
                }
            }
            Message::Close(frame) => {
                // 4000 `lc-half-open` is layout.html's 60s watchdog; a navigation
                // closes with no code, which arrives as no frame.
                if let Some(f) = frame {
                    close_code = Some(f.code);
                    close_text = f.reason.to_string();
                }
                break "client sent close".into();
            }
            _ => {}
        }
    };

    // LC-1208: one line per connection end. `last_out_s` against `last_in_s`
    // separates a stalled send loop (both large) from frames sent but never
    // received by the browser (`last_out_s` small when the client gives up).
    let now_ms = opened_at.elapsed().as_millis() as u64;
    let last_out = last_out_ms.load(Ordering::Relaxed);
    tracing::info!(
        conn_id,
        user = %account.lock().unwrap().id,
        reason = %end_reason,
        close_code = ?close_code,
        close_reason = %close_text,
        age_s = now_ms / 1000,
        last_in_s = last_in.elapsed().as_secs(),
        // -1: the send task never wrote a frame on this connection.
        last_out_s = if last_out == 0 { -1 } else { (now_ms.saturating_sub(last_out) / 1000) as i64 },
        frames_in,
        send_task_done = send_finished,
        "ws connection closed"
    );

    handle_voice_leave(&state, conn_id, "dropped");
    if let Some(uid) = state.hub.disconnect(conn_id) {
        // LC-186 backstop: a hard WS drop never sends a `revoke`, so close any
        // remote-control session this user left open (call end, crash, network
        // loss) and tell the counterpart. LC-905: races `end_control_on_participant_gone`
        // (spawned from `handle_voice_leave` just above) for the same row; the
        // atomic close-and-return in `end_sessions_for_user` means only
        // whichever commits first notifies.
        end_control_sessions_for_disconnect(&state, &uid).await;
        // LC-393 backstop: a hard drop never sends /end, so finalize any
        // transcription session this user started (close + notify + post the
        // saved notice). Idempotent against a peer's explicit /end.
        super::transcripts::finalize_open_for_user(&state, &uid).await;
        // LC-494: the user's last tab closed, so drop them from any stage and
        // refresh the roster for everyone still viewing those rooms.
        for room_id in state.hub.stage_leave_all(&uid) {
            state
                .hub
                .broadcast_to_room(room_id, &ChatEvent::StageChanged { room_id });
        }
        state.hub.broadcast_global(&ChatEvent::UserStatusChanged {
            user_id: uid,
            status: "offline".to_string(),
            custom_status: None,
        });
    }
    send.abort();
}

/// Render a single sidebar unread badge OOB swap reflecting the viewer's
/// current unread count for `room_id`. `room` is the resolved Room used to
/// pick the badge id encoding (kind="dm" + peer_id vs kind="room" + room_id).
async fn render_unread_badge(
    state: &AppState,
    viewer: &User,
    room: &models::Room,
) -> Option<String> {
    let blocked = log_db!(
        db::auth::list_blocked_ids_either_way(&state.auth, &viewer.id).await,
        viewer_id = %viewer.id,
        "list_blocked_ids_either_way failed"
    )?;
    let unread = log_db!(
        db::chat::get_unread_count(&state.chat, &viewer.id, room.id, &blocked).await,
        viewer_id = %viewer.id,
        room_id = room.id,
        "get_unread_count failed"
    )?;
    if room.room_type == "dm" {
        let peer_id = log_db_opt!(
            db::chat::get_dm_peer(&state.chat, room.id, &viewer.id).await,
            room_id = room.id,
            "get_dm_peer failed"
        )?;
        UnreadBadgeFragment {
            kind: "dm",
            id: &peer_id,
            unread,
            mute_mode: "none",
        }
        .render()
        .ok()
    } else {
        let id_str = room.id.to_string();
        UnreadBadgeFragment {
            kind: "room",
            id: &id_str,
            unread,
            mute_mode: "none",
        }
        .render()
        .ok()
    }
}

/// Handle a `DmRead` event. Two distinct sub-cases live in the same arm:
///
/// 1. `actor_user_id == viewer.id` - the viewer themselves opened/refreshed the
///    room in another tab. Re-render their sidebar badge so it clears live
///    across all of their sessions.
///
/// 2. `actor_user_id != viewer.id` - the peer read the viewer's messages in a
///    DM. If both parties have read receipts enabled, render the "Seen HH:MM"
///    caption under the most recent own-authored message <= peer's
///    `last_read_message_id`, and clear the previous caption slot if any.
pub async fn render_dm_read(
    state: &AppState,
    viewer: &User,
    room_id: i64,
    actor_user_id: &str,
    last_read_message_id: i64,
    read_at: &str,
    dm_seen_msg: &Arc<Mutex<HashMap<i64, i64>>>,
) -> Option<String> {
    let room = log_db_opt!(
        db::chat::get_room(&state.chat, room_id).await,
        room_id,
        "get_room failed"
    )?;

    if actor_user_id == viewer.id {
        return render_unread_badge(state, viewer, &room).await;
    }

    if room.room_type != "dm" {
        // LC-489: a group-room read advanced a member's watermark - refresh this
        // viewer's "Seen by" bar (gating + eligibility handled in the helper).
        return render_room_seen_bar(state, viewer, &room).await;
    }

    if !viewer.read_receipts_enabled {
        return None;
    }

    // Symmetric consent: peer must have receipts enabled for the viewer to
    // see "Seen". Look up the peer's user record from auth.
    let peer_record = log_db_opt!(
        db::auth::find_user_by_id(&state.auth, actor_user_id).await,
        user_id = actor_user_id,
        "find_user_by_id failed"
    )?;
    if !peer_record.read_receipts_enabled {
        return None;
    }

    // Find the highest own-authored, non-deleted message in this DM with id
    // <= last_read_message_id. If none, peer hasn't read any of viewer's
    // messages yet - clear any previous caption and stop.
    let new_seen_id = log_db!(
        db::chat::find_dm_seen_state(&state.chat, room_id, &viewer.id, actor_user_id).await,
        room_id,
        viewer_id = %viewer.id,
        "find_dm_seen_state failed"
    )?
    .map(|(id, _)| id)
    .filter(|id| *id <= last_read_message_id);

    let prev_seen_id = {
        let map = dm_seen_msg.lock().unwrap();
        map.get(&room_id).copied()
    };

    if new_seen_id == prev_seen_id {
        return None;
    }

    let mut html = String::new();
    if let Some(prev) = prev_seen_id {
        if Some(prev) != new_seen_id {
            if let Ok(frag) = (SeenIndicatorFragment {
                message_id: prev,
                seen_at_iso: None,
                seen_at_hhmm: String::new(),
                seen_at_title: String::new(),
            })
            .render()
            {
                html.push_str(&frag);
            }
        }
    }
    if let Some(new_id) = new_seen_id {
        if let Ok(frag) = (SeenIndicatorFragment {
            message_id: new_id,
            seen_at_iso: Some(crate::views::room::to_iso_utc(read_at)),
            seen_at_hhmm: crate::views::room::format_hhmm(read_at),
            seen_at_title: read_at.to_string(),
        })
        .render()
        {
            html.push_str(&frag);
        }
    }

    {
        let mut map = dm_seen_msg.lock().unwrap();
        match new_seen_id {
            Some(id) => {
                map.insert(room_id, id);
            }
            None => {
                map.remove(&room_id);
            }
        }
    }

    if html.is_empty() {
        None
    } else {
        Some(html)
    }
}

/// LC-489: render the group-room "Seen by" bar OOB for one viewer, or `None`
/// when the room is ineligible (DM / too large / viewer has receipts off). The
/// id-keyed `#lc-seen-{room_id}` swap drops on connections not viewing the room.
///
/// LC-778: takes the already-loaded room, so a caller that holds one does not
/// pay a second `get_room` per event.
async fn render_room_seen_bar(
    state: &AppState,
    viewer: &User,
    room: &models::Room,
) -> Option<String> {
    let members = match super::room_seen_members_if_applicable(state, viewer, room).await {
        Ok(m) => m?,
        // Best-effort decoration: the bar is dropped, but not silently.
        Err(e) => {
            tracing::warn!(error = %e, room_id = room.id, "seen-bar members lookup failed");
            return None;
        }
    };
    crate::views::room::RoomSeenBar {
        room_id: room.id,
        members,
        oob: true,
    }
    .render()
    .ok()
}

/// Pick the right rendering for a `NewMessage` event for this connection:
///
/// - If the viewer's connection is currently subscribed to the room (room is
///   open in the foreground), render the message into `#messages`.
/// - Else, if the message was authored by someone other than the viewer,
///   render an unread-badge bump for the sidebar.
/// - Otherwise (own message, no open subscription), render nothing.
pub async fn render_new_message_or_bump(
    state: &AppState,
    message: &models::Message,
    // LC-780: viewer-independent inputs resolved once by the producer.
    ctx: &NewMessageContext,
    // LC-230: optimistic-echo dedupe id; rendered as `data-lc-client-id` on
    // the OOB wrapper, but only for the author's own connections.
    client_id: Option<&str>,
    viewer: &User,
    subscribed: &Arc<Mutex<HashSet<i64>>>,
) -> Option<String> {
    // Suppress live delivery from blocked authors. Skips both the foreground
    // render and the sidebar unread bump so a blocked user cannot poke the
    // viewer's UI.
    if warn_default(
        db::auth::is_blocked_either_way(&state.auth, &viewer.id, &message.user_id).await,
        "is_blocked_either_way",
        message.id,
        &viewer.id,
    ) {
        return None;
    }
    let is_subscribed = subscribed.lock().unwrap().contains(&message.room_id);
    // LC-397: the author ALWAYS receives their own message echo (carrying the
    // client_id) so the optimistic placeholder is reconciled even if THIS
    // connection's room subscription has not registered yet. That gap is what
    // left enclave-room sends stuck on "Sending..." while DMs were instant: the
    // author was a broadcast recipient but, not (yet) in `subscribed`, fell to
    // the old author `return None` and got no echo. The echo is an id-keyed OOB
    // swap into #messages, so it self-limits to the tab actually viewing the
    // room; tabs elsewhere drop it harmlessly.
    if message.user_id == viewer.id {
        return render_new_message(state, message, ctx, client_id, viewer).await;
    }
    if is_subscribed {
        // The viewer (a non-author) has the room open in the foreground, so the
        // message is effectively read on arrival. Advance their last-read
        // watermark and broadcast a DmRead so the author sees a live "Seen"
        // update (in DMs) and any other tabs of this user clear their badge.
        if let Ok(read_at) =
            db::chat::set_last_read(&state.chat, &viewer.id, message.room_id, message.id).await
        {
            db::mentions::mark_mentions_read_for_room(
                &state.chat,
                &viewer.id,
                message.room_id,
                message.id,
            )
            .await
            .ok();
            let event = ChatEvent::DmRead {
                room_id: message.room_id,
                user_id: viewer.id.clone(),
                last_read_message_id: message.id,
                read_at,
            };
            // LC-778: deliver only to the parties that render something from
            // this DmRead - the author (the DM "Seen" caption, and the group
            // "Seen by" bar) and this viewer's other tabs (badge clear). A
            // room-wide broadcast made one message in a room with M foreground
            // viewers cost M squared render_dm_read runs, each up to five
            // queries. The trade: a third member's "Seen by" stack no longer
            // updates live when someone else reads; it is best-effort already
            // and re-renders on the next page load or event that reaches them.
            state.hub.broadcast_to_user(&message.user_id, &event);
            state.hub.broadcast_to_user(&viewer.id, &event);
        }
        return render_new_message(state, message, ctx, None, viewer).await;
    }
    // Muted rooms suppress the sidebar unread bump for background recipients.
    // The foreground branch above is intentionally left untouched: viewers
    // with the room open still see new messages and still advance their read
    // watermark.
    let mode = db::notifications::room_mute_mode(&state.chat, &viewer.id, message.room_id)
        .await
        .unwrap_or(db::notifications::MuteMode::None);
    if !mode.allows_unread_bump() {
        return None;
    }
    // LC-179: a new unread arrived for a background recipient. Emit the sidebar
    // unread badge AND reveal the /inbox refresh bar. The bar's #lc-inbox-refresh
    // id exists only on the /inbox page, so connections elsewhere drop it.
    let mut out = render_unread_badge(state, viewer, &ctx.room)
        .await
        .unwrap_or_default();
    if let Ok(bar) = crate::views::ws_fragments::InboxRefreshFragment.render() {
        out.push_str(&bar);
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// LC-66: re-render a poll block for `user_id` (keeps per-viewer
/// `voted_by_me` highlighting correct). Returns None if the message is not
/// a poll.
async fn render_poll(state: &AppState, message_id: i64, user_id: &str) -> Option<String> {
    // LC-803: "not a poll" (no fragment) and "loading the poll failed" were one
    // `None`; the failure is now logged via optional_block, then the early
    // return keeps the no-fragment behaviour.
    let view = crate::views::room::optional_block(
        crate::views::room::build_poll_view(&state.chat, &state.auth, message_id, user_id).await,
        message_id,
        "poll",
    )?;
    crate::views::room::PollUpdateFragment { poll: &view }
        .render()
        .ok()
}

/// LC-527: re-render a follow-up checklist (`#followup-{id}`) for one recipient.
async fn render_follow_up(state: &AppState, message_id: i64, user_id: &str) -> Option<String> {
    let view = crate::views::room::optional_block(
        crate::views::room::build_follow_up_view(&state.chat, &state.auth, message_id, user_id)
            .await,
        message_id,
        "follow_up",
    )?;
    crate::views::room::FollowUpUpdateFragment { follow_up: &view }
        .render()
        .ok()
}

/// LC-783: `ctx` carries the message's reaction counts and reactor titles,
/// resolved once by the producer; only the viewer's personal emoji set and
/// `reacted_by_me` (derived from `ctx`'s reactor ids) are per-recipient.
pub async fn render_reaction_bar(
    state: &AppState,
    ctx: &EditedMessageContext,
    user_id: &str,
) -> Option<String> {
    let message_id = ctx.message.id;
    let emojis = log_db!(
        ctx.base.custom_emojis_for(state, user_id).await,
        user_id,
        "custom_emojis_for failed"
    )?;
    let reactions = ctx.reaction_views_for(user_id, &emojis);
    // LC-595: emit BOTH surfaces unconditionally. A viewer may have the timeline
    // showing, an open thread panel showing, or both, and the server does not
    // track which - an OOB fragment whose target is absent is a no-op in htmx,
    // so sending both is cheaper than tracking panel state and correct in every
    // combination. Without the thread copy, a reaction made anywhere was a
    // silent no-op for a reply displayed in an open panel.
    let timeline = crate::views::room::ReactionBarFragment {
        message_id,
        reactions: &reactions,
        surface: crate::views::room::ReactionSurface::Timeline,
        oob: true,
    }
    .render()
    .ok()?;
    let thread = crate::views::room::ReactionBarFragment {
        message_id,
        reactions: &reactions,
        surface: crate::views::room::ReactionSurface::Thread,
        oob: true,
    }
    .render()
    .ok()?;
    Some(format!("{timeline}{thread}"))
}

/// LC-490: re-render the ack-bar sub-region (`#ack-{id}`) for one recipient.
/// `build_ack_view` returns `None` once the requirement is cleared, which the
/// fragment renders as an empty region (so the bar disappears live).
async fn render_ack_bar(state: &AppState, message_id: i64, user_id: &str) -> Option<String> {
    let ack = super::build_ack_view(state, message_id, user_id)
        .await
        .ok()?;
    AckUpdateFragment { message_id, ack }.render().ok()
}

/// LC-490: re-render the whole bubble for one recipient after the ack
/// requirement is toggled, so the bar + the require/clear menu item flip.
/// Mirrors `render_pin_event` minus the pinned strip. LC-783: `ctx` carries
/// the pin state and the ack roster, resolved once by the producer; only the
/// bookmark flag and `load_message_view_for_viewer_with_ctx`'s other
/// per-viewer pieces vary by recipient.
pub async fn render_ack_required(
    state: &AppState,
    viewer: &User,
    ctx: &EditedMessageContext,
) -> Option<String> {
    let is_bookmarked = db::bookmarks::is_bookmarked(&state.chat, &viewer.id, ctx.message.id)
        .await
        .unwrap_or(false);
    let view = super::load_message_view_for_viewer_with_ctx(state, viewer, ctx, is_bookmarked)
        .await
        .ok()?;
    crate::views::room::SingleMessageFragment {
        message: &view,
        oob: true,
    }
    .render()
    .ok()
}

/// Build a MessageView for a freshly broadcast message rendered for `viewer`.
/// Reactions are empty (a brand-new message has none); can_edit/can_delete
/// reflect viewer's role and authorship.
async fn render_new_message(
    state: &AppState,
    message: &models::Message,
    ctx: &NewMessageContext,
    // LC-230: see render_new_message_or_bump.
    client_id: Option<&str>,
    viewer: &User,
) -> Option<String> {
    let base = &ctx.base;
    let can_edit = message.user_id == viewer.id;
    let can_delete = message.user_id == viewer.id
        || warn_default(
            db::room_rbac::is_room_moderator(
                &state.chat,
                message.room_id,
                &viewer.id,
                &viewer.role,
            )
            .await,
            "is_room_moderator",
            message.id,
            &viewer.id,
        );
    let meta = base.author_for(state, &message.user_id, &viewer.id);
    let custom_emojis = warn_default(
        base.custom_emojis_for(state, &viewer.id).await,
        "custom_emojis",
        message.id,
        &viewer.id,
    );
    // LC-323: same-enclave #channel link targets for this viewer.
    let channels = warn_default(
        base.channels_for(state, viewer).await,
        "channel_refs",
        message.id,
        &viewer.id,
    );
    let view = MessageView {
        id: message.id,
        room_id: message.room_id,
        user_id: message.user_id.clone(),
        username: message.author_name.clone(),
        display_name: meta.display_name,
        avatar_ext: meta.avatar_ext,
        status: meta.status,
        custom_status: meta.custom_status,
        created_at: message.created_at.clone(),
        edited_at: message.edited_at.clone(),
        body: message.body.clone(),
        reactions: Vec::new(),
        can_edit,
        can_delete,
        viewer_id: viewer.id.clone(),
        seen_caption: None,
        is_follow_up: ctx.is_follow_up,
        show_unread_divider: false,
        // LC-244: per-message render; the client inserts live day dividers.
        day_label: None,
        shame_enabled: false,
        shame_hidden: None,
        reply_count: 0,
        parent_id: message.parent_id,
        attachments: base.attachments.clone(),
        mentions: base.mentions.clone(),
        is_pinned: false,
        is_bookmarked: false,
        // LC-490: a brand-new message cannot yet require acknowledgement.
        ack: None,
        custom_emojis,
        channels,
        quote_preview: base.quote_preview.clone(),
        suppress_quote_preview: false,
        is_system: message.is_system,
        sysgroup_open: None,
        sysgroup_close: false,
        poll: base.poll_for(state, message.id, &viewer.id).await,
        follow_up: base.follow_up_for(state, message.id, &viewer.id).await,
        author_is_bot: meta.is_bot,
        actor: meta.actor,
    };
    // LC-230: only the author's own connections carry the dedupe attribute;
    // every other viewer's frame stays byte-identical to the pre-LC-230 shape.
    let echo_client_id = if viewer.id == message.user_id {
        client_id
    } else {
        None
    };
    let mut out = render_template(&NewMessageFragment {
        message: &view,
        client_id: echo_client_id,
        // LC-1214: voice rooms get a room-scoped list id so the call dock's OOB
        // append never lands in another room's #messages (private-chat leak).
        is_voice: ctx.room.is_voice,
    })
    .ok()?;
    // LC-489: a new message resets the room's "Seen by" bar (only the author is
    // caught up to it). Append the recomputed bar OOB so it refreshes live for
    // anyone viewing the room; ineligible rooms append nothing.
    // LC-778: a viewer with receipts off never renders a bar, so skip the
    // member lookup entirely for them.
    if viewer.read_receipts_enabled {
        if let Some(bar) = render_room_seen_bar(state, viewer, &ctx.room).await {
            out.push_str(&bar);
        }
    }
    Some(out)
}

/// Render the per-viewer outerHTML OOB swap for an edited message. The producer
/// loaded the message and its viewer-independent context from the DB when it
/// emitted the event (LC-780), so the broadcast carries the canonical body and
/// edited_at timestamp rather than the event payload's copy.
pub async fn render_edited_message(
    state: &AppState,
    ctx: &EditedMessageContext,
    viewer: &User,
) -> Option<String> {
    let m = &ctx.message;
    let base = &ctx.base;
    if warn_default(
        db::auth::is_blocked_either_way(&state.auth, &viewer.id, &m.user_id).await,
        "is_blocked_either_way",
        m.id,
        &viewer.id,
    ) {
        return None;
    }
    let meta = base.author_for(state, &m.user_id, &viewer.id);
    let custom_emojis = warn_default(
        base.custom_emojis_for(state, &viewer.id).await,
        "custom_emojis",
        m.id,
        &viewer.id,
    );
    // LC-323: same-enclave #channel link targets for this viewer.
    let channels = warn_default(
        base.channels_for(state, viewer).await,
        "channel_refs",
        m.id,
        &viewer.id,
    );
    let reactions: Vec<ReactionView> = ctx
        .reactions
        .iter()
        .zip(&ctx.reactor_titles)
        .map(|(r, title)| {
            ReactionView::new(
                r.emoji.clone(),
                r.count,
                r.reactor_ids.iter().any(|id| id == &viewer.id),
                title.clone(),
                &custom_emojis,
            )
        })
        .collect();
    let can_edit = m.user_id == viewer.id;
    let can_delete = m.user_id == viewer.id
        || warn_default(
            db::room_rbac::is_room_moderator(&state.chat, m.room_id, &viewer.id, &viewer.role)
                .await,
            "is_room_moderator",
            m.id,
            &viewer.id,
        );
    let is_bookmarked = warn_default(
        db::bookmarks::is_bookmarked(&state.chat, &viewer.id, m.id).await,
        "is_bookmarked",
        m.id,
        &viewer.id,
    );
    // LC-490: recompute ack so editing a required message doesn't wipe its bar.
    // LC-783: the producer already resolved the ack roster onto `ctx`.
    let ack = ctx.ack_for(&viewer.id);
    let view = MessageView {
        id: m.id,
        room_id: m.room_id,
        user_id: m.user_id.clone(),
        username: m.author_name.clone(),
        display_name: meta.display_name,
        avatar_ext: meta.avatar_ext,
        status: meta.status,
        custom_status: meta.custom_status,
        created_at: m.created_at.clone(),
        edited_at: m.edited_at.clone(),
        body: m.body.clone(),
        reactions,
        can_edit,
        can_delete,
        viewer_id: viewer.id.clone(),
        seen_caption: None,
        is_follow_up: ctx.is_follow_up,
        show_unread_divider: false,
        // LC-244: per-message render; the client inserts live day dividers.
        day_label: None,
        shame_enabled: false,
        shame_hidden: None,
        reply_count: ctx.reply_count,
        parent_id: m.parent_id,
        attachments: base.attachments.clone(),
        mentions: base.mentions.clone(),
        is_pinned: ctx.is_pinned,
        is_bookmarked,
        ack,
        custom_emojis,
        channels,
        quote_preview: base.quote_preview.clone(),
        suppress_quote_preview: false,
        is_system: m.is_system,
        sysgroup_open: None,
        sysgroup_close: false,
        poll: base.poll_for(state, m.id, &viewer.id).await,
        follow_up: base.follow_up_for(state, m.id, &viewer.id).await,
        author_is_bot: meta.is_bot,
        actor: meta.actor,
    };
    render_template(&EditedMessageFragment { message: &view }).ok()
}

/// Render a thread reply for `viewer` along with an OOB update of the
/// parent's reply-count pill in the main feed. The reply fragment targets
/// `#thread-replies-{parent_id}`, which only exists in the DOM when the
/// viewer has the thread panel open for that parent - HTMX silently drops
/// the swap otherwise. The reply-count fragment targets `#reply-count-{parent_id}`,
/// which lives under every top-level message in the main feed.
pub async fn render_thread_reply(
    state: &AppState,
    parent_id: i64,
    message: &models::Message,
    ctx: &ThreadReplyContext,
    viewer: &User,
) -> Option<String> {
    let base = &ctx.base;
    if warn_default(
        db::auth::is_blocked_either_way(&state.auth, &viewer.id, &message.user_id).await,
        "is_blocked_either_way",
        message.id,
        &viewer.id,
    ) {
        return None;
    }
    let meta = base.author_for(state, &message.user_id, &viewer.id);
    let custom_emojis = warn_default(
        base.custom_emojis_for(state, &viewer.id).await,
        "custom_emojis",
        message.id,
        &viewer.id,
    );
    // LC-323: same-enclave #channel link targets for this viewer.
    let channels = warn_default(
        base.channels_for(state, viewer).await,
        "channel_refs",
        message.id,
        &viewer.id,
    );
    // LC-806: a live reply groups against the thread's previous visible reply
    // the way a panel row groups against the row above it, and carries a day
    // label when it opens a new UTC day. A predecessor this viewer has blocked
    // is invisible to them, so it counts as no predecessor (fresh header).
    let prior = match ctx.prior.as_ref() {
        Some((uid, _))
            if warn_default(
                db::auth::is_blocked_either_way(&state.auth, &viewer.id, uid).await,
                "is_blocked_either_way",
                message.id,
                &viewer.id,
            ) =>
        {
            None
        }
        other => other,
    };
    let is_follow_up = db::chat::is_follow_up_of(
        prior.map(|(u, t)| (u.as_str(), t.as_str())),
        (&message.user_id, &message.created_at),
    );
    let day_label = match prior.map(|(_, at)| at.get(..10)) {
        Some(prev_day) if prev_day == message.created_at.get(..10) => None,
        _ => Some(crate::views::room::day_label_for(&message.created_at)),
    };
    let view = MessageView {
        id: message.id,
        room_id: message.room_id,
        user_id: message.user_id.clone(),
        username: meta.username,
        display_name: meta.display_name,
        avatar_ext: meta.avatar_ext,
        status: meta.status,
        custom_status: meta.custom_status,
        created_at: message.created_at.clone(),
        edited_at: message.edited_at.clone(),
        body: message.body.clone(),
        reactions: Vec::new(),
        can_edit: false,
        can_delete: false,
        viewer_id: viewer.id.clone(),
        seen_caption: None,
        is_follow_up,
        show_unread_divider: false,
        day_label,
        shame_enabled: false,
        shame_hidden: None,
        reply_count: 0,
        parent_id: Some(parent_id),
        attachments: base.attachments.clone(),
        mentions: base.mentions.clone(),
        is_pinned: false,
        is_bookmarked: false,
        // LC-490: thread-reply broadcast; ack bar (if any) updates via its own
        // event. A new reply isn't required at creation time.
        ack: None,
        custom_emojis,
        channels,
        quote_preview: None,
        suppress_quote_preview: false,
        is_system: message.is_system,
        sysgroup_open: None,
        sysgroup_close: false,
        poll: base.poll_for(state, message.id, &viewer.id).await,
        follow_up: base.follow_up_for(state, message.id, &viewer.id).await,
        author_is_bot: meta.is_bot,
        actor: meta.actor,
    };
    let mut html = ThreadReplyOobFragment {
        parent_id,
        message: &view,
    }
    .render()
    .ok()?;
    let pill = ReplyCountFragment {
        message_id: parent_id,
        room_id: message.room_id,
        reply_count: ctx.parent_reply_count,
        oob: true,
    }
    .render()
    .ok()?;
    html.push_str(&pill);
    Some(html)
}

/// Render a `Mentioned` event for the connected user. The hub's
/// `broadcast_to_user` already filters by id; the additional guard in the
/// caller is a belt-and-braces self-check.
fn render_mentioned(event: &ChatEvent) -> Option<String> {
    let ChatEvent::Mentioned {
        kind,
        room_id,
        room_type,
        room_label,
        message_id,
        author_label,
        snippet,
        target_path,
        ..
    } = event
    else {
        return None;
    };
    MentionedFragment {
        kind,
        room_id: *room_id,
        room_type,
        room_label,
        message_id: *message_id,
        author_label,
        snippet,
        target_path,
    }
    .render()
    .ok()
}

/// Render a `Reminder` event for the connected user (LC-63).
fn render_reminder(event: &ChatEvent) -> Option<String> {
    let ChatEvent::Reminder {
        room_label,
        snippet,
        target_path,
        ..
    } = event
    else {
        return None;
    };
    ReminderFragment {
        room_label,
        snippet,
        target_path,
    }
    .render()
    .ok()
}

fn render_mention_cleared(event: &ChatEvent) -> Option<String> {
    let ChatEvent::MentionCleared {
        room_id,
        message_id,
        ..
    } = event
    else {
        return None;
    };
    MentionClearedFragment {
        room_id: *room_id,
        message_id: *message_id,
    }
    .render()
    .ok()
}

/// Render an inbound `CallSignal` into the `#lc-call-bus` OOB fragment the
/// browser's call state machine consumes.
fn render_call_signal(event: &ChatEvent) -> Option<String> {
    let ChatEvent::CallSignal {
        room_id,
        from_user_id,
        from_name,
        kind,
        payload,
        ..
    } = event
    else {
        return None;
    };
    // LC-784: carry the caller's avatar version so call.js builds an immutable
    // remote-avatar URL instead of the bare, per-navigation-revalidating one.
    let from_avatar_version = crate::avatar_version::version_of(from_user_id);
    CallSignalFragment {
        room_id: *room_id,
        from_user_id,
        from_name,
        from_avatar_version: &from_avatar_version,
        kind,
        payload: payload.as_deref(),
    }
    .render()
    .ok()
}

/// LC-393: render a transcription start/end control event into the
/// `#lc-transcript-bus` fragment the browser's transcribe.js drains.
fn render_transcript_control(event: &ChatEvent) -> Option<String> {
    let (kind, transcript_id, by): (&str, i64, &str) = match event {
        ChatEvent::TranscriptStarted {
            transcript_id,
            started_by_name,
            ..
        } => ("started", *transcript_id, started_by_name.as_str()),
        ChatEvent::TranscriptEnded { transcript_id, .. } => ("ended", *transcript_id, ""),
        // LC-859: agent-active stand-down. transcribe.js reads kind="agent" and
        // suppresses its own clip capture (the agent covers every track).
        ChatEvent::TranscriptAgentActive { transcript_id, .. } => ("agent", *transcript_id, ""),
        _ => return None,
    };
    TranscriptControlFragment {
        kind,
        transcript_id,
        started_by_name: by,
    }
    .render()
    .ok()
}

/// LC-393: render one live caption line into the visible `#lc-caption-log`.
fn render_transcript_segment(event: &ChatEvent) -> Option<String> {
    let ChatEvent::TranscriptSegment {
        speaker_name, text, ..
    } = event
    else {
        return None;
    };
    TranscriptSegmentFragment { speaker_name, text }
        .render()
        .ok()
}

/// LC-1118: render one in-call diagnostics row for the live drawer.
fn render_call_diag(event: &ChatEvent) -> Option<String> {
    let ChatEvent::CallDiag {
        user_label,
        kind,
        detail,
        ..
    } = event
    else {
        return None;
    };
    crate::views::ws_fragments::CallDiagFragment {
        user_label,
        kind,
        detail: detail.as_deref(),
    }
    .render()
    .ok()
}

/// Validate and relay one WebRTC call signal to the other member of a DM
/// room. The server is a dumb relay: it confirms the sender belongs to a
/// `dm` room, that the two parties have not blocked each other, and that
/// the `kind`/`payload` are within bounds, then forwards the opaque blob.
///
/// Media kinds (`invite`/`offer`/`answer`/`ice`) go only to the peer.
/// Control kinds (`accept`/`reject`/`cancel`/`hangup`) are additionally
/// echoed to the sender's other tabs so a call answered or ended on one
/// device tears down the ringing UI on the rest.
pub async fn relay_call_signal(
    state: &AppState,
    user: &User,
    from_name: &str,
    room_id: i64,
    kind: &str,
    payload: Option<String>,
) {
    if !CALL_SIGNAL_KINDS.contains(&kind) {
        return;
    }
    if payload.as_ref().is_some_and(|p| p.len() > MAX_CALL_PAYLOAD) {
        return;
    }
    let room = match db::chat::get_room(&state.chat, room_id).await {
        Ok(Some(r)) if r.room_type == "dm" => r,
        _ => return,
    };
    let members = match db::chat::list_room_member_ids(&state.chat, room_id).await {
        Ok(m) => m,
        Err(_) => return,
    };
    if !members.iter().any(|id| id == &user.id) {
        return;
    }
    let Some(peer_id) = members.into_iter().find(|id| id != &user.id) else {
        return;
    };
    // A blocked relationship in either direction kills signaling outright.
    // `unwrap_or(true)` fails closed: a lookup error drops the signal.
    if db::auth::is_blocked_either_way(&state.auth, &user.id, &peer_id)
        .await
        .unwrap_or(true)
    {
        return;
    }
    // An `invite` claims the per-DM ringing slot. On glare (the peer is
    // already ringing us) we replay the winner's invite back to the second
    // caller so their UI flips from outgoing to incoming, and never deliver
    // the second invite to the peer. Terminating signals release the slot.
    if kind == "invite" {
        match state
            .hub
            .try_start_ringing(room_id, &user.id, from_name, payload.clone())
        {
            RingingResult::Started => {
                let event = ChatEvent::CallSignal {
                    room_id,
                    to_user_id: peer_id.clone(),
                    from_user_id: user.id.clone(),
                    from_name: from_name.to_string(),
                    kind: kind.to_string(),
                    payload: payload.clone(),
                };
                state.hub.broadcast_to_user(&peer_id, &event);
                post_call_event_message(state, user, &room, "started a call.").await;
            }
            RingingResult::DuplicateSelf => {
                // Same caller already holds the slot. Drop silently so the
                // peer is not invited a second time and a duplicate "started
                // a call" system message is not posted.
            }
            RingingResult::Glare {
                winner_id,
                from_name: winner_name,
                payload: winner_payload,
            } => {
                let event = ChatEvent::CallSignal {
                    room_id,
                    to_user_id: user.id.clone(),
                    from_user_id: winner_id,
                    from_name: winner_name,
                    kind: "invite".to_string(),
                    payload: winner_payload,
                };
                state.hub.broadcast_to_user(&user.id, &event);
            }
        }
        return;
    }

    if matches!(kind, "accept" | "reject" | "cancel" | "hangup") {
        state.hub.clear_ringing(room_id);
    }

    // LC-438: log the silent end-states as call-event rows so both members keep
    // a record (mirrors "started a call."). `user` is the signal sender: the
    // callee for a decline, the caller for a cancel/no-answer.
    //
    // LC-1075: call.js sends payload "busy" for its auto-decline while the
    // callee is already in another call (see call.js's `handleSignal`
    // "invite" case). That auto-decline is not a user-initiated decline, so
    // it gets its own persisted wording rather than "declined the call.".
    match kind {
        "reject" if payload.as_deref() == Some("busy") => {
            post_call_event_message(state, user, &room, "missed a call: busy.").await
        }
        "reject" => post_call_event_message(state, user, &room, "declined the call.").await,
        "cancel" => post_call_event_message(state, user, &room, "cancelled the call.").await,
        _ => {}
    }

    let mut recipients: Vec<String> = vec![peer_id];
    if matches!(kind, "accept" | "reject" | "cancel" | "hangup") {
        recipients.push(user.id.clone());
    }
    for to in recipients {
        let event = ChatEvent::CallSignal {
            room_id,
            to_user_id: to.clone(),
            from_user_id: user.id.clone(),
            from_name: from_name.to_string(),
            kind: kind.to_string(),
            payload: payload.clone(),
        };
        state.hub.broadcast_to_user(&to, &event);
    }
}

/// Insert a call-event system message (`body`, e.g. "started a call.",
/// "declined the call.", "cancelled the call.") into the DM `room` authored by
/// `user`, then broadcast it like any normal message so it lands in both
/// members' open conversation and bumps the sidebar for anyone not viewing the
/// room. LC-438: gives every call end-state a thread record so a decline / a
/// cancel is never silent for either party.
async fn post_call_event_message(state: &AppState, user: &User, room: &models::Room, body: &str) {
    let new_id = match db::chat::insert_system_message(&state.chat, room.id, &user.id, body).await {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(error = %e, "failed to insert call-event message");
            return;
        }
    };
    let raw = match db::chat::get_message(&state.chat, new_id).await {
        Ok(Some(r)) => r,
        _ => return,
    };
    let message = models::Message {
        id: raw.id,
        room_id: raw.room_id,
        user_id: raw.user_id,
        author_name: user.username.clone(),
        body: raw.body,
        created_at: raw.created_at,
        edited_at: raw.edited_at,
        parent_id: raw.parent_id,
        quote_id: raw.quote_id,
        is_system: raw.is_system,
        webhook_id: raw.webhook_id,
        email_inbox_id: raw.email_inbox_id,
        bridge_id: raw.bridge_id,
        bridge_foreign_name: raw.bridge_foreign_name,
        bridge_kind: raw.bridge_kind,
        bridge_foreign_avatar: raw.bridge_foreign_avatar,
    };
    let render = match super::render_context::NewMessageContext::load(state, &message, room).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, message_id = message.id, "failed to resolve render context for call-event message");
            return;
        }
    };
    let event = ChatEvent::NewMessage {
        message,
        is_dm: true,
        client_id: None,
        render,
    };
    if let Err(e) = super::broadcast_room_message(state, room, &event).await {
        tracing::warn!(error = %e, "failed to broadcast call-event message");
    }
}

/// LC-183: is this user "email-verified" for the purpose of the remote-control
/// gate? The two builds define verification differently (see the LC-182 design
/// doc): standalone has the `#[cfg(standalone)]` email-verification flow that
/// sets `users.email_verified_at`, so the gate is literally that column being
/// non-NULL; saas never populates that column (no verification flow), so a saas
/// account is verified by virtue of being authenticated (the platform owns
/// identity). One place to flip if saas later grows its own column check.
#[cfg(feature = "standalone")]
pub(crate) async fn remote_control_email_verified(auth: &sqlx::SqlitePool, user_id: &str) -> bool {
    db::auth::get_user_email_verified_at(auth, user_id)
        .await
        .ok()
        .flatten()
        .is_some()
}

#[cfg(not(feature = "standalone"))]
pub(crate) async fn remote_control_email_verified(
    _auth: &sqlx::SqlitePool,
    _user_id: &str,
) -> bool {
    true
}

/// LC-183: the security gate for any remote-control consent signal between
/// `a` and `b`. Both must be email-verified (per the build's definition) and
/// neither may have blocked the other nor be banned. Fails closed: any lookup
/// error or missing user denies.
pub(crate) async fn remote_control_allowed(auth: &sqlx::SqlitePool, a: &str, b: &str) -> bool {
    for id in [a, b] {
        match db::auth::find_user_by_id(auth, id).await {
            Ok(Some(u)) if !u.is_banned => {}
            _ => return false,
        }
    }
    if db::auth::is_blocked_either_way(auth, a, b)
        .await
        .unwrap_or(true)
    {
        return false;
    }
    remote_control_email_verified(auth, a).await && remote_control_email_verified(auth, b).await
}

/// LC-183: validate + relay one remote-control consent signal to the other
/// member of a DM room. Like `relay_call_signal` it confirms the sender belongs
/// to a `dm` room and resolves the peer; additionally it enforces
/// `remote_control_allowed` (both verified, not blocked) before forwarding.
/// Consent-only - no input payload is carried here.
pub async fn relay_control_signal(
    state: &AppState,
    user: &User,
    from_name: &str,
    room_id: i64,
    kind: &str,
) {
    if !REMOTE_CONTROL_KINDS.contains(&kind) {
        return;
    }
    // LC-183 built this for DM calls ("the other member" is well-defined
    // there); LC-853 routes every non-DM room to the huddle state machine,
    // which resolves the sharer and enforces one-controller-at-a-time instead.
    // These are structural checks: if they fail the sender is not in a real
    // call, so there is no requester UI to give feedback to - stay silent.
    match db::chat::get_room(&state.chat, room_id).await {
        Ok(Some(r)) if r.room_type == "dm" => {}
        Ok(Some(_)) => {
            relay_huddle_control_signal(state, user, from_name, room_id, kind).await;
            return;
        }
        _ => return,
    }
    let members = match db::chat::list_room_member_ids(&state.chat, room_id).await {
        Ok(m) => m,
        Err(_) => return,
    };
    if !members.iter().any(|id| id == &user.id) {
        return;
    }
    let Some(peer_id) = members.into_iter().find(|id| id != &user.id) else {
        return;
    };

    // LC-627: when a `request` is refused, don't leave the requester on a silent
    // 12s "not answered" timeout - echo an `unavailable` signal straight back so
    // their UI clears and says why. The reason is kept generic on the wire (it
    // must not leak the peer's block/verify status); the tracing line below
    // records the specific gate for operators. Sent as `from = peer_id` because
    // the client's consent handler drops any signal whose sender is itself.
    let refuse = |reason: &'static str| {
        tracing::info!(
            from = %user.id,
            peer = %peer_id,
            room_id,
            reason,
            "remote-control request refused"
        );
        let event = ChatEvent::RemoteControlSignal {
            room_id,
            to_user_id: user.id.clone(),
            from_user_id: peer_id.clone(),
            from_name: from_name.to_string(),
            kind: "unavailable".to_string(),
        };
        state.hub.broadcast_to_user(&user.id, &event);
    };

    // LC-853: workspace kill switch, default off. `deny`/`revoke` pass so an
    // in-flight session can always be torn down after the flag flips.
    // LC-1056: the rollout audience applies to the controller - the sender of a
    // `request`, the peer a `grant` answers - so under "Admins only" an admin
    // can test control of anyone's screen, never the reverse.
    if matches!(kind, "request" | "grant") {
        let controller = if kind == "request" {
            &user.id
        } else {
            &peer_id
        };
        if !super::feature_flags::allows_user_id(
            state,
            &super::feature_flags::REMOTE_CONTROL,
            controller,
        )
        .await
        {
            if kind == "request" {
                refuse("disabled");
            }
            return;
        }
    }

    // LC-186: blunt request spam / re-request harassment. Only `request` is
    // capped (grant/deny/revoke are responses, not initiations).
    if kind == "request"
        && matches!(
            state.rate_limits.check(
                crate::rate_limit::RateLimitKind::RemoteControlRequest,
                &user.id,
                REMOTE_CONTROL_REQUEST_CAP,
            ),
            crate::rate_limit::Outcome::Deny { .. }
        )
    {
        refuse("rate_limited");
        return;
    }
    // LC-953: the pairwise eligibility gate (both verified, neither blocked)
    // applies ONLY to establishing control - `request`/`grant`. `deny`/`revoke`
    // must always go through, so an in-flight session can be torn down and its
    // audit row closed even after the pair's eligibility changes mid-session (a
    // block lands, or an admin unverifies an email); otherwise a revoke returned
    // here before the audit-close/relay below, leaving the session open until the
    // disconnect backstop and the peer never told. Mirrors the huddle path's
    // guard (relay_huddle_control_signal).
    if matches!(kind, "request" | "grant")
        && !remote_control_allowed(&state.auth, &user.id, &peer_id).await
    {
        // Only a `request` has a waiting requester UI to notify.
        if kind == "request" {
            refuse("not_allowed");
        }
        return;
    }
    // LC-186 audit: a grant opens a session row (controller = the recipient of
    // the grant, sharer = the granter); a revoke closes the open row for the
    // room. Best-effort - an audit write failure must not block the relay.
    match kind {
        "grant" => {
            audit_warn(
                db::remote_control_audit::start_session(&state.chat, room_id, &peer_id, &user.id)
                    .await,
                room_id,
                "start_session",
            );
        }
        "revoke" => {
            audit_warn(
                db::remote_control_audit::end_session_by_room(&state.chat, room_id, "revoked")
                    .await,
                room_id,
                "end_session",
            );
        }
        _ => {}
    }
    // LC-855: log every consent event (request/grant/deny/revoke), not only the
    // session lifecycle, so the 1:1 flow shares the huddle's full audit trail.
    audit_warn(
        db::remote_control_audit::log_event(&state.chat, room_id, &user.id, &peer_id, kind).await,
        room_id,
        kind,
    );
    // LC-627: trace the successful relay so a "no prompt on the peer" report can
    // be told apart from a silent drop - if this line is present the signal left
    // the server for the peer, so the next suspect is delivery/render, not relay.
    tracing::info!(
        from = %user.id,
        to = %peer_id,
        room_id,
        kind,
        "remote-control signal relayed to peer"
    );
    let event = ChatEvent::RemoteControlSignal {
        room_id,
        to_user_id: peer_id.clone(),
        from_user_id: user.id.clone(),
        from_name: from_name.to_string(),
        kind: kind.to_string(),
    };
    state.hub.broadcast_to_user(&peer_id, &event);
}

/// LC-853: true when the workspace remote-control switch is on. Read live from
/// the settings KV store (no cache) like the LLM flag, so an admin toggle takes
/// effect on the next signal without a restart.
pub(crate) async fn remote_control_flag_on(state: &AppState) -> bool {
    resolve_remote_control_flag_on(
        db::settings::get_setting(&state.settings, REMOTE_CONTROL_ENABLED_KEY).await,
    )
}

/// LC-1018: narrows a `remote_control_enabled` settings read to a bool,
/// logging a `tracing::warn!` on `Err` before narrowing to `false` (remote
/// control off), which is already the restrictive value here, so an operator
/// debugging "why did remote control silently stay off" has a log line to
/// find. Mirrors `ai_gate::resolve_flag_on`'s LC-919 pattern.
fn resolve_remote_control_flag_on(result: Result<Option<String>, sqlx::Error>) -> bool {
    match result {
        Ok(v) => v.as_deref() == Some("true"),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "remote_control_enabled setting read failed; treating flag as off"
            );
            false
        }
    }
}

/// LC-853: validate + relay one remote-control consent signal inside a huddle
/// (any non-DM room with a live voice session). Unlike the DM path, "the other
/// side" is not structural here, so this owns the multi-party state machine:
///
/// - a `request` targets the room's single current screen-sharer (tracked in
///   the hub from `voice_screen` frames); zero or several sharers refuses -
///   ambiguity fails closed;
/// - one controller at a time: an open audit session or an unexpired pending
///   request answers `busy`, never a queue and never a silent transfer;
/// - `grant`/`deny` are only honored from the current sharer and only while a
///   pending request exists (the pending slot names who gets the answer);
/// - `revoke` is honored from either party of the open session and relayed to
///   the counterpart.
///
/// Wire kinds sent back to the requester beyond the LC-183 set: `busy` (someone
/// else holds or requested control) alongside the LC-627 `unavailable`. Both
/// are outbound-only - inbound frames are still capped to REMOTE_CONTROL_KINDS.
/// Consent-only, like the DM path: no input payload ever rides this relay.
async fn relay_huddle_control_signal(
    state: &AppState,
    user: &User,
    from_name: &str,
    room_id: i64,
    kind: &str,
) {
    // The sender must be in the huddle right now. Room *membership* is not
    // enough: control is a live-call interaction, not a room capability.
    if !state
        .hub
        .voice_room_users(room_id)
        .iter()
        .any(|u| u == &user.id)
    {
        return;
    }

    // Echo a terminal answer straight back to the sender's own UI (LC-627
    // pattern). The wire reason stays generic; the tracing line records the
    // specific gate for operators. `from` is the sender itself - the huddle
    // consumer keys on `kind`, not on the sender id.
    let echo = |wire_kind: &'static str, reason: &'static str| {
        tracing::info!(
            from = %user.id,
            room_id,
            reason,
            "huddle remote-control signal answered"
        );
        let event = ChatEvent::RemoteControlSignal {
            room_id,
            to_user_id: user.id.clone(),
            from_user_id: user.id.clone(),
            from_name: String::new(),
            kind: wire_kind.to_string(),
        };
        state.hub.broadcast_to_user(&user.id, &event);
    };
    let relay_to = |target: &str, kind: &str| {
        tracing::info!(
            from = %user.id,
            to = %target,
            room_id,
            kind,
            "huddle remote-control signal relayed"
        );
        let event = ChatEvent::RemoteControlSignal {
            room_id,
            to_user_id: target.to_string(),
            from_user_id: user.id.clone(),
            from_name: from_name.to_string(),
            kind: kind.to_string(),
        };
        state.hub.broadcast_to_user(target, &event);
    };

    // Workspace kill switch, default off; `deny`/`revoke` pass (see the key's
    // doc - a session must always be endable). LC-1056: a `request` also needs
    // the sender inside the rollout audience; a `grant` re-checks the
    // requester below, once the pending slot names them.
    if matches!(kind, "request" | "grant") && !remote_control_flag_on(state).await {
        if kind == "request" {
            echo("unavailable", "disabled");
        }
        return;
    }
    if kind == "request"
        && !super::feature_flags::allows(state, &super::feature_flags::REMOTE_CONTROL, user).await
    {
        echo("unavailable", "disabled");
        return;
    }
    // LC-855: the per-room opt-out, layered under the workspace switch. Only a
    // fresh request/grant is blocked; an in-flight session can still be revoked
    // if a manager disables the room mid-session.
    if matches!(kind, "request" | "grant")
        && db::chat::get_room_remote_control_disabled(&state.chat, room_id)
            .await
            .unwrap_or(false)
    {
        if kind == "request" {
            echo("unavailable", "room_disabled");
        }
        return;
    }

    // LC-855: append every consent event to the audit (request/grant/deny/
    // revoke), not only the granted sessions. Best-effort; a log failure never
    // blocks the relay. `target` is the other party this event concerns.
    let audit = |target: &str, kind: &str| {
        let chat = state.chat.clone();
        let actor = user.id.clone();
        let target = target.to_string();
        let kind = kind.to_string();
        async move {
            audit_warn(
                db::remote_control_audit::log_event(&chat, room_id, &actor, &target, &kind).await,
                room_id,
                &kind,
            );
        }
    };
    match kind {
        "request" => {
            if matches!(
                state.rate_limits.check(
                    crate::rate_limit::RateLimitKind::RemoteControlRequest,
                    &user.id,
                    REMOTE_CONTROL_REQUEST_CAP,
                ),
                crate::rate_limit::Outcome::Deny { .. }
            ) {
                echo("unavailable", "rate_limited");
                return;
            }
            // LC-855: the dispatched transcription agent joins LiveKit directly,
            // never the hub voice roster, so it is already absent from both
            // voice_room_users (the sender gate above) and voice_screen_sharers.
            // Filter the reserved prefix anyway as defense in depth: an agent is
            // never an eligible controller or controlled party.
            let sharers: Vec<String> = state
                .hub
                .voice_screen_sharers(room_id)
                .into_iter()
                .filter(|s| !s.starts_with(crate::livekit::AGENT_IDENTITY_PREFIX))
                .collect();
            let [sharer] = sharers.as_slice() else {
                // No sharer, or several: there is no unambiguous surface to
                // ask for. (The affordance is hidden in these states, so this
                // is a race or a hand-rolled frame - answer, don't explain.)
                echo("unavailable", "no_single_sharer");
                return;
            };
            if sharer == &user.id {
                return;
            }
            // LC-935: the pairwise eligibility gate applies only to `request` and
            // `grant`. `deny`/`revoke` skip it so a session can always be ended
            // after a block or unverify lands mid-session (as on the 1:1 path, LC-953).
            if !remote_control_allowed(&state.auth, &user.id, sharer).await {
                echo("unavailable", "not_allowed");
                return;
            }
            let busy_session = audit_warn(
                db::remote_control_audit::open_session(&state.chat, room_id).await,
                room_id,
                "open_session",
            )
            .flatten()
            .is_some();
            if busy_session || !state.hub.set_control_pending(room_id, &user.id, sharer) {
                echo("busy", "controller_active_or_pending");
                return;
            }
            audit(sharer, "request").await;
            relay_to(sharer, "request");
        }
        "deny" => {
            if !state
                .hub
                .voice_screen_sharers(room_id)
                .iter()
                .any(|s| s == &user.id)
            {
                echo("unavailable", "not_sharing");
                return;
            }
            let Some(requester) = state.hub.take_control_pending_for_sharer(room_id, &user.id)
            else {
                echo("unavailable", "no_pending_request");
                return;
            };
            audit(&requester, "deny").await;
            relay_to(&requester, "deny");
        }
        "grant" => {
            if !state
                .hub
                .voice_screen_sharers(room_id)
                .iter()
                .any(|s| s == &user.id)
            {
                echo("unavailable", "not_sharing");
                return;
            }
            let Some(requester) = state.hub.take_control_pending_for_sharer(room_id, &user.id)
            else {
                // Expired or never existed: nobody is waiting on this answer.
                echo("unavailable", "no_pending_request");
                return;
            };
            // The requester must still be in the huddle, still eligible, and
            // nobody may have taken control in the meantime - all fail closed.
            if !state
                .hub
                .voice_room_users(room_id)
                .iter()
                .any(|u| u == &requester)
            {
                echo("unavailable", "requester_gone");
                return;
            }
            if !remote_control_allowed(&state.auth, &user.id, &requester).await
                || !super::feature_flags::allows_user_id(
                    state,
                    &super::feature_flags::REMOTE_CONTROL,
                    &requester,
                )
                .await
            {
                echo("unavailable", "not_allowed");
                return;
            }
            if audit_warn(
                db::remote_control_audit::open_session(&state.chat, room_id).await,
                room_id,
                "open_session",
            )
            .flatten()
            .is_some()
            {
                echo("unavailable", "controller_active");
                return;
            }
            audit_warn(
                db::remote_control_audit::start_session(&state.chat, room_id, &requester, &user.id)
                    .await,
                room_id,
                "start_session",
            );
            audit(&requester, "grant").await;
            relay_to(&requester, "grant");
            // LC-855: label the sharer's tile for every viewer. The controller
            // is `requester`; resolve their display name (never an id).
            let controller_name = resolve_display_name(state, &requester).await;
            fanout_control_label(state, room_id, &user.id, controller_name, true);
        }
        "revoke" => {
            let Some(closed) = audit_warn(
                db::remote_control_audit::end_session_for_participant(
                    &state.chat,
                    room_id,
                    &user.id,
                    "revoked",
                )
                .await,
                room_id,
                "revoke",
            )
            .flatten() else {
                echo("unavailable", "no_active_session");
                return;
            };
            let other = if closed.sharer_id == user.id {
                &closed.controller_id
            } else {
                &closed.sharer_id
            };
            audit(other, "revoke").await;
            relay_to(other, "revoke");
            // LC-855: clear the room-wide "is controlling" label.
            fanout_control_label(state, room_id, &closed.sharer_id, String::new(), false);
        }
        _ => {}
    }
}

/// LC-855: fan the room-wide "is controlling" label to everyone in the huddle
/// (not room-topic subscribers). Mirrors the VoiceReaction audience: the label
/// only concerns people seeing the tiles, i.e. the call participants. `active`
/// false clears it.
fn fanout_control_label(
    state: &AppState,
    room_id: i64,
    sharer_id: &str,
    controller_name: String,
    active: bool,
) {
    let event = ChatEvent::VoiceControlChanged {
        room_id,
        sharer_id: sharer_id.to_string(),
        controller_name,
        active,
    };
    for uid in state.hub.voice_room_users(room_id) {
        state.hub.broadcast_to_user(&uid, &event);
    }
}

/// LC-855: resolve a user id to a display name (display_name, else username),
/// never returning the raw id when the lookup succeeds. Used for the room-wide
/// control label; a lookup failure falls back to the id so the label is never
/// empty.
async fn resolve_display_name(state: &AppState, user_id: &str) -> String {
    match db::auth::find_user_by_id(&state.auth, user_id).await {
        Ok(Some(r)) => r
            .display_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(r.username),
        _ => user_id.to_string(),
    }
}

/// LC-855/LC-905: tell the counterpart of a just-closed session `revoke`,
/// audit the event, and clear the room-wide "is controlling" label. Shared by
/// every path that ends a session out from under one of its parties (share
/// stop, soft leave, hard-disconnect backstop, explicit revoke), so all of
/// them notify identically from the row `RETURNING` actually closed.
async fn notify_control_session_ended(
    state: &AppState,
    room_id: i64,
    actor_id: &str,
    controller_id: &str,
    sharer_id: &str,
) {
    let other = if sharer_id == actor_id {
        controller_id
    } else {
        sharer_id
    };
    audit_warn(
        db::remote_control_audit::log_event(&state.chat, room_id, actor_id, other, "revoke").await,
        room_id,
        "revoke",
    );
    let event = ChatEvent::RemoteControlSignal {
        room_id,
        to_user_id: other.to_string(),
        from_user_id: actor_id.to_string(),
        from_name: String::new(),
        kind: "revoke".to_string(),
    };
    state.hub.broadcast_to_user(other, &event);
    fanout_control_label(state, room_id, sharer_id, String::new(), false);
}

/// Log a failed remote-control audit write or lookup with the room and event
/// kind. Audit is best-effort, so the error is never propagated.
fn audit_warn<T>(res: sqlx::Result<T>, room_id: i64, kind: &str) -> Option<T> {
    res.inspect_err(|e| {
        tracing::warn!(room_id, kind, error = %e, "remote-control audit failed");
    })
    .ok()
}

/// LC-186/LC-905: the socket-disconnect backstop. Closes every control
/// session `user_id` was party to (across every room, since a hard drop can
/// happen mid-session in more than one huddle) and notifies each counterpart,
/// mirroring `end_control_on_participant_gone`'s per-row notify so the two
/// backstops behave identically regardless of which one wins a race.
pub async fn end_control_sessions_for_disconnect(state: &AppState, user_id: &str) {
    let closed = match db::remote_control_audit::end_sessions_for_user(
        &state.chat,
        user_id,
        "disconnect",
    )
    .await
    {
        Ok(closed) => closed,
        Err(e) => {
            tracing::warn!(user_id, error = %e, "remote-control audit write failed: disconnect");
            return;
        }
    };
    for sess in closed {
        notify_control_session_ended(
            state,
            sess.room_id,
            user_id,
            &sess.controller_id,
            &sess.sharer_id,
        )
        .await;
    }
}

/// LC-853: a sharer stopping their screen share auto-revokes any control
/// session on it (there is nothing left to control - LC-186's rule, applied to
/// the huddle). LC-905: also releases a pending request aimed AT this sharer
/// specifically (not merely when the room has no sharers left), answering the
/// stranded requester `unavailable` rather than leaving them on the client
/// timeout.
pub async fn end_control_on_share_stop(state: &AppState, room_id: i64, sharer_id: &str) {
    if let Some(requester) = state
        .hub
        .clear_control_pending_for_sharer(room_id, sharer_id)
    {
        let event = ChatEvent::RemoteControlSignal {
            room_id,
            to_user_id: requester.clone(),
            from_user_id: requester.clone(),
            from_name: String::new(),
            kind: "unavailable".to_string(),
        };
        state.hub.broadcast_to_user(&requester, &event);
    }
    let Some(closed) = audit_warn(
        db::remote_control_audit::end_session_by_sharer(
            &state.chat,
            room_id,
            sharer_id,
            "share_ended",
        )
        .await,
        room_id,
        "share_ended",
    )
    .flatten() else {
        return;
    };
    notify_control_session_ended(
        state,
        room_id,
        sharer_id,
        &closed.controller_id,
        &closed.sharer_id,
    )
    .await;
}

/// LC-853: a participant leaving the huddle ends any control session they were
/// party to and notifies the counterpart. The WS-disconnect backstop
/// (`end_sessions_for_user`) closes rows on a hard drop; this covers the soft
/// leave, where the connection lives on but the call role is gone. LC-905: the
/// close and the party check are one atomic statement (`end_session_for_participant`),
/// so this and the disconnect backstop racing the same row can never both
/// notify - whichever commits first gets `Some` back, the other `None`.
pub async fn end_control_on_participant_gone(state: &AppState, room_id: i64, user_id: &str) {
    let Some(closed) = audit_warn(
        db::remote_control_audit::end_session_for_participant(
            &state.chat,
            room_id,
            user_id,
            "left_call",
        )
        .await,
        room_id,
        "left_call",
    )
    .flatten() else {
        return;
    };
    notify_control_session_ended(
        state,
        room_id,
        user_id,
        &closed.controller_id,
        &closed.sharer_id,
    )
    .await;
}

/// Render an inbound `RemoteControlSignal` into the `#lc-control-bus` OOB
/// fragment the client's consent UI consumes.
fn render_control_signal(event: &ChatEvent) -> Option<String> {
    let ChatEvent::RemoteControlSignal {
        room_id,
        from_user_id,
        from_name,
        kind,
        ..
    } = event
    else {
        return None;
    };
    crate::views::ws_fragments::ControlSignalFragment {
        room_id: *room_id,
        from_user_id,
        from_name,
        kind,
    }
    .render()
    .ok()
}

/// Render a voice-channel event into the `#lc-voice-bus` OOB fragment the
/// browser's voice mesh consumes.
/// LC-612: render the sidebar in-call indicator for one recipient.
fn render_incall_badge(event: &ChatEvent) -> Option<String> {
    match event {
        ChatEvent::HuddlePresence { room_id, count, .. } => InCallBadgeFragment {
            room_id: *room_id,
            in_call: *count,
        }
        .render()
        .ok(),
        _ => None,
    }
}

/// LC-611: render the huddle ring for one recipient.
fn render_huddle_ring(event: &ChatEvent) -> Option<String> {
    match event {
        ChatEvent::HuddleStarted {
            room_id,
            room_name,
            starter_id,
            starter_name,
            ..
        } => HuddleRingFragment {
            room_id: *room_id,
            room_name,
            starter_id,
            starter_name,
        }
        .render()
        .ok(),
        _ => None,
    }
}

fn render_voice_event(event: &ChatEvent) -> Option<String> {
    match event {
        ChatEvent::VoiceJoined {
            room_id,
            user_id,
            username,
        } => {
            // LC-784: the joiner's avatar version, so voice.js builds an
            // immutable tile-avatar URL from the WS-delivered id.
            let avatar_version = crate::avatar_version::version_of(user_id);
            VoiceEventFragment {
                room_id: *room_id,
                kind: "joined",
                user_id,
                username,
                avatar_version: &avatar_version,
                peers_json: "",
                payload: None,
            }
            .render()
            .ok()
        }
        ChatEvent::VoiceLeft { room_id, user_id } => VoiceEventFragment {
            room_id: *room_id,
            kind: "left",
            user_id,
            username: "",
            avatar_version: "",
            peers_json: "",
            payload: None,
        }
        .render()
        .ok(),
        ChatEvent::VoiceRoster { room_id, peers, .. } => {
            // LC-784: a version per peer rides inside the roster JSON as the
            // third tuple element, so voice.js can version every existing
            // participant's avatar the same way as fresh joins.
            let triples: Vec<(&String, &String, String)> = peers
                .iter()
                .map(|(id, name)| (id, name, crate::avatar_version::version_of(id)))
                .collect();
            let json = serde_json::to_string(&triples).ok()?;
            VoiceEventFragment {
                room_id: *room_id,
                kind: "roster",
                user_id: "",
                username: "",
                avatar_version: "",
                peers_json: &json,
                payload: None,
            }
            .render()
            .ok()
        }
        ChatEvent::VoiceSignal {
            room_id,
            from_user_id,
            from_name,
            kind,
            payload,
            ..
        } => VoiceEventFragment {
            room_id: *room_id,
            kind,
            user_id: from_user_id,
            username: from_name,
            avatar_version: "",
            peers_json: "",
            payload: payload.as_deref(),
        }
        .render()
        .ok(),
        ChatEvent::VoiceMuteChanged {
            room_id,
            user_id,
            muted,
        } => VoiceEventFragment {
            room_id: *room_id,
            kind: "mute",
            user_id,
            username: "",
            avatar_version: "",
            peers_json: "",
            payload: Some(if *muted { "1" } else { "0" }),
        }
        .render()
        .ok(),
        ChatEvent::VoiceScreenChanged {
            room_id,
            user_id,
            sharing,
        } => VoiceEventFragment {
            room_id: *room_id,
            kind: "screen",
            user_id,
            username: "",
            avatar_version: "",
            peers_json: "",
            payload: Some(if *sharing { "1" } else { "0" }),
        }
        .render()
        .ok(),
        // LC-1232: raise-hand state rides the same one-tick voice bus; voice.js
        // sets/clears the tile hand badge + updates the host queue from it.
        ChatEvent::VoiceHandChanged {
            room_id,
            user_id,
            raised,
        } => VoiceEventFragment {
            room_id: *room_id,
            kind: "hand",
            user_id,
            username: "",
            avatar_version: "",
            peers_json: "",
            payload: Some(if *raised { "1" } else { "0" }),
        }
        .render()
        .ok(),
        // LC-1246: host force-mute rides the same one-tick voice bus. user_id is
        // the target tile, username the moderator's display name (who muted),
        // payload the muted flag; voice.js enforces the local silence + target UI.
        ChatEvent::VoiceForceMuteChanged {
            room_id,
            user_id,
            muted,
            by,
        } => VoiceEventFragment {
            room_id: *room_id,
            kind: "forcemute",
            user_id,
            username: by,
            avatar_version: "",
            peers_json: "",
            payload: Some(if *muted { "1" } else { "0" }),
        }
        .render()
        .ok(),
        // LC-1246: a host's transient "please unmute" prompt. user_id is the
        // target, username the moderator's display name; no payload (advisory).
        ChatEvent::VoiceUnmuteRequested {
            room_id,
            user_id,
            by,
        } => VoiceEventFragment {
            room_id: *room_id,
            kind: "unmuterequest",
            user_id,
            username: by,
            avatar_version: "",
            peers_json: "",
            payload: None,
        }
        .render()
        .ok(),
        // LC-855: control-active state rides the same one-tick voice bus.
        // user_id is the sharer's tile to label, username the controller's
        // display name, payload the active flag.
        ChatEvent::VoiceControlChanged {
            room_id,
            sharer_id,
            controller_name,
            active,
        } => VoiceEventFragment {
            room_id: *room_id,
            kind: "control",
            user_id: sharer_id,
            username: controller_name,
            avatar_version: "",
            peers_json: "",
            payload: Some(if *active { "1" } else { "0" }),
        }
        .render()
        .ok(),
        // LC-825: the reaction rides the same one-tick bus; the emoji is the
        // payload and the display label travels so no client renders an id.
        ChatEvent::VoiceReaction {
            room_id,
            user_id,
            username,
            emoji,
        } => VoiceEventFragment {
            room_id: *room_id,
            kind: "reaction",
            user_id,
            username,
            avatar_version: "",
            peers_json: "",
            payload: Some(emoji),
        }
        .render()
        .ok(),
        _ => None,
    }
}

/// LC-825: per-user cap on floating reactions per minute. Generous, because a
/// burst of rapid taps is the intended feel; the client additionally caps how
/// many it animates at once, so this bounds fan-out and wire volume, not UX.
const CALL_REACTIONS_PER_MINUTE: u32 = 60;

/// LC-825: accept only something that is plausibly ONE emoji: non-empty, at
/// most 32 bytes, no ASCII at all (so no text, markup, or a custom `:shortcode:`
/// in v1), and at most 8 scalars (a flag is 2, a ZWJ family sequence is 7).
/// Returns the trimmed glyph; anything else is dropped by the caller.
pub fn validate_reaction_emoji(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 32 {
        return None;
    }
    if s.chars().any(|c| c.is_ascii() || c.is_control()) {
        return None;
    }
    if s.chars().count() > 8 {
        return None;
    }
    Some(s.to_string())
}

/// LC-859: persist one voice-call lifecycle event, emit a structured log line so
/// the same fact is greppable in the server logs, and nudge the admin voice-log
/// view so it updates live during a meeting. Best-effort: a logging failure is
/// warned and swallowed, never affecting the call. `kind` is a fixed vocabulary
/// (connect / reconnect / left / dropped / mute / unmute / error).
///
/// LC-1122: `call_id` (the room's currently-open call, for the admin view to
/// group by) is supplied by the caller rather than looked up here, since every
/// caller already has it or can derive it more cheaply than a fresh query run
/// on every single event.
pub(crate) async fn record_voice_event(
    state: &AppState,
    room_id: i64,
    user_id: &str,
    user_label: &str,
    kind: &str,
    detail: Option<&str>,
    call_id: Option<i64>,
) {
    if let Err(e) = db::voice_events::log_event(
        &state.chat,
        room_id,
        user_id,
        user_label,
        kind,
        detail,
        call_id,
    )
    .await
    {
        tracing::warn!(room_id, user = %user_id, kind, error = %e, "voice event log failed");
        return;
    }
    tracing::info!(
        room_id,
        user = %user_id,
        kind,
        detail = detail.unwrap_or(""),
        "voice call event"
    );
    state
        .hub
        .broadcast_to_topic("admin", &ChatEvent::AdminVoiceLogChanged);
    // LC-1118: also push the row live to the in-call diagnostics drawer. Only
    // when the flag is on, and only to call_diag:{room} subscribers, which
    // topic_subscribe_allowed restricts to admins - so no other participant
    // receives it. The flag read is the same uncached settings lookup the other
    // feature flags use.
    if super::feature_flags::rollout(state, &super::feature_flags::CALL_DIAGNOSTICS)
        .await
        .is_on()
    {
        state.hub.broadcast_to_topic(
            &format!("call_diag:{room_id}"),
            &ChatEvent::CallDiag {
                room_id,
                user_label: user_label.to_string(),
                kind: kind.to_string(),
                detail: detail.map(|d| d.to_string()),
            },
        );
    }
}

/// LC-869: per-user cap on client-observed voice diagnostics. An ICE connection
/// can flap through 'failed' many times a minute, so the cap is generous but
/// bounded; over-limit reports are dropped silently (no error frame).
const VOICE_DIAG_PER_MINUTE: u32 = 30;

/// LC-984: cap on `voice_mute` frames per user. A normal mute/unmute sequence
/// is a handful of frames, so this bounds a stuck or hostile client only.
const VOICE_MUTE_PER_MINUTE: u32 = 30;
/// LC-869: max bytes of the client-supplied `detail` we persist. A report is a
/// short label ("ice failed: peer ab12cd", "getUserMedia: NotAllowedError"),
/// never a stack trace; anything longer is truncated so the wire and the log
/// row stay bounded regardless of what the browser sends.
const VOICE_DIAG_DETAIL_MAX: usize = 200;

/// Handle a `voice_diag` frame: a browser-observed voice connection error
/// (LC-869). Gated to a current participant of the room, per-user rate limited,
/// and the `detail` is sanitized + length-bounded before it is logged to
/// `voice_events` as kind `error`. Best-effort: a non-participant, an
/// over-limit report, or an empty detail is dropped silently.
pub async fn handle_voice_diag(
    state: &AppState,
    user: &User,
    username: &str,
    conn_id: ConnId,
    room_id: i64,
    detail: String,
    // LC-1114: "diag" (informational, e.g. the ICE route) vs a failure (anything
    // else, incl. absent). Validated to a tiny set so a client cannot invent a
    // kind the admin view does not know how to badge.
    level: Option<String>,
) {
    // Only a current participant of the channel may report on it.
    if !state.hub.is_in_voice_room(conn_id, room_id) {
        return;
    }
    // Bound the noise of a flapping client.
    if !matches!(
        state.rate_limits.check(
            crate::rate_limit::RateLimitKind::VoiceDiag,
            &user.id,
            VOICE_DIAG_PER_MINUTE,
        ),
        crate::rate_limit::Outcome::Allow
    ) {
        return;
    }
    // Sanitize: collapse control characters to spaces so a log row stays one
    // readable line, trim, and cap the length (by chars, so we never split a
    // multi-byte sequence).
    let detail: String = detail
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(VOICE_DIAG_DETAIL_MAX)
        .collect();
    let detail = detail.trim();
    if detail.is_empty() {
        return;
    }
    // LC-1114: an explicit "diag" is informational; everything else is a fault.
    let kind = match level.as_deref() {
        Some("diag") => "diag",
        _ => "error",
    };
    // LC-1122: no just-opened call id in hand here, so this is the one query
    // site needs to stamp the event with its call.
    let call_id = db::voice_calls::open_id(&state.chat, room_id)
        .await
        .unwrap_or(None);
    record_voice_event(
        state,
        room_id,
        &user.id,
        username,
        kind,
        Some(detail),
        call_id,
    )
    .await;
}

/// Handle a `voice_join` frame: validate the room is an accessible voice
/// channel, register the connection in the hub, hand the joiner the current
/// roster, and announce the joiner to everyone already in the channel.
pub async fn handle_voice_join(
    state: &AppState,
    user: &User,
    username: &str,
    conn_id: ConnId,
    room_id: i64,
) {
    // LC-493: the mesh serves both enclave voice channels (`is_voice`) and
    // ad-hoc huddles attached to a group text room. DMs keep their dedicated
    // 1:1 call path, so they are excluded here.
    match db::chat::get_room(&state.chat, room_id).await {
        Ok(Some(r)) if r.room_type != "dm" => {}
        _ => return,
    }
    let is_admin = user.role == "admin";
    if !db::chat::is_room_accessible(&state.chat, room_id, &user.id, is_admin)
        .await
        .unwrap_or(false)
    {
        return;
    }
    // LC-611: an empty mesh before this join means this user STARTED the
    // huddle. Captured before `voice_join` mutates the roster.
    let started_huddle = state.hub.voice_room_users(room_id).is_empty();
    let peers = state.hub.voice_join(conn_id, room_id);
    // LC-1113: the first join opens a call to group this meeting's events under.
    // Done before the connect event below so that event carries the call_id.
    // LC-1122: `open` already returns the id of the row it just inserted, so the
    // started_huddle branch carries it straight into `record_voice_event` below
    // with no further query; only the non-started-huddle case needs a lookup.
    let call_id = if started_huddle {
        match db::voice_calls::open(&state.chat, room_id).await {
            Ok(id) => {
                state.hub.set_voice_call(room_id, id);
                // LC-1116: the room emptied while `open` ran, so that leave found no id.
                if state.hub.voice_room_users(room_id).is_empty() {
                    if let Some(id) = state.hub.take_voice_call(room_id) {
                        super::transcripts::close_call_and_finalize(state, room_id, id).await;
                    }
                }
                Some(id)
            }
            Err(e) => {
                tracing::warn!(room_id, error = %e, "voice call open failed");
                None
            }
        }
    } else {
        db::voice_calls::open_id(&state.chat, room_id)
            .await
            .unwrap_or(None)
    };
    // LC-859: log the connect. A join within 30s of this user's own departure
    // from this room is a reconnect (the LC-764 "dropped then came back" case),
    // derived from the log itself rather than tracked in memory.
    let kind = if db::voice_events::had_recent_departure(&state.chat, room_id, &user.id, 30)
        .await
        .unwrap_or(false)
    {
        "reconnect"
    } else {
        "connect"
    };
    record_voice_event(state, room_id, &user.id, username, kind, None, call_id).await;
    // The joiner gets the roster so it can open a peer connection to each.
    state.hub.broadcast_to_user(
        &user.id,
        &ChatEvent::VoiceRoster {
            room_id,
            to_user_id: user.id.clone(),
            peers,
        },
    );
    // LC-1232: seed the joiner with the hands already raised (in raise order),
    // so their tiles + host queue reflect state from before they joined. Sent
    // only to the joiner, after the roster so the tiles it targets exist.
    for raised_user in state.hub.voice_hands(room_id) {
        state.hub.broadcast_to_user(
            &user.id,
            &ChatEvent::VoiceHandChanged {
                room_id,
                user_id: raised_user,
                raised: true,
            },
        );
    }
    // LC-1246: seed the joiner with the current host force-mutes so every
    // receiver silences those targets from the first frame (mesh enforcement is
    // receiver-side). `by` is empty on a seed - it only drives the target's own
    // "muted by <name>" banner, and a force-muted user's own flag is cleared
    // when they leave, so a joiner is never seeding their own force-mute.
    for muted_user in state.hub.voice_force_muted(room_id) {
        state.hub.broadcast_to_user(
            &user.id,
            &ChatEvent::VoiceForceMuteChanged {
                room_id,
                user_id: muted_user,
                muted: true,
                by: String::new(),
            },
        );
    }
    // Existing voice members learn about the joiner and await its offer (the
    // newest joiner is always the mesh offerer). The event also fans out to
    // anyone just *viewing* the voice page so their participants preview
    // stays in sync without waiting for a page reload.
    let joined = ChatEvent::VoiceJoined {
        room_id,
        user_id: user.id.clone(),
        username: username.to_string(),
    };
    state.hub.broadcast_to_room(room_id, &joined);

    // LC-611: `VoiceJoined` above goes to the room topic, so it only reaches
    // people who already have this room open - who are exactly the people who
    // do not need telling. `started_huddle` is true only when this join found
    // the mesh empty, so the ring fires once per huddle rather than on every
    // subsequent join.
    crate::huddle_ring::ring_members(state, user, username, room_id, started_huddle).await;
    // LC-612: update every member's sidebar in-call indicator with the new size.
    crate::huddle_ring::broadcast_presence(state, room_id).await;
}

/// Remove `conn_id` from its voice channel (if any) and tell the remaining
/// participants. Idempotent - safe to call on both explicit leave and
/// disconnect. `reason` is the LC-859 log kind: `"left"` for an explicit
/// `voice_leave` frame, `"dropped"` for a socket close / hard disconnect.
pub fn handle_voice_leave(state: &AppState, conn_id: ConnId, reason: &str) {
    let Some((room_id, user_id, name)) = state.hub.voice_leave(conn_id) else {
        return;
    };
    // LC-859: log the departure (graceful leave vs ungraceful drop). Spawned
    // because this fn is sync; a drop is the audio-error signal an admin scans
    // for in the voice log.
    // LC-1113: capture "was that the last participant?" now (voice_leave above
    // already removed the conn), so the spawn can close the call AFTER recording
    // this departure - the event still carries the call_id - then finalize the
    // transcript (LC-393 Phase 2). Merged into one task so the ordering holds.
    let is_last = state.hub.voice_room_users(room_id).is_empty();
    // LC-1116: take the emptied call's id now, before any await, so a rejoin's
    // new call can never be the one this leave closes.
    let ended_call = if is_last {
        state.hub.take_voice_call(room_id)
    } else {
        None
    };
    {
        let st = state.clone();
        let uid = user_id.clone();
        let label = name.clone();
        let kind = reason.to_string();
        tokio::spawn(async move {
            // LC-1122: resolve the call id once and reuse it for the event.
            let call_id = match ended_call {
                Some(id) => Some(id),
                None => db::voice_calls::open_id(&st.chat, room_id)
                    .await
                    .unwrap_or(None),
            };
            record_voice_event(&st, room_id, &uid, &label, &kind, None, call_id).await;
            if let Some(id) = ended_call {
                super::transcripts::close_call_and_finalize(&st, room_id, id).await;
            } else if is_last && st.hub.voice_room_users(room_id).is_empty() {
                // No recorded call (its open failed): fall back to the room-scoped close.
                db::voice_calls::close(&st.chat, room_id, call_id)
                    .await
                    .ok();
                super::transcripts::finalize_open_for_room(&st, room_id).await;
            }
        });
    }
    // Tell every subscriber of the room, not just remaining voice members: a
    // viewer who is *not* in the call still needs the update so their
    // participants preview stays accurate.
    let left = ChatEvent::VoiceLeft {
        room_id,
        user_id: user_id.clone(),
    };
    state.hub.broadcast_to_room(room_id, &left);
    // LC-612: refresh the sidebar in-call indicator for every member with the
    // post-leave size (0 tears it down). Spawned because this fn is sync.
    {
        let st = state.clone();
        tokio::spawn(async move {
            crate::huddle_ring::broadcast_presence(&st, room_id).await;
        });
    }
    // LC-853: once the leaver's LAST connection is out of the call (a second
    // tab may still be joined), drop their screen-share record and any pending
    // control request they own, and end any control session they were party to
    // (notifying the counterpart). Spawned because this fn is sync.
    if !state
        .hub
        .voice_room_users(room_id)
        .iter()
        .any(|u| u == &user_id)
    {
        state.hub.set_voice_screen(room_id, &user_id, false);
        // LC-1232: auto-lower a raised hand when its owner leaves the call
        // (Zoom-like). Only broadcast when it was actually raised.
        // An explicit "left" (voice_leave frame) lowers immediately, same as
        // before. A "dropped" connection (socket close / disconnect) instead
        // holds the queue position for VOICE_HAND_HOLD_GRACE, so a reconnect
        // within the window can restore it in place via
        // `restore_or_raise_voice_hand` without ever broadcasting a change
        // the other participants would see as a flicker. If no reconnect
        // claims the hold before it expires, the spawned task below lowers it
        // for real.
        if reason == "left" {
            if state.hub.set_voice_hand(room_id, &user_id, false) {
                state.hub.broadcast_to_room(
                    room_id,
                    &ChatEvent::VoiceHandChanged {
                        room_id,
                        user_id: user_id.clone(),
                        raised: false,
                    },
                );
            }
        } else if state.hub.hold_voice_hand(room_id, &user_id) {
            let st = state.clone();
            let uid = user_id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(crate::ws::hub::VOICE_HAND_HOLD_GRACE).await;
                if st.hub.expire_voice_hand_hold(room_id, &uid) {
                    st.hub.broadcast_to_room(
                        room_id,
                        &ChatEvent::VoiceHandChanged {
                            room_id,
                            user_id: uid,
                            raised: false,
                        },
                    );
                }
            });
        }
        // LC-1246: a force-muted participant leaving clears their force-mute, so
        // a later rejoin is not stale. Broadcast the lift so any receiver still
        // showing their tile drops the enforcement.
        if state.hub.set_voice_force_mute(room_id, &user_id, false) {
            state.hub.broadcast_to_room(
                room_id,
                &ChatEvent::VoiceForceMuteChanged {
                    room_id,
                    user_id: user_id.clone(),
                    muted: false,
                    by: String::new(),
                },
            );
        }
        state.hub.clear_control_pending_for(room_id, &user_id);
        let st = state.clone();
        let uid = user_id.clone();
        tokio::spawn(async move {
            end_control_on_participant_gone(&st, room_id, &uid).await;
        });
    }
    // LC-393 Phase 2 (transcript finalize) + LC-1113 (call close) on the last
    // participant leaving now run inside the departure-event spawn above, so the
    // last event keeps its call_id and the ordering is deterministic.
}

/// LC-494: stage self-actions (the actor operates on their own membership).
enum StageAction {
    Join,
    Leave,
    RaiseHand,
    LowerHand,
    StepDown,
}

/// Apply a stage self-action for `user` in `room_id`, then broadcast the new
/// roster. Gated on room access + stage mode (a DM or stage-off room no-ops).
async fn handle_stage_self(state: &AppState, user: &User, room_id: i64, action: StageAction) {
    if !super::stage::stage_enabled(state, room_id).await {
        return;
    }
    let is_admin = user.role == "admin";
    if !db::chat::is_room_accessible(&state.chat, room_id, &user.id, is_admin)
        .await
        .unwrap_or(false)
    {
        return;
    }
    match action {
        StageAction::Join => state.hub.stage_join(room_id, &user.id),
        StageAction::Leave => state.hub.stage_leave(room_id, &user.id),
        StageAction::RaiseHand => {
            state.hub.stage_raise_hand(room_id, &user.id);
        }
        StageAction::LowerHand => state.hub.stage_lower_hand(room_id, &user.id),
        StageAction::StepDown => state.hub.stage_demote(room_id, &user.id),
    }
    state
        .hub
        .broadcast_to_room(room_id, &ChatEvent::StageChanged { room_id });
}

/// LC-494: host grants (`promote`) or revokes (`!promote`) the floor for
/// `target` in `room_id`. Requires the actor be a stage host.
async fn handle_stage_host(
    state: &AppState,
    user: &User,
    room_id: i64,
    target: &str,
    promote: bool,
) {
    if !super::stage::stage_enabled(state, room_id).await {
        return;
    }
    if !super::stage::is_host(state, user, room_id).await {
        return;
    }
    if promote {
        state.hub.stage_promote(room_id, target);
    } else {
        state.hub.stage_demote(room_id, target);
    }
    state
        .hub
        .broadcast_to_room(room_id, &ChatEvent::StageChanged { room_id });
}

/// Relay one mesh signal (offer/answer/ice) to a specific peer in the same
/// voice channel. The server validates channel co-membership and bounds the
/// payload; it never interprets the SDP/ICE blob.
#[allow(clippy::too_many_arguments)]
fn relay_voice_signal(
    state: &AppState,
    user: &User,
    from_name: &str,
    conn_id: ConnId,
    room_id: i64,
    target_user_id: &str,
    kind: &str,
    payload: Option<String>,
) {
    if !VOICE_SIGNAL_KINDS.contains(&kind) {
        return;
    }
    if payload.as_ref().is_some_and(|p| p.len() > MAX_CALL_PAYLOAD) {
        return;
    }
    if !state.hub.is_in_voice_room(conn_id, room_id) {
        return;
    }
    if !state
        .hub
        .voice_room_users(room_id)
        .iter()
        .any(|u| u == target_user_id)
    {
        return;
    }
    state.hub.broadcast_to_user(
        target_user_id,
        &ChatEvent::VoiceSignal {
            room_id,
            to_user_id: target_user_id.to_string(),
            from_user_id: user.id.clone(),
            from_name: from_name.to_string(),
            kind: kind.to_string(),
            payload,
        },
    );
}

/// Render a full sidebar OOB replacement for `viewer` reflecting current
/// room/DM membership and unread counts. Used to live-update the sidebar
/// when membership changes (new DM, room kick, room invite).
/// LC-161: re-render the viewer's pending-invitations region as an OOB
/// fragment. Pushed when an EnclaveInvitation{Created,Resolved} event reaches
/// this connection (broadcast_to_user already targets the right user); the
/// swap is a no-op on tabs not currently showing the invitations page.
async fn render_invitations(state: &AppState, viewer: &User) -> Option<String> {
    let cards = log_db!(
        crate::routes::enclave::load_invitation_cards(state, &viewer.id).await,
        viewer_id = %viewer.id,
        "load_invitation_cards failed"
    )?;
    crate::views::enclave::InvitationsLiveFragment {
        invitations: &cards,
    }
    .render()
    .ok()
}

/// LC-769: an invitation arriving or resolving must update the live
/// `/invitations` list AND the global invitation indicator in the rail /
/// sidebar (the Home tile badge and the pending-invitations banner), so a
/// recipient who is not sitting on the invitations page still sees it appear -
/// and see it clear when they accept or decline. Emits both OOB fragments in one
/// frame; each connection applies whichever targets its DOM currently has and
/// htmx drops the rest. `current_enclave` keeps the sidebar render in the
/// recipient's current context (see `render_sidebar`).
async fn render_invitation_change(
    state: &AppState,
    viewer: &User,
    current_enclave: Option<i64>,
    current_room: Option<i64>,
) -> Option<String> {
    let mut out = render_invitations(state, viewer).await.unwrap_or_default();
    if let Some(sidebar) = render_sidebar(state, viewer, current_enclave, current_room).await {
        out.push_str(&sidebar);
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// LC-170: re-render the enclave landing-page member list as an OOB fragment.
/// The list is read-only (label + role), so this does not depend on the
/// recipient's identity; one fragment is correct for every subscriber.
/// LC-170/172: re-render the enclave member list for both surfaces that show
/// it. The landing-page list (`#lc-enclave-members`) is read-only, so one
/// render serves every subscriber; the settings-page list
/// (`#lc-enclave-settings-members`) carries kick/role/transfer controls gated
/// on the recipient's `can_delete`, so it is rendered per `viewer`. Both
/// fragments are emitted in one frame: a connection on the landing page matches
/// only the first id, a connection on settings matches only the second, and
/// htmx silently drops the unmatched OOB target.
/// LC-174: re-render the enclave-keyed sidebar nav for `viewer` after a room is
/// added to / removed from `enclave_id`. Per recipient so unread / mention /
/// active state is correct; the fragment's `#sidebar-nav-{enclave_id}` target
/// is present only on a connection currently viewing that enclave, so htmx
/// drops it for everyone else (Home, a different enclave, a stale subscriber).
async fn render_enclave_sidebar_nav(
    state: &AppState,
    viewer: &User,
    enclave_id: i64,
) -> Option<String> {
    let (
        sidebar_categories,
        sidebar_starred_rooms,
        sidebar_starred_peers,
        sidebar_rooms,
        sidebar_peers,
        can_manage_sidebar_categories,
        sidebar_current_enclave,
    ) = super::load_sidebar(state, viewer, Some(enclave_id))
        .await
        .ok()?;
    crate::views::ws_fragments::SidebarNavLiveFragment {
        user: viewer,
        enclave_id,
        sidebar_categories: &sidebar_categories,
        sidebar_starred_rooms: &sidebar_starred_rooms,
        sidebar_starred_peers: &sidebar_starred_peers,
        can_manage_sidebar_categories,
        sidebar_current_enclave,
        sidebar_rooms: &sidebar_rooms,
        sidebar_peers: &sidebar_peers,
    }
    .render()
    .ok()
}

/// LC-175: render the OOB swap for a changed admin user-list row. `removed`
/// emits an `hx-swap-oob="delete"` tombstone for `#user-{id}`; otherwise the
/// fresh row (oob) is rendered. Returns None if a non-removal event races a
/// just-deleted user (the row is gone). Standalone-only: the admin routes
/// module that builds the row is `#[cfg(standalone)]`.
#[cfg(feature = "standalone")]
async fn render_admin_user_row(state: &AppState, user_id: &str, removed: bool) -> Option<String> {
    if removed {
        return crate::views::admin::UserRowDeleteFragment {
            user_id: user_id.to_string(),
        }
        .render()
        .ok();
    }
    let view = super::admin::build_admin_user_view(state, user_id)
        .await
        .ok()??;
    crate::views::admin::UserRowFragment {
        u: &view,
        oob: true,
    }
    .render()
    .ok()
}

/// LC-177: render the OOB swap for a changed admin room-list row. `removed`
/// emits an `hx-swap-oob="delete"` tombstone for `#room-{id}`; otherwise the
/// fresh row (oob) is rendered. Returns None if a non-removal event races a
/// just-archived room. Standalone-only (admin routes module is
/// `#[cfg(standalone)]`).
#[cfg(feature = "standalone")]
async fn render_admin_room_row(state: &AppState, room_id: i64, removed: bool) -> Option<String> {
    if removed {
        return crate::views::admin::RoomRowDeleteFragment { room_id }
            .render()
            .ok();
    }
    let view = super::admin::build_admin_room_view(state, room_id)
        .await
        .ok()??;
    crate::views::admin::RoomRowFragment {
        r: &view,
        oob: true,
    }
    .render()
    .ok()
}

/// LC-334: render the report-queue OOB fragment (`#admin-reports-list` + nav
/// badge) for the `admin` topic after the open-report set changes. Same fragment
/// for every admin, so one render serves all recipients. Standalone-only (the
/// admin queue is `#[cfg(standalone)]`).
#[cfg(feature = "standalone")]
async fn render_admin_reports(state: &AppState) -> Option<String> {
    let reports = log_db!(
        super::report::build_report_views(state).await,
        "build_report_views failed"
    )?;
    let open_count = reports.len() as i64;
    crate::views::report::AdminReportsOob {
        reports,
        open_count,
    }
    .render()
    .ok()
}

/// LC-714: render the support-ticket queue OOB fragment (`#admin-support-list` +
/// nav badge) for one admin's WS connection. Mirrors `render_admin_reports`.
#[cfg(feature = "standalone")]
async fn render_admin_support(state: &AppState) -> Option<String> {
    let tickets = log_db!(
        super::support::build_support_views(state).await,
        "build_support_views failed"
    )?;
    let open_count = tickets.len() as i64;
    crate::views::support::AdminSupportOob {
        tickets,
        open_count,
    }
    .render()
    .ok()
}

/// LC-859: render the voice-log OOB fragment (`#admin-voice-log-list`) for the
/// `admin` topic after a call lifecycle event is logged. Same fragment for every
/// admin, so one render serves all recipients. Standalone-only (the admin page is
/// `#[cfg(standalone)]`).
#[cfg(feature = "standalone")]
async fn render_admin_voice_log(state: &AppState) -> Option<String> {
    let events: Vec<crate::views::admin::VoiceLogRow> =
        db::voice_events::list_recent(&state.chat, 200)
            .await
            .ok()?
            .into_iter()
            .map(|e| crate::views::admin::VoiceLogRow {
                room_id: e.room_id,
                user_id: e.user_id,
                user_label: e.user_label,
                kind: e.kind,
                detail: e.detail,
                created_at: e.created_at,
            })
            .collect();
    crate::views::admin::AdminVoiceLogOob { events }
        .render()
        .ok()
}

/// LC-173: re-render the sidebar self block (avatar + name + custom status) as
/// an OOB fragment after the user edits their profile. Re-fetches the user so
/// the fresh display_name / avatar_ext / custom_status are reflected. Returns
/// None if the user row vanished (deleted account mid-flight).
async fn render_own_profile(state: &AppState, user_id: &str) -> Option<String> {
    let record = db::auth::find_user_by_id(&state.auth, user_id)
        .await
        .ok()??;
    let user = User::from(record);
    crate::views::ws_fragments::OwnProfileLiveFragment { user: &user }
        .render()
        .ok()
}

/// LC-178: re-render the viewer's /saved list as an OOB fragment after a
/// bookmark/unbookmark. Reuses the page's row-builder so the live list matches
/// a fresh page load.
async fn render_saved_list(state: &AppState, viewer: &User) -> Option<String> {
    let entries = super::bookmarks::build_saved_rows(state, viewer)
        .await
        .ok()?;
    crate::views::bookmarks::SavedListFragment { entries: &entries }
        .render()
        .ok()
}

/// LC-172: re-render the enclave settings members list as an OOB fragment for
/// `viewer`. Per-viewer because the role-toggle / kick / transfer controls are
/// gated on `can_delete`. Dropped on tabs not on that enclave's settings page
/// (the `#lc-enclave-settings-members` id is absent there).
async fn render_enclave_members(
    state: &AppState,
    viewer: &User,
    enclave_id: i64,
) -> Option<String> {
    let enclave = db::enclave::get_enclave(&state.chat, enclave_id)
        .await
        .ok()??;
    let members = db::enclave::list_members(&state.chat, enclave_id)
        .await
        .ok()?;
    let member_views = super::enclave::resolve_member_views(state, members)
        .await
        .ok()?;
    let membership = db::enclave::get_membership(&state.chat, enclave_id, &viewer.id)
        .await
        .ok()
        .flatten();
    let can_delete = crate::perms::enclave_can_delete(membership.map(|m| m.role), &viewer.role);
    crate::views::enclave::EnclaveSettingsMembersLiveFragment {
        enclave: &enclave,
        members: &member_views,
        can_delete,
    }
    .render()
    .ok()
}

pub async fn render_sidebar(
    state: &AppState,
    viewer: &User,
    current_enclave: Option<i64>,
    current_room: Option<i64>,
) -> Option<String> {
    // LC-337: render the recipient's CURRENT context, not a hardcoded Home /
    // DM-only shape. The OOB target `#sidebar` exists on every page, so a
    // None-enclave render would clobber an enclave viewer's sidebar (blank
    // categories + enclave rooms) and rename the nav id from
    // `sidebar-nav-{eid}` to `sidebar-nav`. `current_enclave` comes from the
    // connection's `enclave:{id}` topic subscription (see handle_socket).
    let (
        mut sidebar_categories,
        mut sidebar_starred_rooms,
        mut sidebar_starred_peers,
        mut sidebar_rooms,
        mut sidebar_peers,
        can_manage_sidebar_categories,
        sidebar_current_enclave,
    ) = super::load_sidebar(state, viewer, current_enclave)
        .await
        .ok()?;
    // LC-836: `load_sidebar` marks nothing active; the page handlers did that
    // after it, so every OOB refresh used to drop the highlight. Mark the row
    // for the room the connection's `page_context` frame reported, with the
    // same helper the handlers use. `None` (no frame yet, or a page with no
    // room) renders no highlight, which is what those pages show anyway.
    if let Some(room_id) = current_room {
        super::mark_sidebar_active(
            &mut sidebar_categories,
            &mut sidebar_starred_rooms,
            &mut sidebar_rooms,
            &mut sidebar_starred_peers,
            &mut sidebar_peers,
            room_id,
        );
    }
    let switcher = super::load_switcher(state, viewer, sidebar_current_enclave)
        .await
        .ok()?;
    let sidebar = SidebarUpdateFragment {
        oob: true,
        user: viewer,
        sidebar_categories: &sidebar_categories,
        sidebar_starred_rooms: &sidebar_starred_rooms,
        sidebar_starred_peers: &sidebar_starred_peers,
        can_manage_sidebar_categories,
        sidebar_current_enclave,
        sidebar_rooms: &sidebar_rooms,
        sidebar_peers: &sidebar_peers,
        switcher: &switcher,
    }
    .render()
    .ok()?;
    // LC-865: the enclave rail (`#switcher`) sits OUTSIDE `#sidebar`, so the
    // sidebar OOB above never touches the rail's active tile. Re-render the rail
    // OOB in the same frame from the same `switcher` (whose `active` was computed
    // for `sidebar_current_enclave`) so a cross-enclave move relights the correct
    // tile instead of leaving the previous enclave lit (LC-865).
    let rail = SwitcherUpdateFragment {
        user: viewer,
        switcher: &switcher,
    }
    .render()
    .ok()?;
    Some(format!("{sidebar}{rail}"))
}

/// Build the OOB fragments for a MessagePinned / MessageUnpinned event:
/// the re-rendered message bubble (OOB so its hover menu flips for this
/// viewer) followed by the pinned strip (also OOB). Returns the two
/// fragments concatenated in one Text frame. The bubble OOB swap is a
/// no-op for subscribers who don't currently have `#msg-{id}` in their
/// DOM (e.g. the message scrolled off, or this viewer is on a different
/// page) - htmx silently drops unmatched OOB targets. If the message has
/// been deleted between the mutation and the broadcast, the bubble part
/// is skipped and only the strip is emitted.
/// LC-783: `ctx` carries the pin state and the message itself, resolved once
/// by the producer; only the strip's per-viewer pin path, the bookmark flag
/// and `load_message_view_for_viewer_with_ctx`'s other per-viewer pieces vary
/// by recipient.
pub async fn render_pin_event(
    state: &AppState,
    viewer: &User,
    ctx: &EditedMessageContext,
) -> Option<String> {
    use askama::Template;
    let room_id = ctx.message.room_id;
    let message_id = ctx.message.id;
    let room = log_db_opt!(
        db::chat::get_room(&state.chat, room_id).await,
        room_id,
        "get_room failed"
    )?;
    let pin_path = if room.room_type == "dm" {
        let peer_id = log_db_opt!(
            db::chat::get_dm_peer(&state.chat, room_id, &viewer.id).await,
            room_id,
            "get_dm_peer failed"
        )?;
        format!("/dm/{peer_id}/pins")
    } else {
        format!("/room/{room_id}/pins")
    };
    let strip_html =
        super::pinned::build_strip_fragment(state, &viewer.id, room_id, pin_path, true)
            .await
            .ok()?
            .render()
            .ok()?;
    let is_bookmarked = db::bookmarks::is_bookmarked(&state.chat, &viewer.id, message_id)
        .await
        .unwrap_or(false);
    let bubble_html =
        match super::load_message_view_for_viewer_with_ctx(state, viewer, ctx, is_bookmarked).await
        {
            Ok(view) => crate::views::room::SingleMessageFragment {
                message: &view,
                oob: true,
            }
            .render()
            .ok()
            .unwrap_or_default(),
            Err(_) => String::new(),
        };
    Some(format!("{bubble_html}{strip_html}"))
}

/// LC-614: a test-only surface onto the call and huddle WS handlers.
///
/// `relay_call_signal`, `handle_voice_join`, and `handle_voice_leave` are
/// internal to the WS receive loop and have no coverage. They are the code
/// LC-613 (converge call.js/voice.js) and LC-615 (the SFU handover) will
/// refactor, and LC-596 AC4 requires the 1:1 path to keep its behaviour, so
/// they need tests first. Re-exposing them here lets integration tests drive
/// the paths directly, without standing up a full WebSocket upgrade + framing
/// harness that would test axum's plumbing more than this logic. Not a
/// production entry point - the router never routes here.
pub mod test_support {
    pub use super::{handle_voice_diag, handle_voice_join, handle_voice_leave, relay_call_signal};
    // LC-595: the live reaction OOB payload, so a test can assert it carries BOTH
    // surfaces (an open thread panel used to receive nothing at all).
    pub use super::render_reaction_bar;
    pub use super::{render_edited_message, render_thread_reply};
    // LC-783: the ack-required and pin/unpin broadcast renders, so a test can
    // assert the per-viewer render issues no statement the shared context's
    // producer already ran.
    pub use super::{render_ack_required, render_pin_event};
    // LC-834: the mid-connection page move and the sidebar render it steers, so
    // a test can drive a topic change on one connection and assert the sidebar
    // shape follows it. Same reasoning as the call helpers above: the logic is
    // reachable only from the receive loop otherwise.
    pub use super::{apply_page_context, render_sidebar, PageContext, PageScope};
    // LC-838: the live-connection user snapshot, its refresh, and the two gates
    // the ticket names (topic authorization, the read-receipt caption), so a
    // test can change the record mid-connection and assert the gates follow.
    pub use super::{refresh_account, render_dm_read, topic_subscribe_allowed, Account};
    // LC-1021: the direct ban-status check the `Lagged` arm runs so a
    // regression test can force a lag and assert the close decision without
    // a full WebSocket upgrade harness.
    pub use super::user_is_currently_banned;
    // LC-853: the remote-control relay entry (DM + huddle dispatch) and the
    // share-stop auto-revoke, so tests can drive the huddle consent state
    // machine without a WS framing harness. Same reasoning as the call helpers.
    pub use super::{end_control_on_share_stop, relay_control_signal, REMOTE_CONTROL_ENABLED_KEY};
    // LC-905: the soft-leave and hard-disconnect control-session teardown
    // paths, so a test can race them against each other and assert the
    // "closes once, notifies once" guarantee without a real socket drop.
    pub use super::{end_control_on_participant_gone, end_control_sessions_for_disconnect};
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::SqlitePool;

    // LC-825: the reaction glyph gate. The wire must only ever carry one emoji.
    #[test]
    fn reaction_emoji_accepts_single_glyphs_and_sequences() {
        for ok in [
            "👍",
            "❤️",
            "👍🏽",
            "🇺🇸",
            "👨\u{200d}👩\u{200d}👧\u{200d}👦",
            "🤔",
        ] {
            assert_eq!(validate_reaction_emoji(ok).as_deref(), Some(ok), "{ok}");
        }
        // Surrounding whitespace is trimmed, not rejected.
        assert_eq!(validate_reaction_emoji("  🎉 ").as_deref(), Some("🎉"));
    }

    #[test]
    fn reaction_emoji_rejects_text_markup_shortcodes_and_oversize() {
        for bad in [
            "",
            "   ",
            "a",
            "👍x",
            ":smile:",
            "<b>",
            "👍 👍",
            "\u{0001}",
            // 9 scalars: beyond any real single emoji sequence.
            "😀😀😀😀😀😀😀😀😀",
        ] {
            assert!(
                validate_reaction_emoji(bad).is_none(),
                "{bad:?} must be rejected"
            );
        }
        // Over the byte cap even though every scalar is non-ASCII.
        let long: String = "😀".repeat(9);
        assert!(validate_reaction_emoji(&long).is_none());
    }

    // LC-834: the wire shape of the page-context frame. The `enclave_id: null`
    // case is the one that matters: it is how Home and DM pages say "this page
    // is not in an enclave", which no absence-based scheme can express.
    #[test]
    fn page_context_frame_carries_an_explicit_null_enclave() {
        let parse = |s: &str| match serde_json::from_str::<ClientFrame>(s) {
            Ok(ClientFrame::PageContext(ctx)) => ctx,
            _ => panic!("not a page_context frame: {s}"),
        };
        assert_eq!(
            parse(r#"{"type":"page_context","room_id":7,"enclave_id":3}"#),
            PageContext {
                room_id: Some(7),
                enclave_id: Some(3),
            }
        );
        // A DM page: a room, explicitly no enclave.
        assert_eq!(
            parse(r#"{"type":"page_context","room_id":7,"enclave_id":null}"#),
            PageContext {
                room_id: Some(7),
                enclave_id: None,
            }
        );
        // Home: neither. Omitted keys mean the same as null, so an older client
        // that sends a bare frame is read as "no page", not rejected.
        assert_eq!(
            parse(r#"{"type":"page_context","room_id":null,"enclave_id":null}"#),
            PageContext::default()
        );
        assert_eq!(parse(r#"{"type":"page_context"}"#), PageContext::default());
    }

    async fn auth_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations/auth")
            .run(&pool)
            .await
            .unwrap();
        pool
    }

    async fn verify(pool: &SqlitePool, id: &str) {
        sqlx::query("UPDATE users SET email_verified_at = datetime('now') WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    // LC-183: the remote-control gate allows two email-verified, mutually
    // unblocked users. (In saas builds verification is implicit, so the
    // verify() calls are no-ops there but the assertion still holds.)
    #[tokio::test]
    async fn gate_allows_two_verified_unblocked_users() {
        let auth = auth_pool().await;
        let a = db::auth::create_user(&auth, "alice", "h").await.unwrap();
        let b = db::auth::create_user(&auth, "bob", "h").await.unwrap();
        verify(&auth, &a).await;
        verify(&auth, &b).await;
        assert!(remote_control_allowed(&auth, &a, &b).await);
    }

    // Standalone-only: an unverified peer is denied in either direction. In
    // saas the column is not the gate, so this assertion does not apply.
    #[cfg(feature = "standalone")]
    #[tokio::test]
    async fn gate_denies_when_a_peer_is_unverified() {
        let auth = auth_pool().await;
        let a = db::auth::create_user(&auth, "alice", "h").await.unwrap();
        let b = db::auth::create_user(&auth, "bob", "h").await.unwrap();
        verify(&auth, &a).await; // b stays unverified
        assert!(!remote_control_allowed(&auth, &a, &b).await);
        assert!(!remote_control_allowed(&auth, &b, &a).await);
    }

    // A block in either direction denies, regardless of verification/build.
    #[tokio::test]
    async fn gate_denies_when_blocked_either_way() {
        let auth = auth_pool().await;
        let a = db::auth::create_user(&auth, "alice", "h").await.unwrap();
        let b = db::auth::create_user(&auth, "bob", "h").await.unwrap();
        verify(&auth, &a).await;
        verify(&auth, &b).await;
        db::auth::block_user(&auth, &a, &b).await.unwrap();
        assert!(!remote_control_allowed(&auth, &a, &b).await);
        assert!(!remote_control_allowed(&auth, &b, &a).await);
    }

    // LC-981: a banned party on either side denies, so request and grant
    // (which both go through the gate) refuse a banned requester or sharer.
    #[tokio::test]
    async fn gate_denies_when_either_party_is_banned() {
        let auth = auth_pool().await;
        let a = db::auth::create_user(&auth, "alice", "h").await.unwrap();
        let b = db::auth::create_user(&auth, "bob", "h").await.unwrap();
        verify(&auth, &a).await;
        verify(&auth, &b).await;
        db::auth::ban_user(&auth, &a, None).await.unwrap();
        assert!(!remote_control_allowed(&auth, &a, &b).await);
        assert!(!remote_control_allowed(&auth, &b, &a).await);
    }

    // LC-981: a failed lookup (here, an unknown user) fails closed.
    #[tokio::test]
    async fn gate_denies_when_user_lookup_fails() {
        let auth = auth_pool().await;
        let a = db::auth::create_user(&auth, "alice", "h").await.unwrap();
        verify(&auth, &a).await;
        assert!(!remote_control_allowed(&auth, &a, "missing").await);
    }

    /// LC-1018: records every event's fields as a formatted string, so a test
    /// can assert on a `tracing::warn!` call without pulling in a log-capture
    /// crate. Mirrors `server/tests/common::CapturingSubscriber`, kept local
    /// here since integration-test helpers aren't reachable from a unit test.
    #[derive(Clone, Default)]
    struct CapturingSubscriber {
        events: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    struct FieldsToString(String);
    impl tracing::field::Visit for FieldsToString {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(&format!("{}={:?}", field.name(), value));
        }
    }

    impl tracing::Subscriber for CapturingSubscriber {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut visitor = FieldsToString(String::new());
            event.record(&mut visitor);
            self.events.lock().unwrap().push(visitor.0);
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[test]
    fn remote_control_absent_row_is_off() {
        assert!(!resolve_remote_control_flag_on(Ok(None)));
    }

    #[test]
    fn remote_control_true_row_is_on() {
        assert!(resolve_remote_control_flag_on(Ok(Some("true".to_string()))));
    }

    #[test]
    fn remote_control_read_error_is_off_and_logged() {
        let capture = CapturingSubscriber::default();
        let events = capture.events.clone();
        let enabled = tracing::subscriber::with_default(capture, || {
            resolve_remote_control_flag_on(Err(sqlx::Error::RowNotFound))
        });
        assert!(!enabled);
        let logged = events.lock().unwrap();
        assert!(
            logged
                .iter()
                .any(|e| e.contains("remote_control_enabled setting read failed")),
            "expected a warning logging the read failure, got: {logged:?}"
        );
    }
}

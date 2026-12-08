use askama::Template;
use axum::extract::{OriginalUri, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{
    extract::DefaultBodyLimit,
    middleware,
    routing::{delete, get, post, put},
    Router,
};
use std::collections::HashMap;
use tower_http::compression::CompressionLayer;
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;
use tower_http::CompressionLevel;

use crate::auth::{enforce_maintenance_mode, inject_user, OptionalUser};
use crate::db;
use crate::error::AppError;
use crate::models::{Room, User};
use crate::state::AppState;
use crate::version;
use crate::views::layout::{SidebarCategoryGroup, SidebarPeer, SidebarRoom, SwitcherEntry};
use crate::views::message_actor::MessageActor;
use crate::views::not_found::NotFoundPage;
use crate::ws::events::ChatEvent;

mod account;
mod acks;
mod activity;
#[cfg(feature = "standalone")]
mod admin;
pub(crate) mod ai_gate;
pub mod api;
mod api_tokens;
mod assets;
pub(crate) mod assistant;
mod auth;
mod automations;
mod avatar;
mod bookmarks;
mod branding;
mod bridge_avatar_media;
#[cfg(feature = "standalone")]
mod bunyip_sso;
mod call;
mod canned;
mod channel_complete;
mod compose_assist;
mod custom_emojis;
pub(crate) mod feature_flags;
// LC-541: developer-only theme/component gallery (debug builds answer it, a
// release build 404s inside the handler). Declared unconditionally so `just
// check` compiles it in every profile.
mod dev;
// LC-733: registry credential for the desktop self-updater. Standalone-only,
// like the Bunyip sign-in that supplies the token.
#[cfg(feature = "standalone")]
mod desktop_update;
mod dm;
mod dm_mute;
mod drafts;
mod email_inboxes;
mod emoji_complete;
mod enclave;
mod export;
mod feeds;
mod followups;
mod forward;
mod gif;
pub mod help_docs;
mod highlights;
mod home;
mod inbox;
mod kudos;
mod members;
mod mentions;
mod notify_prefs;
mod pinned;
mod polls;
mod push;
mod reactions;
mod read_all;
pub mod related;
mod reminders;
pub mod render_context;
mod report;
mod retention;
pub(crate) mod room;
mod suggest_reply;
mod support;
pub mod support_panel;
// LC-341: expose the extracted Coyote Mode trigger for the test crate without
// making the whole `room` module public.
pub use room::maybe_coyote_ban;
// LC-483: expose the off-request-path voice transcription helper for the test
// crate so it can be asserted deterministically without racing the spawn.
pub use room::maybe_transcribe_voice_message;
// LC-397: expose the per-recipient new-message render so the optimistic-echo
// test can assert the author always gets their own echo, even unsubscribed.
pub use ws::render_new_message_or_bump;
// LC-614: test-only handles onto the call/huddle WS handlers (see the module).
pub use ws::test_support;
mod room_info;
mod room_rbac;
#[cfg(feature = "saas")]
mod saas_auth;
mod scheduled;
mod search;
mod settings;
mod shame_tags;
mod sidebar_categories;
mod slash;
mod stage;
mod starred_rooms;
mod stats;
mod status;
pub(crate) mod summary;
mod switcher;
pub mod thread_title;
mod transcripts;
mod translate;
pub mod triage;
mod unfurl;
mod uploads;
mod user_groups;
mod users;
mod webhooks;
mod ws;

/// True when the request came from htmx, so a mutating handler answers with a
/// fragment instead of a full-page redirect. Mirrors `routes::settings::is_hx`.
pub(crate) fn is_hx(headers: &axum::http::HeaderMap) -> bool {
    headers.contains_key("hx-request")
}

/// LC-837: true when an htmx GET wants a FRAGMENT rather than the page. A
/// boosted navigation (`HX-Boosted`) and a history restore
/// (`HX-History-Restore-Request`) are htmx requests too, but both need the
/// whole page: the client selects `#main` out of it, and a fragment in its
/// place swaps nothing (or the wrong thing) into the shell. Use this, never a
/// bare `hx-request` check, on any GET handler or middleware that has a
/// fragment branch. The `is_hx` helpers above and in the settings / admin /
/// room_rbac modules gate form POSTs, which are never boosted (the nav panel
/// has no plain forms), so they keep the bare check.
pub(crate) fn wants_fragment(headers: &axum::http::HeaderMap) -> bool {
    headers.contains_key("hx-request")
        && !headers.contains_key("hx-boosted")
        && !headers.contains_key("hx-history-restore-request")
}

tokio::task_local! {
    /// LC-924: whether the current request is a boosted navigation. Set by
    /// `track_boosted_nav`; `load_chrome` reads it to skip building the
    /// sidebar/switcher chrome that `hx-select="#main"` (`partials/nav_boost.html`)
    /// throws away client-side. A real navigation over the live socket still gets
    /// the sidebar rebuilt exactly once, via `PageChanged` -> `ws::render_sidebar`
    /// (see `ws.rs`'s `apply_page_context` doc comment), so this avoids the second,
    /// wasted, server-side render rather than leaving the sidebar stale.
    static BOOSTED_NAV: bool;
}

/// Mirrors `crate::i18n::resolve_locale`'s task-local pattern: stash a
/// per-request fact that a page handler several calls deep (`load_chrome`)
/// needs, without threading `HeaderMap` through every one of its ~20 callers.
pub(crate) async fn track_boosted_nav(
    req: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let boosted = req.headers().contains_key("hx-boosted");
    BOOSTED_NAV.scope(boosted, next.run(req)).await
}

/// True when the in-flight request is a boosted navigation. `false` outside a
/// request scoped by `track_boosted_nav` (e.g. a WebSocket task), which is the
/// correct default: those callers must build the real chrome.
pub(crate) fn is_boosted_nav() -> bool {
    BOOSTED_NAV.try_with(|b| *b).unwrap_or(false)
}

/// LC-739: dual-mode answer for a settings form whose success changes page
/// content an inline status fragment cannot patch (a rotated invite code, a
/// removed ban row, a renamed enclave in the page header). htmx gets
/// `HX-Redirect` so the browser navigates to the same URL the no-JS submit
/// redirects to, which re-renders the new content and fires that URL's `?ok=`
/// flash toast; a no-JS submit still gets the plain redirect.
pub(crate) fn redirect_or_hx(headers: &axum::http::HeaderMap, to: &str) -> Response {
    if is_hx(headers) {
        return (
            StatusCode::OK,
            [(
                axum::http::header::HeaderName::from_static("hx-redirect"),
                to.to_string(),
            )],
        )
            .into_response();
    }
    Redirect::to(to).into_response()
}

/// Override a persisted status with `"offline"` when the user has no live
/// WebSocket. Online presence is hub-derived; the `users.status` column only
/// stores the explicit user choice plus the idle auto-flip.
pub(crate) fn effective_status(state: &AppState, user_id: &str, persisted: &str) -> String {
    if state.hub.is_user_connected(user_id) {
        persisted.to_string()
    } else {
        "offline".to_string()
    }
}

/// LC-266: build the per-reaction "who reacted" tooltip text, aligned to
/// `reactions`. Resolves every distinct reactor id across the slice in ONE
/// auth query, then comma-joins each reaction's reactor display names (capped).
/// Best-effort: a label-lookup error yields empty titles (no tooltip), never an
/// `Err`, so the reaction bar always renders.
pub(crate) async fn build_reactor_titles(
    state: &AppState,
    reactions: &[crate::models::reaction::Reaction],
) -> Vec<String> {
    use std::collections::HashSet;
    let mut id_set: HashSet<&str> = HashSet::new();
    for r in reactions {
        for id in &r.reactor_ids {
            id_set.insert(id.as_str());
        }
    }
    if id_set.is_empty() {
        return vec![String::new(); reactions.len()];
    }
    let ids: Vec<&str> = id_set.into_iter().collect();
    let labels = db::auth::display_names_for_ids(&state.auth, &ids)
        .await
        .unwrap_or_default();
    reactions
        .iter()
        .map(|r| reactor_title_from_labels(&r.reactor_ids, &labels))
        .collect()
}

/// Comma-join reactor display names (display_name else username) for one
/// reaction, capped so the rendered `title` attribute stays bounded.
fn reactor_title_from_labels(
    reactor_ids: &[String],
    labels: &HashMap<String, (String, Option<String>)>,
) -> String {
    const CAP: usize = 20;
    let names: Vec<String> = reactor_ids
        .iter()
        .map(|id| match labels.get(id) {
            Some((username, display_name)) => match display_name.as_deref() {
                Some(n) if !n.trim().is_empty() => n.to_string(),
                _ => username.clone(),
            },
            None => id.clone(),
        })
        .collect();
    if names.len() <= CAP {
        names.join(", ")
    } else {
        format!("{}, +{}", names[..CAP].join(", "), names.len() - CAP)
    }
}

/// LC-490: comma-joined acknowledger display names for the roster tooltip.
/// Reuses the reactor name-resolution path (`display_names_for_ids` +
/// `reactor_title_from_labels`).
pub(crate) async fn build_acker_title(state: &AppState, acker_ids: &[String]) -> String {
    if acker_ids.is_empty() {
        return String::new();
    }
    let ids: Vec<&str> = acker_ids.iter().map(|s| s.as_str()).collect();
    let labels = db::auth::display_names_for_ids(&state.auth, &ids)
        .await
        .unwrap_or_default();
    reactor_title_from_labels(acker_ids, &labels)
}

/// LC-490: build the per-viewer ack state for a message, or `None` when the
/// message does not require acknowledgement. Used by every full-bubble render
/// path (so an edit/pin/bookmark does not wipe the ack bar) and the list/thread
/// builders.
pub(crate) async fn build_ack_view(
    state: &AppState,
    message_id: i64,
    viewer_id: &str,
) -> Result<Option<crate::views::room::AckState>, AppError> {
    if !db::acks::is_required(&state.chat, message_id).await? {
        return Ok(None);
    }
    let rollup = db::acks::rollup(&state.chat, message_id, viewer_id).await?;
    let ackers_title = build_acker_title(state, &rollup.acker_ids).await;
    Ok(Some(crate::views::room::AckState {
        count: rollup.count,
        acked_by_me: rollup.acked_by_me,
        ackers_title,
    }))
}

/// LC-489: only rooms with at most this many members show a "Seen by" stack.
/// Caps per-event fan-out cost and keeps the avatar row from overflowing; the
/// privacy posture is also clearer in a small room.
pub(crate) const SEEN_BY_MAX_MEMBERS: i64 = 8;

/// LC-489: the "Seen by" members for a group room, or `None` when the room is
/// not eligible (a DM, larger than `SEEN_BY_MAX_MEMBERS`, or the viewer has read
/// receipts off - symmetric consent, mirroring DM receipts). `Some(vec)` is the
/// eligible case; the vec is empty when nobody is caught up. Only members who
/// themselves enabled read receipts are listed, and the viewer is excluded.
pub(crate) async fn room_seen_members_if_applicable(
    state: &AppState,
    viewer: &User,
    room: &Room,
) -> Result<Option<Vec<crate::views::room::SeenAvatar>>, AppError> {
    if room.room_type == "dm" || !viewer.read_receipts_enabled {
        return Ok(None);
    }
    if db::chat::count_room_members(&state.chat, room.id).await? > SEEN_BY_MAX_MEMBERS {
        return Ok(None);
    }
    let ids = db::chat::room_caught_up_member_ids(&state.chat, room.id, &viewer.id).await?;
    if ids.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let id_refs: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
    let consenting = db::auth::read_receipts_enabled_ids(&state.auth, &id_refs).await?;
    let consent_ids: Vec<&str> = ids
        .iter()
        .filter(|i| consenting.contains(*i))
        .map(|s| s.as_str())
        .collect();
    if consent_ids.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let labels = db::auth::display_names_for_ids(&state.auth, &consent_ids).await?;
    let mut out: Vec<crate::views::room::SeenAvatar> = consent_ids
        .iter()
        .map(|id| {
            let label = labels
                .get(*id)
                .map(|(uname, dname)| match dname.as_deref() {
                    Some(n) if !n.trim().is_empty() => n.to_string(),
                    _ => uname.clone(),
                })
                .unwrap_or_else(|| (*id).to_string());
            crate::views::room::SeenAvatar {
                user_id: (*id).to_string(),
                label,
            }
        })
        .collect();
    out.sort_by_key(|a| a.label.to_lowercase());
    Ok(Some(out))
}

/// Per-message author metadata cached by callers that build many MessageViews.
/// Keeps the join across auth.db and chat.db to a single field per author.
#[derive(Clone, Debug)]
pub struct AuthorMeta {
    pub username: String,
    pub display_name: Option<String>,
    pub avatar_ext: Option<String>,
    pub status: String,
    pub custom_status: Option<String>,
    /// LC-73: true for bot authors, drives the "bot" badge.
    pub is_bot: bool,
    /// LC-77: actor identity (User / Webhook / EmailInbox). For synthetic
    /// actors (Webhook, EmailInbox), the variant payload carries the
    /// configured avatar URL. The display name is populated into
    /// `username` above for all three variants so the template can read
    /// it uniformly.
    pub actor: MessageActor,
}

impl AuthorMeta {
    /// The meta as `viewer_id` sees a REAL-USER author: the author's presence
    /// comes from the hub's connection set, except that the viewer is by
    /// definition present (they are loading this page) even before their
    /// WebSocket finishes opening, so their own persisted status is trusted.
    /// Synthetic actors have no presence and must not go through this.
    pub(crate) fn for_viewer(mut self, state: &AppState, user_id: &str, viewer_id: &str) -> Self {
        if user_id != viewer_id {
            self.status = effective_status(state, user_id, &self.status);
        }
        self
    }

    pub fn unknown() -> Self {
        Self {
            username: "(unknown)".to_string(),
            display_name: None,
            avatar_ext: None,
            status: db::auth::STATUS_ACTIVE.to_string(),
            custom_status: None,
            is_bot: false,
            actor: MessageActor::User,
        }
    }
}

impl From<crate::models::user::UserRecord> for AuthorMeta {
    fn from(r: crate::models::user::UserRecord) -> Self {
        Self {
            username: r.username,
            display_name: r.display_name,
            avatar_ext: r.avatar_ext,
            status: r.status,
            custom_status: r.custom_status,
            is_bot: r.is_bot,
            actor: MessageActor::User,
        }
    }
}

/// Resolve the author identity for a message that may be authored by a real
/// user, an incoming webhook (LC-74), an email-ingress inbox (LC-77), or a
/// protocol bridge (LC-78). Synthetic-actor messages (any of `webhook_id`,
/// `email_inbox_id`, `bridge_id` set) render with the actor's name + avatar
/// and no DM link.
///
/// At most one of `webhook_id`, `email_inbox_id`, `bridge_id` is `Some` for
/// any given message; if multiple are set, the older surfaces win in source
/// order (webhook > email > bridge), so a future migration that accidentally
/// double-tags a row does not silently flip rendering identity.
///
/// `bridge_foreign_name` / `bridge_kind` carry the bridge snapshot (LC-78);
/// they are read directly from `RawMessage`, never joined back to the bridges
/// row, because the foreign actor set is open-ended and the snapshot must
/// survive bridge-row removal under stop-new lifecycle.
///
/// The arg count exceeds clippy's default (9 vs 7) because each `Option<i64>`
/// / `Option<&str>` is read straight off a `RawMessage` row and grouping them
/// into a synthetic-actor struct would force every callsite to build that
/// struct from the same six fields. Suppress here rather than refactor.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_msg_author(
    state: &AppState,
    user_id: &str,
    webhook_id: Option<i64>,
    email_inbox_id: Option<i64>,
    bridge_id: Option<i64>,
    bridge_foreign_name: Option<&str>,
    bridge_kind: Option<&str>,
    bridge_foreign_avatar: Option<&str>,
    viewer_id: &str,
    // LC-321: the room the message belongs to, so the real-user branch can
    // apply a per-room nickname. Synthetic-actor branches ignore it.
    room_id: i64,
) -> Result<AuthorMeta, AppError> {
    let (meta, is_user) = resolve_msg_author_persisted(
        state,
        user_id,
        webhook_id,
        email_inbox_id,
        bridge_id,
        bridge_foreign_name,
        bridge_kind,
        bridge_foreign_avatar,
        room_id,
    )
    .await?;
    Ok(if is_user {
        meta.for_viewer(state, user_id, viewer_id)
    } else {
        meta
    })
}

/// LC-780: the viewer-independent half of [`resolve_msg_author`]. Returns the
/// author with its PERSISTED status plus whether the author is a real user
/// (only a real user's status is viewer-dependent, see
/// [`AuthorMeta::for_viewer`]). The broadcast path resolves this once per
/// event instead of once per recipient.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_msg_author_persisted(
    state: &AppState,
    user_id: &str,
    webhook_id: Option<i64>,
    email_inbox_id: Option<i64>,
    bridge_id: Option<i64>,
    bridge_foreign_name: Option<&str>,
    bridge_kind: Option<&str>,
    bridge_foreign_avatar: Option<&str>,
    room_id: i64,
) -> Result<(AuthorMeta, bool), AppError> {
    if let Some(wid) = webhook_id {
        let (name, avatar_url) = db::webhooks::identity(&state.chat, wid)
            .await?
            .map(|w| (w.name, w.avatar_url))
            .unwrap_or_else(|| ("webhook".to_string(), None));
        return Ok((
            AuthorMeta {
                username: name,
                display_name: None,
                avatar_ext: None,
                status: db::auth::STATUS_ACTIVE.to_string(),
                custom_status: None,
                is_bot: false,
                actor: MessageActor::Webhook(avatar_url),
            },
            false,
        ));
    }
    if let Some(eid) = email_inbox_id {
        let (name, avatar_url) = db::email_inbox::identity(&state.chat, eid)
            .await?
            .map(|w| (w.name, w.avatar_url))
            .unwrap_or_else(|| ("email".to_string(), None));
        return Ok((
            AuthorMeta {
                username: name,
                display_name: None,
                avatar_ext: None,
                status: db::auth::STATUS_ACTIVE.to_string(),
                custom_status: None,
                is_bot: false,
                actor: MessageActor::EmailInbox(avatar_url),
            },
            false,
        ));
    }
    // Gate on the snapshot NAME, not bridge_id: under stop-new removal,
    // `ON DELETE SET NULL` clears bridge_id while the snapshot strings
    // persist, and the render still needs to show "alice (via matrix)" for
    // those historical messages. If foreign_name is set and bridge_id is
    // NULL, the message came from a removed bridge; it stays a bridge actor.
    if let Some(name) = bridge_foreign_name {
        let _ = bridge_id; // intentionally not gated on
        let kind = bridge_kind.unwrap_or("bridge").to_string();
        let name = name.to_string();
        // LC-78-AVATAR-PROXY: pass the cache key through to the template
        // so it renders <img src=/media/bridge-avatar-proxy/{hash}>. The
        // proxy endpoint 404s when fetch is still pending / failed; the
        // template's onerror falls back to initials. None when the message
        // had no foreign avatar OR the proxy gate was off at submit time.
        let avatar_url = bridge_foreign_avatar.map(str::to_string);
        return Ok((
            AuthorMeta {
                username: name,
                display_name: None,
                avatar_ext: None,
                status: db::auth::STATUS_ACTIVE.to_string(),
                custom_status: None,
                is_bot: false,
                actor: MessageActor::Bridge(crate::views::message_actor::BridgeActorMeta {
                    kind,
                    avatar_url,
                }),
            },
            false,
        ));
    }
    Ok((
        load_author_meta_persisted(state, user_id, room_id).await?,
        true,
    ))
}

/// LC-78: synthesize the `actor` block for the LC-75 outgoing-webhook
/// payload. Describes the ORIGINAL author of the message, not whoever
/// triggered the current event (a `message.edited` event still names the
/// message's author here, not the editor). That matches the bridge
/// daemon's loop-back concern: the daemon needs to ignore events for
/// messages it itself produced.
///
/// **Operator-visible contract.** A daemon MUST self-filter
/// `actor.kind == "<its own kind>" && actor.<its own id field> == <its id>`
/// on every outgoing-webhook event or it creates an infinite cross-network
/// amplification loop. The server provides the field; loop-break is the
/// daemon's responsibility (see docs/protocol-bridges.md).
///
/// The bridge arm is gated on `bridge_foreign_name.is_some()`, NOT on
/// `bridge_id.is_some()`, mirroring the render resolver. Under stop-new
/// removal `bridge_id` is nulled while the snapshot strings persist; the
/// resolver and the loop-break payload must stay consistent so removed-
/// bridge messages do not silently flip kind from `bridge` to `user`
/// in mid-life.
pub(crate) fn outgoing_actor(
    user_id: &str,
    webhook_id: Option<i64>,
    email_inbox_id: Option<i64>,
    bridge_id: Option<i64>,
    bridge_foreign_name: Option<&str>,
) -> serde_json::Value {
    if let Some(wid) = webhook_id {
        serde_json::json!({ "kind": "webhook", "webhook_id": wid })
    } else if let Some(eid) = email_inbox_id {
        serde_json::json!({ "kind": "email_inbox", "email_inbox_id": eid })
    } else if bridge_foreign_name.is_some() {
        serde_json::json!({ "kind": "bridge", "bridge_id": bridge_id })
    } else {
        serde_json::json!({ "kind": "user", "user_id": user_id })
    }
}

/// The author's persisted record plus the per-room nickname (LC-321), resolved
/// once per event by the broadcast producer (LC-780) and per call elsewhere. `username` is left
/// untouched so @mentions / DM links / avatar initials still work. Synthetic
/// actors (webhook/email/bridge) never reach this, so they never pick up a
/// nickname.
pub(crate) async fn load_author_meta_persisted(
    state: &AppState,
    user_id: &str,
    room_id: i64,
) -> Result<AuthorMeta, AppError> {
    let mut meta = db::auth::find_user_by_id(&state.auth, user_id)
        .await?
        .map(AuthorMeta::from)
        .unwrap_or_else(AuthorMeta::unknown);
    if let Some(nick) = db::room_nicknames::get(&state.chat, room_id, user_id).await? {
        if !nick.trim().is_empty() {
            meta.display_name = Some(nick);
        }
    }
    Ok(meta)
}

/// Build a complete `MessageView` for one message as seen by `viewer`.
/// Resolves author meta, reactions, follow-up grouping, reply count,
/// attachments, and mentions. Returns `AppError::NotFound` if the message
/// does not exist. `is_pinned` is passed in by the caller so handlers that
/// already know the post-mutation pin state (pin/unpin) don't pay an extra
/// query; callers that don't care can pass `false`.
pub(crate) async fn load_message_view_for_viewer(
    state: &AppState,
    viewer: &User,
    message_id: i64,
    is_pinned: bool,
    is_bookmarked: bool,
) -> Result<crate::views::room::MessageView, AppError> {
    use crate::views::room::{MessageView, ReactionView};
    let m = db::chat::get_message(&state.chat, message_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let meta = resolve_msg_author(
        state,
        &m.user_id,
        m.webhook_id,
        m.email_inbox_id,
        m.bridge_id,
        m.bridge_foreign_name.as_deref(),
        m.bridge_kind.as_deref(),
        m.bridge_foreign_avatar.as_deref(),
        &viewer.id,
        m.room_id,
    )
    .await?;
    let can_edit = m.user_id == viewer.id;
    let can_delete = m.user_id == viewer.id
        || db::room_rbac::is_room_moderator(&state.chat, m.room_id, &viewer.id, &viewer.role)
            .await?;
    let custom_emojis =
        db::custom_emojis::refs_for_room_and_user(&state.chat, m.room_id, &viewer.id).await?;
    let reaction_counts = db::chat::list_reactions(&state.chat, m.id, &viewer.id).await?;
    let reactor_titles = build_reactor_titles(state, &reaction_counts).await;
    let reactions: Vec<ReactionView> = reaction_counts
        .into_iter()
        .zip(reactor_titles)
        .map(|(r, title)| {
            ReactionView::new(r.emoji, r.count, r.reacted_by_me, title, &custom_emojis)
        })
        .collect();
    let prior = db::chat::prior_message_in_room(&state.chat, m.room_id, m.id).await?;
    let is_follow_up = db::chat::is_follow_up_of(
        prior
            .as_ref()
            .map(|p| (p.user_id.as_str(), p.created_at.as_str())),
        (m.user_id.as_str(), m.created_at.as_str()),
    );
    let reply_count = db::chat::count_replies(&state.chat, m.id).await?;
    let attachments = db::uploads::attachments_for_message(&state.chat, m.id).await?;
    let mentions = db::mentions::mentions_for_messages(&state.chat, &state.auth, &[m.id])
        .await?
        .remove(&m.id)
        .unwrap_or_default();
    let quote_preview = match m.quote_id {
        Some(qid) => crate::views::room::build_quote_preview(&state.chat, &state.auth, qid).await?,
        None => None,
    };
    let channels = channel_refs_for_room(state, m.room_id, viewer).await?;
    // LC-490: per-viewer ack state; None unless the message requires it. Computed
    // centrally so every WS single-message render (edit/pin/bookmark/ack) keeps
    // the ack bar instead of wiping it.
    let ack = build_ack_view(state, m.id, &viewer.id).await?;
    Ok(MessageView {
        id: m.id,
        room_id: m.room_id,
        user_id: m.user_id.clone(),
        username: meta.username,
        display_name: meta.display_name,
        avatar_ext: meta.avatar_ext,
        status: meta.status,
        custom_status: meta.custom_status,
        created_at: m.created_at,
        edited_at: m.edited_at,
        body: m.body,
        reactions,
        can_edit,
        can_delete,
        viewer_id: viewer.id.clone(),
        seen_caption: None,
        is_follow_up,
        show_unread_divider: false,
        // LC-244: per-message render; the client inserts live day dividers.
        day_label: None,
        shame_enabled: false,
        shame_hidden: None,
        reply_count,
        parent_id: m.parent_id,
        attachments,
        mentions,
        is_pinned,
        is_bookmarked,
        ack,
        custom_emojis,
        channels,
        quote_preview,
        suppress_quote_preview: false,
        is_system: m.is_system,
        sysgroup_open: None,
        sysgroup_close: false,
        // LC-803: a block that fails to build is logged (optional_block), never
        // silently rendered as "no block".
        poll: crate::views::room::optional_block(
            crate::views::room::build_poll_view(&state.chat, &state.auth, m.id, &viewer.id).await,
            m.id,
            "poll",
        ),
        follow_up: crate::views::room::optional_block(
            crate::views::room::build_follow_up_view(&state.chat, &state.auth, m.id, &viewer.id)
                .await,
            m.id,
            "follow_up",
        ),
        author_is_bot: meta.is_bot,
        actor: meta.actor.clone(),
    })
}

/// LC-783: ctx-carrying sibling of [`load_message_view_for_viewer`], for a
/// recipient that already has an `EditedMessageContext` resolved once by the
/// event's producer (the reaction, ack-required and pin/unpin broadcast
/// arms). Skips every query the context already answered - the author,
/// attachments, mentions, quote preview, room emoji set, reactions, reply
/// count, follow-up flag, pin state and ack roster - and pays only the
/// queries that genuinely vary by viewer: the moderator check behind
/// `can_delete`, the viewer's personal custom emoji, the `#channel` links
/// their role allows, and the bookmark flag (passed in, since it has no
/// shared counterpart). `load_message_view_for_viewer` with no context stays
/// the fallback for every other caller (the per-viewer HTTP routes).
pub(crate) async fn load_message_view_for_viewer_with_ctx(
    state: &AppState,
    viewer: &User,
    ctx: &render_context::EditedMessageContext,
    is_bookmarked: bool,
) -> Result<crate::views::room::MessageView, AppError> {
    use crate::views::room::MessageView;
    let m = &ctx.message;
    let meta = ctx.base.author_for(state, &m.user_id, &viewer.id);
    let can_edit = m.user_id == viewer.id;
    let can_delete = m.user_id == viewer.id
        || db::room_rbac::is_room_moderator(&state.chat, m.room_id, &viewer.id, &viewer.role)
            .await?;
    let custom_emojis = ctx.base.custom_emojis_for(state, &viewer.id).await?;
    let reactions = ctx.reaction_views_for(&viewer.id, &custom_emojis);
    let channels = ctx.base.channels_for(state, viewer).await?;
    let ack = ctx.ack_for(&viewer.id);
    let poll = ctx.base.poll_for(state, m.id, &viewer.id).await;
    let follow_up = ctx.base.follow_up_for(state, m.id, &viewer.id).await;
    Ok(MessageView {
        id: m.id,
        room_id: m.room_id,
        user_id: m.user_id.clone(),
        username: meta.username,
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
        day_label: None,
        shame_enabled: false,
        shame_hidden: None,
        reply_count: ctx.reply_count,
        parent_id: m.parent_id,
        attachments: ctx.base.attachments.clone(),
        mentions: ctx.base.mentions.clone(),
        is_pinned: ctx.is_pinned,
        is_bookmarked,
        ack,
        custom_emojis,
        channels,
        quote_preview: ctx.base.quote_preview.clone(),
        suppress_quote_preview: false,
        is_system: m.is_system,
        sysgroup_open: None,
        sysgroup_close: false,
        poll,
        follow_up,
        author_is_bot: meta.is_bot,
        actor: meta.actor.clone(),
    })
}

/// Refresh the caller's `last_active_at` and, if that bumped the row from
/// idle back to active, broadcast `UserStatusChanged` so subscribers can
/// update their UI. DND status is sticky and never flips here.
///
/// Hot path (active or DND user): defer the column write to the bg
/// writer. The handler returns immediately and never touches the
/// SQLite pool, so a burst of WS messages cannot exhaust connections.
///
/// Cold path (no prior entry, or entry older than the debounce window):
/// run `touch_user_activity` inline so an idle->active flip is observed
/// and broadcast right away. The cold path runs at most once per user
/// per debounce window, which is rare even under load.
pub(crate) async fn touch_user_and_maybe_broadcast(state: &AppState, user_id: &str) {
    use std::time::{Duration, Instant};
    const ACTIVITY_DEBOUNCE: Duration = Duration::from_secs(30);

    let stale = match state.activity_ledger.get(user_id) {
        Some(prev) => Instant::now().duration_since(*prev) >= ACTIVITY_DEBOUNCE,
        None => true,
    };
    if !stale {
        // Routine "stay active" touch: send to the background writer
        // and return. The bg worker batches these into one UPDATE per
        // tick across all touched users.
        state.bg.touch_user(user_id);
        return;
    }
    state
        .activity_ledger
        .insert(user_id.to_string(), Instant::now());

    let flipped = match db::auth::touch_user_activity(&state.auth, user_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, user_id, "touch_user_activity failed");
            return;
        }
    };
    if !flipped {
        return;
    }
    if let Ok(Some(record)) = db::auth::find_user_by_id(&state.auth, user_id).await {
        state.hub.broadcast_global(&ChatEvent::UserStatusChanged {
            user_id: record.id,
            status: record.status,
            custom_status: record.custom_status,
        });
    }
}

/// Build the sidebar's room and DM-peer view-models scoped to the caller's
/// current location. When `current_enclave` is `None` (Home), the sidebar
/// shows DMs only and the rooms list is empty. When `current_enclave` is
/// `Some(eid)`, the sidebar shows the enclave's rooms (filtered by the
/// caller's per-room access for private rooms) and the DM list is empty.
pub(crate) async fn load_sidebar(
    state: &AppState,
    user: &User,
    current_enclave: Option<i64>,
) -> Result<
    (
        Vec<SidebarCategoryGroup>,
        Vec<SidebarRoom>,
        Vec<SidebarPeer>,
        Vec<SidebarRoom>,
        Vec<SidebarPeer>,
        bool,
        Option<i64>,
    ),
    AppError,
> {
    let is_admin = user.role == "admin";
    let blocked = db::auth::list_blocked_ids_either_way(&state.auth, &user.id).await?;

    // Defense-in-depth (LC-415 follow-up): the whole-sidebar re-render routes
    // derive `current_enclave` from client-controlled headers (HX-Current-URL /
    // X-LC-Current-Enclave), so a crafted request could name an enclave the
    // viewer is not in. Rendering that enclave's rooms + category names would
    // leak them, so resolve membership once and drop back to the DM-only
    // sidebar unless the viewer is a member (or a site admin, who may manage any
    // enclave). Page handlers pass an already-authorized enclave, so this is a
    // no-op for them. The membership is reused below for the manage check, so
    // this adds no query over the previous code.
    let enclave_membership = match current_enclave {
        Some(eid) => db::enclave::get_membership(&state.chat, eid, &user.id).await?,
        None => None,
    };
    let current_enclave = match current_enclave {
        Some(eid) if enclave_membership.is_some() || is_admin => Some(eid),
        _ => None,
    };

    // LC-239: rooms/DMs in which the viewer has a fresh unsent draft, so each
    // sidebar row can render the pencil draft indicator. 60-day freshness
    // matches the per-room render purge in `db::drafts::get_fresh_or_purge`.
    let draft_room_ids = db::drafts::room_ids_with_drafts(&state.chat, &user.id, 60).await?;

    // LC-553: unread @-mention counts per room, hoisted above the enclave/home
    // split so both channel rows and DM peer rows can render the `@N` badge.
    let mention_counts: HashMap<i64, i64> =
        db::mentions::count_unread_mentions_per_room(&state.chat, &user.id, is_admin)
            .await?
            .into_iter()
            .collect();

    let (sidebar_rooms, sidebar_peers) = if let Some(eid) = current_enclave {
        let rooms = db::chat::list_rooms_in_enclave(&state.chat, eid, &user.id, is_admin).await?;
        let room_unreads: HashMap<i64, i64> =
            db::chat::list_room_unread_counts(&state.chat, &user.id, is_admin, &blocked)
                .await?
                .into_iter()
                .collect();
        let mute_modes: HashMap<i64, db::notifications::MuteMode> =
            db::notifications::room_mute_modes_for_user(&state.chat, &user.id).await?;
        let sidebar_rooms: Vec<SidebarRoom> = rooms
            .into_iter()
            .map(|r| SidebarRoom {
                unread: *room_unreads.get(&r.id).unwrap_or(&0),
                mentions: *mention_counts.get(&r.id).unwrap_or(&0),
                mute_mode: mute_modes
                    .get(&r.id)
                    .copied()
                    .unwrap_or(db::notifications::MuteMode::None)
                    .as_str()
                    .to_string(),
                has_draft: draft_room_ids.contains(&r.id),
                // LC-612 / LC-1068: seed the in-call count from the live hub so a
                // fresh page load already shows an in-progress call. Covers both
                // huddles and voice channels (the live fan-out below now reaches
                // voice rooms too).
                in_call: state.hub.voice_room_users(r.id).len() as i64,
                id: r.id,
                name: r.name,
                is_voice: r.is_voice,
                active: false,
            })
            .collect();
        (sidebar_rooms, Vec::new())
    } else {
        let dm_rooms = db::chat::list_user_dm_rooms(&state.chat, &user.id).await?;
        let dm_unreads_by_room: HashMap<i64, i64> =
            db::chat::list_dm_unread_counts(&state.chat, &user.id, &blocked)
                .await?
                .into_iter()
                .collect();
        let dm_mute_modes: HashMap<i64, db::notifications::MuteMode> =
            db::notifications::room_mute_modes_for_user(&state.chat, &user.id).await?;
        let mut sidebar_peers: Vec<SidebarPeer> = Vec::with_capacity(dm_rooms.len());
        for (room, peer_id) in &dm_rooms {
            // Skip DMs with users who are blocked in either direction. The
            // peer record may still exist; we just don't surface the DM in
            // the sidebar so the conversation is effectively hidden.
            if db::auth::is_blocked_either_way(&state.auth, &user.id, peer_id).await? {
                continue;
            }
            if let Some(record) = db::auth::find_user_by_id(&state.auth, peer_id).await? {
                let effective = effective_status(state, &record.id, &record.status);
                sidebar_peers.push(SidebarPeer {
                    id: record.id.clone(),
                    dm_room_id: room.id,
                    username: record.username.clone(),
                    display_name: record.display_name.clone(),
                    avatar_ext: record.avatar_ext.clone(),
                    unread: *dm_unreads_by_room.get(&room.id).unwrap_or(&0),
                    mentions: *mention_counts.get(&room.id).unwrap_or(&0),
                    status: effective,
                    custom_status: record.custom_status.clone(),
                    mute_mode: dm_mute_modes
                        .get(&room.id)
                        .copied()
                        .unwrap_or(db::notifications::MuteMode::None)
                        .as_str()
                        .to_string(),
                    active: false,
                    has_draft: draft_room_ids.contains(&room.id),
                });
            }
        }
        (Vec::new(), sidebar_peers)
    };

    // Categories are enclave-scoped (LC-79 redesign): only fetch +
    // bucket when the user is viewing an enclave. Home / DM views have
    // no notion of categories and render the existing flat rooms +
    // peers shape.
    let (sidebar_categories, uncategorized) = if let Some(eid) = current_enclave {
        let mut category_meta =
            db::sidebar_categories::list_categories_for_enclave(&state.chat, eid).await?;
        let assignments =
            db::sidebar_categories::room_assignments_for_enclave(&state.chat, eid).await?;
        let collapsed =
            db::sidebar_categories::list_collapsed_for_user(&state.auth, &user.id).await?;

        let mut by_category: HashMap<i64, Vec<(i64, SidebarRoom)>> = HashMap::new();
        let mut uncategorized: Vec<SidebarRoom> = Vec::with_capacity(sidebar_rooms.len());
        for room in sidebar_rooms {
            match assignments.get(&room.id) {
                Some((cat_id, pos)) => {
                    by_category.entry(*cat_id).or_default().push((*pos, room));
                }
                None => uncategorized.push(room),
            }
        }

        category_meta.sort_by(|a, b| a.position.cmp(&b.position).then(a.id.cmp(&b.id)));
        let sidebar_categories: Vec<SidebarCategoryGroup> = category_meta
            .into_iter()
            .map(|cat| {
                let mut rooms = by_category.remove(&cat.id).unwrap_or_default();
                rooms.sort_by_key(|a| a.0);
                let rooms: Vec<SidebarRoom> = rooms.into_iter().map(|(_, r)| r).collect();
                let unread_total: i64 = rooms
                    .iter()
                    .filter(|r| r.mute_mode == "none")
                    .map(|r| r.unread)
                    .sum();
                let mention_total: i64 = rooms.iter().map(|r| r.mentions).sum();
                SidebarCategoryGroup {
                    id: cat.id,
                    enclave_id: cat.enclave_id,
                    name: cat.name,
                    collapsed: collapsed.contains(&cat.id),
                    rooms,
                    unread_total,
                    mention_total,
                }
            })
            .collect();
        (sidebar_categories, uncategorized)
    } else {
        (Vec::new(), sidebar_rooms)
    };

    // Whether the calling user can edit shared category state in the
    // currently-viewed enclave. Site admins always can; enclave admins
    // and owners can. Read once here so every view that wants to gate
    // an "Add category" / "Rename" / "Delete" affordance does not have
    // to redo the query.
    let can_manage_sidebar_categories = match current_enclave {
        // `enclave_membership` was resolved once at the top for the spoof gate;
        // reuse it (site admins manage any enclave even with no membership row).
        Some(_) => crate::perms::enclave_can_manage(enclave_membership.map(|m| m.role), &user.role),
        None => false,
    };

    // LC-80: split starred rooms / DMs out into their own top-of-sidebar
    // sections. Pull the per-user star set + positions once and bucket
    // both the room and DM lists. A starred categorized room is shown
    // ONLY in the Starred section (not duplicated in its category) so
    // the user sees each row exactly once.
    let starred_ids = db::starred_rooms::starred_room_ids(&state.auth, &user.id).await?;
    let star_positions = db::starred_rooms::star_positions(&state.auth, &user.id).await?;
    let (sidebar_starred_rooms, uncategorized) =
        split_starred_rooms(uncategorized, &starred_ids, &star_positions);
    let mut sidebar_categories = sidebar_categories;
    let mut starred_from_categories: Vec<SidebarRoom> = Vec::new();
    for cat in sidebar_categories.iter_mut() {
        let mut kept = Vec::with_capacity(cat.rooms.len());
        for room in cat.rooms.drain(..) {
            if starred_ids.contains(&room.id) {
                starred_from_categories.push(room);
            } else {
                kept.push(room);
            }
        }
        cat.rooms = kept;
        // Recompute aggregates after pulling out starred rooms so the
        // collapsed-header counts match the rooms still in the category.
        cat.unread_total = cat
            .rooms
            .iter()
            .filter(|r| r.mute_mode == "none")
            .map(|r| r.unread)
            .sum();
        cat.mention_total = cat.rooms.iter().map(|r| r.mentions).sum();
    }
    let mut sidebar_starred_rooms = sidebar_starred_rooms;
    sidebar_starred_rooms.extend(starred_from_categories);
    sidebar_starred_rooms.sort_by_key(|r| star_positions.get(&r.id).copied().unwrap_or(i64::MAX));

    let (sidebar_starred_peers, sidebar_peers) =
        split_starred_peers(sidebar_peers, &starred_ids, &star_positions);

    Ok((
        sidebar_categories,
        sidebar_starred_rooms,
        sidebar_starred_peers,
        uncategorized,
        sidebar_peers,
        can_manage_sidebar_categories,
        current_enclave,
    ))
}

/// Helper: split a SidebarRoom vec into (starred, rest) using the
/// user's per-room star set + position map.
/// LC-836: the one definition of "the row for the page the viewer is on".
/// `room_id` is the chat.db room of the page, a DM page's room included: the
/// room row with that id, wherever LC-80 bucketed it (uncategorized, inside a
/// category, or pulled up into Starred), or the peer row whose `dm_room_id` is
/// it, gets `active` (`aria-current="page"` + the active row class). The page
/// handlers call it for a full render and `ws::render_sidebar` calls it for
/// the OOB refresh after a navigation, so the two cannot drift.
pub fn mark_sidebar_active(
    categories: &mut [SidebarCategoryGroup],
    starred_rooms: &mut [SidebarRoom],
    rooms: &mut [SidebarRoom],
    starred_peers: &mut [SidebarPeer],
    peers: &mut [SidebarPeer],
    room_id: i64,
) {
    let categorized = categories.iter_mut().flat_map(|c| c.rooms.iter_mut());
    for r in rooms
        .iter_mut()
        .chain(starred_rooms.iter_mut())
        .chain(categorized)
    {
        if r.id == room_id {
            r.active = true;
        }
    }
    for p in peers.iter_mut().chain(starred_peers.iter_mut()) {
        if p.dm_room_id == room_id {
            p.active = true;
        }
    }
}

fn split_starred_rooms(
    rooms: Vec<SidebarRoom>,
    starred_ids: &std::collections::HashSet<i64>,
    star_positions: &HashMap<i64, i64>,
) -> (Vec<SidebarRoom>, Vec<SidebarRoom>) {
    let (mut starred, rest): (Vec<_>, Vec<_>) =
        rooms.into_iter().partition(|r| starred_ids.contains(&r.id));
    starred.sort_by_key(|r| star_positions.get(&r.id).copied().unwrap_or(i64::MAX));
    (starred, rest)
}

/// Same split for DMs. DM rows are keyed on the DM peer's user_id in
/// SidebarPeer, but `starred_rooms.room_id` keys on the chat.db DM
/// room id. The DM SidebarPeer carries the peer id, not the room id;
/// the route layer must star by room id, so we surface the DM's
/// room id through SidebarPeer (added below) and filter on that.
fn split_starred_peers(
    peers: Vec<SidebarPeer>,
    starred_ids: &std::collections::HashSet<i64>,
    star_positions: &HashMap<i64, i64>,
) -> (Vec<SidebarPeer>, Vec<SidebarPeer>) {
    let (mut starred, rest): (Vec<_>, Vec<_>) = peers
        .into_iter()
        .partition(|p| starred_ids.contains(&p.dm_room_id));
    starred.sort_by_key(|p| {
        star_positions
            .get(&p.dm_room_id)
            .copied()
            .unwrap_or(i64::MAX)
    });
    (starred, rest)
}

/// Convenience wrapper that returns sidebar lists plus the switcher entries
/// in one call. Most page handlers want all three for layout.html.
pub(crate) async fn load_chrome(
    state: &AppState,
    user: &User,
    current_enclave: Option<i64>,
) -> Result<
    (
        Vec<SidebarCategoryGroup>,
        Vec<SidebarRoom>,
        Vec<SidebarPeer>,
        Vec<SidebarRoom>,
        Vec<SidebarPeer>,
        Vec<SwitcherEntry>,
        bool,
        Option<i64>,
    ),
    AppError,
> {
    // LC-924: `hx-select="#main"` (partials/nav_boost.html) means a boosted
    // GET's caller discards everything this function returns, and a real
    // navigation gets the sidebar rebuilt exactly once anyway, over the live
    // socket, once the client's `page_context` frame lands (`apply_page_context`
    // -> `ws::render_sidebar` in ws.rs). Skip the DB reads and template data
    // build here so a boosted nav does not pay for chrome markup it throws away.
    if is_boosted_nav() {
        return Ok((
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            false,
            current_enclave,
        ));
    }
    let (
        categories,
        starred_rooms,
        starred_peers,
        rooms,
        peers,
        can_manage_sidebar_categories,
        sidebar_current_enclave,
    ) = load_sidebar(state, user, current_enclave).await?;
    let switcher = load_switcher(state, user, current_enclave).await?;
    Ok((
        categories,
        starred_rooms,
        starred_peers,
        rooms,
        peers,
        switcher,
        can_manage_sidebar_categories,
        sidebar_current_enclave,
    ))
}

/// Resolve a room's enclave so the sidebar/switcher can highlight the right
/// icon when the caller is viewing /room/{id}. Returns None for DMs and
/// rooms without an enclave (which should not exist outside DMs).
pub(crate) async fn enclave_for_room(
    state: &AppState,
    room_id: i64,
) -> Result<Option<i64>, AppError> {
    use sqlx::Row;
    let row = sqlx::query("SELECT enclave_id FROM rooms WHERE id=?")
        .bind(room_id)
        .fetch_optional(&state.chat)
        .await?;
    Ok(row.and_then(|r| r.get::<Option<i64>, _>("enclave_id")))
}

/// LC-683: the effective member ids for a room, resolved the one way the header
/// avatar stack and the members panel must agree on. A public/enclave room's
/// access derives from ENCLAVE membership (its `room_members` roster is empty),
/// so its members are the enclave's; a private room or DM uses its explicit
/// roster. Factored out of `routes::room::get_room` so the header count and the
/// panel roster can never diverge.
pub(crate) async fn effective_member_ids(
    state: &AppState,
    room_id: i64,
    room_type: &str,
    enclave_id: Option<i64>,
) -> Result<Vec<String>, AppError> {
    let ids = if room_type != "private" {
        if let Some(eid) = enclave_id {
            db::enclave::list_members(&state.chat, eid)
                .await?
                .into_iter()
                .map(|m| m.user_id)
                .collect()
        } else {
            db::chat::list_room_member_ids(&state.chat, room_id).await?
        }
    } else {
        db::chat::list_room_member_ids(&state.chat, room_id).await?
    };
    Ok(ids)
}

/// Resolve which enclave's sidebar the viewer is currently looking at, for a
/// route that re-renders the whole sidebar (category mutations, star
/// toggle/reorder, mark-read/unread). The re-render needs the viewer's CURRENT
/// enclave - not the mutated entity's enclave, which can differ (a starred or
/// read room may live in another enclave than the one on screen).
///
/// Prefers the `X-LC-Current-Enclave` header that `live.js` sets from the
/// rendered `#sidebar-nav-{id}` on every htmx request: it is always present and
/// always names the enclave the user is looking at. Falls back to parsing
/// `HX-Current-URL` / `Referer` for non-htmx requests (which the path heuristic
/// only resolves for `/enclave/{id}` and `/room/{id}` URLs). When neither
/// resolves the sidebar renders in its enclave-less DM-only shape.
///
/// LC-415: the header-only path returned `None` on any URL the heuristic did
/// not recognise / when the header was stripped / when a sidebar OOB swap raced
/// the submit, which collapsed the re-render to the DM-only shape and dropped
/// the just-changed row ("nothing happened"). The explicit header removes that
/// fragility for every whole-sidebar re-render route.
pub(crate) async fn current_enclave_for_sidebar(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Option<i64> {
    if let Some(eid) = headers
        .get("X-LC-Current-Enclave")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok())
    {
        return Some(eid);
    }
    let raw = headers
        .get("HX-Current-URL")
        .or_else(|| headers.get(axum::http::header::REFERER))?
        .to_str()
        .ok()?;
    let url = url::Url::parse(raw).ok()?;
    let mut segs = url.path_segments()?;
    match segs.next()? {
        "enclave" => segs.next()?.parse::<i64>().ok(),
        "room" => {
            let room_id = segs.next()?.parse::<i64>().ok()?;
            match enclave_for_room(state, room_id).await {
                Ok(eid) => eid,
                Err(e) => {
                    tracing::warn!(error = %e, room_id, "enclave_for_room lookup failed");
                    None
                }
            }
        }
        _ => None,
    }
}

/// LC-323: true when a room name can be `#`-linked. A channel token is
/// `#` + `[A-Za-z0-9_-]{1,64}`, so only names entirely within that charset
/// render as links (and are offered by the autocomplete). Names with spaces or
/// other characters are simply not `#`-linkable in v1.
pub(crate) fn is_linkable_channel_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// LC-323: rooms in `room_id`'s enclave that `viewer` can access and that have
/// a `#`-linkable name, as `ChannelRef`s. Empty for DMs / non-enclave rooms
/// (nothing to link against). Backs both the `#channel` autocomplete and the
/// render-time `#name` -> link resolution, so the two stay consistent.
pub(crate) async fn channel_refs_for_room(
    state: &AppState,
    room_id: i64,
    viewer: &User,
) -> Result<Vec<crate::views::channel_complete::ChannelRef>, AppError> {
    let Some(enclave_id) = enclave_for_room(state, room_id).await? else {
        return Ok(Vec::new());
    };
    channel_refs_for_enclave(state, enclave_id, viewer).await
}

/// LC-780: the per-viewer half of [`channel_refs_for_room`]. The enclave id is
/// the same for every recipient of a broadcast and is resolved once by the
/// producer; the room list is NOT shared because which rooms a viewer can
/// access (private rooms, enclave role) differs per viewer.
pub(crate) async fn channel_refs_for_enclave(
    state: &AppState,
    enclave_id: i64,
    viewer: &User,
) -> Result<Vec<crate::views::channel_complete::ChannelRef>, AppError> {
    use crate::views::channel_complete::ChannelRef;
    let is_admin = viewer.role == "admin";
    let rooms =
        db::chat::list_rooms_in_enclave(&state.chat, enclave_id, &viewer.id, is_admin).await?;
    Ok(rooms
        .into_iter()
        .filter(|r| is_linkable_channel_name(&r.name))
        .map(|r| ChannelRef {
            name: r.name,
            room_id: r.id,
        })
        .collect())
}

/// Build the leftmost switcher column: a Home entry plus one icon per
/// enclave the caller is a member of. The `current_enclave` argument
/// highlights the active icon (None = Home).
pub(crate) async fn load_switcher(
    state: &AppState,
    user: &User,
    current_enclave: Option<i64>,
) -> Result<Vec<SwitcherEntry>, AppError> {
    let blocked = db::auth::list_blocked_ids_either_way(&state.auth, &user.id).await?;

    let dm_unread: i64 = db::chat::list_dm_unread_counts(&state.chat, &user.id, &blocked)
        .await?
        .iter()
        .map(|(_, c)| *c)
        .sum();
    let pending_invites = db::enclave::list_invitations_for_user(&state.chat, &user.id)
        .await?
        .len() as i64;

    // LC-141: render the branding logo on each switcher icon when one is
    // set. `resolve` returns the effective branding for the scope (an
    // enclave row, or the global row as fallback), so a logo URL is set
    // whenever the matching logo route would serve an image.
    // `?v=asset_version` matches the cache-bust the login page and admin
    // preview use, so the switcher logo refreshes on deploy alongside the
    // 1-day Cache-Control the logo route sets.
    let global_logo_upload_id = db::branding::resolve(&state.chat, db::branding::Scope::Global)
        .await?
        .logo_upload_id;
    let global_logo =
        global_logo_upload_id.map(|_| format!("/branding/logo?v={}", state.asset_version));

    let mut entries = Vec::new();
    entries.push(SwitcherEntry {
        id: None,
        label: "Home".to_string(),
        initial: "H".to_string(),
        unread: dm_unread,
        pending_invites,
        active: current_enclave.is_none(),
        logo_url: global_logo,
        can_manage: false,
    });

    let enclaves = db::enclave::list_enclaves_for_user_with_role(&state.chat, &user.id).await?;
    let enclave_ids: Vec<i64> = enclaves.iter().map(|(e, _)| e.id).collect();
    let logo_ids = db::branding::logo_ids_for_enclaves(&state.chat, &enclave_ids).await?;
    for (e, role) in enclaves {
        let initial = e
            .name
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "?".to_string());
        let logo_id = match logo_ids.get(&e.id) {
            Some(inner) => *inner,
            None => global_logo_upload_id,
        };
        let logo_url =
            logo_id.map(|_| format!("/enclave/{}/branding/logo?v={}", e.id, state.asset_version));
        // LC-143: settings gear visibility for the active enclave's tile.
        let can_manage = crate::perms::enclave_can_manage(Some(role), &user.role);
        entries.push(SwitcherEntry {
            id: Some(e.id),
            label: e.name,
            initial,
            // Per-enclave unread aggregation is added in Phase 4 alongside
            // EnclaveRoomAdded broadcasts; for now the icon shows no badge.
            unread: 0,
            pending_invites: 0,
            active: current_enclave == Some(e.id),
            logo_url,
            can_manage,
        });
    }

    Ok(entries)
}

/// Broadcast a `NewMessage` (or other room-wide) event to every user that has
/// the room visible in their sidebar - room members for private/DM rooms, all
/// connected users for public rooms. Each recipient's WebSocket handler then
/// decides how to render based on whether the connection is currently
/// subscribed to the room (open in the foreground) or not (sidebar-only,
/// renders an unread bump). Replaces the narrower `broadcast_to_room` so
/// sidebar badges update live for users who are not actively viewing the
/// room when a new message arrives.
pub(crate) async fn broadcast_room_message(
    state: &AppState,
    room: &Room,
    event: &ChatEvent,
) -> Result<(), AppError> {
    // LC-637: a public room is reachable only by members of its enclave, so fan
    // its events to those members - not every connected socket
    // (list_connected_users), which delivered each public-room event to every
    // user on the server (a blast-radius and a scaling cost) and, paired with
    // the old subscribe authorizer, leaked message bodies to non-members. This
    // matches is_room_accessible, the predicate that admits a public room.
    let mut recipients: Vec<String> = match room.room_type.as_str() {
        "public" => db::chat::list_enclave_member_ids_for_room(&state.chat, room.id).await?,
        _ => db::chat::list_room_member_ids(&state.chat, room.id).await?,
    };
    // LC-1137: the message author ALWAYS receives their own NewMessage, even when
    // they are not in the room's membership set. A site admin can post in any
    // non-DM room via god-mode (is_room_accessible returns true for an admin
    // without a room_members/enclave_members row), so dropping into a call late
    // in a room they never joined left them out of `recipients`: their own
    // connection was skipped, so the author's echo never arrived. Most visible in
    // the in-call chat, whose composer posts with hx-swap="none" and renders no
    // optimistic placeholder, so the author saw nothing while every member saw
    // the message. The author branch of render_new_message_or_bump already
    // renders (and dedupes) their own echo, so delivering it is always correct;
    // the `contains` guard keeps a member author from being sent to twice.
    if let ChatEvent::NewMessage { message, .. } = event {
        if !message.user_id.is_empty() && !recipients.contains(&message.user_id) {
            recipients.push(message.user_id.clone());
        }
    }
    // LC-1192: everyone currently IN the call for this room must also receive the
    // room's live events, even if they are not in its membership set. The in-call
    // chat (voice/page.html) is the room's own message stream, so a participant
    // who dropped into the voice channel / huddle without a room_members (or
    // enclave_members) row would see only their OWN echo (delivered by the author
    // branch above) and none of the other participants' messages - the receiver
    // side of the same gap LC-1137 fixed for the author. voice_room_users are
    // already authorized occupants of the call, so delivering the room's events
    // to them is correct; `contains` keeps a member participant from a double send.
    for uid in state.hub.voice_room_users(room.id) {
        if !recipients.contains(&uid) {
            recipients.push(uid);
        }
    }
    for uid in recipients {
        // OOB DOM updates always deliver - DND only suppresses attention-
        // grabbing notifications (push/toast/sound). When that delivery path
        // ships it should consult should_notify(state, uid) below before
        // firing.
        state.hub.broadcast_to_user(&uid, event);
    }
    Ok(())
}

/// True when `user_id` is currently accepting attention-grabbing
/// notifications. Returns false for DND users. v1 has no push/toast/sound
/// path; this helper is the seam future delivery code must consult.
#[allow(dead_code)]
pub(crate) async fn should_notify(state: &AppState, user_id: &str) -> bool {
    !db::auth::is_user_dnd(&state.auth, user_id)
        .await
        .unwrap_or(false)
}

/// Fallback handler for routes that did not match any registered path. Renders
/// a friendly 404 inside the normal app shell when the caller is logged in,
/// otherwise sends them to /login like any other authenticated route would.
pub(crate) async fn handle_not_found(
    State(state): State<AppState>,
    OptionalUser(user): OptionalUser,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let Some(user) = user else {
        return Redirect::to("/login").into_response();
    };
    let chrome = match load_chrome(&state, &user, None).await {
        Ok(c) => c,
        Err(_) => return (StatusCode::NOT_FOUND, "Not Found").into_response(),
    };
    let (
        sidebar_categories,
        sidebar_starred_rooms,
        sidebar_starred_peers,
        sidebar_rooms,
        sidebar_peers,
        switcher,
        can_manage_sidebar_categories,
        sidebar_current_enclave,
    ) = chrome;
    let page = NotFoundPage {
        user: &user,
        path: Some(uri.path().to_string()),
        sidebar_categories: &sidebar_categories,
        sidebar_starred_rooms: &sidebar_starred_rooms,
        sidebar_starred_peers: &sidebar_starred_peers,
        can_manage_sidebar_categories,
        sidebar_current_enclave,
        sidebar_rooms: &sidebar_rooms,
        sidebar_peers: &sidebar_peers,
        switcher: &switcher,
        asset_version: &state.asset_version,
    };
    match page.render() {
        Ok(body) => (
            StatusCode::NOT_FOUND,
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            body,
        )
            .into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "Not Found").into_response(),
    }
}

pub fn build_router(state: AppState) -> Router {
    let router = Router::new()
        .route("/", get(home::get_home))
        // LC-22 cutover: /login renders the "Sign in with Bunyip" shell only.
        // No POST, no form. Username + password handlers are deleted.
        .route("/login", get(auth::get_login))
        .route("/logout", get(auth::get_logout))
        .route("/room/{room_id}", get(room::get_room))
        // LC-246: message permalink. Redirects to the canonical room/DM page
        // with a #msg-{id} fragment so the client scrolls to + highlights it.
        .route("/m/{message_id}", get(room::get_message_permalink))
        .route("/room/{room_id}/messages", post(room::post_message))
        .route("/room/{room_id}/preview", post(room::post_preview))
        .route("/messages/{message_id}/raw", get(room::get_message_raw))
        .route(
            "/messages/{message_id}/forward",
            get(forward::get_forward_picker),
        )
        .route(
            "/messages/{message_id}/forward/{dest_room_id}",
            post(forward::post_forward),
        )
        // LC-334: report a message (modal + submit). Available in both build
        // modes; the review queue (/admin/reports) is standalone-only.
        .route(
            "/messages/{message_id}/report",
            get(report::get_report_modal).post(report::post_report),
        )
        .route("/room/{room_id}/draft", put(drafts::put_draft))
        .route(
            "/room/{room_id}/notify-prefs",
            post(notify_prefs::post_notify_prefs),
        )
        // LC-568: self-serve leave, driven by the Details panel danger action.
        .route("/room/{room_id}/leave", post(room::post_leave_room))
        .route(
            "/room/{room_id}/thread/{message_id}",
            get(room::get_thread_panel),
        )
        // LC-779: an older page of the room or DM timeline for its sentinel.
        .route("/room/{room_id}/timeline", get(room::get_timeline_older))
        // LC-796: jump-to-date over the whole room, not just the loaded pages.
        .route("/room/{room_id}/days", get(room::get_room_days))
        .route("/room/{room_id}/jump", get(room::get_room_jump))
        // LC-797: POST posts a reply; GET returns an older page of replies for
        // the panel's load-older sentinel.
        .route(
            "/room/{room_id}/thread/{parent_id}/messages",
            post(room::post_thread_reply).get(room::get_thread_older_replies),
        )
        .route(
            "/room/{room_id}/thread/{parent_id}/follow",
            post(room::post_thread_follow).delete(room::delete_thread_follow),
        )
        .route(
            "/room/{room_id}/thread/{parent_id}/mute",
            post(room::post_thread_mute).delete(room::delete_thread_mute),
        )
        .route("/thread-panel", delete(room::close_thread_panel))
        // LC-683: the room members roster, opened from the header avatar cluster
        // into the shared #thread-panel slot (closed via DELETE /thread-panel).
        .route("/room/{room_id}/members", get(members::get_members_panel))
        // LC-484: AI "catch me up" summaries (threads + channel unread range).
        .route(
            "/room/{room_id}/summary",
            get(summary::open_catch_me_up).post(summary::summarize_channel),
        )
        .route(
            "/room/{room_id}/thread/{parent_id}/summary",
            post(summary::summarize_thread),
        )
        // LC-705: workspace-wide "Catch me up" summary on the Home dashboard.
        .route("/home/summary", post(summary::summarize_home))
        .route(
            "/room/{room_id}/composer-quote/{message_id}",
            get(room::get_composer_quote),
        )
        .route("/dm/{peer_id}", get(dm::get_dm))
        .route("/dm/{peer_id}/mute", post(dm_mute::post_dm_mute))
        .route("/dm/{peer_id}/pins", get(pinned::get_dm_pins))
        .route("/room/{room_id}/pins", get(pinned::get_room_pins))
        .route(
            "/room/{room_id}/highlights",
            get(highlights::get_room_highlights),
        )
        .route(
            "/messages/{message_id}/pin",
            post(pinned::post_pin).delete(pinned::delete_pin),
        )
        // LC-486: inline per-message translation into the viewer's locale.
        .route(
            "/messages/{message_id}/translate",
            post(translate::post_translate),
        )
        .route(
            "/messages/{message_id}/bookmark",
            post(bookmarks::post_bookmark).delete(bookmarks::delete_bookmark),
        )
        // LC-479: set/clear the label on a saved message.
        .route(
            "/messages/{message_id}/bookmark/label",
            post(bookmarks::post_label),
        )
        .route("/saved", get(bookmarks::get_saved))
        .route(
            "/scheduled",
            get(scheduled::get_scheduled).post(scheduled::post_scheduled),
        )
        .route(
            "/scheduled/{id}",
            axum::routing::patch(scheduled::patch_scheduled).delete(scheduled::delete_scheduled),
        )
        .route(
            "/reminders",
            get(reminders::get_reminders).post(reminders::post_reminder),
        )
        .route("/reminders/picker", get(reminders::get_picker))
        .route("/reminders/{id}", delete(reminders::delete_reminder))
        .route("/room/{room_id}/poll", post(polls::post_create))
        .route("/room/{room_id}/event", post(polls::post_create_event))
        // LC-488: GIF picker search + post.
        .route("/api/gifs", get(gif::search))
        .route("/room/{room_id}/gif", post(gif::post_gif))
        .route(
            "/room/{room_id}/compose-assist",
            post(compose_assist::post_assist),
        )
        // LC-548: draft 2-3 tappable replies to a received message.
        .route(
            "/messages/{message_id}/suggest-reply",
            post(suggest_reply::post_suggest_reply),
        )
        // LC-549: embeddings-backed related messages for this message.
        .route("/messages/{message_id}/related", get(related::get_related))
        .route("/poll/{message_id}/vote", post(polls::post_vote))
        .route("/follow-up/{item_id}/toggle", post(followups::post_toggle))
        .route("/follow-up/{item_id}/claim", post(followups::post_claim))
        .route("/api/slash-commands", get(slash::get_autocomplete))
        .route("/inbox", get(inbox::get_inbox))
        .route("/activity", get(activity::get_activity))
        // LC-526: kudos leaderboard.
        .route("/kudos", get(kudos::get_leaderboard))
        // LC-536: personal member-stats recap.
        .route("/stats", get(stats::get_stats))
        // LC-250: mark every conversation read in one action.
        .route("/read-all", post(read_all::post_read_all))
        .route("/room/{room_id}/read", post(read_all::post_room_read))
        .route(
            "/messages/{message_id}/unread",
            post(read_all::post_message_unread),
        )
        .route("/switcher", get(switcher::get_switcher))
        .route("/room/{room_id}/info", get(room_info::get_page))
        .route("/room/{room_id}/nickname", post(room_info::post_nickname))
        .route("/room/{room_id}/files", get(room_info::get_files))
        .route("/room/{room_id}/wiki/edit", get(room_info::get_wiki_edit))
        .route(
            "/room/{room_id}/wiki",
            get(room_info::get_wiki).patch(room_info::patch_wiki),
        )
        .route(
            "/room/{room_id}/description/edit",
            get(room_info::get_description_edit),
        )
        .route(
            "/room/{room_id}/description",
            get(room_info::get_description).patch(room_info::patch_description),
        )
        .route("/room/{room_id}/manage", get(room_rbac::get_page))
        .route(
            "/room/{room_id}/moderators",
            // LC-454: page renamed to /manage; GET 302-redirects for back-compat,
            // POST (grant override) keeps its original action URL.
            get(room_rbac::redirect_to_manage).post(room_rbac::post_grant),
        )
        .route(
            "/room/{room_id}/moderators/{user_id}",
            delete(room_rbac::delete_revoke),
        )
        .route(
            "/room/{room_id}/webhooks",
            get(webhooks::get_webhooks).post(webhooks::post_webhooks),
        )
        .route(
            "/room/{room_id}/webhooks/{wid}/revoke",
            post(webhooks::post_revoke),
        )
        .route(
            "/room/{room_id}/feeds",
            get(feeds::get_feeds).post(feeds::post_feeds),
        )
        .route(
            "/room/{room_id}/feeds/{fid}/revoke",
            post(feeds::post_revoke),
        )
        .route(
            "/room/{room_id}/email-inboxes",
            get(email_inboxes::get_email_inboxes).post(email_inboxes::post_email_inboxes),
        )
        .route(
            "/room/{room_id}/email-inboxes/{inbox_id}/revoke",
            post(email_inboxes::post_revoke),
        )
        .route(
            "/room/{room_id}/posting-policy",
            post(room_rbac::post_posting_policy),
        )
        .route("/room/{room_id}/slowmode", post(room_rbac::post_slowmode))
        .route(
            "/room/{room_id}/broadcast-policy",
            post(room_rbac::post_broadcast_policy),
        )
        // LC-492: per-room AI assistant toggle.
        .route("/room/{room_id}/assistant", post(room_rbac::post_assistant))
        // LC-665: per-room scheduled AI digest toggle.
        .route("/room/{room_id}/digest", post(room_rbac::post_digest))
        // LC-494: per-room stage-mode toggle.
        .route("/room/{room_id}/stage", post(room_rbac::post_stage))
        .route(
            "/room/{room_id}/remote-control",
            post(room_rbac::post_remote_control),
        )
        // LC-495: per-room workflow automations (manage-page CRUD).
        .route(
            "/room/{room_id}/automations",
            post(automations::post_create),
        )
        .route(
            "/room/{room_id}/automations/{automation_id}/toggle",
            post(automations::post_toggle),
        )
        .route(
            "/room/{room_id}/automations/{automation_id}",
            axum::routing::delete(automations::delete_automation),
        )
        // LC-512: LiveKit access token for stage audio.
        .route("/room/{room_id}/stage/token", get(stage::get_token))
        // LC-596: LiveKit access token for an SFU-backed huddle.
        .route("/room/{room_id}/huddle/token", get(stage::get_huddle_token))
        .route(
            "/room/{room_id}/retention/preview",
            get(retention::get_preview),
        )
        .route("/room/{room_id}/retention", post(retention::post_set))
        .route(
            "/enclave/{enclave_id}/groups",
            post(user_groups::post_create),
        )
        .route(
            "/enclave/{enclave_id}/groups/{group_id}",
            axum::routing::patch(user_groups::patch_rename).delete(user_groups::delete_group),
        )
        .route(
            "/enclave/{enclave_id}/groups/{group_id}/members",
            post(user_groups::post_add_member),
        )
        .route(
            "/enclave/{enclave_id}/groups/{group_id}/members/search",
            get(user_groups::get_member_search),
        )
        .route(
            "/enclave/{enclave_id}/groups/{group_id}/members/{user_id}",
            delete(user_groups::delete_member),
        )
        .route(
            "/enclave/{enclave_id}/sidebar/categories",
            post(sidebar_categories::post_create),
        )
        .route(
            "/enclave/{enclave_id}/sidebar/categories/positions",
            axum::routing::patch(sidebar_categories::patch_category_positions),
        )
        .route(
            "/enclave/{enclave_id}/sidebar/categories/{category_id}",
            axum::routing::patch(sidebar_categories::patch_category)
                .delete(sidebar_categories::delete_category),
        )
        .route(
            "/enclave/{enclave_id}/sidebar/categories/{category_id}/positions",
            axum::routing::patch(sidebar_categories::patch_room_positions),
        )
        .route(
            "/enclave/{enclave_id}/sidebar/categories/{category_id}/rooms/{room_id}",
            axum::routing::patch(sidebar_categories::patch_room_assignment),
        )
        .route(
            "/enclave/{enclave_id}/sidebar/categories/rooms/{room_id}",
            delete(sidebar_categories::delete_room_assignment),
        )
        .route(
            "/sidebar/categories/{category_id}/collapse",
            axum::routing::patch(sidebar_categories::patch_collapse),
        )
        .route("/rooms/{room_id}/star", post(starred_rooms::post_toggle))
        .route(
            "/sidebar/stars/positions",
            axum::routing::patch(starred_rooms::patch_positions),
        )
        .route(
            "/messages/{message_id}",
            get(room::get_single_message)
                .patch(room::patch_message)
                .delete(room::delete_message),
        )
        .route("/messages/{message_id}/edit", get(room::get_edit_form))
        .route(
            "/messages/{message_id}/history",
            get(room::get_history_panel),
        )
        .route("/history-panel", delete(room::close_history_panel))
        .route(
            "/messages/{message_id}/reactions/picker",
            get(reactions::get_picker),
        )
        .route(
            "/messages/{message_id}/reactions/cancel",
            get(reactions::cancel_picker),
        )
        .route(
            "/messages/{message_id}/reactions/{emoji}",
            post(reactions::toggle_reaction),
        )
        // LC-477: caller's most-used emoji, seeds the one-tap quick-react bar.
        .route("/api/reactions/frequent", get(reactions::get_frequent))
        // LC-490: acknowledgement / required-read tracking.
        .route("/messages/{message_id}/ack", post(acks::post_ack))
        .route(
            "/messages/{message_id}/ack-required",
            post(acks::post_require).delete(acks::delete_require),
        )
        .route("/search", get(search::get_search))
        .route("/searches", post(search::post_save))
        .route("/searches/delete", post(search::post_delete))
        .route("/users/search", get(users::get_user_search))
        .route("/users/{user_id}/hovercard", get(users::get_hovercard))
        .route("/users/mentions", get(mentions::get_autocomplete))
        .route(
            "/rooms/{room_id}/emoji-complete",
            get(emoji_complete::get_autocomplete),
        )
        .route(
            "/rooms/{room_id}/channel-complete",
            get(channel_complete::get_autocomplete),
        )
        .route(
            "/rooms/{room_id}/emoji-picker",
            get(emoji_complete::get_picker),
        )
        .route(
            "/api/rooms/{room_id}/broadcast-count",
            get(mentions::get_broadcast_count),
        )
        .route("/users/{user_id}/block", post(users::post_block))
        .route("/users/{user_id}/unblock", post(users::post_unblock))
        // LC-766: first-entry handle prompt. Reachable in every build; the gate
        // (enforce_handle_confirmed) redirects an unconfirmed user here.
        .route(
            "/welcome/handle",
            get(settings::get_welcome_handle).post(settings::post_welcome_handle),
        )
        .route(
            "/settings",
            get(settings::get_settings).post(settings::post_settings),
        )
        .route("/settings/language", post(settings::post_language))
        .route("/settings/appearance", post(settings::post_appearance))
        .route("/settings/theme", post(settings::post_theme))
        .route("/settings/palette", post(settings::post_palette))
        .route("/settings/scale", post(settings::post_scale))
        .route("/settings/keywords", post(settings::post_keyword_add))
        .route(
            "/settings/keywords/delete",
            post(settings::post_keyword_delete),
        )
        .route("/settings/dnd", post(settings::post_dnd_schedule))
        .route("/settings/dnd/pause", post(settings::post_dnd_pause))
        .route("/settings/dnd/resume", post(settings::post_dnd_resume))
        // LC-482: personal (user-scoped) custom emoji management.
        .route(
            "/settings/emojis",
            post(custom_emojis::post_user_upload).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/settings/emojis/{emoji_id}/delete",
            post(custom_emojis::post_user_delete),
        )
        // LC-487: personal canned responses / saved replies.
        .route("/settings/canned", post(canned::post_create))
        .route("/settings/canned/{id}/delete", post(canned::post_delete))
        .route("/settings/export-data", get(export::get_export))
        .route(
            "/settings/delete-account",
            post(account::post_delete_account),
        )
        .route(
            "/settings/blocked",
            get(settings::get_blocked_list).post(settings::post_block_by_username),
        )
        // LC-439: lift the default ~2 MiB body cap so the handler's own 1 MiB
        // avatar check runs and returns a visible error fragment, instead of a
        // typical >2 MiB photo being 413'd by the body-limit layer (which htmx
        // silently ignores). The handler still rejects anything over 1 MiB.
        .route(
            "/settings/profile",
            post(settings::post_profile).layer(DefaultBodyLimit::max(6 * 1024 * 1024)),
        )
        // LC-72: API-token management - available in both standalone and saas.
        .route(
            "/settings/api-tokens",
            get(api_tokens::get_api_tokens).post(api_tokens::post_api_tokens),
        )
        .route(
            "/settings/api-tokens/{id}/revoke",
            post(api_tokens::post_revoke),
        )
        .route(
            "/settings/avatar/delete",
            post(settings::post_avatar_delete),
        )
        .route(
            "/settings/sessions/{session_id}/revoke",
            post(settings::post_session_revoke),
        )
        .route("/avatars/{user_id}", get(avatar::get_avatar))
        .route("/sw.js", get(push::get_service_worker))
        .route("/push/vapid-public-key", get(push::get_vapid_public_key))
        .route("/push/subscribe", post(push::post_subscribe))
        .route("/push/apns", post(push::post_apns_register))
        .route("/push/fcm", post(push::post_fcm_register))
        // The upload handler streams + caps bytes itself based on settings,
        // so disable Axum's default 2 MiB body cap on this route only.
        .route(
            "/api/upload",
            post(uploads::post_upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/files/{id}", get(uploads::get_file))
        // LC-537: author-only image alt-text editor.
        .route("/api/files/{id}/alt", post(uploads::post_file_alt))
        // LC-667: draft alt text for an image with the operator's vision model.
        .route(
            "/api/files/{id}/alt-draft",
            post(uploads::post_file_alt_draft),
        )
        // LC-590: uploader-triggered retry of a failed server-side transcription.
        .route(
            "/api/files/{id}/retranscribe",
            post(uploads::post_file_retranscribe),
        )
        .route(
            "/media/bridge-avatar-proxy/{hash}",
            get(bridge_avatar_media::get_bridge_avatar),
        )
        .route("/api/emojis/{id}", get(custom_emojis::get_emoji))
        .route("/api/unfurl", get(unfurl::get_unfurl))
        // LC-857: same-origin proxy for a link preview's thumbnail (the remote
        // og:image is CSP-blocked when hotlinked).
        .route(
            "/api/unfurl/image/{url_hash}",
            get(unfurl::get_unfurl_image),
        )
        .route("/status", post(status::post_status))
        .route("/status/picker", get(status::get_picker))
        .route("/status/cancel", get(status::cancel_picker))
        .route("/call/config", get(call::get_config))
        // LC-393: call transcription (Phase 1, DM calls).
        .route("/call/{room_id}/transcript/start", post(transcripts::start))
        .route(
            "/call/{room_id}/transcript/active",
            get(transcripts::active),
        )
        .route(
            "/call/transcript/{transcript_id}/segment",
            post(transcripts::segment),
        )
        .route(
            "/call/transcript/{transcript_id}/audio",
            post(transcripts::audio),
        )
        // LC-813 (LC-810 stage 1): trusted server-capture ingest for the sidecar
        // transcription agent. Token-authenticated, inert when unconfigured.
        .route(
            "/call/transcript/{transcript_id}/agent-clip",
            post(transcripts::agent_clip),
        )
        .route(
            "/call/transcript/{transcript_id}/end",
            post(transcripts::end),
        )
        // LC-442: DELETE on the collection bulk-removes the viewer's empty rows.
        .route(
            "/transcripts",
            get(transcripts::index).delete(transcripts::delete_empty),
        )
        .route(
            "/transcripts/{transcript_id}/export",
            get(transcripts::export),
        )
        .route(
            "/transcripts/{transcript_id}/summary",
            post(transcripts::summary),
        )
        .route(
            "/transcripts/{transcript_id}/brief",
            post(transcripts::brief),
        )
        .route(
            "/transcripts/{transcript_id}/follow-ups",
            post(transcripts::create_followups),
        )
        // LC-1135: propose YouTrack issues from the transcript, then file the
        // accepted ones.
        .route(
            "/transcripts/{transcript_id}/propose-issues",
            post(transcripts::propose_issues),
        )
        .route(
            "/transcripts/{transcript_id}/file-issues",
            post(transcripts::file_issues),
        )
        // LC-441: DELETE on a row removes that one transcript.
        .route(
            "/transcripts/{transcript_id}",
            get(transcripts::show).delete(transcripts::delete_transcript),
        )
        .route("/ws", get(ws::ws_handler))
        .route("/version", get(get_version))
        // LC-581: liveness + readiness probes. See the handlers for why the
        // container HEALTHCHECK targets /healthz (liveness) and monitoring
        // targets /readyz (readiness). Both are exempt from the maintenance gate
        // in `enforce_maintenance_mode` so probes keep working during a window.
        .route("/healthz", get(get_healthz))
        .route("/readyz", get(get_readyz))
        // LC-541: dev-only theme/component gallery. Registered unconditionally;
        // the handler 404s in release builds.
        .route("/dev/theme-gallery", get(dev::theme_gallery))
        .route("/branding/logo", get(branding::get_global_logo))
        .route("/branding/favicon", get(branding::get_global_favicon))
        .route(
            "/enclave/{id}/branding/logo",
            get(branding::get_enclave_logo),
        )
        .merge(enclave::router())
        .merge(support_panel::router())
        .merge(shame_tags::router());

    // LC-22 cutover: Bunyip SSO is the sole sign-in surface in the standalone
    // build. The saas build keeps its own JWT path via `saas_auth::router()`.
    #[cfg(feature = "standalone")]
    let router = router
        .route("/auth/bunyip/start", get(bunyip_sso::get_start))
        .route("/auth/bunyip/callback", get(bunyip_sso::get_callback))
        // LC-587: complete a login withheld for suspicious-login approval.
        .route("/auth/bunyip/approve", post(bunyip_sso::post_approve))
        // LC-733: the desktop updater's registry credential, minted from the
        // same Bunyip login. Session-authenticated, so it sits inside the
        // cookie layers rather than under the bearer-token /api surface.
        .merge(desktop_update::router())
        .merge(admin::router());

    #[cfg(feature = "saas")]
    let router = router.merge(saas_auth::router());

    // LC-794: manifest.webmanifest and offline.html are served from routes that
    // substitute `__ASSET_VERSION__` so their icon / favicon references carry
    // `?v=`; every other file under /assets is still served straight off disk.
    // Axum 0.8 panics on a `route` that overlaps a `nest_service`, so the two
    // handlers and the on-disk assets share one sub-router whose fallback is the
    // ServeDir. `cache_static_assets` layers the whole sub-router, so it adds
    // the immutable header to the handlers and the static files alike.
    let assets = Router::new()
        .route("/manifest.webmanifest", get(assets::get_manifest))
        .route("/offline.html", get(assets::get_offline))
        .fallback_service(ServeDir::new("server/assets"))
        .layer(middleware::from_fn(cache_static_assets));

    router
        .nest("/assets", assets)
        .fallback(handle_not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_maintenance_mode,
        ))
        // LC-766: first-entry handle gate. Sits alongside the maintenance gate
        // (both run after `inject_user` populates the session `User`) and
        // redirects an unconfirmed handle to the prompt.
        .layer(middleware::from_fn(crate::auth::enforce_handle_confirmed))
        // LC-96: branding CSS-var injection runs OUTSIDE the
        // enforcement gates so 503 / 2FA-redirect responses also
        // pick up the brand colors. Runs INSIDE `inject_user` so
        // the resolution still has request context.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            branding::inject_branding_css,
        ))
        // LC-100: resolve the UI locale into a task-local for template `| t`
        // filters. Inner of `inject_user` so the user's saved locale is known.
        .layer(middleware::from_fn(crate::auth::resolve_locale))
        // LC-924: stash whether this GET is a boosted navigation into a
        // task-local, so `load_chrome` can skip the sidebar/switcher build
        // `hx-select="#main"` discards anyway. Does not need `inject_user`
        // (reads only the raw `HX-Boosted` header), so it can sit outside it.
        .layer(middleware::from_fn(track_boosted_nav))
        .layer(middleware::from_fn_with_state(state.clone(), inject_user))
        // LC-72: the JSON API authenticates via bearer tokens (ApiAuth), not
        // the session cookie. Merge it AFTER the cookie / 2FA / maintenance /
        // branding layers so those never apply, but BEFORE TraceLayer so API
        // requests are still traced.
        .merge(api::router())
        .layer(TraceLayer::new_for_http())
        // LC-74: the incoming-webhook route carries the secret in its path.
        // Merge it AFTER TraceLayer so the secret is never written to request
        // logs (only the webhook id is logged, from the handler).
        .merge(webhooks::public_router())
        .merge(feeds::public_router())
        // LC-777: gzip / brotli negotiation. OUTSIDE the branding layer so it
        // compresses the rewritten body, INSIDE the security headers so they
        // still apply to the compressed response.
        .layer(CompressionLayer::new().quality(CompressionLevel::Precise(6)))
        // LC-504: security response headers. OUTERMOST layer so it covers
        // every route - cookie pages, the JSON API, webhooks, feeds, static
        // assets, redirects and error responses alike (a layer applied earlier
        // would miss routes merged after it).
        .layer(middleware::from_fn(
            crate::security_headers::set_security_headers,
        ))
        .with_state(state)
}

/// LC-776: `Cache-Control` for `/assets/*`. `ServeDir` sets only
/// `Last-Modified`, so with no `Cache-Control` a browser falls back to
/// heuristic freshness - near zero in a container whose asset mtimes are the
/// CI checkout - and revalidates every reference on the next navigation. Those
/// conditional GETs are nested INSIDE the layer stack, so each 304 still costs
/// an `inject_user` query.
///
/// The header is claimed only for a URL carrying a non-empty `?v=`, which is
/// what `asset_version` stamps on every reference the templates and scripts
/// emit (LC-794 extended that to the icon family, now that `manifest.webmanifest`
/// and `offline.html` are version-substituted routes rather than bare files).
/// A request without it is a URL the version bust does not cover, and pinning
/// that for a year would strand it at a stale copy, so it keeps the existing
/// revalidate-by-`Last-Modified` behaviour. Set only when absent
/// so a future per-file exception can still choose its own value, and only on
/// a success or a 304 so an error body is never cached.
async fn cache_static_assets(req: axum::extract::Request, next: middleware::Next) -> Response {
    let versioned = req.uri().query().is_some_and(|q| {
        q.split('&')
            .any(|p| p.strip_prefix("v=").is_some_and(|v| !v.is_empty()))
    });
    let mut res = next.run(req).await;
    let cacheable = res.status().is_success() || res.status() == StatusCode::NOT_MODIFIED;
    if versioned && cacheable && !res.headers().contains_key(header::CACHE_CONTROL) {
        res.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    }
    res
}

/// Public diagnostic endpoint. Returns the build metadata baked in by
/// `server/build.rs` so operators can confirm exactly what is running.
async fn get_version() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "version": version::VERSION,
        "git_version": version::GIT_VERSION,
        "git_hash": version::GIT_HASH,
        "build_date": version::BUILD_DATE,
    }))
}

/// LC-581: liveness probe. Cheapest possible signal that the process is up and
/// the async runtime is servicing requests. Touches NO dependency - not the DB,
/// not the SSO OP - on purpose: a liveness probe answers "would a restart help?"
/// and the answer is only "yes" when the process itself is wedged. This is what
/// the container `HEALTHCHECK` (and any orchestrator liveness gate) points at.
///
/// The 504 in LC-581 was a boot that never reached `axum::serve` (a hard
/// dependency was unreachable, so `main` exited and the container crash-looped).
/// Pointing the container healthcheck at a route this cheap means that once the
/// process IS listening it reports healthy immediately, so an orchestrator never
/// culls a good container, and Traefik has a real upstream to route to instead
/// of timing out.
async fn get_healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        axum::Json(serde_json::json!({ "status": "ok" })),
    )
}

/// LC-581: readiness probe. Answers "can this instance actually serve traffic?"
/// by pinging every backing store and reporting the SSO client's presence. A
/// failed store yields 503 so a load balancer / monitoring check can drain or
/// alert; unlike liveness this MUST NOT drive the container healthcheck, or a
/// transient dependency blip would restart an otherwise-fine process (exactly
/// the crash-loop shape that produced the LC-581 gateway timeout).
async fn get_readyz(State(state): State<AppState>) -> Response {
    async fn ping(pool: &sqlx::SqlitePool) -> bool {
        sqlx::query("SELECT 1").fetch_one(pool).await.is_ok()
    }

    let auth_ok = ping(&state.auth).await;
    let chat_ok = ping(&state.chat).await;
    let settings_ok = ping(&state.settings).await;
    // The SSO OP is a hard boot dependency (`main` exits without it), so if we
    // are serving at all the client exists. Report it for completeness, but a
    // runtime OP outage does not make an already-booted instance "not ready" -
    // it degrades login only, so it does not flip the 503.
    let sso_ok = state.bunyip_sso.is_some();

    let ready = auth_ok && chat_ok && settings_ok;
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        axum::Json(serde_json::json!({
            "status": if ready { "ready" } else { "unready" },
            "auth_db": auth_ok,
            "chat_db": chat_ok,
            "settings_db": settings_ok,
            "sso": sso_ok,
        })),
    )
        .into_response()
}

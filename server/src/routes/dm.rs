use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};

use crate::auth::AuthUser;
use crate::db;
use crate::error::AppError;
use crate::models::User;
use crate::state::AppState;
use crate::views::dm::DmPage;
use crate::views::home::WelcomePage;
use crate::views::html;
use crate::ws::events::ChatEvent;

/// GET /dm/{peer_id} - render a DM view between the authenticated user and
/// the peer. Resolves to (or creates) a room with `room_type = "dm"` and
/// renders the same composer/messages layout used by regular rooms.
pub async fn get_dm(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(peer_id): Path<String>,
    Query(super::room::TimelineQuery { at }): Query<super::room::TimelineQuery>,
) -> Result<Response, AppError> {
    // Self-DMs are not supported.
    if peer_id == user.id {
        return Err(AppError::BadRequest(
            "cannot open a DM with yourself".into(),
        ));
    }

    // Resolve the peer; 404 if missing.
    let peer_record = db::auth::find_user_by_id(&state.auth, &peer_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let mut peer: User = peer_record.into();
    peer.status = super::effective_status(&state, &peer.id, &peer.status);

    // If either party has blocked the other, render Home with an inline error
    // bubble explaining why the conversation is unavailable. We deliberately
    // give the same message regardless of which direction the block was
    // placed so the blockee cannot probe whether the blocker has blocked
    // them specifically.
    let blocked = db::auth::is_blocked_either_way(&state.auth, &user.id, &peer.id).await?;
    if blocked {
        let (
            sidebar_categories,
            sidebar_starred_rooms,
            sidebar_starred_peers,
            sidebar_rooms,
            sidebar_peers,
            switcher,
            can_manage_sidebar_categories,
            sidebar_current_enclave,
        ) = super::load_chrome(&state, &user, None).await?;
        let msg = format!("You can't message @{}.", peer.username);
        let page = WelcomePage {
            user: &user,
            sidebar_categories: &sidebar_categories,
            sidebar_starred_rooms: &sidebar_starred_rooms,
            sidebar_starred_peers: &sidebar_starred_peers,
            can_manage_sidebar_categories,
            sidebar_current_enclave,
            sidebar_rooms: &sidebar_rooms,
            sidebar_peers: &sidebar_peers,
            switcher: &switcher,
            asset_version: &state.asset_version,
            flash_error: Some(&msg),
            pending_invites: 0,
            // LC-575: error render, not the dashboard.
            show_dashboard: false,
            catch_up: &[],
            mentions: &[],
            threads: &[],
            dms: &[],
            drafts: &[],
            // LC-705: no dashboard here, so no workspace catch-up card.
            ai_catch_up: false,
            // LC-707: no dashboard here, so the personal glance is unused.
            week_messages: 0,
            week_kudos: 0,
            support_open_count: 0,
            support_recent: &[],
        };
        return Ok(html(&page)?.into_response());
    }

    // Find or create the underlying DM room. The DM room is named after the
    // peer relative to the creator; the rendered title uses peer.username
    // directly so the displayed name matches whoever the viewer is talking to.
    // A private profile cannot be DM'd by someone who has no prior conversation
    // with them, so that branch only ever finds - it never creates.
    let room = if peer.is_profile_public {
        let dm_name = format!("@{}", peer.username);
        // LC-909: race-safe find-or-create, so a concurrent request for the
        // same pair can never produce two rooms; `created` is only true when
        // this call is the one that found nothing and went on to attempt the
        // create, so the "new DM" sidebar nudge fires on that side only, per
        // find_or_create_dm_room's own doc comment.
        let (r, created) =
            db::chat::find_or_create_dm_room(&state.chat, &dm_name, &user.id, &peer.id).await?;
        if created {
            // Notify both parties so their sidebars pick up the new DM live.
            // Each user receives RoomMemberAdded for their own user_id; the WS
            // handler then re-renders that user's sidebar OOB.
            for member_id in [&user.id, &peer.id] {
                let event = ChatEvent::RoomMemberAdded {
                    room_id: r.id,
                    user_id: member_id.clone(),
                };
                state.hub.broadcast_to_user(member_id, &event);
            }
        }
        r
    } else {
        match db::chat::find_dm_room(&state.chat, &user.id, &peer.id).await? {
            Some(r) => r,
            None => {
                // Render Home with an inline error bubble so the user gets app
                // chrome and a clear explanation rather than a bare 404.
                let (
                    sidebar_categories,
                    sidebar_starred_rooms,
                    sidebar_starred_peers,
                    sidebar_rooms,
                    sidebar_peers,
                    switcher,
                    can_manage_sidebar_categories,
                    sidebar_current_enclave,
                ) = super::load_chrome(&state, &user, None).await?;
                let msg = format!(
                    "@{} has a private profile. You can't start a new DM with them.",
                    peer.username
                );
                let page = WelcomePage {
                    user: &user,
                    sidebar_categories: &sidebar_categories,
                    sidebar_starred_rooms: &sidebar_starred_rooms,
                    sidebar_starred_peers: &sidebar_starred_peers,
                    can_manage_sidebar_categories,
                    sidebar_current_enclave,
                    sidebar_rooms: &sidebar_rooms,
                    sidebar_peers: &sidebar_peers,
                    switcher: &switcher,
                    asset_version: &state.asset_version,
                    flash_error: Some(&msg),
                    pending_invites: 0,
                    // LC-575: error render, not the dashboard.
                    show_dashboard: false,
                    catch_up: &[],
                    mentions: &[],
                    threads: &[],
                    dms: &[],
                    drafts: &[],
                    // LC-705: no dashboard here, so no workspace catch-up card.
                    ai_catch_up: false,
                    // LC-707: no dashboard here, so the personal glance is unused.
                    week_messages: 0,
                    week_kudos: 0,
                    support_open_count: 0,
                    support_recent: &[],
                };
                return Ok(html(&page)?.into_response());
            }
        }
    };
    let room_id = room.id;

    // Defensive membership check. find_dm_room/create_dm_room should always
    // produce a room the current user is a member of, but verify so a stale
    // row can never bypass access control.
    if !db::chat::is_room_member(&state.chat, room_id, &user.id).await? {
        return Err(AppError::Forbidden);
    }

    // Capture the viewer's watermark BEFORE marking-as-read at the end of
    // the handler so we can render an "Unread messages" divider above the
    // first message strictly above the watermark.
    let prior_watermark = db::chat::get_dm_read_state(&state.chat, &user.id, room_id)
        .await?
        .map(|s| s.last_read_message_id)
        .unwrap_or(0);

    // LC-779: same bounded, stretchable first page as the room timeline.
    let reach = at.or((prior_watermark > 0).then_some(prior_watermark));
    let (raw_messages, has_older) = db::chat::list_timeline_page(
        &state.chat,
        room_id,
        None,
        reach,
        super::room::TIMELINE_PAGE,
        super::room::TIMELINE_STRETCH_CAP,
    )
    .await?;
    let timeline_older = raw_messages.first().map(|m| m.id).filter(|_| has_older);
    let mut messages =
        super::room::build_timeline(&state, &user, &room, raw_messages, prior_watermark).await?;

    // Compute the "Seen HH:MM" caption (LC-1057: localized in the browser) for the most recent own-authored
    // message that the peer has read. Gated symmetrically: both viewer and
    // peer must have read receipts enabled.
    if user.read_receipts_enabled && peer.read_receipts_enabled {
        if let Some((seen_msg_id, read_at)) =
            db::chat::find_dm_seen_state(&state.chat, room_id, &user.id, &peer.id).await?
        {
            if let Some(msg) = messages.iter_mut().find(|m| m.id == seen_msg_id) {
                msg.seen_caption = Some(read_at);
            }
        }
    }

    // Mark the latest message as read for this viewer and broadcast to the
    // room so other tabs of this user clear the DM badge live. Skipped when
    // the DM has no messages yet.
    if let Some(last) = messages.last() {
        db::chat::set_last_read(&state.chat, &user.id, room_id, last.id).await?;
        db::mentions::mark_mentions_read_for_room(&state.chat, &user.id, room_id, last.id).await?;
        let event = ChatEvent::DmRead {
            room_id,
            user_id: user.id.clone(),
            last_read_message_id: last.id,
            read_at: chrono::Utc::now().to_rfc3339(),
        };
        state.hub.broadcast_to_room(room_id, &event);
    }

    // Sidebar data (after marking-as-read so the badge for this DM is 0).
    let (
        mut sidebar_categories,
        mut sidebar_starred_rooms,
        mut sidebar_starred_peers,
        mut sidebar_rooms,
        mut sidebar_peers,
        switcher,
        can_manage_sidebar_categories,
        sidebar_current_enclave,
    ) = super::load_chrome(&state, &user, None).await?;
    // LC-836: shared with the OOB sidebar refresh; keyed by the DM's room id,
    // which is what the page reports over the socket.
    super::mark_sidebar_active(
        &mut sidebar_categories,
        &mut sidebar_starred_rooms,
        &mut sidebar_rooms,
        &mut sidebar_starred_peers,
        &mut sidebar_peers,
        room.id,
    );

    let mute_mode = db::notifications::room_mute_mode(&state.chat, &user.id, room.id)
        .await
        .unwrap_or(db::notifications::MuteMode::None)
        .as_str()
        .to_string();

    // Pre-render the pinned strip. The DM strip's "See all" link uses
    // the dm-keyed URL so the navigation lands on `/dm/{peer_id}/pins`.
    let pin_path = format!("/dm/{}/pins", peer.id);
    let pinned_strip_html =
        super::pinned::build_strip_fragment(&state, &user.id, room.id, pin_path, false)
            .await?
            .render()?;

    // LC-64: server-persisted draft restore + 60-day lazy cleanup, same
    // shape as the room handler. DMs share the `message_drafts` table
    // (keyed by user_id + room_id) because DMs are `room_type='dm'`
    // rows in the same `rooms` table.
    let initial_draft = db::drafts::get_fresh_or_purge(&state.chat, &user.id, room.id, 60)
        .await?
        .unwrap_or_default();

    // LC-679/LC-702: audience-scoped AI gate. In "everyone" mode both DM
    // participants get AI; in "staff" mode a DM has no enclave and no
    // room-moderator overrides, so `allowed_in_room` reduces to site-admin-only.
    let ai_flag_on = super::ai_gate::flag_on(&state).await;
    let ai_allowed = super::ai_gate::allowed_in_room(&state, room.id, &user).await?;

    // LC-1065: one GIF-availability read feeds both the picker gate and the
    // admin-only "not configured" teaser.
    let gif_available = crate::gif::available(&state).await;
    let page = DmPage {
        user: &user,
        peer: &peer,
        room: &room,
        sidebar_categories: &sidebar_categories,
        sidebar_starred_rooms: &sidebar_starred_rooms,
        sidebar_starred_peers: &sidebar_starred_peers,
        can_manage_sidebar_categories,
        sidebar_current_enclave,
        sidebar_rooms: &sidebar_rooms,
        sidebar_peers: &sidebar_peers,
        switcher: &switcher,
        messages: &messages,
        timeline_older_url: super::room::timeline_older_url(room_id, timeline_older),
        asset_version: &state.asset_version,
        mute_mode,
        pinned_strip_html,
        initial_draft,
        max_upload_bytes: db::settings::max_upload_bytes(&state.settings).await,
        llm_available: ai_flag_on && state.llm_available() && ai_allowed,
        embeddings_available: ai_flag_on && state.embeddings_available() && ai_allowed,
        vision_available: crate::vision::available(),
        gif_available,
        gif_teaser: !gif_available && user.role == "admin",
    };
    let body = html(&page)?;
    let mut response = body.into_response();
    let (name, value) = crate::last_visited::set(&format!("/dm/{}", peer.id));
    response.headers_mut().insert(name, value);
    Ok(response)
}

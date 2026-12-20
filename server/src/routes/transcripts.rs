//! call transcription endpoints. Phase 1 covered 1:1 DM calls; Phase 2
//! adds enclave voice channels (N participants).
//!
//! Calls are P2P (the server never sees audio), so each participant's browser
//! transcribes its OWN mic and POSTs final segments here. The server stores
//! them, broadcasts attributed live captions to the call's participants, and on
//! hangup finalizes the session + drops a linked "transcript saved" notice in
//! the room. The mutating endpoints (start/segment/end) are gated to active
//! participants: a DM member, or - for a voice channel - a user currently joined
//! to the channel (so a room member who never joined can neither start nor be
//! auto-captured). Live events are scoped to the actual participants.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Form;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use super::feature_flags;
use crate::auth::AuthUser;
use crate::db;
use crate::error::AppError;
use crate::models::{Room, User};
use crate::state::AppState;
use crate::views::transcripts::{
    IssueProposalsFragment, ProposalView, ToastOob, TranscriptIndexPage, TranscriptIndexRow,
    TranscriptLine, TranscriptListBody, TranscriptPage,
};
use crate::views::{html, Html};
use crate::ws::events::ChatEvent;

/// Display label for a user id, falling back to the username then the raw id.
async fn label_for(state: &AppState, user_id: &str) -> String {
    match db::auth::find_user_by_id(&state.auth, user_id).await {
        Ok(Some(u)) => u
            .display_name
            .filter(|d| !d.is_empty())
            .unwrap_or(u.username),
        _ => user_id.to_string(),
    }
}

/// like [`label_for`], but for the live-caption hot path, where the
/// same speaker's label would otherwise be re-resolved on every single
/// caption of a call. Caches the result in the hub for the rest of this call
/// session (`transcript_id`); the cache is dropped when the session finalizes
/// (see `finalize` / `finalize_open_for_user`), so a later call re-resolves it
/// (picking up any display-name change made mid-session-to-session).
async fn cached_label_for(state: &AppState, transcript_id: i64, user_id: &str) -> String {
    if let Some(label) = state.hub.cached_speaker_label(transcript_id, user_id) {
        return label;
    }
    let label = label_for(state, user_id).await;
    state
        .hub
        .cache_speaker_label(transcript_id, user_id, label.clone());
    label
}

/// Fetch the room and confirm it is a call-capable surface: a DM (1:1 calls,
/// Phase 1), a voice channel (`is_voice`, Phase 2), or a group room
/// hosting an ad-hoc huddle.
///
/// A huddle is the SAME WebRTC mesh as a voice channel (voice.js, keyed to the
/// text room's id) with the same per-participant mic capture transcription
/// relies on - it was excluded only because its room is not flagged `is_voice`,
/// so captions worked in DMs and voice channels but silently 404'd in huddles.
/// Every group room is huddle-capable (`huddle_enabled` is just
/// `room_type != "dm"`), so the surface check is now just "a real room"; actual
/// authority to open a session is enforced by `require_participant` below, which
/// demands active mesh membership rather than mere room access.
async fn fetch_call_room(state: &AppState, room_id: i64) -> Result<Room, AppError> {
    let room = db::chat::get_room(&state.chat, room_id)
        .await?
        .ok_or(AppError::NotFound)?;
    Ok(room)
}

/// which SFU surface admitted a non-DM caller, mirroring the OR
/// precedence in `require_participant` - mesh checked first because it is
/// in-memory, stage only consulted when mesh does not already admit. A room
/// hosting both a Stage and a huddle at once therefore resolves to whichever
/// gate actually admitted the starter, not to some fixed choice.
fn admitted_surface(in_mesh: bool, is_stage_speaker: bool) -> Option<crate::livekit::Surface> {
    if in_mesh {
        Some(crate::livekit::Surface::Huddle)
    } else if is_stage_speaker {
        Some(crate::livekit::Surface::Stage)
    } else {
        None
    }
}

/// Gate for mutating the live session (start / segment / end): the caller must
/// be an active PARTICIPANT, not merely able to see the room. A DM member is a
/// participant; for a voice channel OR a huddle the caller must currently be
/// joined to the mesh (so a room member who never joined cannot start
/// transcription and silently auto-capture everyone who did).
///
/// this keyed on `is_voice`, which sent huddles (a non-`is_voice` group
/// room) down the DM branch, where plain room membership would have been enough.
/// Now anything that is not a DM is gated on live mesh membership - the hub keys
/// huddles by the text room's id, so `voice_room_users` covers both.
///
/// a Stage carries its audio over the LiveKit SFU, not the mesh, so a
/// Stage speaker is absent from `voice_room_users` and was refused here. The
/// mesh check runs first because it is in-memory and covers every other
/// surface; only a caller it rejects pays for the stage lookup.
///
/// returns WHICH surface admitted the caller (`None` for a DM, which
/// has no SFU surface at all), so a caller that needs to know - the dispatch
/// gate - can name the room the caller is actually IN instead of guessing.
/// capture routes (`segment`, `audio`, `agent_clip`) need the
/// transcription rollout ON at all, but not the caller inside its audience:
/// under "Admins only" an admin opens the session for the whole call, and the
/// other participants' captions must still land. Opening a session is the
/// audience-gated step (`start`).
async fn require_transcription_on(state: &AppState) -> Result<(), AppError> {
    if feature_flags::rollout(state, &feature_flags::TRANSCRIPTION)
        .await
        .is_on()
    {
        Ok(())
    } else {
        Err(AppError::Forbidden)
    }
}

async fn require_participant(
    state: &AppState,
    user: &User,
    room: &Room,
) -> Result<Option<crate::livekit::Surface>, AppError> {
    if room.room_type == "dm" {
        return if db::chat::is_room_member(&state.chat, room.id, &user.id).await? {
            Ok(None)
        } else {
            Err(AppError::Forbidden)
        };
    }
    let in_mesh = state
        .hub
        .voice_room_users(room.id)
        .iter()
        .any(|u| u == &user.id);
    let is_speaker = if in_mesh {
        false
    } else {
        is_stage_speaker(state, room, user).await?
    };
    admitted_surface(in_mesh, is_speaker)
        .map(Some)
        .ok_or(AppError::Forbidden)
}

/// does `user` currently hold the floor on `room`'s stage?
///
/// Listeners are deliberately excluded: a Stage is a broadcast format, so the
/// audience is large and only the people actually speaking are captured. That
/// keeps the capture set equal to the set of published tracks.
///
/// The `stage_enabled` re-check is not redundant with the join path. The roster
/// lives in the hub (`Hub::stages`) and is only mutated by the WS stage frames;
/// turning the stage off in room settings clears neither. Without this a host
/// who disabled the stage would leave every user who held the floor at that
/// moment able to keep opening sessions and posting segments.
async fn is_stage_speaker(state: &AppState, room: &Room, user: &User) -> Result<bool, AppError> {
    let holds_floor = state
        .hub
        .stage_roster(room.id)
        .is_some_and(|r| r.speakers.contains(&user.id));
    if !holds_floor {
        return Ok(false);
    }
    Ok(db::chat::get_room_stage_enabled(&state.chat, room.id).await?)
}

/// Gate for reading a saved transcript: room access (a member can review it
/// after the fact, even once they've left a voice channel).
async fn require_access(state: &AppState, user: &User, room: &Room) -> Result<(), AppError> {
    let ok = if room.room_type == "dm" {
        db::chat::is_room_member(&state.chat, room.id, &user.id).await?
    } else {
        let is_admin = user.role == "admin";
        db::chat::is_room_accessible(&state.chat, room.id, &user.id, is_admin).await?
    };
    if ok {
        Ok(())
    } else {
        Err(AppError::Forbidden)
    }
}

/// The set of users who should receive this call's live transcript events.
///
/// - Enclave voice channel: the current mesh participants. Scoping to them keeps
///   a member who never joined from being auto-captured.
/// - DM (1:1 call): both members.
/// - Ad-hoc huddle in a text room: the mesh participants (`voice_room_users`),
///   same as the `is_voice` branch. had unioned in the room's members
///   too (needed because an ENCLAVE room has no `room_members` rows, so
///   `list_room_member_ids` alone excluded the actual participants there), but
///   that also fanned every caption out to non-participant members of a
///   regular group room hosting a small huddle - a privacy exposure, not just
///   extra cost. `voice_room_users` alone already contains every
///   participant regardless of room type, so it satisfies without
///   reintroducing the leak.
async fn recipients(state: &AppState, room: &Room) -> Vec<String> {
    if room.is_voice {
        state.hub.voice_room_users(room.id)
    } else if room.room_type == "dm" {
        db::chat::list_room_member_ids(&state.chat, room.id)
            .await
            .unwrap_or_default()
    } else {
        state.hub.voice_room_users(room.id)
    }
}

/// Broadcast a per-recipient transcript event to each call participant (one
/// event per recipient, `to_user_id` set, the WS send task renders only for
/// that recipient - mirrors the call/voice signals).
async fn broadcast_to_members(
    state: &AppState,
    room: &Room,
    make_event: impl Fn(String) -> ChatEvent,
) {
    for m in recipients(state, room).await {
        let event = make_event(m.clone());
        state.hub.broadcast_to_user(&m, &event);
    }
}

/// Store one final speech result (trimmed, length-capped in the db layer) and
/// fan it out as an attributed live caption. Shared by the browser-text path
/// (`segment`) and the server-STT path (`audio`). A blank result is a no-op.
///
/// Live captions are the raw speech recognition, verbatim. An earlier build
/// ran every line through a per-segment LLM "correction" pass before
/// display, but on a self-hosted model that returned the model's reply to the
/// line rather than a corrected transcript and added its latency to every
/// caption. The LLM now only powers the post-call summary / brief (batch), which
/// is what the transcript AI was for; live capture stays verbatim.
/// How far back [`is_echo_of`] looks for another participant's caption. Covers
/// the speaker-to-mic round trip plus the slower engine's clip length (5s) with
/// a little slack; longer would start matching genuine agreement.
const ECHO_WINDOW_SECS: u32 = 8;

/// Captions shorter than this many words are never treated as echoes: "yeah",
/// "ok sure" are routinely said back and forth for real, and dropping one costs
/// more than a stray duplicate.
const ECHO_MIN_WORDS: usize = 3;

/// Lowercased words with punctuation stripped, so "Let's ship it!" and
/// "let s ship it" compare equal whichever engine produced them.
fn caption_words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

fn contains_seq(hay: &[String], needle: &[String]) -> bool {
    !needle.is_empty()
        && needle.len() <= hay.len()
        && hay.windows(needle.len()).any(|w| w == needle)
}

/// Is `candidate` an echo of something in `recent` (other participants' recent
/// captions)? True when, normalised, it has at least [`ECHO_MIN_WORDS`] words
/// and equals, or is a contiguous run inside, one of them. Deliberately one
/// directional: a caption that says MORE than the other person did carries this
/// speaker's own words and is kept.
fn is_echo_of(candidate: &str, recent: &[String]) -> bool {
    let c = caption_words(candidate);
    if c.len() < ECHO_MIN_WORDS {
        return false;
    }
    recent.iter().any(|r| contains_seq(&caption_words(r), &c))
}

/// which artifact a produced segment feeds. The server-capture agent
/// assembles the transcript OF RECORD; the browser's own Web Speech /
/// clip output is a LIVE caption. Separating the two is the point of this issue:
/// the fast-but-loose browser text must never land in the stored record while an
/// accurate server pipeline is covering the room. With no agent on the room the
/// browser is still the only source, so it stays the record (the fallback), which
/// keeps DM calls and dispatch-failure calls complete.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The trusted server-capture agent: always the transcript of record.
    Agent,
    /// A participant's browser (Web Speech text or an own-mic clip): a live
    /// caption, and the record only when no agent is covering the room.
    Browser,
}

async fn record_and_broadcast(
    state: &AppState,
    room: &Room,
    transcript_id: i64,
    user: &User,
    text: &str,
    duration_ms: i64,
    origin: Origin,
) -> Result<(), AppError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    // Echo de-dupe: every client transcribes its own mic, and that mic also
    // hears the other participants through the speakers (the browser engine
    // taps the device directly, so our echoCancellation constraint never
    // reaches it). Their words then arrive a moment later under THIS user's
    // name. A caption that just repeats what someone else said within the
    // window is that bleed-through, so drop it instead of mis-attributing it.
    let recent = db::transcripts::recent_texts_by_others(
        &state.chat,
        transcript_id,
        &user.id,
        ECHO_WINDOW_SECS,
    )
    .await?;
    if is_echo_of(trimmed, &recent) {
        tracing::debug!(
            transcript_id,
            user = %user.id,
            "dropping caption that echoes another participant"
        );
        return Ok(());
    }
    // decide whether this segment is written to the transcript of record.
    // The agent is always the record. Browser output is the record only when no
    // agent is covering this room; while an agent is active it is a live caption
    // only, so the fast browser text never pollutes the accurate stored record.
    let persist = match origin {
        Origin::Agent => true,
        Origin::Browser => !state.hub.transcript_agent_active(room.id),
    };
    if persist {
        db::transcripts::append_segment(
            &state.chat,
            transcript_id,
            &user.id,
            trimmed,
            None,
            duration_ms,
        )
        .await?;
    }
    let speaker = cached_label_for(state, transcript_id, &user.id).await;
    broadcast_to_members(state, room, |to| ChatEvent::TranscriptSegment {
        room_id: room.id,
        to_user_id: to,
        transcript_id,
        speaker_id: user.id.clone(),
        speaker_name: speaker.clone(),
        text: trimmed.to_string(),
    })
    .await;
    Ok(())
}

/// mirror a typed in-call chat message into the room's running
/// transcript. A message sent in the in-call chat by someone in the call is part
/// of the meeting, so - when a transcript session is open for the room AND the
/// author is a live call participant - record it as an attributed segment and fan
/// it out as a live caption line, exactly where the spoken captions go. Unlike
/// speech, typed text is unique authoritative content: it is ALWAYS persisted (no
/// echo de-dupe, and recorded even while a server STT agent covers the audio,
/// since the agent transcribes audio only). Best-effort - a failure is logged and
/// never fails the chat post the caller already completed.
pub(crate) async fn record_typed_chat_line(
    state: &AppState,
    room: &Room,
    author_id: &str,
    text: &str,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    // Only while transcription is running for this room's call...
    let Some(transcript_id) = state.hub.open_transcript(room.id) else {
        return;
    };
    // ...and only for someone actually in the call, so a stray room message from
    // a non-participant never lands in the meeting record.
    if !state
        .hub
        .voice_room_users(room.id)
        .iter()
        .any(|u| u == author_id)
    {
        return;
    }
    if let Err(e) =
        db::transcripts::append_segment(&state.chat, transcript_id, author_id, trimmed, None, 0)
            .await
    {
        tracing::warn!(transcript_id, user = %author_id, error = %e, "failed to record typed chat into transcript");
        return;
    }
    let speaker = cached_label_for(state, transcript_id, author_id).await;
    broadcast_to_members(state, room, |to| ChatEvent::TranscriptSegment {
        room_id: room.id,
        to_user_id: to,
        transcript_id,
        speaker_id: author_id.to_string(),
        speaker_name: speaker.clone(),
        text: trimmed.to_string(),
    })
    .await;
}

/// the shared core of the two clip-ingest paths - the browser's own-mic
/// `audio` route and the trusted server-capture `agent_clip` route. Runs one
/// audio clip through STT under the existing load caps and records the result as
/// an attributed segment + live caption. The caller has already resolved the
/// room, the active session, and the SPEAKER the clip belongs to: the browser
/// path's speaker is the authenticated poster; the agent path's is the track's
/// LiveKit participant. `stt` is passed in (not re-fetched) so each caller keeps
/// its own "not configured" ordering, and the caller builds the
/// [`crate::stt::SttRequest`] (it owns the clip bytes + the language hint, which
/// differ by path). Design notes:.
#[allow(clippy::too_many_arguments)]
async fn ingest_clip(
    state: &AppState,
    room: &Room,
    transcript_id: i64,
    speaker: &User,
    stt: &dyn crate::stt::SttClient,
    req: crate::stt::SttRequest,
    origin: Origin,
    fallback_duration_ms: Option<i64>,
) -> Result<(), AppError> {
    // live captions are the heaviest producer (one clip per 5 seconds
    // per speaker), so they are rate-limited alongside stored attachments.
    if !crate::stt_load::try_admit(&state.rate_limits, room.id) {
        tracing::info!(room_id = room.id, "stt rate limited; dropping clip");
        return Err(AppError::TooManyRequests(
            "transcription rate limit".into(),
            60,
        ));
    }
    // concurrency. This SHEDS rather than waits - a caption is
    // latency-bound and worthless once late, and the next clip is 5 seconds
    // away, so queueing would deliver stale captions AND hold the engine longer.
    let Ok(_permit) = crate::stt_load::permits().try_acquire() else {
        tracing::info!(room_id = room.id, "stt at capacity; dropping clip");
        return Err(AppError::TooManyRequests("transcription is busy".into(), 5));
    };
    // single attempt, never the retry ladder. Retrying here held this
    // permit for up to 50s and re-sent the clip to an engine still chewing on
    // the abandoned attempt, so one speaker's hiccup spiralled into every clip
    // being shed. A live caption is stale before a retry could land anyway.
    let result = match crate::stt::transcribe_live_clip(stt, req).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "stt transcription failed; dropping live clip");
            return Err(AppError::Internal("transcription failed".into()));
        }
    };
    // store the real spoken length from the engine's segment timings so
    // the WebVTT export can use it instead of a synthetic cue duration.:
    // the engine measures speech, so it wins whenever it has a timing; the
    // caller's fallback (the agent's own wall-clock clip duration) only covers
    // engines that return no segments, since it also carries leading/trailing
    // silence the engine's timings would have excluded.
    let engine_duration_ms = result.duration_ms();
    let duration_ms = if engine_duration_ms > 0 {
        engine_duration_ms
    } else {
        fallback_duration_ms.unwrap_or(0)
    };
    record_and_broadcast(
        state,
        room,
        transcript_id,
        speaker,
        &result.text,
        duration_ms,
        origin,
    )
    .await
}

/// the operator secret shared with the transcription agent, or `None`
/// when unset (the whole server-capture path is then inert). Read from the
/// environment on each call, matching the `livekit::available()` posture.
fn transcribe_agent_token() -> Option<String> {
    std::env::var("LETS_CHAT_TRANSCRIBE_AGENT_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
}

/// constant-time byte-equality, so a timing side channel cannot recover
/// the configured agent token one byte at a time. A length mismatch
/// short-circuits (a token's length is not the secret).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// the agent-clip trust decision, factored out of env + HTTP so it is
/// unit-tested without process env or a live request. `configured` is the
/// operator secret (`None`/empty = feature off, so no token can ever match);
/// `presented` is the caller's bearer token.
fn agent_token_ok(configured: Option<&str>, presented: Option<&str>) -> bool {
    match (configured, presented) {
        (Some(c), Some(p)) if !c.is_empty() => ct_eq(c.as_bytes(), p.as_bytes()),
        _ => false,
    }
}

/// extract a `Bearer <token>` from the Authorization header (scheme
/// case-insensitive per RFC 7235), mirroring the API-token extractor.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, rest)| rest.trim())
        .filter(|s| !s.is_empty())
}

/// (was): dispatch is attempted only when the session's starter
/// was admitted through a real SFU surface - `require_participant` returns
/// `None` for a DM (no SFU there, just the 1:1 mesh) and `Some` for a Stage or
/// huddle admission - and only when the agent is fully configured. This used to
/// read "any non-DM room", which silently equated "not a DM" with "a huddle"
/// and so hardcoded the huddle room even for a Stage-admitted caller.
fn should_dispatch_agent(surface: Option<crate::livekit::Surface>, dispatch_ready: bool) -> bool {
    dispatch_ready && surface.is_some()
}

/// ( stage 2), surface-aware since best-effort dispatch of
/// the transcription agent for a newly-opened SFU session, into the SAME
/// LiveKit room `surface` names - the room the session's starter was actually
/// admitted into, never a guess. Spawned so it never blocks or fails `start`;
/// on any error the call simply degrades to the existing per-client capture
/// (and the notice). The agent reads the transcript id + callback base
/// from the job metadata and posts per-track clips back to the
/// `agent-clip` route.
fn maybe_dispatch_agent(
    state: &AppState,
    room: &Room,
    transcript_id: i64,
    surface: Option<crate::livekit::Surface>,
) {
    let Some(surface) = surface else {
        // No SFU surface (a DM): dispatch never applies here, not a
        // misconfiguration, so nothing to log.
        return;
    };
    let livekit_ready = crate::livekit::available();
    let token_ready = transcribe_agent_token().is_some();
    let stt_ready = state.stt_available();
    let dispatch_ready = crate::livekit::transcribe_dispatch_ready(stt_ready);
    if !should_dispatch_agent(Some(surface), dispatch_ready) {
        // (F-N3 residual): the success and failure branches below both
        // log; this was the one silent branch. Name which precondition the
        // agent's own README states and the operator most likely forgot.
        tracing::debug!(
            livekit_ready,
            token_ready,
            stt_ready,
            "skipping transcription agent dispatch: precondition not met"
        );
        return;
    }
    let Some(cfg) = crate::livekit::LiveKitConfig::from_env() else {
        return;
    };
    let room_name = crate::livekit::room_name(surface, room.id);
    let metadata = json!({
        "transcript_id": transcript_id,
        "base_url": state.base_url,
    })
    .to_string();
    let state = state.clone();
    let room = room.clone();
    tokio::spawn(async move {
        let now = chrono::Utc::now().timestamp().max(0) as u64;
        match crate::livekit::dispatch_transcription_agent(&cfg, &room_name, metadata, now).await {
            Ok(()) => {
                tracing::info!(room = %room_name, transcript_id, "transcription agent dispatched");
                // the agent is now the single server-side source. Mark it
                // live and tell present clients to stand their per-client capture
                // down; late joiners read the same state via .../transcript/active.
                // We only reach here on a CONFIRMED dispatch, so a dispatch that
                // fails leaves clients capturing and never drops a caption.
                state.hub.set_transcript_agent(room.id, transcript_id);
                broadcast_to_members(&state, &room, |to| ChatEvent::TranscriptAgentActive {
                    room_id: room.id,
                    to_user_id: to,
                    transcript_id,
                })
                .await;
            }
            Err(e) => tracing::warn!(
                room = %room_name,
                error = %e,
                "transcription agent dispatch failed; falling back to per-client capture"
            ),
        }
    });
}

/// POST /call/{room_id}/transcript/start
/// Open (or join) the call's transcription session and notify both members.
pub async fn start(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(room_id): Path<i64>,
) -> Result<Json<Value>, AppError> {
    // only a viewer inside the transcription rollout may open a
    // session. Once open, every participant's capture is accepted (see
    // `require_transcription_on`) and everyone saw the "being transcribed" notice.
    if !feature_flags::allows(&state, &feature_flags::TRANSCRIPTION, &user).await {
        return Err(AppError::Forbidden);
    }
    let room = fetch_call_room(&state, room_id).await?;
    let surface = require_participant(&state, &user, &room).await?;
    // dispatch the agent only when THIS call opens a NEW
    // session, not when a later joiner re-hits start (which joins the
    // already-open one). `start_session` reports this from the same insert
    // that opened (or found) the session, rather than a separate read that
    // races two concurrent starts into both seeing "no session yet".
    let (session, is_new_session) =
        db::transcripts::start_session(&state.chat, room_id, &user.id).await?;
    let by = label_for(&state, &user.id).await;
    let tid = session.id;
    // this session is now the one open for the room, so a late
    // dispatch confirmation from a since-ended session must not re-arm the
    // agent marker on its behalf.
    state.hub.set_open_transcript(room_id, tid);
    broadcast_to_members(&state, &room, |to| ChatEvent::TranscriptStarted {
        room_id,
        to_user_id: to,
        transcript_id: tid,
        started_by_name: by.clone(),
    })
    .await;
    if is_new_session {
        maybe_dispatch_agent(&state, &room, tid, surface);
    }
    Ok(Json(json!({ "transcript_id": tid })))
}

/// GET /call/{room_id}/transcript/active
/// Whether a transcription session is already open for this call. The
/// TranscriptStarted broadcast only reaches members present when it fired, so a
/// client that joins the call afterwards calls this to adopt the open session
/// and auto-start its own capture (so one person's Transcribe covers late
/// joiners too). Participant-gated; `{transcript_id: null}` when nothing is open.
pub async fn active(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(room_id): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let room = fetch_call_room(&state, room_id).await?;
    require_participant(&state, &user, &room).await?;
    // with transcription off, a still-open session is not adopted, so
    // a late joiner never starts capture the capture routes would refuse.
    let tid = if feature_flags::rollout(&state, &feature_flags::TRANSCRIPTION)
        .await
        .is_on()
    {
        db::transcripts::open_session_for_room(&state.chat, room_id)
            .await?
            .map(|s| s.id)
    } else {
        None
    };
    // tell a late joiner whether the server-side transcription agent is
    // already covering this room, so it adopts the session without also starting
    // its own per-client capture (which would double every speaker to whisper).
    let agent_active = state.hub.transcript_agent_active(room_id);
    Ok(Json(
        json!({ "transcript_id": tid, "agent_active": agent_active }),
    ))
}

#[derive(Deserialize)]
pub struct SegmentForm {
    pub text: String,
}

/// POST /call/transcript/{id}/segment
/// Append one finalized speech result and fan it out as a live caption.
pub async fn segment(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(transcript_id): Path<i64>,
    Form(SegmentForm { text }): Form<SegmentForm>,
) -> Result<Html, AppError> {
    require_transcription_on(&state).await?;
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    require_participant(&state, &user, &room).await?;
    // A late segment after the session closed is benign - drop it silently so
    // the client never has to special-case the end race.
    if session.status != "active" {
        return Ok(Html(String::new()));
    }
    // Browser Web Speech path: text only, no engine timings (duration 0 -> the
    // export uses its synthetic cue length for these). browser output is
    // a live caption; it feeds the stored record only when no agent covers the
    // room (see `Origin`).
    record_and_broadcast(
        &state,
        &room,
        transcript_id,
        &user,
        &text,
        0,
        Origin::Browser,
    )
    .await?;
    Ok(Html(String::new()))
}

/// POST /call/transcript/{id}/audio
/// Phase 3: server-side STT. Accepts one short audio clip (raw body, the
/// browser's MediaRecorder webm/opus), forwards it to the operator's configured
/// STT endpoint, and records the returned text as a segment + live caption -
/// same persistence/broadcast path as `segment`, just a different producer.
/// Gated to participants; 400 when server STT is not configured.
pub async fn audio(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(transcript_id): Path<i64>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<Html, AppError> {
    require_transcription_on(&state).await?;
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    require_participant(&state, &user, &room).await?;
    let Some(stt) = state.stt_client.clone() else {
        return Err(AppError::BadRequest(
            "server-side transcription is not configured".into(),
        ));
    };
    // Late clip after the session closed, or an empty body: drop silently.
    if session.status != "active" || body.is_empty() {
        return Ok(Html(String::new()));
    }
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("audio/webm")
        .to_string();
    // hint the engine with the speaker's preferred locale (the clip is
    // this user's own mic). Rooms carry no locale, so the user's is the signal;
    // None lets the engine autodetect.
    //
    // `ingest_clip` retries transient failures and answers non-2xx on
    // exhaustion so the client can show a caption-failed indicator; the clip is
    // still dropped (a call caption is live text, nothing useful to replay), and
    // the capture loop recovers on the next clip. the STT call + load
    // caps + record/broadcast are shared with the server-capture `agent_clip`
    // path via `ingest_clip`.
    let req = crate::stt::SttRequest::new(body.to_vec(), content_type)
        .with_language(user.locale.as_deref())
        .with_timeout_secs(crate::stt::LIVE_CLIP_TIMEOUT_SECS);
    // an own-mic browser clip is a live caption; `Origin::Browser` keeps
    // it out of the stored record while a server agent is covering the room.
    ingest_clip(
        &state,
        &room,
        transcript_id,
        &user,
        stt.as_ref(),
        req,
        Origin::Browser,
        None,
    )
    .await?;
    Ok(Html(String::new()))
}

/// POST /call/transcript/{id}/agent-clip
/// ( stage 1): the trusted server-capture ingest. A sidecar
/// transcription agent (see the design) subscribes to each SFU
/// participant's audio track and POSTs per-track clips here, attributed to the
/// track's participant - not to the caller. This is a service-to-service route:
/// it carries no session, authenticates on a shared bearer token, and is inert
/// (404) when that token is unset, so the whole path is dark by default.
pub async fn agent_clip(
    State(state): State<AppState>,
    Path(transcript_id): Path<i64>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Html, AppError> {
    // Trust boundary. No configured token means the feature is off, so answer as
    // if the route did not exist rather than advertise an unconfigured surface.
    let Some(configured) = transcribe_agent_token() else {
        return Err(AppError::NotFound);
    };
    if !agent_token_ok(Some(&configured), bearer(&headers)) {
        return Err(AppError::Unauthorized);
    }
    require_transcription_on(&state).await?;
    // The speaker is the track's LiveKit participant (identity == user id),
    // carried explicitly by the agent.
    let speaker_id = headers
        .get("x-speaker-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("missing X-Speaker-Id".into()))?;
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    // Defense in depth against a leaked token: resolve the speaker and require
    // that they are a live participant of THIS transcript's room, so a
    // compromised agent cannot forge words from an arbitrary user or room.
    let speaker: User = db::auth::find_user_by_id(&state.auth, speaker_id)
        .await?
        .ok_or(AppError::Forbidden)?
        .into();
    require_participant(&state, &speaker, &room).await?;
    let Some(stt) = state.stt_client.clone() else {
        return Err(AppError::BadRequest(
            "server-side transcription is not configured".into(),
        ));
    };
    // Late clip after the session closed, or an empty body: drop silently.
    if session.status != "active" || body.is_empty() {
        return Ok(Html(String::new()));
    }
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("audio/webm")
        .to_string();
    // (F-N1): the agent has no per-track language to send (it never sent
    // X-Language, so this handler no longer reads it); the speaker's own
    // preferred locale is the only source, mirroring the browser path's
    // fallback.
    let language = speaker.locale.as_deref();
    // the agent measures each clip's real wall-clock duration sample by
    // sample and sends it as X-Duration-Secs. That is a fallback under the
    // engine's own segment timings (see `ingest_clip`), not a replacement,
    // because it includes leading/trailing silence the engine's timings would
    // have excluded. Anything that does not parse as a finite, positive number
    // of seconds is dropped rather than failing the request.
    let fallback_duration_ms = headers
        .get("x-duration-secs")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs > 0.0)
        .map(|secs| (secs * 1000.0).round() as i64);
    let req = crate::stt::SttRequest::new(body.to_vec(), content_type)
        .with_language(language)
        .with_timeout_secs(crate::stt::LIVE_CLIP_TIMEOUT_SECS);
    // the server-capture agent is the transcript of record.
    ingest_clip(
        &state,
        &room,
        transcript_id,
        &speaker,
        stt.as_ref(),
        req,
        Origin::Agent,
        fallback_duration_ms,
    )
    .await?;
    Ok(Html(String::new()))
}

/// POST /call/transcript/{id}/end
/// Close the session (idempotent), notify both members, and post the linked
/// "transcript saved" notice exactly once.
pub async fn end(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(transcript_id): Path<i64>,
) -> Result<Html, AppError> {
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    require_participant(&state, &user, &room).await?;
    finalize(&state, &room, transcript_id).await;
    Ok(Html(String::new()))
}

/// Shared close path used by both the explicit /end and the WS-disconnect
/// backstop. `end_session` only transitions once, so the notice + end broadcast
/// fire exactly once even if both race.
async fn finalize(state: &AppState, room: &Room, transcript_id: i64) {
    let transitioned = db::transcripts::end_session(&state.chat, transcript_id)
        .await
        .unwrap_or(false);
    // the session is closing, so any transcription-agent marker for this
    // room is stale. Clear it before the end broadcast so a later session in the
    // same room starts from a clean (no-agent) state.
    state.hub.clear_transcript_agent(room.id);
    // also drop this session's open-transcript marker (only if it is
    // still the one on record; a later session's marker is left alone), so a
    // dispatch confirmation for THIS session that resolves after this point is
    // guaranteed to see it is stale.
    state.hub.clear_open_transcript(room.id, transcript_id);
    // drop this session's cached speaker labels along with it.
    state.hub.clear_speaker_labels(transcript_id);
    broadcast_to_members(state, room, |to| ChatEvent::TranscriptEnded {
        room_id: room.id,
        to_user_id: to,
        transcript_id,
    })
    .await;
    if transitioned {
        post_saved_message(state, room, transcript_id).await;
    }
}

/// Phase 2 backstop: when a voice channel empties, finalize every
/// session still open for it (save + post the notice) - the equivalent of the
/// per-user disconnect backstop for the shared-channel case. loops
/// over every active row rather than only the newest, so a pre-migration
/// duplicate (or any other path that left more than one active row) is fully
/// closed out instead of leaving a stale one behind.
pub async fn finalize_open_for_room(state: &AppState, room_id: i64) {
    let Ok(sessions) = db::transcripts::open_sessions_for_room(&state.chat, room_id).await else {
        return;
    };
    if sessions.is_empty() {
        return;
    }
    let Ok(room) = fetch_call_room(state, room_id).await else {
        return;
    };
    for session in sessions {
        finalize(state, &room, session.id).await;
    }
}

/// end the call a departure emptied, by id, and finalize the room's
/// transcripts only if that call was still open. A rejoin's `voice_calls::open`
/// supersedes it first otherwise, and any live session belongs to the new call.
pub async fn close_call_and_finalize(state: &AppState, room_id: i64, call_id: i64) {
    match db::voice_calls::close(&state.chat, room_id, Some(call_id)).await {
        Ok(true) => finalize_open_for_room(state, room_id).await,
        Ok(false) => {}
        Err(e) => tracing::warn!(room_id, call_id, error = %e, "voice call close failed"),
    }
}

/// backstop: a hard WS drop never sends /end, so close any session the
/// dropped user started and finalize it (mirrors the remote-control
/// backstop). Called from the WS disconnect cleanup.
pub async fn finalize_open_for_user(state: &AppState, user_id: &str) {
    let closed = db::transcripts::end_open_sessions_started_by(&state.chat, user_id)
        .await
        .unwrap_or_default();
    for tid in closed {
        if let Ok(Some(session)) = db::transcripts::get(&state.chat, tid).await {
            if let Ok(Some(room)) = db::chat::get_room(&state.chat, session.room_id).await {
                // end_session already transitioned (it's in `closed`), so just
                // broadcast end + post the notice. also clear any
                // agent marker, mirroring finalize(). same for the
                // cached speaker labels.
                state.hub.clear_transcript_agent(room.id);
                state.hub.clear_open_transcript(room.id, tid);
                state.hub.clear_speaker_labels(tid);
                broadcast_to_members(state, &room, |to| ChatEvent::TranscriptEnded {
                    room_id: room.id,
                    to_user_id: to,
                    transcript_id: tid,
                })
                .await;
                post_saved_message(state, &room, tid).await;
            }
        }
    }
}

/// Insert + broadcast the "transcript saved" system message linking to the
/// saved transcript (mirrors `post_call_started_message`).
async fn post_saved_message(state: &AppState, room: &Room, transcript_id: i64) {
    // Author the system row as whoever started the session (a real user id, so
    // avatar/name resolution behaves), defaulting to the room if unknown.
    let author_id = match db::transcripts::get(&state.chat, transcript_id).await {
        Ok(Some(t)) => t.started_by,
        _ => return,
    };
    let body = format!("[\u{1F4DD} Call transcript saved](/transcripts/{transcript_id})");
    let new_id =
        match db::chat::insert_system_message(&state.chat, room.id, &author_id, &body).await {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(error = %e, "failed to insert transcript-saved message");
                return;
            }
        };
    // Author label is cosmetic for a system row; use the saved id's room. Build
    // the broadcast message the same way the call-started notice does.
    let raw = match db::chat::get_message(&state.chat, new_id).await {
        Ok(Some(r)) => r,
        _ => return,
    };
    let author_name = label_for(state, &raw.user_id).await;
    let message = crate::models::Message {
        id: raw.id,
        room_id: raw.room_id,
        user_id: raw.user_id,
        author_name,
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
            tracing::warn!(error = %e, message_id = message.id, "failed to resolve render context for transcript-saved message");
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
        tracing::warn!(error = %e, "failed to broadcast transcript-saved message");
    }
}

/// GET /transcripts
/// the archive of every transcript the viewer can access (DM calls +
/// voice channels they belong to), newest first. Each candidate is gated with
/// the same `is_room_accessible` check the single-transcript page uses, so no
/// transcript from a room the viewer cannot see is ever listed.
/// build the visible archive rows for `user`, honoring the search query
/// (matches the resolved title / date / transcript content) and the hide-empty
/// filter. Each candidate is gated with the same `is_room_accessible` check the
/// single-transcript page uses, so no transcript from a room the viewer cannot
/// see is ever listed. `can_delete` follows the rule: the starter or a
/// site admin.
async fn build_index_rows(
    state: &AppState,
    user: &User,
    query: &str,
    hide_empty: bool,
) -> Result<Vec<TranscriptIndexRow>, AppError> {
    const SCAN: i64 = 300;
    const SHOW: usize = 100;
    let is_admin = user.role == "admin";
    let q_lower = query.to_lowercase();
    // Content-match ids ( SQL search), so a query also matches transcript
    // body text - not just the title/date we resolve below.
    let content_ids: std::collections::HashSet<i64> = if query.is_empty() {
        std::collections::HashSet::new()
    } else {
        db::transcripts::list_recent(&state.chat, Some(query), SCAN)
            .await?
            .into_iter()
            .map(|r| r.id)
            .collect()
    };
    let candidates = db::transcripts::list_recent(&state.chat, None, SCAN).await?;

    // Resolve every DM candidate's peer (the other member) and that peer's label
    // in one bulk query each, rather than a per-row member + auth lookup. The
    // membership lookup matches `list_room_member_ids`, so it still headlines the
    // peer for an admin viewing a DM they are not a member of.
    let dm_room_ids: Vec<i64> = candidates
        .iter()
        .filter(|c| c.room_type == "dm" && !(hide_empty && c.segment_count == 0))
        .map(|c| c.room_id)
        .collect();
    let members_by_room = db::chat::member_ids_for_rooms(&state.chat, &dm_room_ids).await?;
    let peer_by_room: std::collections::HashMap<i64, &str> = members_by_room
        .iter()
        .filter_map(|(room_id, members)| {
            members
                .iter()
                .find(|m| *m != &user.id)
                .map(|pid| (*room_id, pid.as_str()))
        })
        .collect();
    let peer_ids: Vec<&str> = peer_by_room.values().copied().collect();
    let peer_labels = db::auth::display_names_for_ids(&state.auth, &peer_ids).await?;

    let mut rows: Vec<TranscriptIndexRow> = Vec::new();
    for c in candidates {
        if rows.len() >= SHOW {
            break;
        }
        if hide_empty && c.segment_count == 0 {
            continue;
        }
        if !db::chat::is_room_accessible(&state.chat, c.room_id, &user.id, is_admin).await? {
            continue;
        }
        // DM: headline the peer (the other member); voice: the channel name.
        let is_dm = c.room_type == "dm";
        let (title, kind_label) = if is_dm {
            let title = match peer_by_room.get(&c.room_id) {
                Some(pid) => peer_labels
                    .get(*pid)
                    .map(|(username, dname)| {
                        dname
                            .clone()
                            .filter(|d| !d.is_empty())
                            .unwrap_or_else(|| username.clone())
                    })
                    .unwrap_or_else(|| (*pid).to_string()),
                None => crate::i18n::translate_current("transcript-kind-dm"),
            };
            (title, crate::i18n::translate_current("transcript-kind-dm"))
        } else {
            let name = if c.room_name.trim().is_empty() {
                crate::i18n::translate_current("transcript-kind-voice")
            } else {
                c.room_name.clone()
            };
            (
                name,
                crate::i18n::translate_current("transcript-kind-voice"),
            )
        };
        // a query matches the resolved title, the date, or the content.
        if !query.is_empty()
            && !title.to_lowercase().contains(&q_lower)
            && !c.started_at.to_lowercase().contains(&q_lower)
            && !content_ids.contains(&c.id)
        {
            continue;
        }
        // only the starter or a site admin may delete a shared record.
        let can_delete = is_admin || can_delete_transcript(&state.chat, c.id, &user.id).await;
        rows.push(TranscriptIndexRow {
            id: c.id,
            title,
            kind_label,
            is_dm,
            started_at: display_dt(&c.started_at),
            ended: c.status != "active",
            segment_count: c.segment_count,
            can_delete,
        });
    }
    Ok(rows)
}

/// the destructive-delete predicate beyond view access - the user who
/// started the transcript (or, at the call site, a site admin) may delete it.
async fn can_delete_transcript(chat: &sqlx::SqlitePool, id: i64, user_id: &str) -> bool {
    matches!(db::transcripts::get(chat, id).await, Ok(Some(t)) if t.started_by == user_id)
}

pub async fn index(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    headers: HeaderMap,
    Query(IndexQuery { q, hide_empty }): Query<IndexQuery>,
) -> Result<Html, AppError> {
    let query = q.unwrap_or_default().trim().to_string();
    let hide_empty = hide_empty.is_some();
    let rows = build_index_rows(&state, &user, &query, hide_empty).await?;

    // htmx search / filter swaps just the list body. a boosted
    // navigation to this page (and a history restore of it) is an htmx request
    // too, and needs the whole page.
    if super::wants_fragment(&headers) {
        return html(&TranscriptListBody {
            rows,
            query,
            hide_empty,
        });
    }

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

    html(&TranscriptIndexPage {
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
        rows,
        query,
        hide_empty,
    })
}

/// DELETE /transcripts/{id}. Removes a saved transcript (+ its segments).
/// Authz: the same read-access gate (`require_access`) AND the destructive rule -
/// only the user who started it, or a site admin, may delete a shared record.
/// Returns an empty body (htmx swaps the row out) plus an out-of-band toast.
pub async fn delete_transcript(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(transcript_id): Path<i64>,
) -> Result<Response, AppError> {
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    require_access(&state, &user, &room).await?;
    if user.role != "admin" && session.started_by != user.id {
        return Err(AppError::Forbidden);
    }
    db::transcripts::delete(&state.chat, transcript_id).await?;
    let toast = html(&ToastOob {
        ok: true,
        message: crate::i18n::translate_current("transcript-deleted"),
    })?;
    Ok(toast.into_response())
}

/// DELETE /transcripts - bulk-delete the viewer's empty (0-line)
/// transcripts. Only rows the viewer may delete (started, or admin) and can
/// access are removed. Returns the re-rendered list body + a toast with the count.
pub async fn delete_empty(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(IndexQuery { q, hide_empty }): Query<IndexQuery>,
) -> Result<Html, AppError> {
    let is_admin = user.role == "admin";
    let mut deleted = 0i64;
    for c in db::transcripts::list_recent(&state.chat, None, 300).await? {
        if c.segment_count != 0 || c.status == "active" {
            continue;
        }
        if !db::chat::is_room_accessible(&state.chat, c.room_id, &user.id, is_admin).await? {
            continue;
        }
        let owner = matches!(db::transcripts::get(&state.chat, c.id).await, Ok(Some(t)) if t.started_by == user.id);
        if !is_admin && !owner {
            continue;
        }
        if db::transcripts::delete(&state.chat, c.id).await? {
            deleted += 1;
        }
    }
    // Re-render the (now-trimmed) list under the current search/filter, plus a
    // toast reporting how many were removed.
    let query = q.unwrap_or_default().trim().to_string();
    let hide_empty = hide_empty.is_some();
    let rows = build_index_rows(&state, &user, &query, hide_empty).await?;
    let body = html(&TranscriptListBody {
        rows,
        query,
        hide_empty,
    })?;
    let toast = html(&ToastOob {
        ok: true,
        message: crate::i18n::translate_current("transcript-deleted-n")
            .replace("%count%", &deleted.to_string()),
    })?;
    Ok(Html(format!("{}{}", body.0, toast.0)))
}

/// GET /transcripts/{id}
/// The saved transcript page, gated to DM members.
pub async fn show(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(transcript_id): Path<i64>,
) -> Result<Html, AppError> {
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    require_access(&state, &user, &room).await?;
    let segments = db::transcripts::list_segments(&state.chat, transcript_id).await?;

    let mut names: HashMap<String, String> = HashMap::new();
    let mut lines = Vec::with_capacity(segments.len());
    for s in segments {
        let speaker_name = match names.get(&s.user_id) {
            Some(n) => n.clone(),
            None => {
                let n = label_for(&state, &s.user_id).await;
                names.insert(s.user_id.clone(), n.clone());
                n
            }
        };
        lines.push(TranscriptLine {
            speaker_name,
            text: s.text,
            spoken_at: display_dt(&s.spoken_at),
        });
    }

    // render the cached summary markdown (if any) to HTML.
    let summary_html = session
        .summary
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|md| crate::views::markdown::render(md, &[], &[]));
    // offer the "Create follow-up tasks" button only when the summary
    // has parseable action items.
    let has_action_items = session
        .summary
        .as_deref()
        .map(|md| !super::followups::parse_action_items(md).is_empty())
        .unwrap_or(false);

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

    // audience-scoped AI gate for the transcript "Summarize" action.
    let ai_flag_on = super::ai_gate::flag_on(&state).await;
    let ai_allowed = super::ai_gate::allowed_in_room(&state, room.id, &user).await?;
    let ai_llm = ai_flag_on && state.llm_available() && ai_allowed;
    // the "Proposed issues" panel. Review is scoped by the AI gate (it
    // uses the LLM); filing additionally needs the staff set. inlined
    // from `youtrack::can_review`/`can_file` to reuse `ai_allowed` and the single
    // `flag_on` read below instead of each re-running its own `allowed_in_room`/
    // `flag_on` chain.
    let youtrack_flag = crate::youtrack::flag_on(&state).await;
    let youtrack_can_review = youtrack_flag && ai_allowed;
    let youtrack_can_file =
        youtrack_flag && super::ai_gate::privileged_in_room(&state, room.id, &user).await?;
    let youtrack_proposals = if youtrack_can_review {
        let base = crate::youtrack::load_config(&state)
            .await
            .map(|c| c.base_url);
        build_proposal_views(
            db::transcript_proposals::list_for_transcript(&state.chat, transcript_id).await?,
            base.as_deref(),
        )
    } else {
        Vec::new()
    };
    html(&TranscriptPage {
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
        transcript_id,
        room_name: room.name,
        started_at: display_dt(&session.started_at),
        ended: session.status != "active",
        lines,
        llm_available: ai_llm,
        llm_teaser: !state.llm_available() && user.role == "admin",
        summary_html,
        has_action_items,
        youtrack_can_review,
        youtrack_can_file,
        youtrack_proposals,
    })
}

/// map stored proposal rows to the review-panel view. `dismissed` rows
/// are hidden; `filed` rows carry their issue link when the base URL is known.
fn build_proposal_views(
    rows: Vec<db::transcript_proposals::IssueProposal>,
    base_url: Option<&str>,
) -> Vec<ProposalView> {
    rows.into_iter()
        .filter(|r| r.status != "dismissed")
        .map(|r| {
            let filed = r.status == "filed";
            let issue_url = match (r.youtrack_issue_id.as_deref(), base_url) {
                (Some(key), Some(base)) => Some(crate::youtrack::issue_url(base, key)),
                _ => None,
            };
            ProposalView {
                id: r.id,
                summary: r.summary,
                assignee_name: r.assignee_name,
                source_lines: r.source_lines,
                filed,
                youtrack_issue_id: r.youtrack_issue_id,
                issue_url,
                error: None,
            }
        })
        .collect()
}

/// POST /transcripts/{id}/propose-issues
/// ask the LLM for issue proposals (summary, assignee, source lines)
/// from the transcript and store them. Gated like the summary (room member +
/// AI gate) plus the YouTrack-issues flag. Returns the review-panel fragment.
pub async fn propose_issues(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(transcript_id): Path<i64>,
) -> Result<Html, AppError> {
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    require_access(&state, &user, &room).await?;
    let youtrack_flag_on = crate::youtrack::flag_on(&state).await;
    if !youtrack_flag_on {
        return Err(AppError::Forbidden);
    }
    // Review uses the LLM, so it is scoped by the AI gate (flag + room toggle +
    // audience). 403 for an out-of-audience member or an AI-off room.
    super::ai_gate::require_llm_in_room(&state, room.id, &user).await?;
    let Some(llm) = state.llm_client.clone() else {
        return Err(AppError::BadRequest(
            "transcript summarization is not configured".into(),
        ));
    };
    let text = build_transcript_prompt_text(&state, transcript_id).await?;
    if text.trim().is_empty() {
        return Err(AppError::BadRequest("transcript is empty".into()));
    }
    let raw = match llm
        .complete_guarded(crate::youtrack::PROPOSE_SYSTEM, &text)
        .await
    {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "transcript issue proposal failed");
            return Err(AppError::BadRequest("issue proposal failed".into()));
        }
    };
    let proposals = crate::youtrack::parse_proposals(&raw);
    db::transcript_proposals::replace_unfiled(&state.chat, transcript_id, &proposals).await?;

    let base = crate::youtrack::load_config(&state)
        .await
        .map(|c| c.base_url);
    let rows = db::transcript_proposals::list_for_transcript(&state.chat, transcript_id).await?;
    // reuse the `youtrack_flag_on` already read above instead of
    // `can_file` re-reading it.
    let can_file =
        youtrack_flag_on && super::ai_gate::privileged_in_room(&state, room.id, &user).await?;
    html(&IssueProposalsFragment {
        transcript_id,
        proposals: build_proposal_views(rows, base.as_deref()),
        can_file,
    })
}

/// POST /transcripts/{id}/file-issues
/// create YouTrack issues for the accepted proposals in one step.
/// Gated by the flag AND the staff set (403 otherwise). Per-row: an API failure
/// leaves that row `proposed` with its error shown; a row already filed is
/// skipped (idempotent). The form carries `accept_{id}` checkboxes plus the
/// edited `summary_{id}` / `assignee_{id}` for each.
pub async fn file_issues(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(transcript_id): Path<i64>,
    Form(fields): Form<HashMap<String, String>>,
) -> Result<Html, AppError> {
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    require_access(&state, &user, &room).await?;
    let youtrack_flag_on = crate::youtrack::flag_on(&state).await;
    if !youtrack_flag_on {
        return Err(AppError::Forbidden);
    }
    // inlined from `youtrack::require_file`/`can_file` to reuse
    // `youtrack_flag_on` and share this single `privileged_in_room` read with
    // the fragment's `can_file` below instead of each re-reading both.
    let can_file =
        youtrack_flag_on && super::ai_gate::privileged_in_room(&state, room.id, &user).await?;
    if !can_file {
        return Err(AppError::Forbidden);
    }
    let Some(cfg) = crate::youtrack::load_config(&state).await else {
        return Err(AppError::BadRequest("YouTrack is not configured".into()));
    };

    let accepted_ids: Vec<i64> = fields
        .keys()
        .filter_map(|k| k.strip_prefix("accept_"))
        .filter_map(|id| id.parse::<i64>().ok())
        .collect();

    let mut errors: HashMap<i64, String> = HashMap::new();
    for id in accepted_ids {
        let Some(row) = db::transcript_proposals::get(&state.chat, id).await? else {
            continue;
        };
        // Only this transcript's still-proposed rows are fileable.
        if row.transcript_id != transcript_id || row.status != "proposed" {
            continue;
        }
        // Claim the row BEFORE the external POST so two concurrent filers of the
        // same proposal cannot both create an issue (review #1). A lost claim
        // means another request is already filing it; skip.
        if !db::transcript_proposals::claim_for_filing(&state.chat, id).await? {
            continue;
        }
        // Cap the edited summary like the generated one so an over-long override
        // cannot be filed verbatim (review #4).
        let summary: String = fields
            .get(&format!("summary_{id}"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(row.summary.as_str())
            .chars()
            .take(500)
            .collect();
        let assignee_login = fields
            .get(&format!("assignee_{id}"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let description = build_issue_description(&row, &state.base_url, transcript_id);
        let issue = crate::youtrack::NewIssue {
            summary: &summary,
            description: &description,
            assignee_login: assignee_login.as_deref(),
        };
        match crate::youtrack::create_issue(&cfg, &issue).await {
            Ok(key) => {
                db::transcript_proposals::finalize_filed(&state.chat, id, &key, &user.id).await?;
                db::moderation::log_mod_action(
                    &state.chat,
                    "youtrack_issue_filed",
                    "",
                    &user.id,
                    Some(&format!("transcript={transcript_id} issue={key}")),
                    Some(room.id),
                    None,
                )
                .await?;
            }
            Err(e) => {
                // Release the claim so the row can be retried; Display is
                // token-safe by construction.
                db::transcript_proposals::release_claim(&state.chat, id).await?;
                tracing::warn!(error = %e, proposal_id = id, "youtrack issue filing failed");
                errors.insert(id, e.to_string());
            }
        }
    }

    let rows = db::transcript_proposals::list_for_transcript(&state.chat, transcript_id).await?;
    let mut proposals = build_proposal_views(rows, Some(&cfg.base_url));
    for p in proposals.iter_mut() {
        if let Some(err) = errors.get(&p.id) {
            p.error = Some(err.clone());
        }
    }
    html(&IssueProposalsFragment {
        transcript_id,
        proposals,
        can_file,
    })
}

/// The YouTrack issue description for a filed proposal: the source lines, the
/// proposed (plain-text) assignee, and a pointer back to the transcript.
fn build_issue_description(
    row: &db::transcript_proposals::IssueProposal,
    base_url: &str,
    transcript_id: i64,
) -> String {
    let assignee = row.assignee_name.as_deref().unwrap_or("(unspecified)");
    let link = format!(
        "{}/transcripts/{transcript_id}",
        base_url.trim_end_matches('/')
    );
    format!(
        "Filed from a Let's Chat call transcript.\n\nProposed assignee: {assignee}\n\nSource lines:\n{}\n\nTranscript: {link}",
        row.source_lines
    )
}

/// assemble the `Speaker: text` transcript prompt for the model, bounded
/// so the prompt stays a reasonable size. Shared by the on-demand summary handler
/// and the per-viewer "what did I miss" brief.
async fn build_transcript_prompt_text(
    state: &AppState,
    transcript_id: i64,
) -> Result<String, AppError> {
    const MAX_PROMPT_CHARS: usize = 48_000;
    let segments = db::transcripts::list_segments(&state.chat, transcript_id).await?;
    // Resolve a display name per distinct speaker, preserving first-appearance
    // order. a leading `Participants:` roster gives the model the exact
    // name set to attribute decisions + action items against.
    let mut names: HashMap<String, String> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for s in &segments {
        if !names.contains_key(&s.user_id) {
            names.insert(s.user_id.clone(), label_for(state, &s.user_id).await);
            order.push(s.user_id.clone());
        }
    }
    let mut text = String::new();
    if !order.is_empty() {
        let roster: Vec<&str> = order.iter().map(|id| names[id].as_str()).collect();
        text.push_str("Participants: ");
        text.push_str(&roster.join(", "));
        text.push_str("\n\n");
    }
    for s in &segments {
        text.push_str(&names[&s.user_id]);
        text.push_str(": ");
        text.push_str(&s.text);
        text.push('\n');
        if text.len() >= MAX_PROMPT_CHARS {
            break;
        }
    }
    Ok(text)
}

/// POST /transcripts/{id}/summary
/// generate (or regenerate) the transcript's LLM summary, store it, and
/// return the rendered summary fragment. Gated like the transcript page; 400
/// when no LLM endpoint is configured.
pub async fn summary(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(transcript_id): Path<i64>,
) -> Result<Html, AppError> {
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    require_access(&state, &user, &room).await?;
    // runtime flag + role gate (403 for unprivileged/flag-off).
    super::ai_gate::require_llm_in_room(&state, room.id, &user).await?;
    let Some(llm) = state.llm_client.clone() else {
        return Err(AppError::BadRequest(
            "transcript summarization is not configured".into(),
        ));
    };

    let text = build_transcript_prompt_text(&state, transcript_id).await?;
    if text.trim().is_empty() {
        return Err(AppError::BadRequest("transcript is empty".into()));
    }

    let md = match llm.summarize(&text).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "transcript summarization failed");
            return Err(AppError::BadRequest("summarization failed".into()));
        }
    };
    db::transcripts::set_summary(&state.chat, transcript_id, &md).await?;
    let summary_html = crate::views::markdown::render(&md, &[], &[]);
    let has_action_items = !super::followups::parse_action_items(&md).is_empty();
    html(&crate::views::transcripts::TranscriptSummaryFragment {
        transcript_id,
        summary_html,
        has_action_items,
    })
}

/// the personal-brief system prompt. Frames the transcript as data and
/// asks for a short, second-person brief of only what concerns the named viewer.
const BRIEF_SYSTEM: &str = "You brief one participant on a call they may have missed or joined \
late. You are given the call transcript (each line is 'Name: what they said', led by a \
'Participants:' line) and, above it, the NAME of the person to brief. Address that person directly \
as 'you' and tell them only what matters to them: decisions that were made, any action items, \
requests, or questions directed at them, and anything that mentioned or concerns them. Be concise - \
a few short bullets. If nothing in the call specifically concerns them, say so plainly in one line \
and give a one-sentence gist of the call. Use only what is in the transcript; never invent people, \
names, or details.";

/// POST /transcripts/{id}/brief
/// a per-viewer "what did I miss" brief - decisions, action items aimed
/// at the viewer, and anything that mentioned or concerns them. Gated like the
/// summary page (any member can read it). Personalized to the viewer, so unlike
/// the shared summary it is NOT cached: it is per-viewer and cheap to regenerate,
/// the same posture as the chat catch-me-up.
pub async fn brief(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(transcript_id): Path<i64>,
) -> Result<Html, AppError> {
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    require_access(&state, &user, &room).await?;
    // runtime flag + role gate (403 for unprivileged/flag-off).
    super::ai_gate::require_llm_in_room(&state, room.id, &user).await?;
    let Some(llm) = state.llm_client.clone() else {
        return Err(AppError::BadRequest(
            "transcript summarization is not configured".into(),
        ));
    };

    let text = build_transcript_prompt_text(&state, transcript_id).await?;
    if text.trim().is_empty() {
        return Err(AppError::BadRequest("transcript is empty".into()));
    }
    // The viewer's name is DATA (the guardrail keeps it from being treated as an
    // instruction), so the model knows who "you" refers to.
    let name = label_for(&state, &user.id).await;
    let user_content = format!("Person to brief: {name}\n\n{text}");
    let md = match llm.complete_guarded(BRIEF_SYSTEM, &user_content).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "transcript brief failed");
            return Err(AppError::BadRequest("brief failed".into()));
        }
    };
    let brief_html = crate::views::markdown::render(&md, &[], &[]);
    html(&crate::views::transcripts::TranscriptBriefFragment {
        transcript_id,
        brief_html,
    })
}

/// POST /transcripts/{id}/follow-ups
/// turn the transcript summary's "## Action items" into a trackable
/// checklist posted to the call's room. Gated like the summary; 400 when the
/// summary has no action items yet. Returns a small confirmation fragment.
pub async fn create_followups(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(transcript_id): Path<i64>,
) -> Result<Html, AppError> {
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    require_access(&state, &user, &room).await?;

    let items = super::followups::parse_action_items(session.summary.as_deref().unwrap_or(""));
    if items.is_empty() {
        return Err(AppError::BadRequest(
            "this transcript has no action items to turn into tasks".into(),
        ));
    }
    let title = crate::i18n::translate_current("followup-card-title");
    let message_id = db::followups::create(
        &state.chat,
        room.id,
        &user.id,
        &title,
        Some(transcript_id),
        &items,
    )
    .await?;
    super::room::finalize_message_send(&state, &room, &user, message_id, &title, None).await?;
    html(&crate::views::transcripts::FollowUpsCreatedFragment {})
}

#[derive(Deserialize)]
pub struct IndexQuery {
    #[serde(default)]
    pub q: Option<String>,
    /// present ("1") to hide 0-line transcripts.
    #[serde(default)]
    pub hide_empty: Option<String>,
}

#[derive(Deserialize)]
pub struct ExportQuery {
    #[serde(default)]
    pub format: Option<String>,
    /// present ("1") to export the RAW, uncorrected recognition instead
    /// of the AI-corrected display text - the preserved record is retrievable.
    #[serde(default)]
    pub raw: Option<String>,
}

/// Parse a stored transcript timestamp. writes millisecond precision
/// ("%Y-%m-%d %H:%M:%S%.f"); the whole-second `datetime('now')` form is kept as
/// a fallback so rows written before that still export.
fn parse_dt(s: &str) -> Option<chrono::NaiveDateTime> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S"))
        .ok()
}

/// the timestamp as shown to a human - the stored value without its
/// sub-second fraction, which is precision for the cue maths, not for the page.
fn display_dt(s: &str) -> String {
    match s.split_once('.') {
        Some((secs, _frac)) => secs.to_string(),
        None => s.to_string(),
    }
}

/// Seconds -> "HH:MM:SS".
fn fmt_clock(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    format!(
        "{:02}:{:02}:{:02}",
        total / 3600,
        (total % 3600) / 60,
        total % 60
    )
}

/// Seconds -> WebVTT "HH:MM:SS.mmm".
fn fmt_vtt(secs: f64) -> String {
    let s = secs.max(0.0);
    let total = s as u64;
    let ms = ((s - total as f64) * 1000.0).round() as u64;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        total / 3600,
        (total % 3600) / 60,
        total % 60,
        ms
    )
}

/// GET /transcripts/{id}/export?format=txt|vtt
/// download a saved transcript as plain text or WebVTT. Gated like the
/// transcript page; served as an attachment.
pub async fn export(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(transcript_id): Path<i64>,
    Query(ExportQuery { format, raw }): Query<ExportQuery>,
) -> Result<Response, AppError> {
    let session = db::transcripts::get(&state.chat, transcript_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let room = fetch_call_room(&state, session.room_id).await?;
    require_access(&state, &user, &room).await?;
    let want_raw = raw.is_some();
    let segments = db::transcripts::list_segments(&state.chat, transcript_id).await?;

    // Resolve speaker labels (cache) and each segment's offset from the call
    // start, in seconds.
    let start = parse_dt(&session.started_at);
    let mut names: HashMap<String, String> = HashMap::new();
    // (offset_secs, speaker, text, duration_ms) - threads the real
    // per-segment duration through for the VTT cue length.
    let mut lines: Vec<(f64, String, String, i64)> = Vec::with_capacity(segments.len());
    for s in &segments {
        let name = match names.get(&s.user_id) {
            Some(n) => n.clone(),
            None => {
                let n = label_for(&state, &s.user_id).await;
                names.insert(s.user_id.clone(), n.clone());
                n
            }
        };
        let off = match (start, parse_dt(&s.spoken_at)) {
            (Some(a), Some(b)) => (b - a).num_milliseconds().max(0) as f64 / 1000.0,
            // an unparseable timestamp still exports (0.0 keeps the cue
            // ordered) but is NOT silently a real offset - it is a wrong answer
            // presented as a real one, so say so.
            _ => {
                tracing::warn!(
                    transcript_id,
                    segment_id = s.id,
                    started_at = %session.started_at,
                    spoken_at = %s.spoken_at,
                    "unparseable transcript timestamp; exporting this cue at offset 0"
                );
                0.0
            }
        };
        // raw export emits the uncorrected recognition; the default
        // emits the AI-corrected display text.
        let text = if want_raw {
            s.raw().to_string()
        } else {
            s.text.clone()
        };
        lines.push((off, name, text, s.duration_ms));
    }

    let vtt = format.as_deref() == Some("vtt");
    let (body, content_type, ext) = if vtt {
        (build_vtt(&lines), "text/vtt; charset=utf-8", "vtt")
    } else {
        (
            build_txt(&room.name, &display_dt(&session.started_at), &lines),
            "text/plain; charset=utf-8",
            "txt",
        )
    };
    let headers = [
        (axum::http::header::CONTENT_TYPE, content_type.to_string()),
        (
            axum::http::header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"transcript-{transcript_id}.{ext}\""),
        ),
    ];
    Ok((headers, body).into_response())
}

/// Plain-text transcript: a header then `HH:MM:SS  Speaker: text` per line.
fn build_txt(room_name: &str, started_at: &str, lines: &[(f64, String, String, i64)]) -> String {
    let mut out = format!("Call transcript - {room_name} - {started_at}\n\n");
    for (off, speaker, text, _dur) in lines {
        out.push_str(&format!("{}  {}: {}\n", fmt_clock(*off), speaker, text));
    }
    out
}

/// WebVTT transcript. Cue times are forced monotonic (segments can still share
/// an offset, and pre- rows are only second-resolution): each cue starts
/// at `max(real_offset, prev_end)`. Its END is the real spoken duration
/// (from the engine's segment timings) when known, else the pre-
/// synthetic length: the next cue's start, floored to keep the cue non-zero.
/// Either way cues stay valid, ordered, and non-overlapping.
fn build_vtt(lines: &[(f64, String, String, i64)]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    let mut cursor = 0.0_f64;
    for (i, (off, speaker, text, dur_ms)) in lines.iter().enumerate() {
        let start = off.max(cursor);
        // Real duration when the engine gave us one; otherwise fall back to the
        // synthetic "until the next cue" length. Never let the next cue start
        // before this one really ends, so a real duration still can't overlap.
        let end = if *dur_ms > 0 {
            start + (*dur_ms as f64) / 1000.0
        } else {
            let next = lines
                .get(i + 1)
                .map(|(o, _, _, _)| *o)
                .unwrap_or(start + 3.0);
            next.max(start + 2.0)
        };
        cursor = end;
        // Escape the VTT-significant characters in the cue payload.
        let safe = text
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let safe_speaker = speaker
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        out.push_str(&format!(
            "{} --> {}\n<v {}>{}\n\n",
            fmt_vtt(start),
            fmt_vtt(end),
            safe_speaker,
            safe
        ));
    }
    out
}

#[cfg(test)]
mod agent_token_tests {
    use super::{agent_token_ok, ct_eq};

    #[test]
    fn ct_eq_matches_only_identical_bytes() {
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreu"));
        assert!(!ct_eq(b"secret", b"secre")); // length mismatch
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn unconfigured_token_makes_the_gate_inert() {
        // AC(d): with no operator secret, no presented token can pass -
        // the route is dark regardless of what a caller sends.
        assert!(!agent_token_ok(None, Some("anything")));
        assert!(!agent_token_ok(None, None));
        assert!(!agent_token_ok(Some(""), Some("")));
    }

    #[test]
    fn configured_token_accepts_only_the_exact_secret() {
        assert!(agent_token_ok(Some("s3cr3t"), Some("s3cr3t")));
        assert!(!agent_token_ok(Some("s3cr3t"), Some("wrong")));
        assert!(!agent_token_ok(Some("s3cr3t"), None)); // missing bearer
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::{admitted_surface, should_dispatch_agent};
    use crate::livekit::{room_name, Surface};

    #[test]
    fn dispatch_only_with_a_real_surface_and_when_ready() {
        // A resolved surface (Stage or Huddle) with the agent configured -> dispatch.
        assert!(should_dispatch_agent(Some(Surface::Stage), true));
        assert!(should_dispatch_agent(Some(Surface::Huddle), true));
        // No surface (a DM: `require_participant` returns `None`) -> never dispatch.
        assert!(!should_dispatch_agent(None, true));
        // Agent not configured: never dispatch, whatever the surface.
        assert!(!should_dispatch_agent(Some(Surface::Stage), false));
        assert!(!should_dispatch_agent(None, false));
    }

    /// a session opened by a stage speaker resolves the Stage's own
    /// LiveKit room, not the huddle's - the defect this issue closes (the old
    /// gate hardcoded `Surface::Huddle` for every non-DM caller).
    #[test]
    fn stage_speaker_admission_dispatches_into_the_stage_room() {
        let surface = admitted_surface(/* in_mesh */ false, /* is_stage_speaker */ true);
        assert_eq!(surface, Some(Surface::Stage));
        assert_eq!(room_name(surface.unwrap(), 42), "stage-42");
    }

    /// A session opened by a live mesh participant resolves the huddle's room.
    #[test]
    fn mesh_participant_admission_dispatches_into_the_huddle_room() {
        let surface = admitted_surface(/* in_mesh */ true, /* is_stage_speaker */ false);
        assert_eq!(surface, Some(Surface::Huddle));
        assert_eq!(room_name(surface.unwrap(), 42), "huddle-42");
    }

    /// A DM has no SFU surface at all: `require_participant`'s DM branch never
    /// calls `admitted_surface` and always resolves `None`, so dispatch is
    /// skipped outright instead of guessing a room.
    #[test]
    fn dm_has_no_surface_and_dispatches_nothing() {
        assert!(!should_dispatch_agent(None, true));
    }

    /// a room hosting both a Stage and a huddle at once - the surface
    /// follows whichever gate actually admitted the starter, not the room's
    /// shape. Mesh is checked first (it's in-memory), so a starter who is BOTH
    /// a live mesh participant and a stage speaker lands in the huddle they
    /// actually joined.
    #[test]
    fn with_both_rosters_populated_the_surface_follows_the_admitting_gate() {
        assert_eq!(admitted_surface(true, true), Some(Surface::Huddle));
        assert_eq!(admitted_surface(false, true), Some(Surface::Stage));
    }
}

#[cfg(test)]
mod echo_tests {
    use super::is_echo_of;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn exact_repeat_of_another_speaker_is_an_echo() {
        assert!(is_echo_of(
            "Let's ship the transcription fix today.",
            &v(&["let's ship the transcription fix today"])
        ));
    }

    #[test]
    fn case_and_punctuation_do_not_matter() {
        assert!(is_echo_of(
            "LET US SHIP, the fix!",
            &v(&["let us ship the fix"])
        ));
    }

    #[test]
    fn a_fragment_of_what_they_said_is_an_echo() {
        // The bleed-through is a degraded copy: often only the middle of the
        // phrase is recognised.
        assert!(is_echo_of(
            "ship the transcription fix",
            &v(&["okay let us ship the transcription fix today"])
        ));
    }

    #[test]
    fn short_interjections_are_never_dropped() {
        assert!(!is_echo_of("yeah", &v(&["yeah"])));
        assert!(!is_echo_of("ok sure", &v(&["ok sure"])));
    }

    #[test]
    fn saying_more_than_they_did_is_the_speakers_own_words() {
        assert!(!is_echo_of(
            "ship the fix today and then deploy it",
            &v(&["ship the fix today"])
        ));
    }

    #[test]
    fn different_text_is_not_an_echo() {
        assert!(!is_echo_of(
            "what time is the meeting",
            &v(&["let us ship the fix today"])
        ));
        assert!(!is_echo_of("let us ship the fix today", &[]));
    }
}

/// `finalize_open_for_room` is a private route-layer fn (called from
/// `ws.rs`'s room-empty backstop), so it is exercised here directly rather
/// than through the full HTTP + WS stack an external integration test would
/// need to simulate a voice channel emptying.
#[cfg(test)]
mod finalize_open_for_room_tests {
    use super::*;
    use crate::ws::hub::Hub;
    use sqlx::SqlitePool;
    use std::sync::Arc;

    async fn chat_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations/chat")
            .run(&pool)
            .await
            .unwrap();
        pool
    }

    async fn test_state() -> AppState {
        let auth = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations/auth")
            .run(&auth)
            .await
            .unwrap();
        AppState {
            geoip: None,
            login_approval_enabled: false,
            bg: crate::bg::spawn(auth.clone()),
            auth,
            chat: chat_pool().await,
            settings: {
                let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
                sqlx::migrate!("./migrations/settings")
                    .run(&pool)
                    .await
                    .unwrap();
                pool
            },
            hub: Arc::new(Hub::new()),
            asset_version: "test".into(),
            last_seen_ledger: crate::auth::new_last_seen_ledger(),
            activity_ledger: crate::auth::new_last_seen_ledger(),
            secret_key: None,
            vapid: None,
            push_client: Arc::new(crate::push::MockPushClient::default()),
            apns_client: None,
            fcm_client: None,
            mailer: None,
            base_url: "http://localhost:8080".to_string(),
            ice_servers: "[]".to_string(),
            rate_limits: crate::rate_limit::RateLimits::new(),
            bunyip_sso: None,
            stt_client: None,
            llm_client: None,
            embedding_client: None,
        }
    }

    /// A's leave emptied the room, but B rejoined (opening a new call)
    /// and started a transcript before A's deferred close ran. Closing A's call
    /// by id must leave B's call and transcript live.
    #[tokio::test]
    async fn superseded_call_close_leaves_the_new_call_and_transcript_live() {
        let state = test_state().await;
        let room_id = db::chat::create_room(&state.chat, "voicechan", None, "public", None, None)
            .await
            .unwrap();
        let a_call = db::voice_calls::open(&state.chat, room_id).await.unwrap();
        let b_call = db::voice_calls::open(&state.chat, room_id).await.unwrap();
        let (b_session, _) = db::transcripts::start_session(&state.chat, room_id, "bob")
            .await
            .unwrap();

        close_call_and_finalize(&state, room_id, a_call).await;

        assert_eq!(
            db::voice_calls::open_id(&state.chat, room_id)
                .await
                .unwrap(),
            Some(b_call),
            "B's call stays open"
        );
        let b_now = db::transcripts::get(&state.chat, b_session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(b_now.status, "active", "B's transcript stays active");
    }

    /// with no rejoin, the emptied call closes and its transcript ends.
    #[tokio::test]
    async fn emptied_call_close_finalizes_its_transcript() {
        let state = test_state().await;
        let room_id = db::chat::create_room(&state.chat, "voicechan", None, "public", None, None)
            .await
            .unwrap();
        let call = db::voice_calls::open(&state.chat, room_id).await.unwrap();
        let (session, _) = db::transcripts::start_session(&state.chat, room_id, "alice")
            .await
            .unwrap();

        close_call_and_finalize(&state, room_id, call).await;

        assert_eq!(
            db::voice_calls::open_id(&state.chat, room_id)
                .await
                .unwrap(),
            None
        );
        let now = db::transcripts::get(&state.chat, session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(now.status, "ended");
    }

    /// AC: `finalize_open_for_room` must close EVERY active session for
    /// the room, not only the newest. In steady state the
    /// `idx_call_transcripts_one_open` unique index makes more than one active
    /// row per room impossible, so this constructs the pre-migration-style
    /// pathological state the migration's dedupe step also had to handle (two
    /// active rows for one room) by dropping that index for the test, the same
    /// way a database that predates this migration could have reached it.
    #[tokio::test]
    async fn closes_every_active_session_not_only_the_newest() {
        let state = test_state().await;
        let room_id = db::chat::create_room(&state.chat, "voicechan", None, "public", None, None)
            .await
            .unwrap();

        // Simulate a pre-migration database: without the unique index, two
        // active rows can coexist for the same room.
        sqlx::query("DROP INDEX idx_call_transcripts_one_open")
            .execute(&state.chat)
            .await
            .unwrap();
        let (older, _) = db::transcripts::start_session(&state.chat, room_id, "alice")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO call_transcripts (room_id, started_by, status) VALUES (?, ?, 'active')",
        )
        .bind(room_id)
        .bind("bob")
        .execute(&state.chat)
        .await
        .unwrap();

        let active_before = db::transcripts::open_sessions_for_room(&state.chat, room_id)
            .await
            .unwrap();
        assert_eq!(active_before.len(), 2, "both active rows exist going in");

        finalize_open_for_room(&state, room_id).await;

        let active_after = db::transcripts::open_sessions_for_room(&state.chat, room_id)
            .await
            .unwrap();
        assert!(
            active_after.is_empty(),
            "every active session must be closed, not only the newest: {active_after:?}"
        );
        let older_now = db::transcripts::get(&state.chat, older.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(older_now.status, "ended");
    }
}

/// a dispatch confirmation for a session that has already ended, and
/// whose room has since opened a new session, must never affect the new
/// session's persist decision. `finalize` and `record_and_broadcast` are
/// private route-layer fns, so exercised here directly rather than through
/// the full HTTP + WS stack.
#[cfg(test)]
mod stale_dispatch_confirmation_tests {
    use super::*;
    use crate::models::User;
    use crate::ws::hub::Hub;
    use sqlx::SqlitePool;
    use std::sync::Arc;

    async fn chat_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations/chat")
            .run(&pool)
            .await
            .unwrap();
        pool
    }

    async fn test_state() -> AppState {
        let auth = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations/auth")
            .run(&auth)
            .await
            .unwrap();
        AppState {
            geoip: None,
            login_approval_enabled: false,
            bg: crate::bg::spawn(auth.clone()),
            auth,
            chat: chat_pool().await,
            settings: {
                let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
                sqlx::migrate!("./migrations/settings")
                    .run(&pool)
                    .await
                    .unwrap();
                pool
            },
            hub: Arc::new(Hub::new()),
            asset_version: "test".into(),
            last_seen_ledger: crate::auth::new_last_seen_ledger(),
            activity_ledger: crate::auth::new_last_seen_ledger(),
            secret_key: None,
            vapid: None,
            push_client: Arc::new(crate::push::MockPushClient::default()),
            apns_client: None,
            fcm_client: None,
            mailer: None,
            base_url: "http://localhost:8080".to_string(),
            ice_servers: "[]".to_string(),
            rate_limits: crate::rate_limit::RateLimits::new(),
            bunyip_sso: None,
            stt_client: None,
            llm_client: None,
            embedding_client: None,
        }
    }

    /// AC: session A opens and ends before its dispatch confirmation
    /// resolves; session B then opens in the same room. A's confirmation
    /// resolving late must be a no-op, so `transcript_agent_active` stays
    /// false and a browser-origin caption for B is still persisted.
    #[tokio::test]
    async fn late_dispatch_confirmation_from_a_closed_session_never_re_arms_the_room() {
        let state = test_state().await;
        let room_id = db::chat::create_room(&state.chat, "huddle-room", None, "public", None, None)
            .await
            .unwrap();
        let user_id = db::auth::create_user(&state.auth, "alice", "")
            .await
            .unwrap();
        let record = db::auth::find_user_by_id(&state.auth, &user_id)
            .await
            .unwrap()
            .unwrap();
        let user: User = record.into();
        let room = db::chat::get_room(&state.chat, room_id)
            .await
            .unwrap()
            .unwrap();

        // Session A starts (mirrors `start`'s hub bookkeeping) and ends before
        // its dispatch task's confirmation resolves.
        let (session_a, _) = db::transcripts::start_session(&state.chat, room_id, &user_id)
            .await
            .unwrap();
        state.hub.set_open_transcript(room_id, session_a.id);
        finalize(&state, &room, session_a.id).await;

        // Session B opens in the same room.
        let (session_b, _) = db::transcripts::start_session(&state.chat, room_id, &user_id)
            .await
            .unwrap();
        state.hub.set_open_transcript(room_id, session_b.id);

        // A's dispatch confirmation resolves late, carrying A's transcript id.
        state.hub.set_transcript_agent(room_id, session_a.id);
        assert!(
            !state.hub.transcript_agent_active(room_id),
            "a stale confirmation for the closed session A must not mark the room agent-active"
        );

        record_and_broadcast(
            &state,
            &room,
            session_b.id,
            &user,
            "hello from session B",
            500,
            Origin::Browser,
        )
        .await
        .unwrap();

        let segments = db::transcripts::list_segments(&state.chat, session_b.id)
            .await
            .unwrap();
        assert_eq!(
            segments.len(),
            1,
            "session B's browser caption must persist"
        );
        assert_eq!(segments[0].text, "hello from session B");
    }
}

/// `recipients`' huddle branch (a non-`is_voice`, non-DM room) and the
/// speaker-label cache used by the live-caption hot path.
#[cfg(test)]
mod huddle_recipients_and_label_cache_tests {
    use super::*;
    use crate::ws::hub::Hub;
    use sqlx::SqlitePool;
    use std::sync::Arc;

    async fn chat_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations/chat")
            .run(&pool)
            .await
            .unwrap();
        pool
    }

    async fn test_state() -> AppState {
        let auth = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations/auth")
            .run(&auth)
            .await
            .unwrap();
        AppState {
            geoip: None,
            login_approval_enabled: false,
            bg: crate::bg::spawn(auth.clone()),
            auth,
            chat: chat_pool().await,
            settings: {
                let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
                sqlx::migrate!("./migrations/settings")
                    .run(&pool)
                    .await
                    .unwrap();
                pool
            },
            hub: Arc::new(Hub::new()),
            asset_version: "test".into(),
            last_seen_ledger: crate::auth::new_last_seen_ledger(),
            activity_ledger: crate::auth::new_last_seen_ledger(),
            secret_key: None,
            vapid: None,
            push_client: Arc::new(crate::push::MockPushClient::default()),
            apns_client: None,
            fcm_client: None,
            mailer: None,
            base_url: "http://localhost:8080".to_string(),
            ice_servers: "[]".to_string(),
            rate_limits: crate::rate_limit::RateLimits::new(),
            bunyip_sso: None,
            stt_client: None,
            llm_client: None,
            embedding_client: None,
        }
    }

    /// AC: a huddle in a group room must deliver captions only to
    /// `voice_room_users`, not to every room member. Regression test for the
    /// bug: a non-participant room member ("carol") who never joined the
    /// huddle must be absent from `recipients`, while the actual participant
    /// ("alice") is present.
    #[tokio::test]
    async fn huddle_recipients_excludes_non_participant_room_members() {
        let state = test_state().await;
        let room_id = db::chat::create_room(&state.chat, "huddle-room", None, "public", None, None)
            .await
            .unwrap();
        db::chat::add_room_member(&state.chat, room_id, "alice")
            .await
            .unwrap();
        db::chat::add_room_member(&state.chat, room_id, "carol")
            .await
            .unwrap();

        // Only alice actually joins the huddle's voice mesh.
        let (conn_id, _rx, _) = state.hub.connect("alice", "alice");
        state.hub.voice_join(conn_id, room_id);

        let room = db::chat::get_room(&state.chat, room_id)
            .await
            .unwrap()
            .unwrap();
        assert!(!room.is_voice, "huddle room must not be flagged is_voice");
        assert_eq!(room.room_type, "public");

        let got = recipients(&state, &room).await;
        assert_eq!(got, vec!["alice".to_string()]);
        assert!(
            !got.contains(&"carol".to_string()),
            "non-participant room member must not receive huddle captions: {got:?}"
        );
    }

    /// AC: a speaker's label is resolved at most once per call
    /// session. Verified by changing the username AFTER the first resolution
    /// and confirming the second call still returns the cached (stale) value
    /// instead of re-querying auth.db.
    #[tokio::test]
    async fn cached_label_for_resolves_at_most_once_per_session() {
        let state = test_state().await;
        let room_id = db::chat::create_room(&state.chat, "dmish", None, "public", None, None)
            .await
            .unwrap();
        let (session, _) = db::transcripts::start_session(&state.chat, room_id, "alice")
            .await
            .unwrap();
        let user_id = db::auth::create_user(&state.auth, "alice", "")
            .await
            .unwrap();

        let first = cached_label_for(&state, session.id, &user_id).await;
        assert_eq!(first, "alice");

        sqlx::query("UPDATE users SET username = 'renamed' WHERE id = ?")
            .bind(&user_id)
            .execute(&state.auth)
            .await
            .unwrap();

        let second = cached_label_for(&state, session.id, &user_id).await;
        assert_eq!(
            second, "alice",
            "second lookup within the same session must hit the cache, not re-resolve"
        );

        // A different call session must resolve again (the cache is scoped to
        // the session, not the user forever): use a distinct transcript_id
        // rather than a second real session, since the one-open-session-per-
        // room index would just hand back the same session.id.
        let other_session_id = session.id + 1;
        let fourth = cached_label_for(&state, other_session_id, &user_id).await;
        assert_eq!(fourth, "renamed");
    }

    /// a call participant typing in the in-call chat during a transcribed
    /// call has their text recorded into the open transcript (trimmed, attributed).
    #[tokio::test]
    async fn typed_chat_is_mirrored_into_the_open_transcript_for_a_participant() {
        let state = test_state().await;
        let room_id = db::chat::create_room(&state.chat, "voice", None, "public", None, None)
            .await
            .unwrap();
        let (session, _) = db::transcripts::start_session(&state.chat, room_id, "u-alice")
            .await
            .unwrap();
        state.hub.set_open_transcript(room_id, session.id);
        let (conn_id, _rx, _) = state.hub.connect("u-alice", "Alice");
        state.hub.voice_join(conn_id, room_id);
        let room = db::chat::get_room(&state.chat, room_id)
            .await
            .unwrap()
            .unwrap();

        record_typed_chat_line(&state, &room, "u-alice", "  the budget is 5000  ").await;

        let segs = db::transcripts::list_segments(&state.chat, session.id)
            .await
            .unwrap();
        assert_eq!(
            segs.len(),
            1,
            "the typed line should be one transcript segment"
        );
        assert_eq!(
            segs[0].text, "the budget is 5000",
            "stored trimmed, verbatim"
        );
        assert_eq!(segs[0].user_id, "u-alice", "attributed to the sender");
    }

    /// with no transcript session open for the room there is nothing to
    /// record into, so a typed message is not captured.
    #[tokio::test]
    async fn typed_chat_is_not_recorded_without_an_open_transcript() {
        let state = test_state().await;
        let room_id = db::chat::create_room(&state.chat, "voice", None, "public", None, None)
            .await
            .unwrap();
        let (session, _) = db::transcripts::start_session(&state.chat, room_id, "u-alice")
            .await
            .unwrap();
        // Deliberately NOT set_open_transcript: the hub has no open transcript.
        let (conn_id, _rx, _) = state.hub.connect("u-alice", "Alice");
        state.hub.voice_join(conn_id, room_id);
        let room = db::chat::get_room(&state.chat, room_id)
            .await
            .unwrap()
            .unwrap();

        record_typed_chat_line(&state, &room, "u-alice", "hello team").await;

        let segs = db::transcripts::list_segments(&state.chat, session.id)
            .await
            .unwrap();
        assert!(segs.is_empty(), "no open transcript -> nothing recorded");
    }

    /// a message from someone who is NOT in the call never enters the
    /// meeting record, even while a transcript is open.
    #[tokio::test]
    async fn typed_chat_from_a_non_participant_is_not_recorded() {
        let state = test_state().await;
        let room_id = db::chat::create_room(&state.chat, "voice", None, "public", None, None)
            .await
            .unwrap();
        let (session, _) = db::transcripts::start_session(&state.chat, room_id, "u-alice")
            .await
            .unwrap();
        state.hub.set_open_transcript(room_id, session.id);
        // bob is connected but never joins the call's voice mesh.
        let (_conn, _rx, _) = state.hub.connect("u-bob", "Bob");
        let room = db::chat::get_room(&state.chat, room_id)
            .await
            .unwrap()
            .unwrap();

        record_typed_chat_line(&state, &room, "u-bob", "i am not in the call").await;

        let segs = db::transcripts::list_segments(&state.chat, session.id)
            .await
            .unwrap();
        assert!(
            segs.is_empty(),
            "a non-participant's message must not enter the transcript"
        );
    }
}

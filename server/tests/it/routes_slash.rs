//! integration: slash commands.
//!
//! Covers /help (ephemeral, not broadcast), /me, /shrug, /remind, unknown
//! fallback to literal, custom static_text, admin-only RBAC, and the
//! autocomplete endpoint.

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use lets_chat::{db, routes, state::AppState, ws::hub::Hub};
use sqlx::SqlitePool;
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

use crate::common;

fn ensure_tempdir() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let p = std::env::temp_dir().join(format!("lc-slash-tests-{}", std::process::id()));
        std::fs::create_dir_all(&p).expect("mkdir");
        db::set_data_dir(p.to_string_lossy().into_owned());
    });
}

struct TestApp {
    app: Router,
    alice: String,
    alice_session: String,
    bob_session: String,
    chat: SqlitePool,
}

async fn app() -> TestApp {
    ensure_tempdir();
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;
    let alice = db::auth::create_user(&auth, "alice", "h").await.unwrap();
    let bob = db::auth::create_user(&auth, "bob", "h").await.unwrap();
    for id in [&alice, &bob] {
        sqlx::query("UPDATE users SET totp_enabled=1 WHERE id=?")
            .bind(id)
            .execute(&auth)
            .await
            .unwrap();
    }
    let alice_session = db::auth::create_session(&auth, &alice).await.unwrap();
    let bob_session = db::auth::create_session(&auth, &bob).await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let bg = lets_chat::bg::spawn(auth.clone());
    let state = AppState {
        geoip: None,
        login_approval_enabled: false,
        auth: auth.clone(),
        chat: chat.clone(),
        settings,
        hub: Arc::new(Hub::new()),
        asset_version: "test".into(),
        last_seen_ledger: lets_chat::auth::new_last_seen_ledger(),
        activity_ledger: lets_chat::auth::new_last_seen_ledger(),
        bg,
        secret_key: Some(Arc::new([0u8; 32])),
        vapid: None,
        push_client: Arc::new(lets_chat::push::MockPushClient::default()),
        apns_client: None,
        fcm_client: None,
        mailer: None,
        base_url: "http://localhost:8080".to_string(),
        ice_servers: "[]".to_string(),
        rate_limits: lets_chat::rate_limit::RateLimits::new(),
        bunyip_sso: None,
        stt_client: None,
        llm_client: None,
        embedding_client: None,
    };
    // Room in an enclave Alice owns; add Bob as a member too.
    let eid = db::enclave::create_enclave(&chat, "Acme", None, &alice)
        .await
        .unwrap();
    db::enclave::add_member(
        &chat,
        eid,
        &bob,
        lets_chat::models::enclave::EnclaveRole::Member,
    )
    .await
    .unwrap();
    TestApp {
        app: routes::build_router(state),
        alice,
        alice_session,
        bob_session,
        chat,
    }
}

async fn make_room(t: &TestApp) -> i64 {
    let eid: i64 = sqlx::query_scalar("SELECT id FROM enclaves WHERE name = 'Acme'")
        .fetch_one(&t.chat)
        .await
        .unwrap();
    db::chat::create_room(&t.chat, "general", None, "public", None, Some(eid))
        .await
        .unwrap()
}

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

async fn post_msg(app: &Router, sess: &str, room: i64, body: &str) -> (StatusCode, String) {
    let form = format!("body={}&file_id=&quote_id=", enc(body));
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/room/{room}/messages"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("session={sess}"))
        .body(Body::from(form))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn latest_body(chat: &SqlitePool, room: i64) -> Option<String> {
    sqlx::query_scalar("SELECT body FROM messages WHERE room_id = ? ORDER BY id DESC LIMIT 1")
        .bind(room)
        .fetch_optional(chat)
        .await
        .unwrap()
}

async fn msg_count(chat: &SqlitePool, room: i64) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE room_id = ?")
        .bind(room)
        .fetch_one(chat)
        .await
        .unwrap()
}

#[tokio::test]
async fn help_is_ephemeral_not_broadcast() {
    let t = app().await;
    let room = make_room(&t).await;
    let (status, body) = post_msg(&t.app, &t.alice_session, room, "/help").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Slash commands"), "help panel rendered");
    assert!(body.contains("/me"), "lists built-ins");
    assert!(
        body.contains("lc-command-result"),
        "ephemeral OOB target, not a broadcast message"
    );
    // /help shows a concrete example under the abstract syntax.
    assert!(
        body.contains("e.g. /remind 1h Check the deploy"),
        "help shows an example line: {body}"
    );
    assert_eq!(msg_count(&t.chat, room).await, 0, "/help posts no message");
}

/// the autocomplete panel lists every command (empty query), carries the
/// concrete example for a complex command, and offers the "See all commands"
/// link to /help.
#[tokio::test]
async fn autocomplete_panel_shows_examples_and_see_all() {
    let t = app().await;
    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/slash-commands?q=")
        .header(header::COOKIE, format!("session={}", t.alice_session))
        .body(Body::empty())
        .unwrap();
    let res = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body =
        String::from_utf8_lossy(&to_bytes(res.into_body(), 1 << 20).await.unwrap()).into_owned();
    assert!(body.contains("/poll"), "lists commands: {body}");
    assert!(
        body.contains("e.g. /poll"),
        "example line under a complex command: {body}"
    );
    assert!(
        body.contains("See all commands"),
        "links to the full /help reference: {body}"
    );
}

/// the argument-hint bar (typing `/remind `) keeps guiding with the
/// command's example after it is chosen.
#[tokio::test]
async fn hint_bar_shows_the_example() {
    let t = app().await;
    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/slash-commands?hint=true&q=remind")
        .header(header::COOKIE, format!("session={}", t.alice_session))
        .body(Body::empty())
        .unwrap();
    let res = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body =
        String::from_utf8_lossy(&to_bytes(res.into_body(), 1 << 20).await.unwrap()).into_owned();
    assert!(
        body.contains("&lt;15m|1h|3h|1d&gt;") || body.contains("/remind"),
        "usage: {body}"
    );
    assert!(
        body.contains("e.g. /remind 1h Check the deploy"),
        "hint shows the example: {body}"
    );
}

/// a slash command's own validation error (here /ask with no LLM
/// configured) is surfaced ephemerally to the invoker as a 200 with the real
/// message + the X-LC-Slash-Error header - NOT a 4xx that the composer masks as
/// a generic "could not send" banner, and nothing is posted.
#[tokio::test]
async fn ask_error_surfaces_ephemerally_not_as_send_failure() {
    let t = app().await;
    let room = make_room(&t).await;
    let form = format!("body={}&file_id=&quote_id=", enc("/ask what's up"));
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/room/{room}/messages"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("session={}", t.alice_session))
        .body(Body::from(form))
        .unwrap();
    let res = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "surfaced as 200, not a 4xx");
    assert_eq!(
        res.headers()
            .get("x-lc-slash-error")
            .map(|v| v.to_str().unwrap()),
        Some("1"),
        "header tells the composer to keep the typed command"
    );
    let body =
        String::from_utf8_lossy(&to_bytes(res.into_body(), 1 << 20).await.unwrap()).into_owned();
    assert!(
        body.contains("lc-command-result"),
        "ephemeral OOB target: {body}"
    );
    assert!(
        body.contains("not configured"),
        "shows the real reason, not a generic banner: {body}"
    );
    assert_eq!(
        msg_count(&t.chat, room).await,
        0,
        "nothing posted on failure"
    );
}

/// the same treatment for a plain built-in usage error (/remind with no
/// arguments) - the usage message is shown, not the generic banner.
#[tokio::test]
async fn command_usage_error_is_ephemeral() {
    let t = app().await;
    let room = make_room(&t).await;
    let (status, body) = post_msg(&t.app, &t.alice_session, room, "/remind").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("lc-command-result"), "ephemeral: {body}");
    assert!(body.contains("usage: /remind"), "shows usage: {body}");
    assert_eq!(msg_count(&t.chat, room).await, 0);
}

#[tokio::test]
async fn me_posts_italic_action() {
    let t = app().await;
    let room = make_room(&t).await;
    let (status, _) = post_msg(&t.app, &t.alice_session, room, "/me waves").await;
    // slash dispatch returns 204 for message-posting commands (form
    // is `hx-swap="none"`, so the rendered ComposerFragment was discarded).
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(latest_body(&t.chat, room).await.unwrap(), "_waves_");
}

#[tokio::test]
async fn shrug_appends_glyph() {
    let t = app().await;
    let room = make_room(&t).await;
    post_msg(&t.app, &t.alice_session, room, "/shrug oh well").await;
    let body = latest_body(&t.chat, room).await.unwrap();
    assert!(body.starts_with("oh well "));
    assert!(body.contains('\u{30c4}'), "contains the shrug face");
}

#[tokio::test]
async fn unknown_command_falls_back_to_literal() {
    let t = app().await;
    let room = make_room(&t).await;
    post_msg(&t.app, &t.alice_session, room, "/foobar hi there").await;
    assert_eq!(
        latest_body(&t.chat, room).await.unwrap(),
        "/foobar hi there",
        "unknown slash posts the literal text"
    );
}

#[tokio::test]
async fn remind_posts_and_sets_reminder() {
    let t = app().await;
    let room = make_room(&t).await;
    let (status, _) = post_msg(&t.app, &t.alice_session, room, "/remind 1h call mom").await;
    // see /me note above.
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(latest_body(&t.chat, room).await.unwrap(), "call mom");
    let pending = db::reminders::list_pending_for_user(&t.chat, &t.alice)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1, "reminder set on the posted note");
}

#[tokio::test]
async fn custom_static_text_substitutes_args() {
    let t = app().await;
    let room = make_room(&t).await;
    db::slash::insert_global(
        &t.chat,
        "greet",
        "Greet someone",
        db::slash::CustomKind::StaticText,
        "Hello {args}!",
        false,
        "admin",
    )
    .await
    .unwrap();
    post_msg(&t.app, &t.alice_session, room, "/greet world").await;
    assert_eq!(latest_body(&t.chat, room).await.unwrap(), "Hello world!");
}

#[tokio::test]
async fn admin_only_command_rejects_non_admin() {
    let t = app().await;
    let room = make_room(&t).await;
    db::slash::insert_global(
        &t.chat,
        "secret",
        "admins only",
        db::slash::CustomKind::StaticText,
        "the eagle lands at dawn",
        true, // admin_only
        "admin",
    )
    .await
    .unwrap();
    // Bob is a plain user. the RBAC block still prevents execution
    // (nothing posted), but the refusal is now surfaced as an ephemeral message
    // (200 + the slash-error header) instead of a bare 403 the composer would
    // mask as a generic "could not send" banner.
    let (status, body) = post_msg(&t.app, &t.bob_session, room, "/secret").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("lc-command-result"),
        "ephemeral refusal: {body}"
    );
    assert!(body.contains("permission"), "explains the refusal: {body}");
    assert!(
        !body.contains("eagle lands"),
        "the admin-only command did not execute"
    );
    assert_eq!(msg_count(&t.chat, room).await, 0, "no message posted");
}

#[tokio::test]
async fn autocomplete_lists_matching_commands() {
    let t = app().await;
    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/slash-commands?q=he")
        .header(header::COOKIE, format!("session={}", t.alice_session))
        .body(Body::empty())
        .unwrap();
    let res = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        body.contains("/help"),
        "autocomplete matches /help for q=he"
    );
}

// a query that matches no command name or description keyword renders
// the subtle "no matching commands" empty state (not an empty/hidden body).
#[tokio::test]
async fn autocomplete_no_match_shows_empty_state() {
    let t = app().await;
    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/slash-commands?q=zzzzz")
        .header(header::COOKIE, format!("session={}", t.alice_session))
        .body(Body::empty())
        .unwrap();
    let res = t.app.clone().oneshot(req).await.unwrap();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        body.contains("No matching commands"),
        "non-matching query renders the empty state"
    );
    assert!(
        !body.contains("role=\"listbox\""),
        "empty state has no listbox"
    );
}

// filtering also matches a description keyword, not just the name.
// "action" appears only in /me's description ("Post an action in the third
// person."), so it must surface /me.
#[tokio::test]
async fn autocomplete_matches_description_keyword() {
    let t = app().await;
    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/slash-commands?q=action")
        .header(header::COOKIE, format!("session={}", t.alice_session))
        .body(Body::empty())
        .unwrap();
    let res = t.app.clone().oneshot(req).await.unwrap();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        body.contains("/me"),
        "description keyword 'action' matches /me"
    );
}

// hint mode returns the single command's argument-usage bar (not the
// interactive list) for an exact command name.
#[tokio::test]
async fn autocomplete_hint_mode_returns_usage_bar() {
    let t = app().await;
    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/slash-commands?q=poll&hint=true")
        .header(header::COOKIE, format!("session={}", t.alice_session))
        .body(Body::empty())
        .unwrap();
    let res = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let body = String::from_utf8_lossy(&bytes);
    assert!(body.contains("lc-slash-hint"), "renders the hint bar");
    assert!(body.contains("Question"), "shows the poll argument usage");
    assert!(
        !body.contains("role=\"option\""),
        "hint bar is non-interactive (no options)"
    );
}

// hint mode for an unrecognized command renders nothing (the popover
// stays hidden while typing args of a non-command).
#[tokio::test]
async fn autocomplete_hint_mode_unknown_is_empty() {
    let t = app().await;
    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/slash-commands?q=nope&hint=true")
        .header(header::COOKIE, format!("session={}", t.alice_session))
        .body(Body::empty())
        .unwrap();
    let res = t.app.clone().oneshot(req).await.unwrap();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        body.trim().is_empty(),
        "unknown command hint renders nothing, got: {body}"
    );
}

#[tokio::test]
async fn autocomplete_hides_admin_only_from_non_admin() {
    let t = app().await;
    db::slash::insert_global(
        &t.chat,
        "secretcmd",
        "admins only",
        db::slash::CustomKind::StaticText,
        "x",
        true, // admin_only
        "admin",
    )
    .await
    .unwrap();
    // Bob is a plain user; the admin-only command must not appear.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/slash-commands?q=secret")
        .header(header::COOKIE, format!("session={}", t.bob_session))
        .body(Body::empty())
        .unwrap();
    let res = t.app.clone().oneshot(req).await.unwrap();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        !body.contains("secretcmd"),
        "admin-only command hidden from non-admin autocomplete"
    );
}

// ── Link filter coverage for /me, /remind, /kudos ─────────────────────────

#[tokio::test]
async fn me_remind_kudos_are_rejected_by_a_block_rule() {
    let t = app().await;
    let room = make_room(&t).await;
    db::anti_spam::insert_rule(
        &t.chat,
        "*.evil.com",
        db::anti_spam::FilterAction::Block,
        "admin",
    )
    .await
    .unwrap();
    let before = msg_count(&t.chat, room).await;

    let (status, body) = post_msg(
        &t.app,
        &t.alice_session,
        room,
        "/me visit https://x.evil.com/path",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "/me body: {body}");
    assert!(body.contains("disallowed"), "/me body: {body}");

    let (status, body) = post_msg(
        &t.app,
        &t.alice_session,
        room,
        "/remind 1h see https://x.evil.com/path",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "/remind body: {body}");
    assert!(body.contains("disallowed"), "/remind body: {body}");

    let (status, body) = post_msg(
        &t.app,
        &t.alice_session,
        room,
        "/kudos @bob check https://x.evil.com/path",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "/kudos body: {body}");
    assert!(body.contains("disallowed"), "/kudos body: {body}");

    assert_eq!(
        msg_count(&t.chat, room).await,
        before,
        "a blocked link must insert no row for any of the three commands"
    );
    let pending = db::reminders::list_pending_for_user(&t.chat, &t.alice)
        .await
        .unwrap();
    assert!(
        pending.is_empty(),
        "/remind must not set a reminder when blocked"
    );
}

#[tokio::test]
async fn me_remind_kudos_are_quarantined_by_a_quarantine_rule() {
    let t = app().await;
    let room = make_room(&t).await;
    db::anti_spam::insert_rule(
        &t.chat,
        "*.spammy.net",
        db::anti_spam::FilterAction::Quarantine,
        "admin",
    )
    .await
    .unwrap();

    let (status, _) = post_msg(
        &t.app,
        &t.alice_session,
        room,
        "/me visit https://x.spammy.net/path",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "/me quarantine returns 204");

    let (status, _) = post_msg(
        &t.app,
        &t.alice_session,
        room,
        "/remind 1h see https://x.spammy.net/path",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "/remind quarantine returns 204"
    );

    let (status, _) = post_msg(
        &t.app,
        &t.alice_session,
        room,
        "/kudos @bob check https://x.spammy.net/path",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "/kudos quarantine returns 204"
    );

    // All three inserted a row, but none is visible (quarantined = 1), so
    // none of them was broadcast live.
    let visible = db::chat::list_messages(&t.chat, room).await.unwrap();
    assert!(
        visible.iter().all(|m| !m.body.contains("spammy.net")),
        "no quarantined body should be visible: {visible:?}"
    );
    let pending = db::anti_spam::list_pending_quarantine(&t.chat)
        .await
        .unwrap();
    assert_eq!(
        pending.len(),
        3,
        "all three sends must land in the quarantine review queue"
    );

    // Side effects tied to the broadcasted send must not fire either.
    let reminders = db::reminders::list_pending_for_user(&t.chat, &t.alice)
        .await
        .unwrap();
    assert!(
        reminders.is_empty(),
        "/remind must not set a reminder for a quarantined note"
    );
}

#[tokio::test]
async fn me_remind_kudos_unaffected_when_no_rule_matches() {
    let t = app().await;
    let room = make_room(&t).await;
    // No anti-spam rule registered: all three must behave exactly as
    // without the link filter.
    let (status, _) = post_msg(&t.app, &t.alice_session, room, "/me waves hello").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(latest_body(&t.chat, room).await.unwrap(), "_waves hello_");

    let (status, _) = post_msg(&t.app, &t.alice_session, room, "/remind 1h call mom").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(latest_body(&t.chat, room).await.unwrap(), "call mom");
    let pending = db::reminders::list_pending_for_user(&t.chat, &t.alice)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);

    let (status, _) = post_msg(&t.app, &t.alice_session, room, "/kudos @bob nice work").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(latest_body(&t.chat, room)
        .await
        .unwrap()
        .contains("nice work"));
}

//! AI help desk support-ticket flow through the HTTP surface.
//! - `/human` with no admin available files a ticket into the queue.
//! - Resolving a ticket in the admin queue notifies the requester by a bot DM.
//! - Claiming a ticket opens a dedicated support channel joining the requester,
//!   the admin, and the assistant bot, and is a no-op if already claimed.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use lets_chat::embeddings::MockEmbeddingClient;
use lets_chat::state::AppState;
use lets_chat::ws::hub::Hub;
use lets_chat::{db, routes};
use tower::ServiceExt;

use crate::common;

fn state_from(
    auth: sqlx::SqlitePool,
    chat: sqlx::SqlitePool,
    settings: sqlx::SqlitePool,
) -> AppState {
    let bg = lets_chat::bg::spawn(auth.clone());
    AppState {
        geoip: None,
        login_approval_enabled: false,
        auth,
        chat,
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
        llm_client: Some(Arc::new(lets_chat::llm::MockLlmClient {
            canned: "unused".into(),
        })),
        embedding_client: None,
    }
}

async fn enable_ai(settings: &sqlx::SqlitePool) {
    db::settings::set_setting(settings, "llm_enabled", "true")
        .await
        .unwrap();
}

fn state_with_embeddings(
    auth: sqlx::SqlitePool,
    chat: sqlx::SqlitePool,
    settings: sqlx::SqlitePool,
) -> AppState {
    AppState {
        embedding_client: Some(Arc::new(MockEmbeddingClient::default())),
        ..state_from(auth, chat, settings)
    }
}

// `/support` and `/human` are the escalation-to-a-person surface, not
// per-room AI content generation, so a room's own AI toggle (defaulting off)
// must not block either - only the global flag applies. Regression for the
// fold-in that widened `require_llm_in_room`'s room-toggle check onto
// both handlers.
#[tokio::test]
async fn support_and_human_ignore_the_room_ai_toggle() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;

    let admin = db::auth::create_user(&auth, "admin", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&admin)
        .execute(&auth)
        .await
        .unwrap();
    let member = db::auth::create_user(&auth, "member", "h").await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let session = db::auth::create_session(&auth, &member).await.unwrap();
    enable_ai(&settings).await;

    // Room 1 (General) has never had its toggle flipped on - the default off
    // state is exactly the regression scenario.
    assert!(
        !db::chat::get_room_assistant_enabled(&chat, 1)
            .await
            .unwrap(),
        "room toggle defaults off"
    );

    let app: Router = routes::build_router(state_with_embeddings(
        auth.clone(),
        chat.clone(),
        settings.clone(),
    ));

    // a slash-command gate failure is not a raw 4xx - `try_dispatch`
    // turns it into a 200 carrying an ephemeral `SlashError` body, marked with
    // the `x-lc-slash-error` header, so the composer shows the real reason
    // instead of htmx's generic "could not send" banner. So the gate check
    // here is the header's absence, not the HTTP status.
    let support_req = Request::builder()
        .method(Method::POST)
        .uri("/room/1/messages")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("session={session}"))
        .body(Body::from("body=/support+how+do+I+reset+my+password"))
        .unwrap();
    let res = app.clone().oneshot(support_req).await.unwrap();
    assert!(
        res.headers().get("x-lc-slash-error").is_none(),
        "/support must not be blocked by the room's AI toggle when the room's off, got status {}",
        res.status()
    );

    let human_req = Request::builder()
        .method(Method::POST)
        .uri("/room/1/messages")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("session={session}"))
        .body(Body::from("body=/human+need+a+person"))
        .unwrap();
    let res = app.oneshot(human_req).await.unwrap();
    assert!(
        res.headers().get("x-lc-slash-error").is_none(),
        "/human must not be blocked by the room's AI toggle when the room's off, got status {}",
        res.status()
    );
}

// dropping the room-toggle check must not also drop the global flag
// check - with the flag off, /support and /human still refuse exactly as
// before.
#[tokio::test]
async fn support_and_human_still_refuse_with_the_global_flag_off() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;

    let admin = db::auth::create_user(&auth, "admin", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&admin)
        .execute(&auth)
        .await
        .unwrap();
    let member = db::auth::create_user(&auth, "member", "h").await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let session = db::auth::create_session(&auth, &member).await.unwrap();
    // llm_enabled is left unset (absent row reads OFF).

    let app: Router = routes::build_router(state_with_embeddings(
        auth.clone(),
        chat.clone(),
        settings.clone(),
    ));

    let support_req = Request::builder()
        .method(Method::POST)
        .uri("/room/1/messages")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("session={session}"))
        .body(Body::from("body=/support+how+do+I+reset+my+password"))
        .unwrap();
    let res = app.clone().oneshot(support_req).await.unwrap();
    assert_eq!(
        res.headers()
            .get("x-lc-slash-error")
            .and_then(|v| v.to_str().ok()),
        Some("1"),
        "/support must still refuse when the global LLM flag is off"
    );

    let human_req = Request::builder()
        .method(Method::POST)
        .uri("/room/1/messages")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("session={session}"))
        .body(Body::from("body=/human+need+a+person"))
        .unwrap();
    let res = app.oneshot(human_req).await.unwrap();
    assert_eq!(
        res.headers()
            .get("x-lc-slash-error")
            .and_then(|v| v.to_str().ok()),
        Some("1"),
        "/human must still refuse when the global LLM flag is off"
    );
}

#[tokio::test]
async fn human_with_no_admin_files_a_ticket() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;

    // An admin (so General membership backfills and the member can post) plus a
    // member. The admin is made idle (activity older than the availability
    // window), so no admin is "available now" and the escalation falls through to
    // filing a ticket.
    let admin = db::auth::create_user(&auth, "admin", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&admin)
        .execute(&auth)
        .await
        .unwrap();
    let member = db::auth::create_user(&auth, "member", "h").await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    // this test exercises the /human escalation flow, not the room AI
    // toggle, so opt General (room 1) in (the toggle defaults off).
    db::chat::set_room_assistant_enabled(&chat, 1, true)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET last_active_at = datetime('now','-1 day'), last_ws_seen_at = NULL WHERE id=?")
        .bind(&admin)
        .execute(&auth)
        .await
        .unwrap();
    let session = db::auth::create_session(&auth, &member).await.unwrap();
    enable_ai(&settings).await;

    let app: Router = routes::build_router(state_from(auth, chat.clone(), settings));

    let req = Request::builder()
        .method(Method::POST)
        .uri("/room/1/messages")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("session={session}"))
        .body(Body::from("body=/human+account+locked"))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    // A ticket was filed capturing the request, from the origin room.
    assert_eq!(db::support_tickets::count_open(&chat).await.unwrap(), 1);
    let open = db::support_tickets::list_open(&chat).await.unwrap();
    assert_eq!(open[0].requester_id, member);
    assert_eq!(open[0].room_id, Some(1));
    assert!(
        open[0].body.contains("account locked"),
        "ticket carries the request, got: {}",
        open[0].body
    );
}

// the /admin/support queue is standalone-only (the router gates the
// admin area behind `#[cfg(feature = "standalone")]`), so these admin cases 404
// under saas. Filing a ticket via /human above is build-agnostic and stays.
#[cfg(feature = "standalone")]
#[tokio::test]
async fn resolving_a_ticket_notifies_the_requester() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;

    let admin = db::auth::create_user(&auth, "admin", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&admin)
        .execute(&auth)
        .await
        .unwrap();
    let requester = db::auth::create_user(&auth, "member", "h").await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let admin_session = db::auth::create_session(&auth, &admin).await.unwrap();

    // A ticket already in the queue.
    let ticket_id = db::support_tickets::create(&chat, &requester, Some(1), "general", "help me")
        .await
        .unwrap();

    let app: Router = routes::build_router(state_from(auth.clone(), chat.clone(), settings));

    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/admin/support/{ticket_id}/resolve"))
        .header(header::COOKIE, format!("session={admin_session}"))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // The ticket is resolved...
    assert_eq!(db::support_tickets::count_open(&chat).await.unwrap(), 0);

    // ...and the requester got a bot DM about it.
    let bot = db::auth::find_user_by_username(&auth, "assistant")
        .await
        .unwrap()
        .expect("assistant bot created for the notification");
    let dm = db::chat::find_dm_room(&chat, &bot.id, &requester)
        .await
        .unwrap()
        .expect("bot DM to the requester exists");
    let body: String =
        sqlx::query_scalar("SELECT body FROM messages WHERE room_id=? ORDER BY id DESC LIMIT 1")
            .bind(dm.id)
            .fetch_one(&chat)
            .await
            .unwrap();
    assert!(
        body.contains("resolved"),
        "requester told it was resolved, got: {body}"
    );
    assert!(
        body.contains(&format!("#{ticket_id}")),
        "DM references the ticket number, got: {body}"
    );
}

// standalone-only /admin/support surface (see the note above).
#[cfg(feature = "standalone")]
#[tokio::test]
async fn claiming_a_ticket_opens_a_shared_channel() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;

    let admin = db::auth::create_user(&auth, "admin", "h").await.unwrap();
    let admin2 = db::auth::create_user(&auth, "admin2", "h").await.unwrap();
    for a in [&admin, &admin2] {
        sqlx::query("UPDATE users SET role='admin' WHERE id=?")
            .bind(a)
            .execute(&auth)
            .await
            .unwrap();
    }
    let requester = db::auth::create_user(&auth, "member", "h").await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let admin_session = db::auth::create_session(&auth, &admin).await.unwrap();
    let admin2_session = db::auth::create_session(&auth, &admin2).await.unwrap();

    let ticket_id = db::support_tickets::create(&chat, &requester, Some(1), "general", "help me")
        .await
        .unwrap();

    let app: Router =
        routes::build_router(state_from(auth.clone(), chat.clone(), settings.clone()));

    let claim = |session: String| {
        let app = app.clone();
        async move {
            let req = Request::builder()
                .method(Method::POST)
                .uri(format!("/admin/support/{ticket_id}/claim"))
                .header(header::COOKIE, format!("session={session}"))
                .body(Body::empty())
                .unwrap();
            app.oneshot(req).await.unwrap()
        }
    };

    let res = claim(admin_session).await;
    assert_eq!(res.status(), StatusCode::OK);

    // Ticket left the open queue (claimed, not resolved).
    assert_eq!(db::support_tickets::count_open(&chat).await.unwrap(), 0);

    // A dedicated private support room was created, joining requester + admin + bot.
    let bot = db::auth::find_user_by_username(&auth, "assistant")
        .await
        .unwrap()
        .expect("assistant bot created");
    let (room_id, room_name, room_type): (i64, String, String) =
        sqlx::query_as("SELECT id, name, room_type FROM rooms WHERE name LIKE 'Support:%'")
            .fetch_one(&chat)
            .await
            .expect("support room created");
    assert_eq!(room_type, "private", "support room is private");
    // the claim response redirects the acting admin into that new channel.
    assert_eq!(
        res.headers()
            .get("HX-Redirect")
            .and_then(|v| v.to_str().ok()),
        Some(format!("/room/{room_id}").as_str()),
        "claim redirects the admin to the support channel"
    );
    assert!(
        room_name.contains(&format!("#{ticket_id}")),
        "room name carries the ticket id, got: {room_name}"
    );
    let members: Vec<String> =
        sqlx::query_scalar("SELECT user_id FROM room_members WHERE room_id=?")
            .bind(room_id)
            .fetch_all(&chat)
            .await
            .unwrap();
    for expected in [&requester, &admin, &bot.id] {
        assert!(
            members.contains(expected),
            "support room includes {expected}, members: {members:?}"
        );
    }

    // The requester got a bot DM pointing at the new channel.
    let dm = db::chat::find_dm_room(&chat, &bot.id, &requester)
        .await
        .unwrap()
        .expect("bot DM to the requester exists");
    let dm_body: String =
        sqlx::query_scalar("SELECT body FROM messages WHERE room_id=? ORDER BY id DESC LIMIT 1")
            .bind(dm.id)
            .fetch_one(&chat)
            .await
            .unwrap();
    assert!(
        dm_body.contains(&format!("/room/{room_id}")),
        "DM links to the support channel, got: {dm_body}"
    );

    // A second admin claiming the same ticket is a no-op: no second support room.
    let res2 = claim(admin2_session).await;
    assert_eq!(res2.status(), StatusCode::OK);
    let support_rooms: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM rooms WHERE name LIKE 'Support:%'")
            .fetch_one(&chat)
            .await
            .unwrap();
    assert_eq!(support_rooms, 1, "claim is idempotent; no duplicate room");
}

// a claim must still succeed for a requester whose account was deleted
// while the ticket sat in the queue ( does not purge support_tickets).
#[cfg(feature = "standalone")]
#[tokio::test]
async fn claiming_a_ticket_tolerates_a_deleted_requester() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;

    let admin = db::auth::create_user(&auth, "admin", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&admin)
        .execute(&auth)
        .await
        .unwrap();
    let requester = db::auth::create_user(&auth, "member", "h").await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let admin_session = db::auth::create_session(&auth, &admin).await.unwrap();

    let ticket_id = db::support_tickets::create(&chat, &requester, Some(1), "general", "help me")
        .await
        .unwrap();

    // The requester's account is gone by the time an admin gets to the ticket.
    db::auth::delete_user(&auth, &requester).await.unwrap();

    let app: Router = routes::build_router(state_from(auth.clone(), chat.clone(), settings));

    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/admin/support/{ticket_id}/claim"))
        .header(header::COOKIE, format!("session={admin_session}"))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let support_rooms: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM rooms WHERE name LIKE 'Support:%'")
            .fetch_one(&chat)
            .await
            .unwrap();
    assert_eq!(support_rooms, 1, "one support room created");

    let ticket = db::support_tickets::get(&chat, ticket_id)
        .await
        .unwrap()
        .expect("ticket still exists");
    assert_eq!(ticket.status, "claimed");
}

// a failure while building the support channel must leave the ticket
// exactly as it was: still open, still in the queue, no audit row written.
#[cfg(feature = "standalone")]
#[tokio::test]
async fn failed_channel_creation_leaves_the_ticket_open() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;

    let admin = db::auth::create_user(&auth, "admin", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&admin)
        .execute(&auth)
        .await
        .unwrap();
    let requester = db::auth::create_user(&auth, "member", "h").await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let admin_session = db::auth::create_session(&auth, &admin).await.unwrap();

    let ticket_id = db::support_tickets::create(&chat, &requester, Some(1), "general", "help me")
        .await
        .unwrap();

    // Force channel creation to fail partway through: `claim_ticket` seeds the
    // new room with a message after creating it and adding members, so
    // dropping `messages` makes that insert fail deterministically without
    // touching anything the earlier, successful steps depend on.
    sqlx::query("DROP TABLE messages")
        .execute(&chat)
        .await
        .unwrap();

    let app: Router = routes::build_router(state_from(auth.clone(), chat.clone(), settings));

    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/admin/support/{ticket_id}/claim"))
        .header(header::COOKIE, format!("session={admin_session}"))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert!(
        res.status().is_server_error() || res.status().is_client_error(),
        "channel creation failure surfaces as an error, got {}",
        res.status()
    );

    // The ticket was left exactly as it was: still open, still in the queue.
    assert_eq!(db::support_tickets::count_open(&chat).await.unwrap(), 1);
    let ticket = db::support_tickets::get(&chat, ticket_id)
        .await
        .unwrap()
        .expect("ticket still exists");
    assert_eq!(ticket.status, "open");

    // No audit row was written for a claim that never completed.
    let audit_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mod_actions WHERE action='support_claimed' AND target_user=?",
    )
    .bind(format!("ticket#{ticket_id}"))
    .fetch_one(&chat)
    .await
    .unwrap();
    assert_eq!(audit_rows, 0, "no audit row for a failed claim");
}

// two admins racing to claim the same ticket must produce exactly one
// channel-creating winner, and the loser must not see an error page.
#[cfg(feature = "standalone")]
#[tokio::test]
async fn concurrent_claims_have_exactly_one_winner() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;

    let admin = db::auth::create_user(&auth, "admin", "h").await.unwrap();
    let admin2 = db::auth::create_user(&auth, "admin2", "h").await.unwrap();
    for a in [&admin, &admin2] {
        sqlx::query("UPDATE users SET role='admin' WHERE id=?")
            .bind(a)
            .execute(&auth)
            .await
            .unwrap();
    }
    let requester = db::auth::create_user(&auth, "member", "h").await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let admin_session = db::auth::create_session(&auth, &admin).await.unwrap();
    let admin2_session = db::auth::create_session(&auth, &admin2).await.unwrap();

    let ticket_id = db::support_tickets::create(&chat, &requester, Some(1), "general", "help me")
        .await
        .unwrap();

    let app: Router =
        routes::build_router(state_from(auth.clone(), chat.clone(), settings.clone()));

    let claim = |session: String| {
        let app = app.clone();
        async move {
            let req = Request::builder()
                .method(Method::POST)
                .uri(format!("/admin/support/{ticket_id}/claim"))
                .header(header::COOKIE, format!("session={session}"))
                .body(Body::empty())
                .unwrap();
            app.oneshot(req).await.unwrap()
        }
    };

    let (res1, res2) = tokio::join!(claim(admin_session), claim(admin2_session));

    // Neither admin sees an error page: the loser gets the queue OOB refresh
    // ( builds the channel before flipping status, so both attempts may
    // successfully create their own room; only one becomes the ticket's
    // official channel, and the other is logged as orphaned).
    assert_eq!(res1.status(), StatusCode::OK);
    assert_eq!(res2.status(), StatusCode::OK);

    assert_eq!(db::support_tickets::count_open(&chat).await.unwrap(), 0);
    let ticket = db::support_tickets::get(&chat, ticket_id)
        .await
        .unwrap()
        .expect("ticket still exists");
    assert_eq!(ticket.status, "claimed");

    // Exactly one admin's claim was recorded as the winner: one audit row.
    let audit_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mod_actions WHERE action='support_claimed' AND target_user=?",
    )
    .bind(format!("ticket#{ticket_id}"))
    .fetch_one(&chat)
    .await
    .unwrap();
    assert_eq!(
        audit_rows, 1,
        "exactly one channel-creating winner is audited"
    );
}

// pending support requests surface outside the admin section - an
// admin-only rail tile (every page) and a Home dashboard card - so an admin does
// not have to be in /admin to see the queue. A non-admin sees neither.
// the admin-home pending-support card is standalone-only (see above).
// the Home card is also AI-gated like the rail tile and admin nav tab
//, so with the AI help desk off the card renders no ticket content.
#[cfg(feature = "standalone")]
#[tokio::test]
async fn pending_support_surfaces_on_home_for_admins_only() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;

    let admin = db::auth::create_user(&auth, "admin", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&admin)
        .execute(&auth)
        .await
        .unwrap();
    let requester = db::auth::create_user(&auth, "member", "h").await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let admin_session = db::auth::create_session(&auth, &admin).await.unwrap();
    let member_session = db::auth::create_session(&auth, &requester).await.unwrap();
    db::support_tickets::create(&chat, &requester, Some(1), "general", "printer on fire")
        .await
        .unwrap();

    let app: Router = routes::build_router(state_from(auth.clone(), chat.clone(), settings));

    let home = |session: String| {
        let app = app.clone();
        async move {
            let req = Request::builder()
                .method(Method::GET)
                .uri("/?home=1")
                .header(header::COOKIE, format!("session={session}"))
                .body(Body::empty())
                .unwrap();
            let res = app.oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8(bytes.to_vec()).unwrap()
        }
    };

    // Admin, AI help desk off (unconfigured in this test): rail tile + admin nav
    // tab are hidden via the injected branding style, and the Home
    // dashboard card now renders no ticket content either, matching.
    let admin_home = home(admin_session).await;
    assert!(
        admin_home.contains(".lc-rail-support,.lc-admin-support-tab{display:none}"),
        "with the AI help desk off, the support entries are hidden via the injected style"
    );
    assert!(
        admin_home.contains("lc-home-support-card"),
        "the card's container stays in the DOM for the live OOB swap target"
    );
    assert!(
        !admin_home.contains("printer on fire"),
        "with the AI help desk off, the Home dashboard card ships no ticket content either"
    );

    // Non-admin: neither surface.
    let member_home = home(member_session).await;
    assert!(
        !member_home.contains("lc-rail-support"),
        "a non-admin never sees the Support rail tile"
    );
    assert!(
        !member_home.contains("printer on fire"),
        "a non-admin never sees pending support content"
    );
}

// with the AI help desk on, the Home dashboard card renders exactly
// as it did before the gate - the pending ticket is visible to the admin.
#[cfg(feature = "standalone")]
#[tokio::test]
async fn pending_support_card_renders_on_home_when_ai_help_desk_is_on() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;
    enable_ai(&settings).await;

    let admin = db::auth::create_user(&auth, "admin", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&admin)
        .execute(&auth)
        .await
        .unwrap();
    let requester = db::auth::create_user(&auth, "member", "h").await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let admin_session = db::auth::create_session(&auth, &admin).await.unwrap();
    db::support_tickets::create(&chat, &requester, Some(1), "general", "printer on fire")
        .await
        .unwrap();

    let app: Router =
        routes::build_router(state_with_embeddings(auth.clone(), chat.clone(), settings));

    let req = Request::builder()
        .method(Method::GET)
        .uri("/?home=1")
        .header(header::COOKIE, format!("session={admin_session}"))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let admin_home = String::from_utf8(bytes.to_vec()).unwrap();

    assert!(
        !admin_home.contains(".lc-rail-support,.lc-admin-support-tab{display:none}"),
        "with the AI help desk on, the support entries are not hidden"
    );
    assert!(
        admin_home.contains("lc-home-support-card") && admin_home.contains("printer on fire"),
        "with the AI help desk on, the Home dashboard card shows the pending request"
    );
}

// the plain `/support <question>` slash command (handle_support's
// echo_asker=false path, slash.rs) writes no asker-authored row, so the only
// place `question` can leak a quarantined link into the room is the
// assistant's quoted header. Regression for the gap found in review: that
// header must hide the question on a Quarantine match exactly like the
// echoed-row (support panel) path does.
#[tokio::test]
async fn support_slash_command_quarantined_by_link_filter_hides_question_in_header() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;

    let admin = db::auth::create_user(&auth, "admin", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&admin)
        .execute(&auth)
        .await
        .unwrap();
    let member = db::auth::create_user(&auth, "member", "h").await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let session = db::auth::create_session(&auth, &member).await.unwrap();
    enable_ai(&settings).await;
    db::settings::set_setting(&settings, "link_filter_enabled", "true")
        .await
        .unwrap();
    db::anti_spam::insert_rule(
        &chat,
        "*.spammy.net",
        db::anti_spam::FilterAction::Quarantine,
        "admin",
    )
    .await
    .unwrap();

    let app: Router =
        routes::build_router(state_with_embeddings(auth.clone(), chat.clone(), settings));

    let req = Request::builder()
        .method(Method::POST)
        .uri("/room/1/messages")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("session={session}"))
        .body(Body::from(
            "body=/support+see+https://foo.spammy.net+for+the+answer",
        ))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    // echo_asker=false: the asker's own question is never inserted as a row.
    let asker_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE user_id=?")
        .bind(&member)
        .fetch_one(&chat)
        .await
        .unwrap();
    assert_eq!(asker_rows, 0, "the slash command echoes no asker row");

    let bot = db::auth::find_user_by_username(&auth, "assistant")
        .await
        .unwrap()
        .expect("assistant bot created");
    let header_row: String = sqlx::query_scalar(
        "SELECT body FROM messages WHERE room_id=1 AND user_id=? ORDER BY id ASC LIMIT 1",
    )
    .bind(&bot.id)
    .fetch_one(&chat)
    .await
    .unwrap();
    assert!(
        !header_row.contains("spammy.net"),
        "the assistant's quoted header must not repeat the quarantined question, got: {header_row}"
    );

    let logged: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mod_actions WHERE action='link_quarantine' AND target_user=?",
    )
    .bind(&member)
    .fetch_one(&chat)
    .await
    .unwrap();
    assert_eq!(logged, 1, "the quarantine catch is still logged for audit");
}

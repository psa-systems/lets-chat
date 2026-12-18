//! jump-to-date endpoints (`GET /room/{id}/days` and `/room/{id}/jump`).
//!
//! The day index is a room-scoped server query, and a day outside the loaded
//! pages resolves server-side to the `?at=` permalink path, which stretches the
//! bounded first page back to render the target. Seeds days more than one page
//! apart so the old/middle days are not in the default first page.

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use lets_chat::{db, routes, state::AppState, ws::hub::Hub};
use sqlx::SqlitePool;
use std::sync::Arc;
use tower::ServiceExt;

use crate::common;

struct TestApp {
    app: Router,
    chat: SqlitePool,
    alice_id: String,
    alice_session: String,
}

async fn setup() -> TestApp {
    let auth = common::auth_pool().await;
    let chat = common::chat_pool().await;
    let settings = common::settings_pool().await;

    let alice_id = db::auth::create_user(&auth, "alice", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&alice_id)
        .execute(&auth)
        .await
        .unwrap();
    let alice_session = db::auth::create_session(&auth, &alice_id).await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();

    let bg = lets_chat::bg::spawn(auth.clone());
    let state = AppState {
        geoip: None,
        login_approval_enabled: false,
        auth,
        chat: chat.clone(),
        settings,
        hub: Arc::new(Hub::new()),
        asset_version: "test".into(),
        last_seen_ledger: lets_chat::auth::new_last_seen_ledger(),
        activity_ledger: lets_chat::auth::new_last_seen_ledger(),
        bg,
        // None => the 2FA enrollment middleware is inactive, so authed GETs are
        // not redirected to /settings/2fa/setup.
        secret_key: None,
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
    let app = routes::build_router(state);
    TestApp {
        app,
        chat,
        alice_id,
        alice_session,
    }
}

/// Insert one top-level message in room 1 at an explicit UTC timestamp; returns
/// its id.
async fn seed(chat: &SqlitePool, author: &str, ts: &str, body: &str) -> i64 {
    // `last_insert_rowid()` is connection-local; read it off the execute result
    // rather than a separate pooled query, which may land on another connection.
    sqlx::query("INSERT INTO messages (room_id, user_id, body, created_at) VALUES (1, ?, ?, ?)")
        .bind(author)
        .bind(body)
        .bind(ts)
        .execute(chat)
        .await
        .unwrap()
        .last_insert_rowid()
}

async fn get(app: &Router, sess: &str, uri: &str) -> (StatusCode, Option<String>, String) {
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::COOKIE, format!("session={sess}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let body =
        String::from_utf8(to_bytes(resp.into_body(), 10 << 20).await.unwrap().to_vec()).unwrap();
    (status, location, body)
}

#[tokio::test]
async fn jump_to_date_spans_the_whole_room() {
    let t = setup().await;

    // An old day and a middle day, each far below the first page.
    let old_id = seed(&t.chat, &t.alice_id, "2020-01-01 12:00:00", "old-day-msg").await;
    let mid_id = seed(&t.chat, &t.alice_id, "2020-03-01 09:00:00", "mid-day-msg").await;
    // A recent day with more than one page of messages, so the default first
    // page (TIMELINE_PAGE = 50) holds only this day and the older two are not
    // loaded.
    for i in 0..60 {
        seed(
            &t.chat,
            &t.alice_id,
            &format!("2020-06-01 12:{i:02}:00"),
            &format!("recent-{i}"),
        )
        .await;
    }

    // Day index comes from the server, covering all three days.
    let (st, _, body) = get(&t.app, &t.alice_session, "/room/1/days").await;
    assert_eq!(st, StatusCode::OK);
    for day in ["2020-01-01", "2020-03-01", "2020-06-01"] {
        assert!(body.contains(day), "day index missing {day}: {body}");
    }

    // Jump to the middle day redirects to the first message on/after it via ?at=.
    let (st, loc, _) = get(&t.app, &t.alice_session, "/room/1/jump?day=2020-03-01").await;
    assert!(st.is_redirection(), "expected redirect, got {st}");
    assert_eq!(
        loc.as_deref(),
        Some(format!("/room/1?at={mid_id}#msg-{mid_id}").as_str())
    );

    // That target is NOT in the default page but renders once ?at= stretches it.
    let (st, _, body) = get(&t.app, &t.alice_session, &format!("/room/1?at={mid_id}")).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        body.contains("mid-day-msg"),
        "jump target was not rendered in the stretched page"
    );

    // The oldest day resolves to its own first message too.
    let (_, loc, _) = get(&t.app, &t.alice_session, "/room/1/jump?day=2020-01-01").await;
    assert_eq!(
        loc.as_deref(),
        Some(format!("/room/1?at={old_id}#msg-{old_id}").as_str())
    );

    // A malformed day is a 400.
    let (st, _, _) = get(&t.app, &t.alice_session, "/room/1/jump?day=not-a-date").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // A day with no message on or after it lands on the room, no ?at=.
    let (_, loc, _) = get(&t.app, &t.alice_session, "/room/1/jump?day=2099-01-01").await;
    assert_eq!(loc.as_deref(), Some("/room/1"));
}

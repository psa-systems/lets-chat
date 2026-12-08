//! LC-796: jump-to-date spans the whole room. The day index comes from a
//! room-scoped query, and a day outside the loaded pages resolves server-side
//! to the `?at=` permalink path, which renders the target.
use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use lets_chat::{db, routes, state::AppState, ws::hub::Hub};
use sqlx::{Row, SqlitePool};
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

fn ensure_tempdir() -> &'static str {
    static TEMPDIR: OnceLock<String> = OnceLock::new();
    TEMPDIR
        .get_or_init(|| {
            let p = std::env::temp_dir().join(format!("lc-796-tests-{}", std::process::id()));
            std::fs::create_dir_all(&p).expect("create test data dir");
            db::set_data_dir(p.to_string_lossy().to_string());
            p.to_string_lossy().to_string()
        })
        .as_str()
}

mod common;

struct TestApp {
    app: Router,
    viewer_id: String,
    viewer_session: String,
    auth: SqlitePool,
    chat: SqlitePool,
}

async fn app() -> TestApp {
    ensure_tempdir();
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;
    let viewer_id = db::auth::create_user(&auth, "viewer", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin', totp_enabled=1 WHERE id=?")
        .bind(&viewer_id)
        .execute(&auth)
        .await
        .unwrap();
    let viewer_session = db::auth::create_session(&auth, &viewer_id).await.unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let auth_for_test = auth.clone();
    let chat_for_test = chat.clone();
    let bg = lets_chat::bg::spawn(auth.clone());
    let state = AppState {
        geoip: None,
        login_approval_enabled: false,
        auth,
        chat,
        settings,
        hub: Arc::new(Hub::new()),
        asset_version: "test".into(),
        last_seen_ledger: lets_chat::auth::new_last_seen_ledger(),
        activity_ledger: lets_chat::auth::new_last_seen_ledger(),
        bg: bg.clone(),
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
    let app = routes::build_router(state);
    TestApp {
        app,
        viewer_id,
        viewer_session,
        auth: auth_for_test,
        chat: chat_for_test,
    }
}

async fn get(app: &Router, sess: &str, uri: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::COOKIE, format!("session={sess}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let body =
        String::from_utf8(to_bytes(resp.into_body(), 10 << 20).await.unwrap().to_vec()).unwrap();
    (status, body)
}

/// Seed `n` messages in room 1 on `day` with bodies `{tag}-NNNNN`, in one
/// statement. Returns the new ids, ascending.
async fn seed_day(t: &TestApp, author: &str, day: &str, tag: &str, n: i64) -> Vec<i64> {
    let before: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM messages")
        .fetch_one(&t.chat)
        .await
        .unwrap();
    sqlx::query(
        "WITH RECURSIVE c(x) AS (SELECT 0 UNION ALL SELECT x + 1 FROM c WHERE x < ?) \
         INSERT INTO messages (room_id, user_id, body, created_at) \
         SELECT 1, ?, printf('%s-%05d', ?, x), ? || printf(' 12:%02d:%02d', x / 60 % 60, x % 60) FROM c",
    )
    .bind(n - 1)
    .bind(author)
    .bind(tag)
    .bind(day)
    .execute(&t.chat)
    .await
    .unwrap();
    sqlx::query("SELECT id FROM messages WHERE id > ? ORDER BY id")
        .bind(before)
        .fetch_all(&t.chat)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.get::<i64, _>(0))
        .collect()
}

async fn redirect_target(t: &TestApp, uri: &str) -> (StatusCode, Option<String>) {
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::COOKIE, format!("session={}", t.viewer_session))
        .body(Body::empty())
        .unwrap();
    let resp = t.app.clone().oneshot(req).await.unwrap();
    let loc = resp
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_string());
    (resp.status(), loc)
}

#[tokio::test]
async fn jump_to_a_day_outside_the_loaded_pages_renders_its_first_message() {
    let t = app().await;
    let poster = db::auth::create_user(&t.auth, "poster", "h").await.unwrap();
    db::enclave::backfill_general_membership(&t.auth, &t.chat)
        .await
        .unwrap();
    let jan = seed_day(&t, &poster, "2026-01-05", "jan", 20).await;
    let feb = seed_day(&t, &poster, "2026-02-10", "feb", 200).await;
    let mar = seed_day(&t, &poster, "2026-03-15", "mar", 100).await;
    db::chat::set_last_read(&t.chat, &t.viewer_id, 1, *mar.last().unwrap())
        .await
        .unwrap();

    // The first page holds only March, so January and February are not loaded.
    let (status, page) = get(&t.app, &t.viewer_session, "/room/1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!page.contains("jan-00000") && !page.contains("feb-00000"));

    // The day index covers the whole room.
    let (status, days) = get(&t.app, &t.viewer_session, "/room/1/days").await;
    assert_eq!(status, StatusCode::OK);
    let days: serde_json::Value = serde_json::from_str(&days).unwrap();
    let days: Vec<&str> = days["days"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap())
        .collect();
    for d in ["2026-01-05", "2026-02-10", "2026-03-15"] {
        assert!(days.contains(&d), "day index must include {d}: {days:?}");
    }

    // A day with no messages lands on the next day that has some.
    let (status, loc) = redirect_target(&t, "/room/1/jump?day=2026-01-20").await;
    assert!(status.is_redirection());
    let loc = loc.unwrap();
    assert_eq!(loc, format!("/room/1?at={0}#msg-{0}", feb[0]));
    let (_, landed) = get(&t.app, &t.viewer_session, loc.split('#').next().unwrap()).await;
    assert!(
        landed.contains("feb-00000"),
        "the jump target renders in the page"
    );

    let (_, loc) = redirect_target(&t, "/room/1/jump?day=2026-01-05").await;
    assert_eq!(loc.unwrap(), format!("/room/1?at={0}#msg-{0}", jan[0]));
    let (_, loc) = redirect_target(&t, "/room/1/jump?day=2027-01-01").await;
    assert_eq!(loc.unwrap(), "/room/1");
    let (status, _) = redirect_target(&t, "/room/1/jump?day=nope").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

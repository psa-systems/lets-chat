//! the room and DM timeline render one bounded page (stretched back to
//! the unread watermark or an `?at=` target), older pages load through
//! `/room/{id}/timeline?before=`, and response size no longer grows with
//! room age.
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
            let p = std::env::temp_dir().join(format!("lc-779-tests-{}", std::process::id()));
            std::fs::create_dir_all(&p).expect("create test data dir");
            db::set_data_dir(p.to_string_lossy().to_string());
            p.to_string_lossy().to_string()
        })
        .as_str()
}

use crate::common;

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

/// Seed `n` top-level messages in room 1 with zero-padded bodies `body-NNNNN`,
/// in one statement. Returns the ids in ascending order.
async fn seed(t: &TestApp, author: &str, from: i64, n: i64) -> Vec<i64> {
    sqlx::query(
        "WITH RECURSIVE c(x) AS (SELECT ? UNION ALL SELECT x + 1 FROM c WHERE x < ?) \
         INSERT INTO messages (room_id, user_id, body) \
         SELECT 1, ?, printf('body-%05d', x) FROM c",
    )
    .bind(from)
    .bind(from + n - 1)
    .bind(author)
    .execute(&t.chat)
    .await
    .unwrap();
    sqlx::query("SELECT id FROM messages WHERE room_id = 1 AND parent_id IS NULL ORDER BY id")
        .fetch_all(&t.chat)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.get::<i64, _>(0))
        .collect()
}

async fn other_author(t: &TestApp) -> String {
    let id = db::auth::create_user(&t.auth, "poster", "h").await.unwrap();
    db::enclave::backfill_general_membership(&t.auth, &t.chat)
        .await
        .unwrap();
    id
}

async fn mark_read_through(t: &TestApp, id: i64) {
    db::chat::set_last_read(&t.chat, &t.viewer_id, 1, id)
        .await
        .unwrap();
}

async fn set_day(t: &TestApp, id: i64, day: &str) {
    sqlx::query("UPDATE messages SET created_at = ? || ' 12:00:00' WHERE id = ?")
        .bind(day)
        .bind(id)
        .execute(&t.chat)
        .await
        .unwrap();
}

#[tokio::test]
async fn first_page_is_bounded_and_links_older_pages() {
    let t = app().await;
    let poster = other_author(&t).await;
    let ids = seed(&t, &poster, 0, 120).await;
    mark_read_through(&t, *ids.last().unwrap()).await;

    let (status, body) = get(&t.app, &t.viewer_session, "/room/1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("body-00119"), "newest row renders");
    assert!(body.contains("body-00070"), "page holds the newest 50 rows");
    assert!(
        !body.contains("body-00069"),
        "rows older than the page are not rendered"
    );
    let cursor = ids[ids.len() - 50];
    let older = format!("/room/1/timeline?before={cursor}");
    assert!(
        body.contains(&older),
        "sentinel points at the oldest loaded row"
    );

    let (status, page) = get(&t.app, &t.viewer_session, &older).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("body-00020") && page.contains("body-00069"));
    assert!(!page.contains("body-00019"));
    assert!(
        page.contains(&format!("id=\"msg-{cursor}\""))
            && page.contains("hx-swap-oob=\"outerHTML\""),
        "the old boundary row is re-rendered out of band"
    );
    let next = format!("/room/1/timeline?before={}", ids[20]);
    assert!(
        page.contains(&next),
        "the older page carries the next sentinel"
    );

    let (_, last) = get(&t.app, &t.viewer_session, &next).await;
    assert!(last.contains("body-00000") && last.contains("body-00019"));
    assert!(
        !last.contains("/room/1/timeline?before="),
        "history exhausted: no sentinel"
    );
}

#[tokio::test]
async fn first_page_stretches_to_the_unread_watermark() {
    let t = app().await;
    let poster = other_author(&t).await;
    let ids = seed(&t, &poster, 0, 200).await;
    // Read through row 9, so row 10 is the first unread, far above the page.
    mark_read_through(&t, ids[9]).await;

    let (status, body) = get(&t.app, &t.viewer_session, "/room/1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("body-00010"),
        "the first unread row is on the page"
    );
    assert!(
        body.contains("data-unread-divider"),
        "the unread divider is placed"
    );
    let divider = body.find("data-unread-divider").unwrap();
    assert!(
        divider < body.find("body-00010").unwrap() && divider > body.find("body-00009").unwrap(),
        "the divider sits directly above the first unread row"
    );
}

#[tokio::test]
async fn unread_divider_sits_at_the_top_when_the_watermark_predates_the_first_page() {
    let t = app().await;
    let poster = other_author(&t).await;
    let ids = seed(&t, &poster, 0, 600).await;
    // The watermark is far older than the stretch cap, so the unread row
    // itself never loads; the divider must still land correctly, at the
    // top of what did load rather than vanishing or landing elsewhere.
    mark_read_through(&t, ids[0]).await;

    let (status, body) = get(&t.app, &t.viewer_session, "/room/1").await;
    assert_eq!(status, StatusCode::OK);
    let oldest_loaded_idx = ids.len() - 500;
    let oldest_loaded = ids[oldest_loaded_idx];
    assert!(
        body.contains(&format!("body-{:05}", oldest_loaded_idx)),
        "the page stretches back only to the cap"
    );
    assert!(
        !body.contains(&format!("body-{:05}", oldest_loaded_idx - 1)),
        "rows beyond the cap are not rendered"
    );
    let divider = body.find("data-unread-divider").unwrap();
    assert!(
        divider
            < body
                .find(&format!("body-{:05}", oldest_loaded_idx))
                .unwrap(),
        "with the unread row unloaded, the divider sits above the oldest loaded row"
    );
    assert!(
        body.contains(&format!("/room/1/timeline?before={oldest_loaded}")),
        "history older than the watermark still loads through the sentinel"
    );
}

#[tokio::test]
async fn at_query_stretches_to_a_permalink_target() {
    let t = app().await;
    let poster = other_author(&t).await;
    let ids = seed(&t, &poster, 0, 200).await;
    mark_read_through(&t, *ids.last().unwrap()).await;

    let (status, body) = get(&t.app, &t.viewer_session, &format!("/room/1?at={}", ids[5])).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("body-00005"),
        "the permalink target is rendered"
    );

    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/m/{}", ids[5]))
        .header(header::COOKIE, format!("session={}", t.viewer_session))
        .body(Body::empty())
        .unwrap();
    let resp = t.app.clone().oneshot(req).await.unwrap();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(location, format!("/room/1?at={0}#msg-{0}", ids[5]));
}

#[tokio::test]
async fn older_page_blanks_a_divider_that_no_longer_starts_a_day() {
    let t = app().await;
    let poster = other_author(&t).await;
    let ids = seed(&t, &poster, 0, 120).await;
    mark_read_through(&t, *ids.last().unwrap()).await;
    // The boundary row (the first page's oldest, ids[70]) and the older
    // page's newest row (ids[69]) share a day: the boundary's divider,
    // rendered on the first page, is redundant once the join shows an
    // earlier same-day row above it.
    let cursor = ids[ids.len() - 50];
    set_day(&t, ids[69], "2026-01-02").await;
    set_day(&t, cursor, "2026-01-02").await;

    let (status, page) = get(
        &t.app,
        &t.viewer_session,
        &format!("/room/1/timeline?before={cursor}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains(&format!("id=\"lc-daydiv-{cursor}\"")) && page.contains("hidden"),
        "the boundary's now-redundant day divider is blanked out of band"
    );
}

#[tokio::test]
async fn older_page_keeps_a_divider_that_still_starts_a_day() {
    let t = app().await;
    let poster = other_author(&t).await;
    let ids = seed(&t, &poster, 0, 120).await;
    mark_read_through(&t, *ids.last().unwrap()).await;
    // The boundary row (ids[70]) starts a new day relative to the older
    // page's newest row (ids[69]): its divider from the first page is
    // still correct and must not be blanked.
    let cursor = ids[ids.len() - 50];
    set_day(&t, ids[69], "2026-01-01").await;
    set_day(&t, cursor, "2026-01-02").await;

    let (status, page) = get(
        &t.app,
        &t.viewer_session,
        &format!("/room/1/timeline?before={cursor}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !page.contains(&format!("id=\"lc-daydiv-{cursor}\"")),
        "a divider that still starts a day is never blanked"
    );
}

#[tokio::test]
async fn response_size_does_not_grow_with_room_age() {
    let t = app().await;
    let poster = other_author(&t).await;
    let ids = seed(&t, &poster, 0, 100).await;
    mark_read_through(&t, *ids.last().unwrap()).await;
    let (_, small) = get(&t.app, &t.viewer_session, "/room/1").await;

    let ids = seed(&t, &poster, 100, 9_900).await;
    mark_read_through(&t, *ids.last().unwrap()).await;
    let (status, large) = get(&t.app, &t.viewer_session, "/room/1").await;
    assert_eq!(status, StatusCode::OK);
    let (s, l) = (small.len() as f64, large.len() as f64);
    assert!(
        (l - s).abs() / s <= 0.20,
        "10,000-row room must render within 20% of a 100-row room: {s} vs {l}"
    );
}

//! the sidebar, switcher and forward picker each resolved every DM peer
//! with its own block check and user lookup, so page chrome cost two auth
//! queries per DM conversation. These tests pin the shared `dm_peer_rows` path
//! to a fixed query count, using the same global query-capturing subscriber as
//! `lc782_batched_row_lookups.rs`.
use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use lets_chat::{db, routes, state::AppState, ws::hub::Hub};
use sqlx::SqlitePool;
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

fn ensure_tempdir() -> &'static str {
    static TEMPDIR: OnceLock<String> = OnceLock::new();
    TEMPDIR
        .get_or_init(|| {
            let p = std::env::temp_dir().join(format!("lc-786-tests-{}", std::process::id()));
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

// `sqlx-sqlite` runs every query on a dedicated per-connection worker thread
// (see `sqlx-sqlite`'s `connection/worker.rs`), not on the async task's own
// thread, so `tracing::subscriber::set_default`'s thread-local override (what
// `common::CapturingSubscriber` is designed for) never reaches it: the worker
// thread falls back to the process-wide GLOBAL default instead. Installing the
// capture there means it stays live for the rest of this test binary and sees
// every thread, so access to the shared event log is serialized through
// `SERIAL` and drained before each render to keep the tests in this file from
// reading each other's queries.
static EVENTS: std::sync::LazyLock<std::sync::Arc<std::sync::Mutex<Vec<String>>>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
static SERIAL: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

struct GlobalCapturingSubscriber;

impl tracing::Subscriber for GlobalCapturingSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct FieldsToString(String);
        impl tracing::field::Visit for FieldsToString {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if !self.0.is_empty() {
                    self.0.push(' ');
                }
                self.0.push_str(&format!("{}={:?}", field.name(), value));
            }
        }
        let mut visitor = FieldsToString(String::new());
        event.record(&mut visitor);
        EVENTS.lock().unwrap().push(visitor.0);
    }
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

fn install_global_subscriber() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::subscriber::set_global_default(GlobalCapturingSubscriber).ok();
    });
}

/// Render `uri` and return every `sqlx::query` event logged anywhere in the
/// process during that render.
async fn queries_for(app: &Router, sess: &str, uri: &str) -> (StatusCode, String, Vec<String>) {
    install_global_subscriber();
    let _guard = SERIAL.lock().await;
    EVENTS.lock().unwrap().clear();
    let (status, body) = get(app, sess, uri).await;
    let logged = EVENTS.lock().unwrap().clone();
    (status, body, logged)
}

fn matching(events: &[String], needle: &str) -> usize {
    events.iter().filter(|e| e.contains(needle)).count()
}

// ── blocked_peer_ids ────────────────────────────────────────────────────────

/// The batched block check must agree with `is_blocked_either_way` per
/// candidate, for a block in each direction and for an unblocked candidate.
#[tokio::test(flavor = "current_thread")]
async fn blocked_peer_ids_matches_is_blocked_either_way() {
    let t = app().await;
    let blocked_by_viewer = db::auth::create_user(&t.auth, "blocked-by-viewer", "h")
        .await
        .unwrap();
    let blocks_viewer = db::auth::create_user(&t.auth, "blocks-viewer", "h")
        .await
        .unwrap();
    let friend = db::auth::create_user(&t.auth, "friend", "h").await.unwrap();
    db::auth::block_user(&t.auth, &t.viewer_id, &blocked_by_viewer)
        .await
        .unwrap();
    db::auth::block_user(&t.auth, &blocks_viewer, &t.viewer_id)
        .await
        .unwrap();

    let candidates = [
        blocked_by_viewer.as_str(),
        blocks_viewer.as_str(),
        friend.as_str(),
    ];
    let batched = db::auth::blocked_peer_ids(&t.auth, &t.viewer_id, &candidates)
        .await
        .unwrap();
    for c in candidates {
        let single = db::auth::is_blocked_either_way(&t.auth, &t.viewer_id, c)
            .await
            .unwrap();
        assert_eq!(batched.contains(c), single, "mismatch for candidate {c}");
    }
    assert_eq!(batched.len(), 2);
    assert!(db::auth::blocked_peer_ids(&t.auth, &t.viewer_id, &[])
        .await
        .unwrap()
        .is_empty());
}

// ── sidebar DM peers ────────────────────────────────────────────────────────

async fn open_dm(t: &TestApp, viewer: &str, peer_name: &str) -> String {
    let peer = db::auth::create_user(&t.auth, peer_name, "h")
        .await
        .unwrap();
    db::chat::find_or_create_dm_room(&t.chat, "dm", viewer, &peer)
        .await
        .unwrap();
    peer
}

/// A viewer with 30 DM conversations must cost the page chrome exactly as many
/// queries as a viewer with 1, and a blocked peer's DM must stay hidden.
#[tokio::test(flavor = "current_thread")]
async fn sidebar_dm_peers_cost_is_fixed_regardless_of_dm_count() {
    let t = app().await;
    // Two plain members, so role-dependent chrome is identical for both.
    let one_id = db::auth::create_user(&t.auth, "one", "h").await.unwrap();
    let one_session = db::auth::create_session(&t.auth, &one_id).await.unwrap();
    open_dm(&t, &one_id, "solo-peer").await;

    let many_id = db::auth::create_user(&t.auth, "many", "h").await.unwrap();
    let many_session = db::auth::create_session(&t.auth, &many_id).await.unwrap();
    for i in 0..30 {
        open_dm(&t, &many_id, &format!("many-peer-{i}")).await;
    }
    let hidden = open_dm(&t, &many_id, "hidden-peer").await;
    db::auth::block_user(&t.auth, &hidden, &many_id)
        .await
        .unwrap();
    db::enclave::backfill_general_membership(&t.auth, &t.chat)
        .await
        .unwrap();

    // Warm per-user first-visit writes so both measured renders are steady state.
    for sess in [&one_session, &many_session, &t.viewer_session] {
        queries_for(&t.app, sess, "/inbox").await;
    }
    let (status_one, body_one, one) = queries_for(&t.app, &one_session, "/inbox").await;
    let (status_many, body_many, many) = queries_for(&t.app, &many_session, "/inbox").await;
    assert_eq!(status_one, StatusCode::OK);
    assert_eq!(status_many, StatusCode::OK);
    assert!(
        body_one.contains("solo-peer"),
        "expected the 1-DM sidebar row"
    );
    assert!(
        body_many.contains("many-peer-0"),
        "expected the 30-DM sidebar rows"
    );
    assert!(
        !body_many.contains("hidden-peer"),
        "a DM with a peer blocked either way must stay hidden"
    );

    assert_eq!(
        matching(&many, "FROM user_blocks"),
        matching(&one, "FROM user_blocks"),
        "block checks must not scale with DM count, 1 DM: {one:?}, 30 DMs: {many:?}"
    );
    assert_eq!(
        matching(&many, "FROM users WHERE id"),
        matching(&one, "FROM users WHERE id"),
        "peer lookups must not scale with DM count, 1 DM: {one:?}, 30 DMs: {many:?}"
    );
    assert_eq!(
        matching(&many, "JOIN room_members m2"),
        matching(&one, "JOIN room_members m2"),
        "DM room/peer listing must not scale with DM count, 1 DM: {one:?}, 30 DMs: {many:?}"
    );
}

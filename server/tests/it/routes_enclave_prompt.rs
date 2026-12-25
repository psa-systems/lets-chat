//! General is the authoritative auto-default enclave again, so the
//! "create your first enclave" prompt and its two tests are gone.
//!
//! Remaining coverage: an enclave manager can add a bot directly as a member
//! (bots cannot accept invitations), a non-manager cannot, and POST /enclaves
//! rejects an overlong name.

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use lets_chat::ws::events::ChatEvent;
use lets_chat::{db, routes, state::AppState, ws::hub::Hub};
use sqlx::SqlitePool;
use std::sync::Arc;
use tokio::sync::broadcast::error::TryRecvError;
use tower::ServiceExt;

use crate::common;

struct TestApp {
    app: Router,
    auth: SqlitePool,
    chat: SqlitePool,
    hub: Arc<Hub>,
    alice_id: String,
    alice_session: String,
    bob_session: String,
    carol_id: String,
    bot_id: String,
}

async fn setup() -> TestApp {
    let auth = common::auth_pool().await;
    let chat = common::chat_pool().await;
    let settings = common::settings_pool().await;

    let alice_id = db::auth::create_user(&auth, "alice", "h").await.unwrap();
    let bob_id = db::auth::create_user(&auth, "bob", "h").await.unwrap();
    let carol_id = db::auth::create_user(&auth, "carol", "h").await.unwrap();
    // alice is a site admin so she is an enclave owner on the enclaves she
    // creates; bob is a plain user used for the non-manager path.
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&alice_id)
        .execute(&auth)
        .await
        .unwrap();
    let bot_id = db::auth::create_bot(&auth, "helperbot").await.unwrap();

    let alice_session = db::auth::create_session(&auth, &alice_id).await.unwrap();
    let bob_session = db::auth::create_session(&auth, &bob_id).await.unwrap();

    // Deliberately NOT auto-joining General here: these tests exercise the
    // add-bot and create-validation flows with users who start in no community
    // enclave, and each test creates the enclave it needs.

    let bg = lets_chat::bg::spawn(auth.clone());
    let hub = Arc::new(Hub::new());
    let state = AppState {
        geoip: None,
        login_approval_enabled: false,
        auth: auth.clone(),
        chat: chat.clone(),
        settings,
        hub: hub.clone(),
        asset_version: "test".into(),
        last_seen_ledger: lets_chat::auth::new_last_seen_ledger(),
        activity_ledger: lets_chat::auth::new_last_seen_ledger(),
        bg,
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
        auth,
        chat,
        hub,
        alice_id,
        alice_session,
        bob_session,
        carol_id,
        bot_id,
    }
}

async fn post_form(app: &Router, sess: &str, uri: &str, body: String) -> StatusCode {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::COOKIE, format!("session={sess}"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn owner_can_add_bot_to_enclave() {
    let t = setup().await;
    let eid = db::enclave::create_enclave(&t.chat, "alicetown", None, &t.alice_id)
        .await
        .unwrap();

    let status = post_form(
        &t.app,
        &t.alice_session,
        &format!("/enclave/{eid}/members/add-bot"),
        format!("bot_id={}", t.bot_id),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let membership = db::enclave::get_membership(&t.chat, eid, &t.bot_id)
        .await
        .unwrap();
    assert!(
        membership.is_some(),
        "the bot should now be a member of the enclave",
    );
}

#[tokio::test]
async fn non_manager_cannot_add_bot() {
    let t = setup().await;
    // alice owns the enclave; bob is not a member, so cannot manage it.
    let eid = db::enclave::create_enclave(&t.chat, "alicetown", None, &t.alice_id)
        .await
        .unwrap();

    let status = post_form(
        &t.app,
        &t.bob_session,
        &format!("/enclave/{eid}/members/add-bot"),
        format!("bot_id={}", t.bot_id),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    assert!(
        db::enclave::get_membership(&t.chat, eid, &t.bot_id)
            .await
            .unwrap()
            .is_none(),
        "a non-manager must not be able to add a bot",
    );
}

#[tokio::test]
async fn add_bot_rejects_non_bot_user() {
    let t = setup().await;
    let eid = db::enclave::create_enclave(&t.chat, "alicetown", None, &t.alice_id)
        .await
        .unwrap();

    // carol is a normal user, not a bot; the add-bot path must reject her.
    let status = post_form(
        &t.app,
        &t.alice_session,
        &format!("/enclave/{eid}/members/add-bot"),
        format!("bot_id={}", t.carol_id),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    assert!(
        db::enclave::get_membership(&t.chat, eid, &t.carol_id)
            .await
            .unwrap()
            .is_none(),
        "a non-bot user must not be added via the add-bot route",
    );
}

#[tokio::test]
async fn add_bot_rejects_disabled_bot() {
    let t = setup().await;
    let eid = db::enclave::create_enclave(&t.chat, "alicetown", None, &t.alice_id)
        .await
        .unwrap();
    // Disabling a bot (via /admin/bots/{id}/disable) site-bans it; such a bot
    // must not be addable to an enclave.
    sqlx::query("UPDATE users SET is_banned=1 WHERE id=?")
        .bind(&t.bot_id)
        .execute(&t.auth)
        .await
        .unwrap();

    let status = post_form(
        &t.app,
        &t.alice_session,
        &format!("/enclave/{eid}/members/add-bot"),
        format!("bot_id={}", t.bot_id),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        db::enclave::get_membership(&t.chat, eid, &t.bot_id)
            .await
            .unwrap()
            .is_none(),
        "a disabled bot must not be added",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_add_bot_broadcasts_exactly_once() {
    // Two near-simultaneous add-bot requests for the same bot/enclave (double-
    // click or a client retry) both pass the pre-insert membership check; only
    // the winning INSERT may broadcast EnclaveMemberAdded (same defect class as
    // post_discover_join / post_join_by_code, see concurrent_discover_joins_post_one_welcome).
    let t = setup().await;
    let eid = db::enclave::create_enclave(&t.chat, "alicetown", None, &t.alice_id)
        .await
        .unwrap();

    let (_conn_id, mut rx, _) = t.hub.connect(&t.alice_id, "alice");
    t.hub.subscribe_topic(_conn_id, &format!("enclave:{eid}"));

    let uri = format!("/enclave/{eid}/members/add-bot");
    let body = format!("bot_id={}", t.bot_id);
    let (a, b) = tokio::join!(
        post_form(&t.app, &t.alice_session, &uri, body.clone()),
        post_form(&t.app, &t.alice_session, &uri, body),
    );
    assert_eq!(a, StatusCode::SEE_OTHER);
    assert_eq!(b, StatusCode::SEE_OTHER);

    let membership = db::enclave::get_membership(&t.chat, eid, &t.bot_id)
        .await
        .unwrap();
    assert!(membership.is_some(), "the bot should be a member");

    let mut broadcasts = 0;
    loop {
        match rx.try_recv() {
            Ok(ChatEvent::EnclaveMemberAdded { user_id, .. }) if user_id == t.bot_id => {
                broadcasts += 1;
            }
            Ok(_) => continue,
            Err(TryRecvError::Empty) | Err(TryRecvError::Closed) => break,
            Err(TryRecvError::Lagged(_)) => continue,
        }
    }
    assert_eq!(
        broadcasts, 1,
        "concurrent add-bot requests must broadcast EnclaveMemberAdded exactly once"
    );
}

#[tokio::test]
async fn create_enclave_rejects_overlong_name() {
    let t = setup().await;
    let long = "x".repeat(81);
    let status = post_form(&t.app, &t.bob_session, "/enclaves", format!("name={long}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

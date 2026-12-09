//! A moderator force-muting (or unmuting) a `target_user_id` who is not a
//! current participant of the room's voice call must be a no-op, not a
//! silent, unreachable flag that later seeds back at a future joiner.

use lets_chat::routes::test_support::{handle_voice_force_mute, handle_voice_join};
use lets_chat::state::AppState;
use lets_chat::ws::events::ChatEvent;
use lets_chat::ws::hub::{ConnId, Hub};
use lets_chat::{db, models::User};
use std::sync::Arc;

use crate::common;

fn drain(rx: &mut tokio::sync::broadcast::Receiver<ChatEvent>) -> Vec<ChatEvent> {
    let mut out = Vec::new();
    while let Ok(e) = rx.try_recv() {
        out.push(e);
    }
    out
}

fn has_force_mute_seed_for(events: &[ChatEvent], user: &str) -> bool {
    events.iter().any(|e| {
        matches!(e, ChatEvent::VoiceForceMuteChanged { user_id, muted: true, .. } if user_id == user)
    })
}

struct Setup {
    state: AppState,
    hub: Arc<Hub>,
    alice: User,
    alice_id: String,
    bob_id: String,
    room: i64,
}

async fn user_row(state: &AppState, id: &str) -> User {
    db::auth::find_user_by_id(&state.auth, id)
        .await
        .unwrap()
        .expect("user exists")
        .into()
}

async fn setup() -> Setup {
    let dir = std::env::temp_dir().join(format!("lc-voice-force-mute-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create test data dir");
    db::set_data_dir(dir.to_string_lossy().to_string());

    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let settings = common::pool("settings").await;

    // Alice is a site admin, so she passes the room-moderator gate everywhere
    // (mirrors server/tests/it/huddle.rs's setup).
    let a = db::auth::create_user(&auth, "alice", "h").await.unwrap();
    let b = db::auth::create_user(&auth, "bob", "h").await.unwrap();
    sqlx::query("UPDATE users SET role='admin' WHERE id=?")
        .bind(&a)
        .execute(&auth)
        .await
        .unwrap();
    db::enclave::backfill_general_membership(&auth, &chat)
        .await
        .unwrap();
    let room = 1;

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
    let hub = state.hub.clone();
    let alice = user_row(&state, &a).await;
    Setup {
        state,
        hub,
        alice,
        alice_id: a,
        bob_id: b,
        room,
    }
}

/// Joins `alice` to the huddle through the real handler and returns her
/// moderator-side connection id, so each test can issue force-mute frames
/// "as alice".
async fn join_alice(s: &Setup) -> ConnId {
    let (conn, _rx, _) = s.hub.connect(&s.alice_id, "alice");
    handle_voice_join(&s.state, &s.alice, "alice", conn, s.room).await;
    conn
}

#[tokio::test]
async fn force_mute_targeting_a_non_participant_is_a_no_op() {
    let s = setup().await;
    let alice_conn = join_alice(&s).await;

    // "u-999" never joined the room's voice call.
    handle_voice_force_mute(
        &s.state,
        &s.alice,
        "alice",
        alice_conn,
        s.room,
        "u-999",
        true,
    )
    .await;

    assert!(
        !s.hub.voice_force_muted(s.room).contains(&"u-999".to_string()),
        "a target with no voice-call connection must never gain a force-mute entry"
    );
}

#[tokio::test]
async fn force_mute_targeting_a_real_participant_still_mutes_and_broadcasts() {
    let s = setup().await;
    let alice_conn = join_alice(&s).await;

    let (bob_conn, mut bob_rx, _) = s.hub.connect(&s.bob_id, "bob");
    s.hub.subscribe(bob_conn, s.room);
    s.hub.voice_join(bob_conn, s.room);
    let _ = drain(&mut bob_rx); // clear the join announcement

    handle_voice_force_mute(
        &s.state,
        &s.alice,
        "alice",
        alice_conn,
        s.room,
        &s.bob_id,
        true,
    )
    .await;

    assert!(
        s.hub.voice_force_muted(s.room).contains(&s.bob_id),
        "a real participant is still force-muted, unchanged from today"
    );
    assert!(
        has_force_mute_seed_for(&drain(&mut bob_rx), &s.bob_id),
        "the room is still told about a real force-mute"
    );
}

#[tokio::test]
async fn force_unmute_targeting_a_non_participant_remains_a_no_op() {
    let s = setup().await;
    let alice_conn = join_alice(&s).await;

    handle_voice_force_mute(
        &s.state,
        &s.alice,
        "alice",
        alice_conn,
        s.room,
        "u-999",
        false,
    )
    .await;

    assert!(
        !s.hub.voice_force_muted(s.room).contains(&"u-999".to_string()),
        "an unmute targeting a non-participant must stay a no-op, not insert anything"
    );
}

#[tokio::test]
async fn joiner_never_seeds_a_force_mute_change_about_their_own_id() {
    let s = setup().await;
    let alice_conn = join_alice(&s).await;

    // Bob joins, gets force-muted while a real participant, then leaves -
    // leaving clears his force-mute (the invariant this fix depends on).
    let (bob_conn, mut bob_rx, _) = s.hub.connect(&s.bob_id, "bob");
    s.hub.subscribe(bob_conn, s.room);
    s.hub.voice_join(bob_conn, s.room);
    let _ = drain(&mut bob_rx);
    handle_voice_force_mute(
        &s.state,
        &s.alice,
        "alice",
        alice_conn,
        s.room,
        &s.bob_id,
        true,
    )
    .await;
    assert!(s.hub.voice_force_muted(s.room).contains(&s.bob_id));
    lets_chat::routes::test_support::handle_voice_leave(&s.state, bob_conn, "left");
    assert!(
        s.hub.voice_force_muted(s.room).is_empty(),
        "leaving clears the target's own force-mute"
    );

    // A different, never-force-muted user now joins the same room for the
    // first time.
    let carol = db::auth::create_user(&s.state.auth, "carol", "h")
        .await
        .unwrap();
    db::enclave::backfill_general_membership(&s.state.auth, &s.state.chat)
        .await
        .unwrap();
    let carol_user = user_row(&s.state, &carol).await;
    let (carol_conn, mut carol_rx, _) = s.hub.connect(&carol, "carol");
    handle_voice_join(&s.state, &carol_user, "carol", carol_conn, s.room).await;

    assert!(
        !has_force_mute_seed_for(&drain(&mut carol_rx), &carol),
        "the joiner must never receive a seeded force-mute event about their own id"
    );
}

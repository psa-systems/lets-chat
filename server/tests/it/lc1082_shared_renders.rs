//! a muted-room style fan-out used to run `list_blocked_ids_either_way`
//! plus `get_unread_count` once per background recipient, and each admin-topic
//! event re-queried and re-rendered its queue once per admin connection. These
//! tests pin the batched unread helpers to the per-viewer result and the shared
//! admin render to a single run per event.
use lets_chat::db;
use lets_chat::routes::render_context::SharedRender;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::common;

async fn post(chat: &sqlx::SqlitePool, author: &str, parent: Option<i64>) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO messages (room_id, user_id, body, parent_id) VALUES (1, ?, 'm', ?) RETURNING id",
    )
    .bind(author)
    .bind(parent)
    .fetch_one(chat)
    .await
    .unwrap()
}

/// Summing the batched per-author counts, minus each viewer's blocked authors,
/// must equal `get_unread_count` for every viewer.
#[tokio::test]
async fn batched_unread_matches_per_viewer_count() {
    let auth = common::pool("auth").await;
    let chat = common::pool("chat").await;
    let mut ids = Vec::new();
    for name in ["a", "b", "c", "x", "y"] {
        ids.push(db::auth::create_user(&auth, name, "h").await.unwrap());
    }
    let (a, b, c, x, y) = (&ids[0], &ids[1], &ids[2], &ids[3], &ids[4]);

    let first = post(&chat, x, None).await;
    post(&chat, x, None).await;
    post(&chat, x, None).await;
    post(&chat, y, None).await;
    post(&chat, y, None).await;
    post(&chat, a, None).await;
    post(&chat, x, Some(first)).await; // thread reply, never counted
    db::auth::block_user(&auth, a, y).await.unwrap();
    db::auth::block_user(&auth, y, b).await.unwrap();
    db::chat::set_last_read(&chat, c, 1, first).await.unwrap();

    let viewers: Vec<String> = vec![a.clone(), b.clone(), c.clone(), x.clone()];
    let blocked = db::auth::blocked_ids_either_way_for_viewers(&auth, &viewers)
        .await
        .unwrap();
    let by_author = db::chat::unread_by_author_for_members(&chat, 1, &viewers)
        .await
        .unwrap();

    for v in &viewers {
        let single_blocked = db::auth::list_blocked_ids_either_way(&auth, v)
            .await
            .unwrap();
        assert_eq!(blocked.get(v), Some(&single_blocked), "blocked set for {v}");
        let expected = db::chat::get_unread_count(&chat, v, 1, &single_blocked)
            .await
            .unwrap();
        let empty = HashSet::new();
        let bset = blocked.get(v).unwrap_or(&empty);
        let batched: i64 = by_author
            .get(v)
            .map(|rows| {
                rows.iter()
                    .filter(|(author, _)| !bset.contains(author))
                    .map(|(_, n)| n)
                    .sum()
            })
            .unwrap_or(0);
        assert_eq!(batched, expected, "unread for {v}");
    }
}

/// Concurrent recipients of one admin event share a single render.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_render_runs_once_for_all_recipients() {
    let render = SharedRender::default();
    let runs = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let render = render.clone();
        let runs = runs.clone();
        tasks.push(tokio::spawn(async move {
            render
                .get_or_render(|| async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    Some("<div id=\"admin-reports-list\"></div>".to_string())
                })
                .await
        }));
    }
    for t in tasks {
        assert_eq!(
            t.await.unwrap().as_deref(),
            Some("<div id=\"admin-reports-list\"></div>")
        );
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

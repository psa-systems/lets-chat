pub mod acks;
pub mod activity;
pub mod analytics;
pub mod anti_spam;
pub mod api_tokens;
pub mod apns_subscriptions;
pub mod auth;
pub mod automations;
pub mod bookmarks;
pub mod branding;
pub mod bridge_avatar_proxies;
pub mod bridges;
pub mod chat;
pub mod custom_emojis;
pub mod doc_chunks;
pub mod drafts;
pub mod email_inbox;
pub mod email_ingress_dedup;
pub mod email_ingress_drops;
pub mod enclave;
pub mod enclave_welcome;
pub mod fcm_subscriptions;
pub mod followups;
pub mod highlights;
pub mod imap_config;
pub mod imap_poll_status;
pub mod inbox;
pub mod kudos;
pub mod mentions;
pub mod message_embeddings;
pub mod moderation;
pub mod notification_keywords;
pub mod notifications;
pub mod oidc_pending;
pub mod outgoing_webhooks;
pub mod pinned;
pub mod polls;
pub mod push_subscriptions;
pub mod quota;
pub mod reminders;
pub mod remote_control_audit;
pub mod reply_tokens;
pub mod reports;
pub mod retention_status;
pub mod room_feeds;
pub mod room_nicknames;
pub mod room_rbac;
pub mod saved_searches;
pub mod scheduled;
pub mod settings;
pub mod shame_tags;
pub mod sidebar_categories;
pub mod slash;
pub mod starred_rooms;
pub mod stats;
pub mod support_tickets;
pub mod thread_followers;
pub mod thread_muters;
pub mod transcript_proposals;
pub mod transcripts;
pub mod translations;
pub mod uploads;
pub mod user_groups;
pub mod vapid;
pub mod voice_calls;
pub mod voice_events;
pub mod webhooks;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::SqlitePool;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::Duration;

/// maximum active push subscriptions a single user may hold *per
/// channel* (Web Push, APNs, FCM each get their own budget). Registering
/// beyond this evicts the least-recently-seen rows for that user in that
/// channel. Generous for real multi-device use; far below abuse levels. The
/// register endpoints require an authenticated session, so this caps a
/// logged-in user's storage footprint rather than an anonymous one.
pub const MAX_PUSH_SUBSCRIPTIONS_PER_USER: i64 = 20;

static DATA_DIR: OnceLock<String> = OnceLock::new();

/// Initialize the global data directory. Called once at startup from main.
/// Idempotent for tests: a second call with the same string is a no-op; a
/// second call with a different string is also silently ignored, since the
/// first writer wins (`OnceLock` semantics) and the production caller is
/// always main().
pub fn set_data_dir(dir: String) {
    let _ = DATA_DIR.set(dir);
}

/// The currently active data directory. Exposed so the backup /
/// restore admin routes can locate sibling staging paths and the
/// marker file without re-implementing the env-var + default chain.
pub fn data_dir() -> &'static str {
    DATA_DIR.get().map(|s| s.as_str()).unwrap_or("/data")
}

/// Directory where user avatar files live. Created on demand.
pub fn avatars_dir() -> PathBuf {
    let p = PathBuf::from(data_dir()).join("avatars");
    if let Err(e) = std::fs::create_dir_all(&p) {
        tracing::warn!(error = %e, path = %p.display(), "failed to create avatars dir");
    }
    p
}

/// Directory where user-uploaded attachments live (content-addressed by sha256).
pub fn uploads_dir() -> PathBuf {
    let p = PathBuf::from(data_dir()).join("uploads");
    if let Err(e) = std::fs::create_dir_all(&p) {
        tracing::warn!(error = %e, path = %p.display(), "failed to create uploads dir");
    }
    p
}

/// bridge-avatar-proxy: directory where bridge-avatar cache files live,
/// named `{hash}` (no extension; content type comes from
/// `bridge_avatar_proxies.content_type`). One file per row in the cache
/// table; the GC sweep deletes both together.
pub fn bridge_avatars_dir() -> PathBuf {
    let p = PathBuf::from(data_dir()).join("bridge-avatars");
    if let Err(e) = std::fs::create_dir_all(&p) {
        tracing::warn!(error = %e, path = %p.display(), "failed to create bridge-avatars dir");
    }
    p
}

/// Build [`SqliteConnectOptions`] for a SQLite file at `path`, choosing
/// durability by location. A file under the OS temp dir is a throwaway
/// (test / scratch) DB and opens with `journal_mode = MEMORY` +
/// `synchronous = OFF`, so it pays no commit fsync latency, which is what
/// surfaced as `PoolTimedOut` on a disk-saturated CI runner. Every other path
/// keeps the durable default: WAL (readers proceed while a writer holds the
/// file) + NORMAL + a `busy_timeout` so contending writers wait for the lock
/// instead of returning SQLITE_BUSY. The choice is by path, not a `cfg(test)`
/// or feature flag, so the serving binary and the tests share one code path.
/// (PSPEC-1.4.2)
pub fn sqlite_connect_options(path: &std::path::Path) -> SqliteConnectOptions {
    let (journal, sync) = if is_under_temp_dir(path) {
        (SqliteJournalMode::Memory, SqliteSynchronous::Off)
    } else {
        (SqliteJournalMode::Wal, SqliteSynchronous::Normal)
    };
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(journal)
        .synchronous(sync)
        .busy_timeout(Duration::from_secs(5))
}

/// True when `path` resolves under `std::env::temp_dir()`. The DB file may not
/// exist yet, so canonicalize the parent dir (not the file) to follow a
/// symlinked temp dir (e.g. macOS `/var` -> `/private/var`); fall back to a
/// plain prefix check when canonicalization fails.
fn is_under_temp_dir(path: &std::path::Path) -> bool {
    let tmp = std::env::temp_dir();
    let tmp = tmp.canonicalize().unwrap_or_else(|_| tmp.clone());
    let base = path.parent().unwrap_or(path);
    match base.canonicalize() {
        Ok(p) => p.starts_with(&tmp),
        Err(_) => path.starts_with(std::env::temp_dir()),
    }
}

async fn init_pool(name: &str, migrator: sqlx::migrate::Migrator) -> SqlitePool {
    let dir = data_dir();
    std::fs::create_dir_all(dir).expect("Failed to create data directory");
    let path = PathBuf::from(dir).join(format!("{name}.db"));
    let opts = sqlite_connect_options(&path);
    // Pre-open a small set of connections so the first burst of requests
    // does not pay the SQLite open + PRAGMA cost serially, and shorten
    // the acquire timeout so a saturated pool surfaces as a fast 500 in
    // the logs instead of stalling the response for the default 30 s.
    let pool = SqlitePoolOptions::new()
        .max_connections(16)
        .min_connections(4)
        .acquire_timeout(Duration::from_secs(3))
        .test_before_acquire(false)
        .connect_with(opts)
        .await
        .unwrap_or_else(|e| panic!("Failed to connect to {name} DB: {e}"));
    migrator
        .run(&pool)
        .await
        .unwrap_or_else(|e| panic!("Failed to run {name} migrations: {e}"));
    pool
}

pub async fn open_chat_pool() -> SqlitePool {
    init_pool("chat", sqlx::migrate!("./migrations/chat")).await
}

pub async fn open_auth_pool() -> SqlitePool {
    let pool = init_pool("auth", sqlx::migrate!("./migrations/auth")).await;
    // in-place hash any pre-migration sessions rows whose `id`
    // is still the raw cookie token. Runs at most once per database
    // (gated by the `sessions_hash_migration_marker` table); idempotent.
    if let Err(e) = crate::db::auth::backfill_sessions_hashed_at_rest(&pool).await {
        tracing::error!(error = %e, "sessions hash backfill failed");
    }
    pool
}

pub async fn open_settings_pool() -> SqlitePool {
    init_pool("settings", sqlx::migrate!("./migrations/settings")).await
}

/// Rewrite the checksums recorded in each database's `_sqlx_migrations` table
/// to match the migration files shipped by this build, without running any
/// migration. Run once, with the server stopped, after an upgrade whose only
/// migration-file change was editing the text of an already-applied migration
/// (for example a comment edit). sqlx verifies the recorded checksum against
/// the embedded file on startup and refuses to boot when they differ, so an
/// edit to applied migration SQL has to be reconciled in the database before
/// the new build will start.
///
/// Refuses a recorded version this build does not ship, or whose description
/// differs, so a database from a different lineage is never silently
/// "repaired". Returns the total number of rows changed across all three
/// databases.
pub async fn refresh_migration_checksums() -> Result<u64, Box<dyn std::error::Error + Send + Sync>>
{
    let mut total = 0;
    total += refresh_one_db("auth", sqlx::migrate!("./migrations/auth")).await?;
    total += refresh_one_db("chat", sqlx::migrate!("./migrations/chat")).await?;
    total += refresh_one_db("settings", sqlx::migrate!("./migrations/settings")).await?;
    Ok(total)
}

async fn refresh_one_db(
    name: &str,
    migrator: sqlx::migrate::Migrator,
) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
    let dir = data_dir();
    let url = format!("sqlite:{dir}/{name}.db");
    // Open read-write but never create: a missing database here means the
    // command was pointed at the wrong data dir, and we want that surfaced
    // rather than papered over with an empty file. Single connection: this
    // is a one-shot maintenance pass, not the serving pool.
    let opts = SqliteConnectOptions::from_str(&url)
        .map_err(|e| format!("invalid {name} db url: {e}"))?
        .create_if_missing(false)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .map_err(|e| format!("failed to open {name} db at {dir}/{name}.db: {e}"))?;
    let rows: Vec<(i64, String, Vec<u8>)> = sqlx::query_as(
        "SELECT version, description, checksum FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(&pool)
    .await?;
    let mut changed = 0u64;
    for (version, description, recorded) in rows {
        let Some(shipped) = migrator.iter().find(|m| m.version == version) else {
            return Err(format!(
                "{name}: applied migration {version} ({description}) is not shipped by this build"
            )
            .into());
        };
        if shipped.description != description {
            return Err(format!(
                "{name}: applied migration {version} is `{description}` but this build ships `{}`",
                shipped.description
            )
            .into());
        }
        if recorded.as_slice() == shipped.checksum.as_ref() {
            continue;
        }
        let result = sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
            .bind(shipped.checksum.as_ref().to_vec())
            .bind(version)
            .execute(&pool)
            .await?;
        changed += result.rows_affected();
    }
    pool.close().await;
    tracing::info!(db = name, changed, "migration checksums refreshed");
    Ok(changed)
}

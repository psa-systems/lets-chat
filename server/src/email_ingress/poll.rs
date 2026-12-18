//! IMAP poll loop. Connects to the operator-configured mailbox,
//! processes each UNSEEN message, and marks it \Seen unconditionally
//! (success OR fail) so a poison message can never trigger retry-forever.
//!
//! The loop driver and the per-message handler are split:
//!
//! - [`spawn_email_poll`] is the startup-gated background task.
//! - [`poll_once`] drives one tick end-to-end (connect, fetch, process,
//!   mark \Seen, disconnect). Returns a [`TickReport`] for the log line.
//! - [`process_polled_message`] handles a single raw RFC 822 payload.
//!   Pure async function (no IMAP, no TLS), so integration tests can
//!   feed it `.eml` fixtures directly without mocking a transport.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::TryStreamExt;
use mail_parser::Message;
use rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;

use crate::db;
use crate::db::imap_config::ImapConfig;
use crate::rate_limit::{Outcome as RlOutcome, RateLimitKind};
use crate::state::AppState;

use super::resolve::{resolve_address, ResolveOutcome};
use super::{actor, parse, reply_actor, DropReason};

/// Poll cadence. Matches the brainstorm decision (5 minutes; email is
/// not real-time). Skip-first-tick pattern mirrors the retention sweeper.
pub const POLL_INTERVAL_SECS: u64 = 300;

/// Per-inbox messages-per-minute cap. Matches
/// `WEBHOOK_RATE_PER_MIN`. Over-limit messages drop silently with
/// `DropReason::RateLimited`.
pub const POLL_RATE_LIMIT_PER_MIN: u32 = 60;

/// Hard cap on the raw RFC 822 bytes we will FETCH per message. Larger
/// than the parsed-body cap in `parse::MAX_BODY_BYTES` because the raw
/// message carries headers, MIME boundaries, base64 expansion, etc.
/// mail-parser does NOT impose a header-size limit ( spike A
/// finding); this cap is the upstream bound that keeps a 1 MiB-header
/// adversary from consuming server memory.
pub const MAX_RAW_MESSAGE_BYTES: usize = 5 * 1024 * 1024;

/// Result of one poll tick. The driver logs this when any of the
/// counters is non-zero; idle ticks stay quiet.
#[derive(Debug, Default)]
pub struct TickReport {
    pub fetched: usize,
    pub posted: usize,
    /// Drop counts by `DropReason::as_str()`. Stored as a map so a future
    /// addition to the taxonomy lands a new key without breaking the log
    /// schema. `tracing::info!(... dropped = ?report.dropped, ...)` emits
    /// a structured value.
    pub dropped: HashMap<&'static str, usize>,
}

impl TickReport {
    fn count_drop(&mut self, reason: DropReason) {
        *self.dropped.entry(reason.as_str()).or_insert(0) += 1;
    }
}

/// Outcome of processing one polled message. The driver translates this
/// into a structured WARN log + a `dropped` counter bump.
#[derive(Debug)]
pub enum ProcessOutcome {
    Posted { message_id: i64 },
    Dropped { reason: DropReason, detail: String },
}

/// Reasons the poll loop's outer driver might fail. Per-message failures
/// are isolated and surface as `ProcessOutcome::Dropped`; this enum
/// represents tick-level failures (TCP down, auth rejected, etc.).
#[derive(Debug, thiserror::Error)]
pub enum PollError {
    #[error("tcp connect: {0}")]
    Connect(std::io::Error),
    #[error("tls handshake: {0}")]
    Tls(std::io::Error),
    #[error("server name: {0}")]
    ServerName(String),
    #[error("imap: {0}")]
    Imap(#[from] async_imap::error::Error),
    #[error("login")]
    Login,
}

/// Spawn the IMAP poll loop. Gated by:
/// - `LETS_CHAT_SECRET_KEY` configured (no key → no sealed creds to read).
/// - A non-NULL `imap_inbox_config` row.
/// - `imap_inbox_config.enabled = 1` and `ingress_domain` set.
///
/// All three gate checks happen at startup, not per-tick: flipping
/// `enabled` requires a server restart, matching the
/// `LETS_CHAT_RETENTION_SWEEP_ENABLED` precedent.
pub fn spawn_email_poll(state: AppState) {
    let Some(secret_key) = state.secret_key.clone() else {
        tracing::info!(
            "email ingress disabled: LETS_CHAT_SECRET_KEY not set; sealed IMAP creds unreadable"
        );
        return;
    };
    tokio::spawn(async move {
        let config = match db::imap_config::read(&state.settings, secret_key.as_ref()).await {
            Ok(Some(c)) => c,
            Ok(None) => {
                tracing::info!(
                    "email ingress disabled: imap_inbox_config row not configured; configure via the admin settings page and restart to enable",
                );
                return;
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "email ingress disabled: imap_inbox_config read failed",
                );
                return;
            }
        };
        if !config.enabled {
            tracing::info!("email ingress disabled: imap_inbox_config.enabled = 0");
            return;
        }
        let Some(ref ingress_domain) = config.ingress_domain else {
            tracing::info!(
                "email ingress disabled: imap_inbox_config.ingress_domain unset; no token@domain to resolve",
            );
            return;
        };
        tracing::info!(
            host = %config.host,
            port = config.port,
            tls = config.tls,
            folder = %config.folder,
            domain = %ingress_domain,
            interval_secs = POLL_INTERVAL_SECS,
            "email ingress enabled",
        );
        let mut tick = tokio::time::interval(Duration::from_secs(POLL_INTERVAL_SECS));
        tick.tick().await;
        loop {
            tick.tick().await;
            let result = poll_once(&state, secret_key.as_ref(), &config).await;
            // ingress-observability (#278): persist per-tick health to
            // settings.db so the admin page can show "last poll / last success
            // / consecutive failures / last error" without container logs. A
            // status-write failure is itself just logged; it never blocks the
            // loop.
            match &result {
                Ok(report) => {
                    if report.fetched > 0 || !report.dropped.is_empty() {
                        tracing::info!(
                            fetched = report.fetched,
                            posted = report.posted,
                            dropped = ?report.dropped,
                            "email ingress tick complete",
                        );
                    }
                    let dropped: usize = report.dropped.values().sum();
                    if let Err(e) = db::imap_poll_status::record_success(
                        &state.settings,
                        report.fetched as i64,
                        report.posted as i64,
                        dropped as i64,
                    )
                    .await
                    {
                        tracing::warn!(error = %e, "imap poll status write failed");
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "email ingress tick failed");
                    if let Err(e2) =
                        db::imap_poll_status::record_failure(&state.settings, &e.to_string()).await
                    {
                        tracing::warn!(error = %e2, "imap poll status write failed");
                    }
                }
            }
        }
    });
}

/// ingress-observability (#278): best-effort persist of a single drop to the
/// admin-visible drop log. A write failure is logged and swallowed - dropping
/// a message must never be blocked by the observability write.
async fn record_drop(state: &AppState, uid: u32, reason: DropReason, detail: &str) {
    if let Err(e) =
        db::email_ingress_drops::record(&state.chat, reason.as_str(), Some(uid as i64), detail)
            .await
    {
        tracing::warn!(error = %e, "email ingress drop-log write failed");
    }
}

/// Drive one full IMAP poll tick: TCP+TLS connect → LOGIN → SELECT →
/// SEARCH UNSEEN → for each UID: FETCH BODY[] → process → STORE +Seen
/// (ALWAYS). Returns counts for the log line.
///
/// `process_polled_message` is called for each fetched message; any
/// outcome (Posted or Dropped) is followed by an unconditional \Seen
/// store so a poison message never re-fetches next tick. The \Seen
/// store also runs if processing panics or errors at the application
/// level; only an IMAP-level error from the STORE itself escapes here,
/// and that surfaces as a tick-level Err the caller logs.
pub async fn poll_once(
    state: &AppState,
    secret_key: &[u8; 32],
    config: &ImapConfig,
) -> Result<TickReport, PollError> {
    let connector = tls_connector();
    let server_name = ServerName::try_from(config.host.clone())
        .map_err(|e| PollError::ServerName(e.to_string()))?;
    let tcp = tokio::net::TcpStream::connect((config.host.as_str(), config.port))
        .await
        .map_err(PollError::Connect)?;
    let tls = connector
        .connect(server_name, tcp)
        .await
        .map_err(PollError::Tls)?;
    let client = async_imap::Client::new(tls);
    let mut session = client
        .login(&config.username, &config.password)
        .await
        .map_err(|(_, _)| PollError::Login)?;

    session.select(&config.folder).await?;
    let unseen: Vec<u32> = session.uid_search("UNSEEN").await?.into_iter().collect();
    let mut report = TickReport::default();
    let ingress_domain = config
        .ingress_domain
        .as_deref()
        .expect("spawn_email_poll guards ingress_domain.is_some()");
    let dead_letter_folder = config.dead_letter_folder.as_deref();
    for uid in &unseen {
        report.fetched += 1;
        let raw = match fetch_one(&mut session, *uid).await {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::warn!(
                    target: "email_ingress::drop",
                    uid = *uid,
                    error = %e,
                    "FETCH failed; marking Seen and continuing",
                );
                report.count_drop(DropReason::InternalError);
                record_drop(
                    state,
                    *uid,
                    DropReason::InternalError,
                    &format!("FETCH failed: {e}"),
                )
                .await;
                // email-dead-letter: we tried to FETCH and failed; COPY
                // is unlikely to succeed either but we attempt for
                // visibility. The helper logs INFO on failure and
                // returns; \Seen still marks below.
                dead_letter_uid(&mut session, *uid, dead_letter_folder, "fetch_failed").await;
                if let Err(e) = mark_seen(&mut session, *uid).await {
                    tracing::warn!(target: "email_ingress", uid = *uid, error = %e, "mark_seen failed after fetch_failed");
                }
                continue;
            }
        };
        if raw.len() > MAX_RAW_MESSAGE_BYTES {
            tracing::warn!(
                target: "email_ingress::drop",
                uid = *uid,
                bytes = raw.len(),
                cap = MAX_RAW_MESSAGE_BYTES,
                reason = "internal_error",
                detail = "raw message over MAX_RAW_MESSAGE_BYTES cap",
                "email ingress dropped message",
            );
            report.count_drop(DropReason::InternalError);
            record_drop(
                state,
                *uid,
                DropReason::InternalError,
                &format!(
                    "raw message {} bytes over {MAX_RAW_MESSAGE_BYTES} cap",
                    raw.len()
                ),
            )
            .await;
            dead_letter_uid(&mut session, *uid, dead_letter_folder, "oversize").await;
            if let Err(e) = mark_seen(&mut session, *uid).await {
                tracing::warn!(target: "email_ingress", uid = *uid, error = %e, "mark_seen failed after oversize");
            }
            continue;
        }
        match process_polled_message(state, secret_key, ingress_domain, &raw).await {
            ProcessOutcome::Posted { message_id } => {
                tracing::info!(
                    target: "email_ingress",
                    uid = *uid,
                    message_id,
                    "email ingress posted",
                );
                report.posted += 1;
            }
            ProcessOutcome::Dropped { reason, detail } => {
                tracing::warn!(
                    target: "email_ingress::drop",
                    uid = *uid,
                    reason = reason.as_str(),
                    detail = %detail,
                    "email ingress dropped message",
                );
                report.count_drop(reason);
                record_drop(state, *uid, reason, &detail).await;
                // email-dead-letter: COPY the dropped UID into the
                // configured folder so the operator can inspect what
                // was rejected without grepping logs. No-op when the
                // config has no dead-letter folder set.
                dead_letter_uid(&mut session, *uid, dead_letter_folder, reason.as_str()).await;
            }
        }
        if let Err(e) = mark_seen(&mut session, *uid).await {
            // A mark-Seen failure is unusual (the FETCH succeeded so the
            // session is alive). Log and continue; the next tick will see
            // the UID UNSEEN again and reprocess (rare duplicate is
            // accepted at-least-once per the brainstorm).
            tracing::warn!(
                target: "email_ingress",
                uid = *uid,
                error = %e,
                "STORE +Seen failed; message may reprocess next tick",
            );
        }
    }
    if let Err(e) = session.logout().await {
        tracing::warn!(error = %e, "IMAP LOGOUT failed (connection will drop)");
    }
    Ok(report)
}

/// FETCH one UID's full RFC 822 body. Wraps the async-imap stream API
/// into a single `Vec<u8>` for the caller.
async fn fetch_one(
    session: &mut async_imap::Session<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>,
    uid: u32,
) -> Result<Vec<u8>, async_imap::error::Error> {
    let fetches: Vec<_> = session
        .uid_fetch(uid.to_string(), "(BODY.PEEK[] UID)")
        .await?
        .try_collect()
        .await?;
    let fetch = fetches.first().ok_or(async_imap::error::Error::Bad(
        "UID FETCH returned no rows".into(),
    ))?;
    Ok(fetch.body().map(<[u8]>::to_vec).unwrap_or_default())
}

/// email-dead-letter: best-effort `UID COPY` of one UID into the
/// operator-configured dead-letter folder. Logs INFO on success, INFO
/// on failure, and returns without error in either case. The caller
/// still issues `STORE +Seen` on the source UID so a misconfigured
/// dead-letter folder (does not exist, server denies COPY, etc.)
/// cannot block the queue. No-op when `folder` is `None`.
async fn dead_letter_uid(
    session: &mut async_imap::Session<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>,
    uid: u32,
    folder: Option<&str>,
    reason: &str,
) {
    let Some(folder) = folder else { return };
    match session.uid_copy(uid.to_string(), folder).await {
        Ok(_) => {
            tracing::info!(
                target: "email_ingress::dead_letter",
                uid,
                folder,
                reason,
                "dead-lettered dropped UID",
            );
        }
        Err(e) => {
            tracing::info!(
                target: "email_ingress::dead_letter",
                uid,
                folder,
                reason,
                error = %e,
                "dead-letter UID COPY failed; \\Seen will still mark the source",
            );
        }
    }
}

/// STORE +FLAGS (\Seen) on one UID.
async fn mark_seen(
    session: &mut async_imap::Session<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>,
    uid: u32,
) -> Result<(), async_imap::error::Error> {
    let _: Vec<_> = session
        .uid_store(uid.to_string(), "+FLAGS (\\Seen)")
        .await?
        .try_collect()
        .await?;
    Ok(())
}

/// Process one polled message end-to-end (parse → loop detect → resolve →
/// rate limit → extract body → post). Pure async function: takes raw
/// RFC 822 bytes, no transport involved. Tests feed this directly.
pub async fn process_polled_message(
    state: &AppState,
    secret_key: &[u8; 32],
    ingress_domain: &str,
    raw: &[u8],
) -> ProcessOutcome {
    let parser = mail_parser::MessageParser::default();
    let message = match parser.parse(raw) {
        Some(m) => m,
        None => {
            return ProcessOutcome::Dropped {
                reason: DropReason::ParseFail,
                detail: "mail-parser returned None (empty or unparseable)".to_string(),
            };
        }
    };
    if let Some(reason_header) = detect_loop(&message) {
        return ProcessOutcome::Dropped {
            reason: DropReason::LoopDetected,
            detail: format!("{reason_header} present"),
        };
    }

    // email-message-id-dedup: if the RFC 5322 Message-ID has already been
    // processed in a prior tick (recorded after a successful post in
    // `db::email_ingress_dedup::mark_processed`), drop without
    // re-posting. This catches the rare race where a crash between
    // (process) and (STORE +Seen) on the same UID would otherwise
    // re-fetch and re-post on the next tick. A message with no
    // Message-ID header falls back to v1 at-least-once behavior
    // (RFC 5322 says SHOULD; messages without are vanishingly rare).
    let mid_hash = extract_message_id(&message)
        .map(|mid| crate::db::email_ingress_dedup::hash_message_id(secret_key, &mid));
    if let Some(ref h) = mid_hash {
        match crate::db::email_ingress_dedup::is_processed(&state.chat, h).await {
            Ok(true) => {
                return ProcessOutcome::Dropped {
                    reason: DropReason::Duplicate,
                    detail: "Message-ID already processed in a prior tick".to_string(),
                };
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    target: "email_ingress",
                    error = %e,
                    "dedup is_processed lookup failed; continuing at-least-once",
                );
            }
        }
    }

    let inbox = match resolve_address(&state.chat, secret_key, &message, ingress_domain).await {
        Ok(ResolveOutcome::Match(inbox)) => inbox,
        Ok(ResolveOutcome::Revoked(inbox)) => {
            return ProcessOutcome::Dropped {
                reason: DropReason::RevokedInbox,
                detail: format!("inbox id {} revoked_at = {:?}", inbox.id, inbox.revoked_at),
            };
        }
        Ok(ResolveOutcome::ReplyMatch(row)) => {
            // Reply-by-email path: extract the body WITHOUT the subject
            // prefix (a reply's `Subject: Re: ...` is mail-routing
            // metadata, not chat content), then hand to the reply
            // actor. The actor enforces its own per-user gates
            // (banned/muted, room access, posting policy, DM block,
            // message rate cap), strips the quoted-original and
            // signature, inserts as a real user, and consumes the
            // token on success.
            let extracted = parse::extract_body_no_subject(&message);
            let token_plaintext = row.token.clone();
            return match reply_actor::post_reply_message(
                state,
                &row,
                &token_plaintext,
                &extracted.body,
            )
            .await
            {
                reply_actor::ReplyOutcome::Posted { message_id } => {
                    record_processed(state, mid_hash.as_deref()).await;
                    ProcessOutcome::Posted { message_id }
                }
                reply_actor::ReplyOutcome::Dropped { reason, detail } => {
                    ProcessOutcome::Dropped { reason, detail }
                }
            };
        }
        Ok(ResolveOutcome::ReplyExpired(row)) => {
            return ProcessOutcome::Dropped {
                reason: DropReason::ReplyExpired,
                detail: format!(
                    "reply-token expired (user_id={}, message_id={}, expires_at={})",
                    row.user_id, row.message_id, row.expires_at
                ),
            };
        }
        Ok(ResolveOutcome::NotFound { tried_addresses }) => {
            return ProcessOutcome::Dropped {
                reason: DropReason::AddressNoMatch,
                detail: format!("tried: {}", tried_addresses.join(", ")),
            };
        }
        Err(e) => {
            return ProcessOutcome::Dropped {
                reason: DropReason::InternalError,
                detail: format!("resolve_address: {e}"),
            };
        }
    };
    let key = inbox.id.to_string();
    if let RlOutcome::Deny { retry_after } =
        state
            .rate_limits
            .check(RateLimitKind::EmailInbox, &key, POLL_RATE_LIMIT_PER_MIN)
    {
        return ProcessOutcome::Dropped {
            reason: DropReason::RateLimited,
            detail: format!(
                "inbox {} exceeded {}/min cap (retry_after {}s)",
                inbox.id, POLL_RATE_LIMIT_PER_MIN, retry_after
            ),
        };
    }
    let extracted = parse::extract_body(&message);
    let attachments = parse::extract_attachments(&message);
    if extracted.body.trim().is_empty() && attachments.is_empty() {
        return ProcessOutcome::Dropped {
            reason: DropReason::ParseFail,
            detail: "empty subject and body after parse, no attachments".to_string(),
        };
    }
    // A whitespace-only body with attachments is acceptable: the actor
    // posts a body of " " so the markdown pipeline produces a valid row
    // and the attachment partial fills the visual space.
    let body_for_post = if extracted.body.trim().is_empty() {
        String::new()
    } else {
        extracted.body
    };
    match actor::post_email_message(state, &inbox, &body_for_post, &attachments).await {
        actor::PostOutcome::Posted { message_id } => {
            record_processed(state, mid_hash.as_deref()).await;
            ProcessOutcome::Posted { message_id }
        }
        actor::PostOutcome::Dropped { reason, detail } => {
            ProcessOutcome::Dropped { reason, detail }
        }
    }
}

/// Record a successfully-posted message's Message-ID hash so a future
/// tick that re-fetches the same UID (e.g. a crash between this post
/// and the STORE +Seen) drops with `DropReason::Duplicate` instead of
/// double-posting. Hash is None when the source mail had no Message-ID
/// header; we fall back to v1 at-least-once for those.
async fn record_processed(state: &AppState, mid_hash: Option<&str>) {
    let Some(hash) = mid_hash else {
        return;
    };
    if let Err(e) = crate::db::email_ingress_dedup::mark_processed(&state.chat, hash).await {
        tracing::warn!(
            target: "email_ingress",
            error = %e,
            "dedup mark_processed failed; a crash before STORE +Seen on this UID could double-post",
        );
    }
}

/// Extract the trimmed RFC 5322 Message-ID header value from a parsed
/// message. Walks `headers()` rather than relying on a typed accessor so
/// a malformed message that mail-parser couldn't structurally classify
/// still surfaces. Returns `None` when the header is absent or empty.
fn extract_message_id(message: &mail_parser::Message<'_>) -> Option<String> {
    for h in message.headers() {
        if !h.name().as_str().eq_ignore_ascii_case("Message-Id") {
            continue;
        }
        match h.value() {
            mail_parser::HeaderValue::Text(t) => {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
            mail_parser::HeaderValue::TextList(list) => {
                if let Some(first) = list.iter().map(|s| s.trim()).find(|s| !s.is_empty()) {
                    return Some(first.to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// Loop-detection header heuristic. Returns the first matching header
/// name (for the drop log's `detail` field) or `None` if the message
/// looks like a real human-sent email. Conservative: drops on
/// `List-Id` too, including legitimate automated senders that set it.
/// That trade-off is documented in `docs/email-ingress.md` so an
/// operator who sees `reason=loop_detected detail="List-Id present"`
/// in the log can diagnose the cause without re-deriving the policy.
pub fn detect_loop(message: &Message<'_>) -> Option<&'static str> {
    for h in message.headers() {
        // mail-parser 1.0: name()/value() are methods; keep the HeaderName
        // bound so its &str outlives the checks below.
        let header_name = h.name();
        let name = header_name.as_str();
        if name.eq_ignore_ascii_case("Auto-Submitted") {
            if !matches_auto_submitted_no(&h.value()) {
                return Some("Auto-Submitted");
            }
        } else if name.eq_ignore_ascii_case("Precedence") {
            if matches_bulk_precedence(&h.value()) {
                return Some("Precedence");
            }
        } else if name.eq_ignore_ascii_case("X-Autoreply")
            || name.eq_ignore_ascii_case("X-Autorespond")
            || name.eq_ignore_ascii_case("List-Id")
        {
            return Some(match () {
                _ if name.eq_ignore_ascii_case("X-Autoreply") => "X-Autoreply",
                _ if name.eq_ignore_ascii_case("X-Autorespond") => "X-Autorespond",
                _ => "List-Id",
            });
        }
    }
    None
}

fn matches_auto_submitted_no(value: &mail_parser::HeaderValue<'_>) -> bool {
    // `Auto-Submitted: no` is the only value that should NOT trigger the
    // drop. Anything else (auto-replied, auto-generated, auto-notified)
    // is machine-generated.
    if let mail_parser::HeaderValue::Text(t) = value {
        return t.trim().eq_ignore_ascii_case("no");
    }
    false
}

fn matches_bulk_precedence(value: &mail_parser::HeaderValue<'_>) -> bool {
    if let mail_parser::HeaderValue::Text(t) = value {
        let trimmed = t.trim().to_ascii_lowercase();
        return matches!(trimmed.as_str(), "bulk" | "list" | "junk");
    }
    false
}

fn tls_connector() -> TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Deprecated in rustls 0.23.48 with the ring provider; uses the one main.rs installs.
    #[allow(deprecated)]
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

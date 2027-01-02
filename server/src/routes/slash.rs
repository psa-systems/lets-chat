//! slash-command dispatch + autocomplete.
//!
//! `try_dispatch` is called from `post_message` when the body starts with
//! `/`. It runs after every access / posting gate, so a command can never
//! bypass room RBAC. Built-in commands come from `crate::commands`; custom
//! ones from `db::slash`. An unknown `/foo` returns `None` so the caller
//! falls back to posting the literal text (commands cannot grief a user who
//! happens to type a slash).

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{Duration, Utc};
use serde::Deserialize;

use crate::auth::AuthUser;
use crate::commands;
use crate::db;
use crate::error::AppError;
#[allow(unused_imports)]
use crate::i18n::filters;
use crate::models::{Room, User};
use crate::state::AppState;
use crate::views::{html, Html};
use askama::Template; // in-scope for the |t/|tn template filters.

/// Cap on a webhook command's response body, so a misbehaving endpoint
/// cannot post a wall of text.
const WEBHOOK_MAX_BODY: usize = 4000;
const WEBHOOK_TIMEOUT_SECS: u64 = 5;

/// One command row for the help panel + autocomplete dropdown.
pub struct SlashRow {
    pub name: String,
    pub usage: String,
    pub description: String,
    /// a concrete example for commands with non-trivial syntax; `None`
    /// otherwise (no example line is rendered).
    pub example: Option<String>,
}

#[derive(Template)]
#[template(path = "room/slash_popover.html")]
struct SlashPopover {
    commands: Vec<SlashRow>,
    /// The name prefix the user typed (without the leading `/`). Used to decide
    /// between the hidden state (empty query, nothing typed) and the "no
    /// matching commands" empty state (a real query that matched nothing).
    query: String,
}

/// argument-hint bar shown while a recognized command's arguments are
/// being typed (e.g. `/poll `). Non-interactive; just surfaces the usage line.
#[derive(Template)]
#[template(path = "room/slash_hint.html")]
struct SlashHint {
    command: Option<SlashRow>,
}

#[derive(Template)]
#[template(path = "room/slash_help.html")]
struct SlashHelp {
    commands: Vec<SlashRow>,
}

/// a slash command's user-facing error, surfaced ephemerally to the
/// invoker (OOB into `#lc-command-result`) instead of propagating a 4xx that the
/// `hx-swap="none"` composer turns into a generic "could not send" banner.
#[derive(Template)]
#[template(path = "room/slash_error.html")]
struct SlashError {
    message: String,
}

/// whether the AI slash surface (`/ask`) should be offered to `user` in
/// `room_id`. Mirrors the per-message AI menu items' `data-lc-llm` gate exactly:
/// the runtime flag on, an LLM configured, and the viewer within the AI audience
/// for this room. A lookup error degrades to "unavailable" (hide), never
/// an error - the listing is best-effort and dispatch enforces the real gate.
async fn ai_slash_available(state: &AppState, user: &User, room_id: i64) -> bool {
    super::ai_gate::flag_on(state).await
        && state.llm_available()
        && super::ai_gate::allowed_in_room(state, room_id, user)
            .await
            .unwrap_or(false)
}

/// Visible commands for `user`, honoring `admin_only` and the AI gate
/// for `llm_only` commands. Built-ins first, then custom. A row matches when its
/// name starts with `prefix` OR its description contains `prefix` as a
/// keyword; an empty prefix matches all.
fn visible_commands(
    user: &User,
    custom: &[db::slash::CustomCommand],
    prefix: &str,
    ai_available: bool,
) -> Vec<SlashRow> {
    let is_admin = user.role == "admin";
    let matches = |name: &str, description: &str| {
        name.starts_with(prefix) || description.to_ascii_lowercase().contains(prefix)
    };
    let mut rows = Vec::new();
    for b in commands::BUILTINS {
        if b.admin_only && !is_admin {
            continue;
        }
        // hidden built-ins (e.g. /human) still dispatch but are not
        // listed in the autocomplete dropdown or /help.
        if b.hidden {
            continue;
        }
        // an AI command is listed only when AI is available here.
        if b.llm_only && !ai_available {
            continue;
        }
        if matches(b.name, b.description) {
            rows.push(SlashRow {
                name: b.name.to_string(),
                usage: b.usage.to_string(),
                description: b.description.to_string(),
                example: b.example.map(str::to_string),
            });
        }
    }
    for c in custom {
        if c.admin_only && !is_admin {
            continue;
        }
        if matches(&c.name, &c.description) {
            rows.push(SlashRow {
                name: c.name.clone(),
                usage: format!("/{}", c.name),
                description: c.description.clone(),
                example: None,
            });
        }
    }
    rows
}

/// the single command whose name exactly equals `name` (honoring
/// `admin_only`), for the argument-hint bar. Built-ins win over custom.
fn exact_command(
    user: &User,
    custom: &[db::slash::CustomCommand],
    name: &str,
    ai_available: bool,
) -> Option<SlashRow> {
    let is_admin = user.role == "admin";
    if let Some(b) = commands::find_builtin(name) {
        if b.admin_only && !is_admin {
            return None;
        }
        // hide the AI command's hint bar when AI is unavailable here.
        if b.llm_only && !ai_available {
            return None;
        }
        return Some(SlashRow {
            name: b.name.to_string(),
            usage: b.usage.to_string(),
            description: b.description.to_string(),
            example: b.example.map(str::to_string),
        });
    }
    custom
        .iter()
        .find(|c| c.name == name && (!c.admin_only || is_admin))
        .map(|c| SlashRow {
            name: c.name.clone(),
            usage: format!("/{}", c.name),
            description: c.description.clone(),
            example: None,
        })
}

#[derive(Deserialize)]
pub struct AutocompleteQuery {
    #[serde(default)]
    pub q: String,
    /// when true, return the argument-hint bar for the exact command
    /// named by `q` instead of the filtered command list.
    #[serde(default)]
    pub hint: bool,
    /// the composer's room, so the AI slash gate (`/ask`) can be scoped
    /// to flag + config + this room's privilege. Absent (older clients) => the
    /// AI command is hidden, the safe default.
    #[serde(default)]
    pub room_id: Option<i64>,
}

/// the custom commands visible to `user`: admin-defined global commands
/// plus the user's own canned responses (saved replies). A personal canned
/// response whose name collides with a global command is dropped here so the
/// list/help show one row; dispatch resolves global first for the same reason.
async fn custom_for_user(
    state: &AppState,
    user: &User,
) -> Result<Vec<db::slash::CustomCommand>, AppError> {
    let mut custom = db::slash::list_global(&state.chat).await?;
    let canned = db::slash::list_canned_for_user(&state.chat, &user.id).await?;
    for c in canned {
        if !custom.iter().any(|g| g.name == c.name) {
            custom.push(c);
        }
    }
    Ok(custom)
}

/// GET /api/slash-commands?q=&hint=  - autocomplete dropdown (list mode) or the
/// argument-hint bar (`hint=true`) for the composer.
pub async fn get_autocomplete(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(q): Query<AutocompleteQuery>,
) -> Result<Html, AppError> {
    let prefix = q.q.trim_start_matches('/').to_ascii_lowercase();
    let custom = custom_for_user(&state, &user).await?;
    // is the AI slash surface available in the composer's room?
    let ai_available = match q.room_id {
        Some(room_id) => ai_slash_available(&state, &user, room_id).await,
        None => false,
    };
    if q.hint {
        let command = exact_command(&user, &custom, &prefix, ai_available);
        return html(&SlashHint { command });
    }
    let commands = visible_commands(&user, &custom, &prefix, ai_available);
    html(&SlashPopover {
        commands,
        query: prefix,
    })
}

/// Try to handle `body` as a slash command. Returns `Ok(None)` when the body is
/// not a recognized command (caller posts it as a literal message).
///
/// a recognized command's own validation error (BadRequest / Forbidden)
/// is surfaced to the invoker as an ephemeral message (200, OOB into
/// `#lc-command-result`) rather than propagating a 4xx - the composer runs
/// `hx-swap="none"`, so a 4xx body is discarded and only the generic "could not
/// send" banner shows, hiding the real reason (e.g. "/ask" when the assistant is
/// not enabled). A genuine server error still propagates. The response carries
/// `X-LC-Slash-Error` so the composer keeps the typed command for the user to fix.
pub(crate) async fn try_dispatch(
    state: &AppState,
    room: &Room,
    user: &User,
    body: &str,
) -> Result<Option<Response>, AppError> {
    match dispatch_known(state, room, user, body).await {
        Ok(outcome) => Ok(outcome),
        Err(e) => {
            let message = match &e {
                AppError::BadRequest(m) => m.clone(),
                AppError::Forbidden => crate::i18n::translate_current("room-slash-forbidden"),
                _ => return Err(e),
            };
            let mut resp = html(&SlashError { message })?.into_response();
            resp.headers_mut().insert(
                "x-lc-slash-error",
                axum::http::HeaderValue::from_static("1"),
            );
            Ok(Some(resp))
        }
    }
}

/// The command dispatch itself. Errors it returns are mapped to ephemeral
/// messages by [`try_dispatch`]; `Ok(None)` means the body was not a recognized
/// command (the caller posts it literally).
async fn dispatch_known(
    state: &AppState,
    room: &Room,
    user: &User,
    body: &str,
) -> Result<Option<Response>, AppError> {
    let body = body.trim();
    if !body.starts_with('/') {
        return Ok(None);
    }
    let without = &body[1..];
    let (cmd, rest) = match without.split_once(char::is_whitespace) {
        Some((c, r)) => (c, r.trim()),
        None => (without, ""),
    };
    let cmd = cmd.to_ascii_lowercase();
    if cmd.is_empty() {
        return Ok(None);
    }

    // Built-in commands.
    if let Some(b) = commands::find_builtin(&cmd) {
        if b.admin_only && user.role != "admin" {
            return Err(AppError::Forbidden);
        }
        // Set when the link filter quarantined the command's own insert; the
        // quarantine response (silent NO_CONTENT + echo-drop) is returned
        // instead of the usual NO_CONTENT below, mirroring `post_message`.
        let mut quarantined: Option<Response> = None;
        match cmd.as_str() {
            "help" => {
                let custom = custom_for_user(state, user).await?;
                // /help lists the AI command only when AI is available here.
                let ai_available = ai_slash_available(state, user, room.id).await;
                let rows = visible_commands(user, &custom, "", ai_available);
                return Ok(Some(html(&SlashHelp { commands: rows })?.into_response()));
            }
            "me" => {
                if rest.is_empty() {
                    return Err(AppError::BadRequest("usage: /me <action>".into()));
                }
                // Italic body reads as an emote beneath the author's name.
                quarantined = post_message_body(state, room, user, &format!("_{rest}_")).await?;
            }
            "shrug" => {
                let prefix = if rest.is_empty() {
                    String::new()
                } else {
                    format!("{rest} ")
                };
                quarantined = post_message_body(
                    state,
                    room,
                    user,
                    &format!("{prefix}\u{00af}\\_(\u{30c4})_/\u{00af}"),
                )
                .await?;
            }
            "poll" => {
                let (question, options) = super::polls::parse_command(rest)?;
                if let Some(resp) = super::polls::create_poll(
                    state, room, user, &question, &options, false, false, None,
                )
                .await?
                {
                    return Ok(Some(resp));
                }
            }
            "remind" => {
                quarantined = handle_remind(state, room, user, rest).await?;
            }
            "kudos" => {
                quarantined = handle_kudos(state, room, user, rest).await?;
            }
            "ask" => {
                // in-channel AI assistant. Posts the answer as the
                // assistant bot; errors (not configured / disabled / rate
                // limited) surface to the asker's composer.
                super::assistant::handle_ask(state, room, user, rest).await?;
            }
            "support" => {
                // AI help desk. Answers from the docs knowledge base and
                // posts as the assistant bot; errors surface to the composer.
                super::help_docs::handle_support(state, room, user, rest, false).await?;
            }
            "human" => {
                // AI help desk escalation. Notifies the admins that the
                // user wants a person; errors surface to the composer.
                super::help_docs::handle_human(state, room, user, rest).await?;
            }
            _ => return Ok(None),
        }
        if let Some(resp) = quarantined {
            return Ok(Some(resp));
        }
        // form is `hx-swap="none"` so the rendered ComposerFragment
        // was discarded by htmx. Return 204; the side-effects (posted
        // message, reminder row) already broadcast via the WS hub.
        return Ok(Some(StatusCode::NO_CONTENT.into_response()));
    }

    // Custom (admin-defined) commands.
    if let Some(c) = db::slash::get_global(&state.chat, &cmd).await? {
        if c.admin_only && user.role != "admin" {
            return Err(AppError::Forbidden);
        }
        let out = match c.kind {
            db::slash::CustomKind::StaticText => c.target.replace("{args}", rest),
            db::slash::CustomKind::WebhookPost => run_webhook(&c.target, rest).await?,
        };
        let out = out.trim();
        if out.is_empty() {
            return Err(AppError::BadRequest("command produced no output".into()));
        }
        if let Some(resp) = post_message_body(state, room, user, out).await? {
            return Ok(Some(resp));
        }
        // see note above; same waste pattern for custom commands.
        return Ok(Some(StatusCode::NO_CONTENT.into_response()));
    }

    // the caller's own canned responses (saved replies). Checked after
    // built-ins and global commands so neither can be shadowed; static_text
    // expansion is identical to a global static_text command.
    if let Some(c) = db::slash::get_canned_for_user(&state.chat, &user.id, &cmd).await? {
        let out = c.target.replace("{args}", rest);
        let out = out.trim();
        if out.is_empty() {
            return Err(AppError::BadRequest(
                "canned response produced no output".into(),
            ));
        }
        if let Some(resp) = post_message_body(state, room, user, out).await? {
            return Ok(Some(resp));
        }
        return Ok(Some(StatusCode::NO_CONTENT.into_response()));
    }

    // Unknown command: fall back to posting the literal text.
    Ok(None)
}

/// Insert a normal message and broadcast it (shared by /me, /shrug, custom).
/// Subject to the admin link filter like any other send: a `Block` match
/// rejects before the insert, a `Quarantine` match inserts the row, flips its
/// `quarantined` bit, and returns the silent response to the caller instead
/// of broadcasting it (`Ok(Some(_))`); anything else broadcasts normally and
/// returns `Ok(None)`.
async fn post_message_body(
    state: &AppState,
    room: &Room,
    user: &User,
    body: &str,
) -> Result<Option<Response>, AppError> {
    let link_decision = super::room::link_filter_decision(state, body).await?;
    super::room::reject_blocked_link(&link_decision)?;
    let new_id = db::chat::insert_message(&state.chat, room.id, &user.id, body).await?;
    if let Some(resp) =
        super::room::apply_link_filter(state, user, room.id, new_id, &link_decision).await?
    {
        return Ok(Some(resp));
    }
    super::room::finalize_message_send(state, room, user, new_id, body, None).await?;
    Ok(None)
}

/// `/remind <when> <text>`: post the note as a message, then set a reminder
/// for the author about that message (reuses). Subject to the link filter
/// against `text` like [`post_message_body`]; a quarantine match returns the
/// silent response and skips the broadcast and the reminder row.
async fn handle_remind(
    state: &AppState,
    room: &Room,
    user: &User,
    rest: &str,
) -> Result<Option<Response>, AppError> {
    let (when, text) = rest
        .split_once(char::is_whitespace)
        .map(|(w, t)| (w, t.trim()))
        .ok_or_else(|| AppError::BadRequest("usage: /remind <15m|1h|3h|1d> <text>".into()))?;
    if text.is_empty() {
        return Err(AppError::BadRequest("usage: /remind <when> <text>".into()));
    }
    let minutes = parse_duration_minutes(when).ok_or_else(|| {
        AppError::BadRequest("reminder time must look like 15m, 1h, 3h, or 1d".into())
    })?;
    let link_decision = super::room::link_filter_decision(state, text).await?;
    super::room::reject_blocked_link(&link_decision)?;
    let new_id = db::chat::insert_message(&state.chat, room.id, &user.id, text).await?;
    if let Some(resp) =
        super::room::apply_link_filter(state, user, room.id, new_id, &link_decision).await?
    {
        return Ok(Some(resp));
    }
    super::room::finalize_message_send(state, room, user, new_id, text, None).await?;
    let remind_at = (Utc::now() + Duration::minutes(minutes))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    db::reminders::insert(&state.chat, &user.id, new_id, &remind_at).await?;
    Ok(None)
}

/// Max chars kept from a kudos reason (bounds the rendered message body, in
/// the same spirit as the markdown length caps).
const KUDOS_REASON_MAX: usize = 500;

/// `/kudos @user <reason>`: record a kudos and post a recognition message that
/// mentions the receiver (so the existing mention pipeline notifies them). The
/// reason is optional. Self-kudos and unknown users are rejected. Subject to
/// the link filter against the composed `body` (which embeds the
/// caller-supplied `reason`) like [`post_message_body`]; a quarantine match
/// returns the silent response and skips the broadcast and the kudos record.
async fn handle_kudos(
    state: &AppState,
    room: &Room,
    user: &User,
    rest: &str,
) -> Result<Option<Response>, AppError> {
    let rest = rest.trim();
    let (target, reason) = match rest.split_once(char::is_whitespace) {
        Some((t, r)) => (t, r.trim()),
        None => (rest, ""),
    };
    let uname = target.trim().strip_prefix('@').unwrap_or(target.trim());
    if uname.is_empty() {
        return Err(AppError::BadRequest("usage: /kudos @user <reason>".into()));
    }
    let receiver = db::auth::find_user_by_username(&state.auth, uname)
        .await?
        .ok_or_else(|| AppError::BadRequest(format!("no such user @{uname}")))?;
    if receiver.id == user.id {
        return Err(AppError::BadRequest("you can't give yourself kudos".into()));
    }

    let reason_capped: Option<String> = if reason.is_empty() {
        None
    } else {
        Some(reason.chars().take(KUDOS_REASON_MAX).collect())
    };
    let prefix = crate::i18n::translate_current("kudos-recognition-prefix");
    let body = match &reason_capped {
        Some(r) => format!("{prefix} @{}: {r}", receiver.username),
        None => format!("{prefix} @{}", receiver.username),
    };

    let link_decision = super::room::link_filter_decision(state, &body).await?;
    super::room::reject_blocked_link(&link_decision)?;
    let new_id = db::chat::insert_message(&state.chat, room.id, &user.id, &body).await?;
    if let Some(resp) =
        super::room::apply_link_filter(state, user, room.id, new_id, &link_decision).await?
    {
        return Ok(Some(resp));
    }
    super::room::finalize_message_send(state, room, user, new_id, &body, None).await?;

    let enclave_id = super::enclave_for_room(state, room.id).await?;
    db::kudos::record(
        &state.chat,
        &user.id,
        &receiver.id,
        room.id,
        enclave_id,
        reason_capped.as_deref(),
        Some(new_id),
    )
    .await?;
    Ok(None)
}

/// Parse `15m` / `2h` / `1d` (and bare `m`/`h`/`d` suffixes) into minutes.
fn parse_duration_minutes(s: &str) -> Option<i64> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: i64 = num.parse().ok()?;
    if n <= 0 {
        return None;
    }
    // checked_mul: a huge value would otherwise overflow (panic in debug).
    match unit {
        "m" => Some(n),
        "h" => n.checked_mul(60),
        "d" => n.checked_mul(60 * 24),
        _ => None,
    }
}

/// SSRF guard for webhook command URLs. Requires an http(s) scheme and
/// rejects hosts that resolve into the loopback / private / link-local
/// ranges (or are obviously internal by name), so a custom command cannot
/// be pointed at internal services or a cloud metadata endpoint. Checked
/// both at admin save time and again here at execution time.
pub(crate) fn webhook_url_ok(url: &str) -> bool {
    let rest = match url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        Some(r) => r,
        None => return false,
    };
    // Host is up to the first '/', '?', or '#'; strip userinfo and port.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host).trim();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return false;
    }
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".internal") {
        return false;
    }
    // Reject IP literals in any non-globally-routable range (shared SSRF
    // predicate). Hostnames that are not IP literals pass this cheap check and
    // are resolved + re-validated at delivery time in `run_webhook`.
    if let Ok(ip) = lower.parse::<std::net::IpAddr>() {
        return crate::ssrf::is_globally_routable(ip);
    }
    true
}

/// POST a custom command's args to its webhook URL and return the response
/// body (capped). Failures surface as a BadRequest so the invoker sees why.
async fn run_webhook(url: &str, args: &str) -> Result<String, AppError> {
    if !webhook_url_ok(url) {
        return Err(AppError::BadRequest(
            "custom command webhook URL is not allowed".into(),
        ));
    }
    // URL validation (parse + scheme + host_resolves_public)
    // happens inside `http_client::outbound_post`. The `webhook_url_ok`
    // string check above stays as an explicit IP-literal pre-gate against
    // operator-misconfigured URLs (extra defense in depth + better-
    // matched error message at config time).
    let payload =
        serde_json::to_string(&serde_json::json!({ "args": args })).unwrap_or_else(|_| "{}".into());
    let req = crate::http_client::outbound_post(url)
        .await
        .map_err(|_| AppError::BadRequest("custom command webhook URL is not allowed".into()))?;
    let resp = req
        .timeout(std::time::Duration::from_secs(WEBHOOK_TIMEOUT_SECS))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(payload)
        .send()
        .await
        .map_err(|_| AppError::BadRequest("custom command webhook failed".into()))?;
    if !resp.status().is_success() {
        return Err(AppError::BadRequest(format!(
            "custom command webhook returned {}",
            resp.status().as_u16()
        )));
    }
    let text = resp
        .text()
        .await
        .map_err(|_| AppError::BadRequest("custom command webhook returned no body".into()))?;
    Ok(text.chars().take(WEBHOOK_MAX_BODY).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_url_guard() {
        assert!(webhook_url_ok("https://example.com/hook"));
        assert!(webhook_url_ok("http://api.example.com:8443/x?y=1"));
        // Rejected: bad scheme, loopback, private, link-local, metadata, internal names.
        assert!(!webhook_url_ok("ftp://example.com"));
        assert!(!webhook_url_ok("http://localhost/x"));
        assert!(!webhook_url_ok("http://127.0.0.1:6379"));
        assert!(!webhook_url_ok("http://[::1]/x"));
        assert!(!webhook_url_ok("http://10.0.0.5/x"));
        assert!(!webhook_url_ok("http://192.168.1.1/x"));
        assert!(!webhook_url_ok("http://169.254.169.254/latest/meta-data/"));
        assert!(!webhook_url_ok("http://172.16.0.1/x"));
        assert!(!webhook_url_ok("http://0.0.0.0/x"));
        assert!(!webhook_url_ok("http://db.internal/x"));
        assert!(!webhook_url_ok("not a url"));
    }

    #[test]
    fn duration_parsing() {
        assert_eq!(parse_duration_minutes("15m"), Some(15));
        assert_eq!(parse_duration_minutes("2h"), Some(120));
        assert_eq!(parse_duration_minutes("1d"), Some(1440));
        assert_eq!(parse_duration_minutes("0m"), None);
        assert_eq!(parse_duration_minutes("5"), None);
        assert_eq!(parse_duration_minutes(""), None);
        assert_eq!(parse_duration_minutes("5x"), None);
        // No overflow panic on a huge value.
        assert_eq!(parse_duration_minutes("9999999999999999999d"), None);
    }
}

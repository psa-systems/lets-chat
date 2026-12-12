#[allow(unused_imports)]
use crate::i18n::filters;
use askama::Template; // in-scope for the |t/|tn template filters.

use crate::models::User;
use crate::views::layout::{SidebarPeer, SidebarRoom, SwitcherEntry};

/// public marketing landing page shown at `/` to logged-out visitors
/// (authenticated users go straight to the chat home). Mirrors the Bunyip /
/// Mokosh landing pattern: hero with the messenger-bird mascot, a features
/// grid, and a "Sign in with Bunyip" call to action.
#[derive(Template)]
#[template(path = "landing.html")]
pub struct LandingPage<'a> {
    pub asset_version: &'a str,
    pub app_version: &'a str,
    pub git_hash: &'a str,
    pub build_date: &'a str,
    /// Host portion of the configured Bunyip issuer, shown in the
    /// "you'll be redirected to ..." note (same as the login page).
    pub bunyip_issuer_host: &'a str,
}

#[derive(Template)]
#[template(path = "home/welcome.html")]
pub struct WelcomePage<'a> {
    pub user: &'a User,
    pub sidebar_categories: &'a [crate::views::layout::SidebarCategoryGroup],
    pub sidebar_starred_rooms: &'a [SidebarRoom],
    pub sidebar_starred_peers: &'a [SidebarPeer],
    pub can_manage_sidebar_categories: bool,
    pub sidebar_current_enclave: Option<i64>,
    pub sidebar_rooms: &'a [SidebarRoom],
    pub sidebar_peers: &'a [SidebarPeer],
    pub switcher: &'a [SwitcherEntry],
    pub asset_version: &'a str,
    pub flash_error: Option<&'a str>,
    /// count of pending enclave invitations, drives the count badge on
    /// the welcome empty-state "View invitations" quick action (hidden when 0).
    pub pending_invites: usize,
    /// when true, render the Home dashboard card grid (the user has at
    /// least one accessible room or DM). When false the onboarding welcome /
    /// empty-state renders instead, exactly as before.
    pub show_dashboard: bool,
    /// dashboard cards. Each is capped server-side; empty slices render
    /// an "all caught up" state per card. See `routes::home::get_home`.
    pub catch_up: &'a [CatchUpRow],
    pub mentions: &'a [MentionRow],
    pub threads: &'a [ThreadRow],
    pub dms: &'a [DmRow],
    pub drafts: &'a [DraftRow],
    /// show the workspace-wide "Catch me up" AI card. True only when the
    /// AI surface is available to this viewer (flag on, LLM configured, within
    /// the audience) AND there is something unread to summarize.
    pub ai_catch_up: bool,
    /// personal "your week" glance shown in the greeting area - messages
    /// the user sent and kudos they received in the last 7 days. Cheap scalar
    /// aggregates (the same two the weekly recap uses), linked to /stats /kudos.
    pub week_messages: i64,
    pub week_kudos: i64,
    /// admin-only pending-support glance. `support_open_count` is the open
    /// support-ticket count (0 for non-admins and when the queue is empty);
    /// `support_recent` is the newest few open tickets. Drives the dashboard
    /// support card and is the initial state for the live `#lc-home-support-card`
    /// OOB swap on the `admin` topic.
    pub support_open_count: i64,
    pub support_recent: &'a [crate::views::support::SupportView],
}

/// one channel-with-unread row on the dashboard "Catch up" card.
pub struct CatchUpRow {
    pub room_id: i64,
    pub name: String,
    /// One-line preview of the newest unread message. rendered through
    /// `markdown::plain_line`, so markdown links/emphasis collapse to readable
    /// text. a bodyless (attachment-only) message shows a per-type label
    /// instead ("🖼 Image", "🎞 Video", "🎤 Voice message", "📎 File").
    pub preview: String,
    pub unread: i64,
    /// the newest unread message's timestamp (SQLite `YYYY-MM-DD
    /// HH:MM:SS`, UTC), shown quietly on the row. Empty hides the time.
    pub created_at: String,
    /// the newest unread message's author, so the row shows an avatar of
    /// *who* is waiting. `author_id` drives the `/avatars/{id}` src; `author_name`
    /// seeds the initials fallback when `author_avatar_ext` is None.
    pub author_id: String,
    pub author_name: String,
    pub author_avatar_ext: Option<String>,
    /// routes the row avatar through `partials/avatar.html`, which
    /// needs a live presence status alongside the id/name/ext it already had.
    pub author_status: String,
    pub author_custom_status: Option<String>,
}

impl CatchUpRow {
    /// `created_at` as an unambiguous RFC3339 UTC string for the
    /// `<time datetime>` attribute (mirrors `MessageView::created_at_iso`).
    pub fn created_at_iso(&self) -> String {
        crate::views::room::to_iso_utc(&self.created_at)
    }

    /// the date portion (`YYYY-MM-DD`) shown as the server-rendered
    /// fallback row time. the `<time data-lc-ts>` wrapper upgrades
    /// this to the shared relative-time formatter on the client.
    pub fn day(&self) -> &str {
        self.created_at.get(..10).unwrap_or(&self.created_at)
    }
}

/// one "you were mentioned" summary row (per room) on the Mentions card.
pub struct MentionRow {
    pub room_id: i64,
    pub name: String,
    pub count: i64,
}

/// one followed-thread row on the Threads card. Links into the room
/// anchored at the thread's root message (`/room/{room_id}#msg-{parent_id}`).
pub struct ThreadRow {
    pub room_id: i64,
    pub parent_id: i64,
    pub room_name: String,
    pub preview: String,
    pub unread: i64,
}

/// one recent-DM row on the Direct messages card.
pub struct DmRow {
    pub peer_id: String,
    pub label: String,
    /// First character seeds the initials avatar when `avatar_ext` is None.
    pub username: String,
    pub avatar_ext: Option<String>,
    /// routes the row avatar through `partials/avatar.html`.
    pub status: String,
    pub custom_status: Option<String>,
    pub unread: i64,
}

/// one draft row on the Drafts card. `href` already resolves to the
/// right deep-link (`/dm/{peer}` for DM drafts, `/room/{id}` for channels).
pub struct DraftRow {
    pub href: String,
    pub label: String,
}

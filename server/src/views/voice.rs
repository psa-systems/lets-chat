#[allow(unused_imports)]
use crate::i18n::filters;
use askama::Template; // LC-188: in-scope for the |t/|tn template filters.

use crate::models::{Room, User};
use crate::views::layout::{SidebarPeer, SidebarRoom, SwitcherEntry};

/// One participant currently in a voice channel, as seen on the initial
/// server render. The browser mesh keeps the live grid in sync after the
/// viewer joins; this list is just the "who's here right now" preview.
pub struct VoiceParticipant {
    pub user_id: String,
    pub label: String,
    /// LC-884: routes the lobby avatar through `partials/avatar.html`.
    pub avatar_ext: Option<String>,
    pub status: String,
    pub custom_status: Option<String>,
}

#[derive(Template)]
#[template(path = "voice/page.html")]
pub struct VoicePage<'a> {
    pub user: &'a User,
    pub room: &'a Room,
    pub enclave_id: i64,
    pub sidebar_categories: &'a [crate::views::layout::SidebarCategoryGroup],
    pub sidebar_starred_rooms: &'a [SidebarRoom],
    pub sidebar_starred_peers: &'a [SidebarPeer],
    pub can_manage_sidebar_categories: bool,
    /// LC-1078: whether the viewer can manage this room (site admin, or enclave
    /// owner/admin), computed DIRECTLY in the handler - not from load_chrome,
    /// which zeroes its chrome flags on a boosted nav, so gating the Manage
    /// control on `can_manage_sidebar_categories` hid it on the normal
    /// (boosted) navigation into a voice room. Mirrors the room page's
    /// `can_manage_overrides`.
    pub can_manage_overrides: bool,
    /// LC-1233: whether THIS viewer may lower other participants' raised hands -
    /// exactly `is_room_moderator` for this room, the same gate the WS
    /// `voice_lower_hand` / `voice_lower_all_hands` handlers enforce. The call bar
    /// exposes it as `data-lc-can-manage` so voice.js shows the lower controls to
    /// precisely the users the server will honor (no moderator without controls,
    /// no control that no-ops). Distinct from `can_manage_overrides` (the
    /// room-settings right), which does not match the moderator gate.
    pub can_moderate_call: bool,
    pub sidebar_current_enclave: Option<i64>,
    pub sidebar_rooms: &'a [SidebarRoom],
    pub sidebar_peers: &'a [SidebarPeer],
    pub switcher: &'a [SwitcherEntry],
    pub asset_version: &'a str,
    /// JSON array of `RTCIceServer` objects for the mesh peer connections.
    pub ice_servers: &'a str,
    pub participants: &'a [VoiceParticipant],
    /// LC-853: workspace remote-control switch. Gates the "Request control"
    /// affordance + consent UI include; the server refuses signals
    /// independently, so this is presentation, not enforcement.
    pub remote_control_enabled: bool,
    /// LC-1118: show the admin-only live diagnostics drawer. True only for a
    /// site admin while the CALL_DIAGNOSTICS flag is on. The WS layer gates the
    /// `call_diag:{room}` subscribe and broadcast on the same two conditions,
    /// so a non-admin never receives the live feed even if this were wrong.
    pub show_call_diag: bool,
    /// LC-1118: the current open call's events, oldest first, seeding the
    /// drawer; live rows append from the WS feed after render. Empty unless
    /// `show_call_diag`.
    pub call_diag_events: &'a [crate::db::voice_events::VoiceEvent],
    /// LC-1123: in-call text chat. Always empty on the initial render (the
    /// panel is live-only, with no history seeding); live arrivals append into
    /// `#messages` via the existing NewMessage WS pipeline (the voice root
    /// carries `data-lc-live-room`), so no per-message server render is needed
    /// here.
    pub messages: &'a [crate::views::room::MessageView],
    /// LC-779: shared `room/messages.html` field; the live-only chat never pages.
    pub timeline_older_url: Option<String>,
}

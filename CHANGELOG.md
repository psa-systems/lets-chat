# Changelog

Operator-facing record of changes that affect how you **run, configure, secure, or upgrade** lets-chat. If you operate a deployment, read the Security and Changed entries before upgrading: they call out default-on behavior changes and "set this env var / upgrade promptly" actions.

This file records **tagged releases**. The project's release flow (`just create-release`, see `docs/releasing.md`) bumps the version, tags, and publishes; this file is curated at that point by the release-cutter, who reads the PR titles and descriptions merged since the last tag and picks out the operator-visible ones. Between releases, the operator-visible delta is always reconstructable from `git log --oneline --first-parent <last-tag>..HEAD` and never lives only here.

Format loosely follows [Keep a Changelog](https://keepachangelog.com). Sections: **Security** (must-act), **Changed** (behavior/default/config changes), **Added**, **Fixed**, **Deprecated**. Internal-only work (refactors, test hygiene, decoder hardening with no operator impact) is intentionally omitted; the git history is the complete record.

## [Unreleased]

## [v0.23.1] - 2026-12-30

Build fixes only; no server behavior change from v0.23.0. This is the first v0.23 image operators can actually deploy: the v0.23.0 tag never produced a server image because the web image build broke on bun 1.5.0 (in the bumped builder image) refusing to minify the served CSS and JS over their own input files. The macOS desktop `.dmg`, which built under v0.23.0 but failed to upload, now publishes too.

### Changed

- **Upgrade action (unchanged from v0.23.0): if you are upgrading from v0.22.0, run `lets-chat refresh-migration-checksums` with the server stopped before starting this build.** v0.23.1 contains all of v0.23.0, including the comment-only scrub of two already-shipped migration files, so the checksum reconciliation the v0.23.0 entry below describes still applies. No schema change; a fresh database is unaffected.

## [v0.23.0] - 2026-12-30

### Security

- Updated the transitive `zbus` dependency to clear RUSTSEC-2026-0724, flagged by the cargo-audit dependency-scan gate. No operator action beyond deploying this release.

### Changed

- **Upgrade action: run `lets-chat refresh-migration-checksums` before starting the new build.** A comment-only scrub rewrote two already-shipped migration files (`auth/0026_user_density.sql` and `chat/0080_followups.sql`). sqlx checksums each migration's full bytes and refuses to boot a database whose recorded checksum no longer matches (`migration <N> was previously applied but has been modified`), so a deployed database must have its recorded checksums reconciled first. Stop the server, run `lets-chat refresh-migration-checksums` (it rewrites `_sqlx_migrations.checksum` to match the shipped files and refuses a database from a different lineage), then start the new build. No schema change; a fresh database is unaffected. This is the same procedure the v0.22.0 upgrade required.
- **Link filtering and send gates now cover more write paths.** The moderation link filter (quarantine/warn/block) is now applied to forwarded messages and thread replies, not just top-level posts, and thread replies now run the full send gates (rate limits, slowmode, posting policy, new-member cooldown, enclave ban, DM block). A deployment relying on these policies now sees them enforced consistently across every message write path.
- **Private call presence and moderation are scoped to room membership.** Presence in a private voice room, and a host force-mute/unmute, now require the target to be a member of that room, so a non-member can neither appear in nor be acted on in a private call. Live reaction, acknowledgement and pin updates are also no longer delivered across a blocked user pair.

### Added

- **Jump to any date across a room's whole history.** The jump-to-date control now spans the entire room rather than only the loaded window, backed by a new covering index so the day scan stays fast on large rooms.
- **The macOS desktop `.dmg` is now built and published automatically.** It is produced on a native CI runner and uploaded alongside the Linux and Windows release artifacts, replacing the former manual on-a-Mac build step. Published documentation also now updates on production with every release.

### Fixed

- Your own huddle tile no longer disappears after a flaky connection, and SFU call audio re-attaches cleanly on reconnect (with reconnection state now logged for diagnosis).
- Invitation-accept, enclave-join and bot-add now announce a new member exactly once under concurrent requests: the welcome message and the member-added broadcast are gated on the actual membership insert.
- macOS desktop users are now shown a clear notice that in-app self-update is unavailable, instead of a silent or failed update check.
- Composer autocomplete suggestions now insert reliably when clicked.
- Lower database load on the home dashboard, transcript archive, message-render, mention, admin and list surfaces: per-row user, room and DM-peer lookups are batched into a fixed number of queries.

## [v0.22.0] - 2026-12-10

### Security

- Updated `lettre` to 0.11.26 to clear five advisories against 0.11.24: path traversal in `FileTransport::read` (RUSTSEC-2026-0665), CR/LF header injection (RUSTSEC-2026-0668), SMTP command injection via line breaks in command arguments (RUSTSEC-2026-0669), quadratic line-ending conversion DoS (RUSTSEC-2026-0666), and predictable MIME boundaries (RUSTSEC-2026-0667). lets-chat sends outbound email (notifications, email-ingress replies) through `lettre`, so deploy promptly; no operator action beyond deploying.

### Changed

- **Upgrade action: run `lets-chat refresh-migration-checksums` before starting the new build.** A one-time tracker-reference scrub rewrote comments in already-shipped migration files. sqlx checksums each migration's full bytes and refuses to boot a database whose recorded checksum no longer matches (`migration <N> was previously applied but has been modified`), so a deployed database must have its recorded checksums reconciled first. Stop the server, run `lets-chat refresh-migration-checksums` (it rewrites `_sqlx_migrations.checksum` across the auth/chat/settings databases to match the shipped files and refuses a database from a different lineage), then start the new build. No schema change; a fresh database is unaffected.

## [v0.21.0] - 2026-12-08

### Security

- Updated `serde_json` (1.0.157), `url` (2.5.9) and `cookie` (0.18.3) to clear the RUSTSEC advisories flagged against the previous lockfile (RUSTSEC-2026-0649 / -0650 / -0659, RUSTSEC-2026-0592, RUSTSEC-2026-0594). No operator action beyond deploying this release; a cargo-audit gate now runs in CI so a vulnerable dependency cannot land unnoticed.

This release is otherwise internal: the CI/release pipeline moved to a develop/main branch model with a tiered check workflow (operator-facing behavior unchanged).

## [v0.20.0] - 2026-12-06

### Added

- **Set how loud each person is, or mute them just for you, in a call.** Each tile now has an audio menu (the speaker button) with a volume slider and a "Mute for me" toggle. It is entirely local and private: it changes only what you hear, sends nothing to anyone, and your choice per person is remembered across the call and a rejoin. Works on both the mesh and SFU call paths.
- **Hosts can mute a participant for the whole call.** A room moderator can force-mute someone from the audio menu on their tile. It is a real moderation action, so the muted person is told who muted them and cannot unmute themselves until the host lifts it; lifting it does not silently turn their microphone back on (they choose to speak again), and a separate "ask to unmute" just prompts a self-muted person without touching their mic. Enforced for everyone in the call.

### Changed

- **The in-call transcript panel is clearer.** Follow-up polish to the start/stop consolidation: one Start control instead of two, a weighted notice that starting transcription turns it on for everyone in the call (including late joiners) with a one-time confirm, and a short hint by the engine picker explaining that Fast transcribes in your browser while Accurate sends your audio to this server.

### Fixed

- **A call no longer floods the diagnostics log with repeated speech errors.** When a participant's browser blocks the built-in speech recognizer, the client used to retry it in a tight loop and log the same "speech error" dozens of times. It now logs once, stops the futile retries, and - when a server-side transcription endpoint is configured - falls back to it so that participant's captions still come through.

## [v0.19.0] - 2026-12-02

### Changed

- **Start and stop call transcription from the transcript panel.** The call bar used to carry two similarly named buttons - Transcribe (start/stop) and Transcript (open the panel) - and people clicked Transcript expecting transcription to begin, then had to find Transcribe separately. The standalone Transcribe button is gone; the start/stop control now lives inside the transcript panel with a clear "Start transcribing" / "Stop transcription" state, so opening the transcript and starting it are one path. A recording dot on the call bar's Transcript button shows when transcription is on, and an opened-but-not-started panel explains how to begin instead of looking blank. How transcription works is unchanged - only where you start it.

### Fixed

- **Raise-hand refinements.** The raised-hands queue popover now closes on Escape or a click outside it, and a raised hand keeps its place in the queue if your connection briefly drops and reconnects, instead of going to the back.

## [v0.18.0] - 2026-11-29

### Added

- **Raise your hand in a call, plus the existing quick reactions.** A new "Raise hand" button in the call bar puts a persistent hand on your tile that everyone sees, so you can ask to speak without interrupting. It stays up until you lower it (or a room moderator does); a "hands raised" count opens an ordered queue showing who raised first, and moderators can lower one hand or all of them. Your hand lowers automatically when you leave, and stays up when you unmute (like Zoom). The quick floating reactions (the smiley/React button) are unchanged. Works in the pop-out call window too.
- **Change what you're sharing mid-share, without stopping.** While you're sharing your screen in a call, a "Change source" button now lets you pick a different screen or window (or, in a Chromium browser, a different tab) and swap to it in place - viewers keep seeing your share with no drop or restart. The picker is the browser/OS one, so it only ever offers sources that environment can actually capture: in a web browser that includes a specific tab, but in the desktop app it is screens and windows only (the native webview can't capture a browser tab). The control appears only while you're sharing, and only where screen sharing is available in the first place.

### Fixed

- **The call diagnostics log no longer flags normal transcription as errors.** The per-call voice log (Admin > Voice log) was marking expected transcription conditions as errors - the server-side speech-to-text hitting its rate limit and backing off (which is the load limit working as designed), a live mic with no captions (usually just a quiet moment), and the browser recognizer falling back to the server engine. A healthy call could show dozens of "errors" with nothing actually wrong. These are now recorded as informational entries, so the error view reflects real faults (a blocked microphone, a failed connection) and a genuinely bad call stands out instead of drowning in noise.
- **Saving your profile no longer fails because of a handle you already had.** A user whose handle was grandfathered in above the 18-character limit could not save any profile change - display name, bio, pronouns, timezone, avatar, or email - because the save re-checked the length of their existing, unchanged handle and rejected the whole form. An unchanged handle is now left alone, so those saves go through; changing a handle to an over-length value is still rejected as before.

## [v0.17.0] - 2026-11-23

### Added

- **TURN relay support for calls, with per-user credentials.** Calls could drop audio for people behind a strict NAT or firewall: a mesh call can only connect peers that can reach each other directly, and with STUN only there was no fallback, so one participant could be unable to hear another while everyone else was fine. You can now configure a TURN relay (`LETS_CHAT_TURN_URLS` / `LETS_CHAT_TURN_SECRET` / `LETS_CHAT_TURN_TTL_SECS`, coturn's shared-secret scheme) to give those peers a relay path. The relay credential handed to each browser is short-lived and unique per user, so it can't be harvested and abused. Requires deploying a TURN server (e.g. coturn); see `docs/configuration.md`. No change to deployments that don't set it.
- **Your own call tile now shows a connection-quality signal.** The signal-bars indicator used to appear only on other people's tiles, so you could not tell how your own connection was doing. Your tile now shows one too, worked out from your links to everyone else - including the loss others report on the audio you send (the usual "can they hear me?" case). It only turns yellow/red when the trouble is shared across most people (a sign it is your link), so one person's bad connection never makes your own indicator look bad. It applies to mesh calls, the same ones where the other tiles' indicators appear.

## [v0.16.0] - 2026-11-22

### Fixed

- **A private DM no longer leaks into a voice call's in-call chat.** The in-call chat reused the same page element id as every room's message list, and the call dock stays on screen when you browse to another conversation during a call. A private DM you opened mid-call could then have its messages appear inside the call's chat (and call messages appear in the DM), because the browser delivered each live message to both lists at once. The in-call chat now uses its own per-room element, so the two message streams can never cross. The server-side meeting transcript was never affected; this was a display leak.
- **Opening a room from the Home dashboard no longer drops a call you are in.** The Home dashboard's room, DM, mention and draft rows (and the stats / discover / invitations links) were plain links that did a full page reload, which tore down the whole page - including a live voice call that lives outside the main content area - so clicking one mid-call kicked you out of the meeting. They now navigate in place like the sidebar does, keeping the connection and the call alive. (The one "jump to a thread's message" row stays a full navigation so it still scrolls to that message.)

## [v0.15.0] - 2026-11-19

### Added

- **A heads-up that in-call chat is saved to the transcript.** When transcription is on during a call, the in-call chat now shows a short notice above the composer - "Transcription is on - messages you send are saved to the call transcript" - so people know their typed messages become part of the meeting record (that mirroring shipped in). The notice appears only while transcription is actually recording, so it never implies messages are being saved when they are not.
- **The unread count pops when a new message lands.** A room's sidebar unread count already updated live, but the badge was static and easy to miss; it now briefly animates when a message bumps it, so a fresh unread is noticeable at a glance. Only the live update animates (a page load or sidebar refresh does not), and it respects reduced-motion.

### Fixed

- **The in-call Chat button lights up with an unread count again.** A new message in the in-call chat is meant to flag the Chat (speech-bubble) button in the call toolbar so you notice it without the chat open. The dock rework had moved that cue onto the Chat tab inside the dock, which is hidden while the dock is collapsed - the usual state - so nothing ever showed. The always-visible toolbar button now lights up and shows how many messages are unread, counting each new one up and clearing when you open the chat.
- **The call dock's tab strip no longer leaves a gap when diagnostics is off.** With the admin diagnostics tab hidden (its feature flag off), the dock's tab strip left a conspicuous empty gap where that tab would have been. The tabs now share the strip evenly, so it looks right with two tabs or three.
- **Active users no longer randomly dropped from chat, and a stalled render can no longer cascade the server into an overload.** The live connection's 30s keepalive ping was sent from the same loop that renders each incoming event, so when a render stalled (database contention) the ping was starved; clients only reply to that ping, so their replies stopped and the server dropped the "silent" connection after 90s - even though the person was right there. Worse, a stall hit every connection at once, so everyone reconnected and re-fetched together and piled load onto an already-struggling host. Each render is now time-bounded so the keepalive stays punctual: healthy connections are no longer dropped, and the reconnect storm that could take the server down is avoided. A render that does exceed the budget is skipped and recovered by the existing catch-up path.

## [v0.14.0] - 2026-11-17

### Added

- **One tabbed dock for in-call chat, transcript, and diagnostics.** On a voice-channel page the chat, the live transcript, and the admin diagnostics panel used to be three separate floating panels that fought for the same corners and overlapped. They now share a single right-side dock with a tab strip (Chat / Transcript / Diagnostics), so there is one predictable home for all call side-content and overlap is structurally impossible. The chat and diagnostics live inside the dock; the Transcript tab shows the same shared transcript drawer in place (so 1:1 calls are unchanged). The Diagnostics tab is admin-only and appears only when the call-diagnostics feature flag is on, exactly as the old panel was gated. On a narrow screen the dock becomes a bottom sheet. This supersedes the earlier chat/transcript side-by-side offset.
- **A nudge when you talk while muted.** In a voice channel or huddle, if you start speaking while your mic is muted, the Mute button now pulses amber, a "You're muted" hint appears beside it, and a short attention sound plays (when call sounds are on), so you notice before saying much to no one. Detection is entirely on-device: a local clone of your mic track keeps listening for the reminder while the real track stays muted and silent to everyone else. It fires only after about a second and a half of sustained speech (so a cough or a passing noise does not trigger it), re-reminds at most every few seconds, and clears the instant you unmute or stop. It is announced to screen readers and respects reduced-motion.
- **Typed in-call chat is captured in the meeting transcript.** When someone in a call types a message in the in-call chat while transcription is on, it is now recorded into the live transcript and the saved meeting record, attributed to the sender and timestamped, so a meeting that mixes talking and typing has one complete record. Only while transcription is running and only for people actually in the call.

### Fixed

- **Re-opening the voice channel you are already in no longer ends the call.** While in a voice channel's call, clicking that same channel again in the sidebar used to kick you out of the meeting. It now keeps the call alive and pops it out into the floating panel (leaving a "bring back" placeholder in the page), the same way switching to a text room or another enclave already does. Leaving via the Leave button still ends the call.
- **The call roster no longer miscounts, and a stopped screen share no longer leaves your tile stuck, after a flaky reconnect.** If your connection dropped and reconnected during a call, you silently fell out of the server's participant list: the sidebar showed one fewer person than were really in the call, and you could stop reliably receiving the room's messages. Separately, a teammate's screen share that ended while you were reconnecting could leave your view stuck on the big staged tile. On reconnect the app now re-announces that you are still in the call (restoring the count and the message flow) and re-syncs the screen-share state - every participant re-announces, and a share that ended during the gap is cleared - so the grid returns to the normal layout.
- **Live messages no longer silently vanish when a connection briefly falls behind.** Each live connection has a bounded in-memory event queue; when a client could not keep up for a moment (a flaky network, a busy room, a burst of activity) the queue overflowed and the skipped events were dropped with no recovery and no server-side trace, so a teammate's message could silently never arrive and the session could look stuck. The queue is now larger so ordinary bursts no longer overflow it, a connection that does fall behind is told to resync (it re-fetches the current view and catches the missed messages up instead of holding a permanent gap), and both the lag events and the idle-timeout disconnects are now logged so operators can measure how often they happen. Part of investigating random "kicked out" / "can't see each other's messages" reports.
- **Call tiles can now be shrunk back to an even grid, including the big screen-share tile.** The expand control made one tile the full stage, but the tile that is already big - whoever is sharing their screen - couldn't be shrunk, so its button appeared to do nothing. Each tile's button now reads "Expand" to make that tile the stage and "Shrink" on whichever tile is currently big (a tile you expanded, or the auto-staged screen share) to collapse everyone back into an equal gallery. So you can drop the shared screen down to the same size as everyone else when you want to, then expand any tile again. Still your own view only - it is never sent to anyone else.
- **In-call chat now shows everyone's messages, not just your own.** During a call, a participant who was in the call but not a formal member of the room - most often a site admin who dropped into a room they reach through god-mode - saw only the messages they sent themselves; other people's messages never arrived. Room messages are now delivered to everyone currently in the call for that room (they are already authorized occupants), so the in-call chat is complete for every participant. This is the receiving-side counterpart to the earlier fix that made the author see their own message.
- **The in-call chat no longer hides behind the transcript panel.** On a voice-channel page, opening the transcript (a full-height right sidebar) covered the in-call chat drawer pinned in the bottom-right corner. The chat now slides left of the transcript so the two sit side by side, and returns to the corner when the transcript closes (a chat you have dragged elsewhere stays where you put it). The chat's header also gets a visible drag handle and a "drag to move" hint, so repositioning it is discoverable instead of a hidden hover-only cursor.

## [v0.13.0] - 2026-11-16

### Fixed

- **Room and enclave switching does less work per navigation.** After every live swap the page re-ran the code-copy enhancer over the whole document; a room/enclave change fires several of those swaps at once, so the entire page was re-walked several times per navigation. That pass now only looks at the part of the page that actually changed (matching the other post-swap passes). It is a small win in a fast browser and a more noticeable one in the macOS desktop app's older webview, where the switch felt laggy. No visible change otherwise.
- **The Windows desktop app no longer fails to launch with "WebView2Loader.dll was not found".** The Windows build is cross-compiled from Linux with the MinGW toolchain, which links the WebView2 loader dynamically, so the app needs `WebView2Loader.dll` next to its executable - and the installer and portable zip were not shipping it, so the app would not start. Both now include the DLL beside the executable (the installer writes it into the program folder; the portable zip extracts it alongside the exe). No separate download is needed, and the self-updater is unaffected (it replaces the exe in place next to the already-installed DLL). Windows builds remain unsigned for now, so SmartScreen will still warn until code signing lands.

### Added

- **Clicking a desktop notification now opens the room or DM it is about.** Previously a native notification from the desktop app could only focus the window on click; now it also navigates to the message it refers to, the same way the app's `lets-chat://` deep links do. This needed the desktop notification plugin's new desktop click support, which rode a Tauri/webview-engine upgrade (Tauri 2.12, wry 0.57, WebView2 bindings); the upgrade also fixes notifications closing instantly on some Linux (GNOME) setups. No configuration change. The click-to-navigate path is verified to build on Linux; the Windows and macOS builds are validated when their installers are produced.
- **You can now expand any call tile to focus it, and pick which screen share to watch.** During a call, each participant tile has an expand button (shown on hover or keyboard focus): click it to blow that tile up to fill the call area on your screen and shrink the rest into a filmstrip, and minimize it to go back to the automatic layout. This also lets you choose which share to watch when more than one person is sharing at once - previously every share was enlarged with no way to pick one. The choice is yours alone and is not sent to anyone else, so each person can focus on whatever they want. Works in the room huddle, the voice-channel page, and the pop-out / floating call window.
- **The in-call diagnostics panel can now be dragged out of the way.** The admin-only live diagnostics panel on a voice-channel page was pinned in the corner and could sit on top of other UI (for example the profile at the foot of the nav rail) with no way to move it. Drag it by its header to reposition it; a plain click still expands/collapses it, and where you leave it is remembered in that browser. Admin-only and only on the voice-channel page, as before.
- **In-call chat messages now give a cue instead of arriving silently.** During a group call the chat drawer is easy to miss, so new messages appeared with no sign. A new message now briefly highlights in the drawer (so you can see your own message went through), and when one arrives while you are not looking - the drawer is closed or the window is in the background - a soft sound plays and the Chat button shows an unread dot that clears when you open it. The sound follows your existing notification-sound preference, and nothing changes outside a call.

### Fixed

- **Screen share that cannot start now tells you why instead of doing nothing, including on group calls.** Two silent failures are fixed. First, on macOS 12 and earlier the desktop app's embedded web view has no screen-capture support at all (Apple added it in macOS 13), so the button appeared dead; it now shows a clear message ("not available in the desktop app on this version of macOS; open Let's Chat in a web browser to share your screen"). Second, on a group call a real failure (for example a Linux user still missing the GStreamer/PipeWire packages from) was swallowed with no message and nothing in the voice log; it now surfaces the same error the one-to-one and peer-to-peer paths already showed (which points Linux users at the packages to install). Both cases are also recorded in the call's voice log. This does not add screen sharing on macOS 12 (an OS limitation); it makes failures visible and actionable.
- **Linux desktop screen share now installs its prerequisites and reports failures.** On Linux, sharing the screen from the desktop app failed with a white window because the GStreamer `pipewiresrc` and `uritranscodebin` elements were missing. The `.deb` now depends on the GStreamer, PipeWire and desktop-portal packages it needs; the raw binary and `.AppImage` need them installed by hand (see "Linux screen sharing prerequisites" in `docs/features.md`). A screen share that fails for any reason other than cancelling the picker now shows an error in the call instead of failing silently.
- **A teammate's tile no longer keeps a frozen frame after they stop screen-sharing, in a mesh call.** The fix cleared the frozen frame for SFU calls but not for peer-to-peer (mesh) calls: right after clearing the tile, the client re-derived the peer's video from the connection and re-showed the same still-live-but-frozen screen track, putting the frozen frame straight back. The client no longer re-derives on a stop signal, so the tile reliably drops to the avatar (and a camera the teammate switches to still appears).
- **A stopped screen share no longer leaves a frozen frame in the sharer's tile.** When someone stopped sharing their screen, their call tile could keep showing the last frozen frame instead of reverting to their avatar or camera, because some browsers leave the stopped video track live-but-frozen on the receiver. The tile now clears that stale frame as soon as the "stopped sharing" signal arrives (and re-shows their camera if they switch to one).
- **The live-transcription audio upload now backs off instead of hammering the server.** When the server rejected a transcription audio clip - rate-limited (HTTP 429) or the transcript was gone (404) - the client kept uploading the next clip anyway, filling the console with repeated errors and adding load. It now pauses uploads for a cooldown after a rate-limit, and stops uploading to a transcript that has gone away.

## [v0.12.0] - 2026-11-11

### Added

- **The desktop app now raises native OS notifications for mentions, DMs and incoming calls.** Running inside the Let's Chat desktop shell, a mention, direct message or reminder that would have shown a browser notification now fires a real OS notification instead (and only one - the browser notification is not also shown). Incoming calls, which previously only rang in-page, now also notify natively so a huddle is not missed while the window is in the background. Notifications honour the same notification preference and per-room mute / do-not-disturb gating as everywhere else (the desktop bridge reuses the server-gated signal, so a muted room stays silent). Clicking a notification to jump straight to the room arrives with the deep-link work.
- **The desktop app registers `lets-chat://` links (Windows & Linux).** Opening a `lets-chat://room/15` (or `/dm/...`, or a `#msg-...` anchor) link - or launching the app with one - opens and focuses the desktop window and navigates straight to that room, DM or message, mapping onto the app's existing routes. Only one instance runs: a second launch with a link focuses and navigates the already-open window instead of opening another. On macOS the link is delivered through a different OS path, which arrives with the macOS build (below).
- **The desktop app shows your unread count on the dock / taskbar icon.** When mentions and direct messages arrive while the Let's Chat window is in the background, the running count now appears as a badge on the app icon (a number on the Linux dock and macOS dock, a red dot overlay on the Windows taskbar), and clears when you catch up. It mirrors the same unread total the window title and sidebar already show, so a muted or do-not-disturb room never bumps the badge (the desktop bridge reads the server-gated unread signal, nothing new server-side). macOS uses the same dock-badge path but is verified under the separate Mac-build ticket.
- **The desktop app now builds and runs on macOS.** The Mac shell reaches parity with the Windows and Linux ones: `lets-chat://` deep links open and navigate the app (delivered via the macOS on_open_url path rather than the command line), microphone and camera work in huddles (macOS shows its one-time permission prompt the first time and remembers the choice), and the dock badge and native notifications fire. Screen sharing additionally needs the macOS Screen Recording permission, granted once in System Settings on first use. This is currently a local, unsigned development bundle (`just build-desktop-mac`); Developer ID signing, notarization and a macOS CI runner are a later phase, so Gatekeeper must be bypassed to launch it for now (right-click the app and choose Open).
- **The desktop app now handles "open in new tab" links instead of dropping them.** A link that opens in a new window or tab (for example a portal "Community" button that points at Let's Chat) used to do nothing in the desktop shell, because a wrapped single-window webview has no second window to put it in. Such links now route by destination: a first-party one (the configured server's own domain and its sibling apps, plus the product domains) opens in the existing app window, and any other link opens in your default browser, so an external site a message links to never takes over the app window. The first-party set is derived from the configured server URL, so self-hosted and custom-domain deployments work too.
- **Desktop installers are published to the private package registry.** Each release builds the downloadable desktop installers - a Linux `.deb` and `.AppImage`, and for Windows an NSIS installer (`-setup.exe`) plus a portable `.exe` - and publishes them to the private org package registry (`dev.a8n.run/psa-systems-private`, under `generic/lets-chat/<version>/`), where members download them; a macOS `.dmg` is uploaded there too once built on a Mac. They are not attached to the public release page. Released installers open the production server by default on first launch (you can still point the app at a different server from the welcome screen, and that choice is remembered - useful for self-hosted or multiple instances). All builds are unsigned for now, so Windows SmartScreen and macOS Gatekeeper will warn until code signing lands. The existing auto-update path is unchanged.

- **A dropped voice connection now recovers on its own instead of staying silent until you rejoin.** In a mesh call, when a peer connection failed to establish (common for a late joiner whose network path can't be negotiated on the first try), it used to sit dead until the person left and rejoined the call a couple of times - so they could not hear or be heard by that peer. The connection now automatically restarts ICE when it fails and re-establishes the media path. Only one side of each pair restarts (so the two ends don't collide), it tries once per failure and waits a moment first (a transient blip when someone else leaves resolves on its own), and a successful recovery is noted in the per-call voice log.

### Changed

- **The per-call voice log now says why a call problem happened, not just that it did.** Connection and screen-share diagnostics used to be too thin to act on: a failure logged only "ice failed", a successful connection only its local network route ("via host"), and a black screen share "frames ?/?" with no further clue. Each row now carries the specifics an operator needs: a successful connection shows the full route and round-trip time (e.g. "via host/srflx rtt 42ms"); a failure shows whether a route was ever established and, if not, which candidate types were gathered (so a missing relay from a STUN/TURN gap is visible); and a black screen share shows the frames, bytes and resolution arriving, distinguishing "nothing is arriving" from "arriving but not decoding".

### Fixed

- **Pressing Enter sends a message again on older Safari and the macOS desktop app.** On Safari 15 and earlier (which includes the system webview the desktop app uses on macOS 12 and below), pressing Enter in the composer did nothing: no message sent and not even a newline, so you had to click Send. The composer relied on a browser feature (`requestSubmit`) that those versions lack, so the keypress silently failed. A small compatibility shim restores it, so Enter-to-send, thread replies, saving a message edit with Cmd/Ctrl+Enter, and in-call chat all work again on those browsers. Current browsers are unaffected.
- **Call reactions animate again on older Safari and the macOS desktop app.** The floating emoji reactions in a call rise and swell as they float up; on Safari 15 and earlier (the system webview on macOS 12 and below) they instead just appeared at the bottom and faded, because the animation measured its travel in a CSS unit those versions do not support. The animation now uses a plain pixel measurement, so reactions animate the same everywhere.
- **Turning your camera off then on again now works in the desktop app.** In the desktop app on macOS, turning video off and back on during a call failed after the first time (the camera would not come back), and joining a call could be intermittent - the system webview there cannot re-open a camera or microphone once it has been released, unlike a normal browser. The desktop app now keeps the camera held (but not transmitting) while video is off, so re-enabling it is instant and reliable, and a call join/rejoin retries the device briefly if it is momentarily busy. In the desktop app the camera's indicator light therefore stays on while video is off (nothing is sent); in a regular browser the camera is released as before. Screen sharing in the desktop app on macOS 12 is a separate, known limitation.

## [v0.11.0] - 2026-11-10

### Security

- **Bot creation now validates the bot's handle.** The admin "create bot" form wrote `users.username` with no validation beyond non-empty, so an admin POST could store an over-length or illegal handle that no other path would accept. Bot handles now go through the same validator as every other handle (length cap, allowed charset), closing the last unvalidated handle write path.
- **Admin "invite to room" is now gated to private rooms on the server.** The admin invite form was only hidden for non-private rooms in the template; a hand-crafted POST naming a public room still inserted a `room_members` row (which grants nothing, since public-room access comes from enclave membership), and a missing room fell through to the insert instead of a 404. The route now refuses a non-private room with 400 and a missing room with 404, matching the enclave member routes.

### Changed

- **Chat handles are now capped at 18 characters.** A newly chosen or newly changed handle must be at most 18 characters (letters, numbers and `_`), enforced on every write path (settings, SSO provisioning, and admin bot creation). Existing handles longer than 18 are grandfathered: they keep working, stay mentionable, and are only constrained when their owner next changes them. The settings, welcome and bot-creation fields and their help text now state the real limit (they previously said 64 while the server rejected at 33).
- **Speaking participants now show a live mic-level ring instead of a canned equalizer.** Each call tile pulses a green ring around the avatar (and the tile border) that grows and brightens with the speaker's actual microphone level, and sits flat when they are muted or silent, so you can see who is talking, how loud, and that your own mic works. This replaces the old three-bar equalizer in the name pill, which looked identical to the connection-quality signal glyph next to it. Honors `prefers-reduced-motion` (a steady ring, no pulsing).

### Added

- **Search the live transcript during a call.** The in-call transcript drawer now has a search box: typing filters the caption list to the lines that match and highlights the matched text, with a live match count, and new lines that arrive are filtered in step (a match appears, a non-match stays hidden). Clearing the box restores the full transcript. Entirely client-side over the captions already in the drawer.
- **Turn a call's action items into YouTrack issues.** After a call, a reviewer can open the transcript and generate proposed issues from it: each proposal is a one-line summary, a proposed assignee (the spoken name), and the transcript lines it came from. The reviewer edits and accepts the ones they want and files them as real YouTrack issues in one step; nothing is filed without that review. An admin configures one org-wide YouTrack in Settings (base URL, a sealed API token, a default project), and a feature flag plus the moderator/admin role gate who can file, so a stray participant cannot spray the tracker. Proposing uses the transcript's LLM summary, so it follows the same AI audience and per-room AI toggle as the other transcript AI features.

### Fixed

- **Hovering a sidebar row now shows a visible fill.** The room, DM, profile and tool-button hover states reused the sidebar's panel-elevation tint, which sat at only 1.1:1 to 1.4:1 against the sidebar surface in every palette and mode (far below the 3:1 that WCAG 2.2 SC 1.4.11 asks of a state indicator), so hover read as nothing changing. Each palette now defines a dedicated `--sidebar-hover` fill tuned to at least 3:1 against its sidebar surface while keeping the theme's hue, and the hover consumers point at it. Keyboard focus is unchanged (the focus ring already indicated state). The contrast verifier now also checks non-text state-fill pairs at a 3:1 floor and runs in `just pre-commit` and CI, so a future token edit that flattens the difference fails the build.
- **In-call chat shows the author's own message when they are not a room member.** A site admin can open and post in a call via god-mode in a room they never joined (e.g. dropping into a call late). The in-call chat delivered their message to every room member but not back to the author, so the sender saw nothing from their own end while everyone else saw it immediately. The author now always receives their own message, member or not.
- **Late-join screen blackouts now self-heal instead of needing a page reload.** When you join a call where someone is already sharing their screen and the share renders black for you (frames never arrive), the client now automatically recovers the affected peer connection: first an ICE restart, then a scoped rebuild of just that one connection, before falling back to a prompt to rejoin. The per-call voice log (`/admin/voice-log`) also records why a blackout happened (decoded/received frame counts and the ICE route: host/srflx/relay) and logs when a screen recovers, so the blackout entry is diagnostic rather than just a flag. Mesh path only; the SFU path keeps its own media handling.
- **Call captions are no longer mis-attributed to the wrong speaker from mic bleed.** The browser speech-to-text engine listens to a raw microphone that also picks up other participants through your speakers, so another person's words (especially a Firefox/Safari user, whose browser cannot transcribe their own voice) could be transcribed and attributed to you. A caption is now dropped when your own echo-cancelled microphone showed no speech while it was produced, so bleed-through no longer lands under the wrong name. This does not transcribe a non-Chrome participant's own voice (that needs server-side STT); it stops the wrong-speaker lines.
- **A 1:1 screen-control session can always be revoked, even after eligibility changes.** In a direct-message call, if the two people became ineligible to share control mid-session (one blocked the other, or an admin unverified an email), a Revoke was silently dropped: the session stayed open and the other person was never told, until the connection-drop backstop eventually cleaned it up. Revoke and deny now always go through; only starting control (request/grant) is gated by eligibility.
- **Call tiles no longer hide behind the controls in a short or narrow window.** On the full voice page the participant tiles were centered in the stage, so when the tiles were taller than the available space (a short window, or a couple of large tiles) the top row was pushed up under the control bar and could not be scrolled back into view. The grid now anchors to the top once the tiles overflow (while still centering them when they fit), so every tile stays reachable at any window size down to phone width.

## [v0.10.0] - 2026-11-05

Minor release on top of v0.9.0. Headline: in-call text chat for voice rooms, plus a default-on change for call sound. Read the Changed entry before upgrading.

### Added

- **In-call text chat in voice rooms.** A Chat control in the voice call bar (shown once you join) opens a panel where anyone in the call can send and read messages live during the call, like Google Meet or Zoom. Messages post to the voice room's own message channel and arrive live over the WebSocket; the panel is live-only (it fills with messages sent during the call). The panel is draggable (its position is remembered per browser), hidden by default, and does not clutter the pre-join lobby.
- **In-call live admin diagnostics drawer.** A feature-flagged, admin-only panel inside a call that streams the per-call voice events (joins, drops, WebRTC errors) live, so an admin can trace a bad call without leaving it for `/admin/voice-log`. Off by default; turn it on under Admin > Feature flags.
- **ICE route diagnostic on the SFU/LiveKit path.** The selected ICE route (host / srflx / relay) is now reported into the per-call diagnostic log on the SFU path too, not only on the mesh path, so a TURN-carried SFU call is visible to admins.
- **Transcription and screen-share faults in the voice log.** The per-call diagnostic log (`/admin/voice-log`) now records transcription events (start/stop, speech-recognition errors, segment-upload failures, and a "no captions while the mic is live" signal) and screen-share events, including a per-viewer blackout entry when a shared screen renders black for some participants but not others. Lets an admin trace why transcription did not pick someone up, or why one viewer saw a black screen while others saw it fine.

### Changed

- **Call sound now defaults on.** New accounts default to notification sound on, and a migration flips existing accounts on, so the call sound cues (incoming-call ring, someone-joined cue) are audible by default. If you relied on sound being off by default, note this change; each user can still turn it off in Settings.

### Fixed

- **Call sound cues actually play, and are louder.** The incoming-call ring and the join cue were synthesized on a WebAudio context created inside a WebSocket event with no user gesture, so the browser autoplay policy silently dropped them. The shared audio context is now primed on the first user interaction, and the cues are brighter and louder, so a ring or a peer joining is noticeable.
- **An expired session on a live call page redirects to sign-in.** When a session expired while a call page was open, the page froze on "Connection lost. Reconnecting..." with a stale roster and transcript and a sign-in panel swapped into it. The server now answers an expired htmx request with a full redirect, and the reconnect loop detects a dead session and navigates to sign-in.
- **Room-member removal is gated to private rooms.** Removing a member from a room is restricted to private rooms, matching the intended room-type permissions.

## [v0.9.0] - 2026-11-03

Minor release on top of v0.8.2. Headline: an admin per-call diagnostic log to trace why a call misbehaved. Plus call-UI fixes and one operator-facing container-startup change.

### Added

- **Per-call admin diagnostic log.** `/admin/voice-log` now groups the voice-event stream into calls: a "recent calls" list (room, duration, people, event + error counts, a Live badge) drills into one call's whole timeline at `/admin/voice-log/call/{id}`. The browser also reports WebRTC diagnostics into that log on the mesh path: the selected ICE route (host / srflx / **relay**, where `relay` means a TURN server carried it) on connect, and screen-share (`getDisplayMedia`) failures. Admin-only; technical events only, no call content; kept 24 hours. Lets an admin trace a blank screen-share or a failed join from the panel instead of needing a user's browser console.

### Changed

- **Runtime images start as root, then drop privileges via gosu.** The web and transcription-agent containers now start as root and drop to the unprivileged runtime user through a shared `gosu-entrypoint.sh`, so a bind-mounted data directory's ownership is fixed at startup. No action needed unless you pinned the container to run as a fixed non-root UID.

### Fixed

- **A popped-out call stays alive when you open Settings.** The settings deep-links in the rail, account menu, and your own hovercard were full-page reloads that tore down the live call; they are boosted navigations now, so the pop-out call and socket survive, while the right settings tab still opens.
- **The in-call tile grid fits the stage and screen-share re-binds.** Participant tiles scale to fit instead of overflowing into a scrolling single column with clashing names; a peer's screen-share now re-binds on the screen signal (a track that arrived on a drained renegotiation no longer leaves a blank tile), and a pop-out with a shared screen keeps a filmstrip row so names do not crowd one tile.
- **The live transcript is cleared per call.** The caption panel is a persistent element that was never cleared, so a new call (even the next day) stacked its captions under the previous call's. It now clears when a different call's session starts and when a call ends, while a reconnect to the same call keeps its captions.
- **The post-call summary dialog traps focus.** Keyboard focus stays within the dialog, as expected for a modal.
- **The invite modal targets the enclave you are viewing.** A follow-up to the stale-enclave race: the invite search now reads the current enclave synchronously from the page context.

## [v0.8.2] - 2026-10-21

Patch release on top of v0.8.1: five UI and call-history fixes, no operator action.

### Changed

- **Invite people moved next to the enclave gear.** The Invite control was always an enclave-wide invite, so it now opens from a modal beside the enclave settings gear (reachable from any page, not just a room), and the per-room Invite button is gone. Private rooms instead get a room-specific picker in their header to add existing enclave members to that room.
- **Support entries hide when the AI help desk is off.** The support rail link and help bubble no longer appear for admins when the AI help desk is disabled (no LLM/embeddings or the AI gate is closed), so there is no dead support entry that leads nowhere.

### Fixed

- **Voice room Manage is discoverable and icon-only.** The Manage control now renders for managers on a boosted navigation (the gate is computed on the voice page itself, like text rooms), stays beside the room name, and is icon-only to match the app's other header actions.
- **Add room creates the room in the enclave you are viewing.** A follow-up to the add-room dialog could still target a stale enclave in the window between a navigation landing and the sidebar refresh resolving. It now reads the current enclave synchronously from the page context.
- **A busy auto-decline reads as "missed a call: busy".** When an invite arrived while you were already in another call, the auto-decline was logged with the same "declined the call." text as a deliberate decline. It now persists a distinct "missed a call: busy." message, so the caller's history no longer reads as an intentional decline.

## [v0.8.1] - 2026-10-20

Patch release on top of v0.8.0: two UI fixes, no operator action. (Backfilled: the release PR merged before this section landed on the release branch.)

### Fixed

- **A voice room can now be deleted.** The voice page had no Manage link, so there was no path to the room's delete option. Managers now get a Manage link in the voice header, reaching the same manage / Danger-zone delete flow text rooms already had.

### Changed

- **Enclave settings is a discoverable gear.** The current-enclave header replaces its chevron menu with a labelled Settings gear (manager-only) and drops the "Discover or create enclaves" item, which duplicated the enclave rail's + button. A non-manager now sees just the enclave name.

## [v0.8.0] - 2026-10-20

Eighth tagged release, on top of v0.7.0. All three changes are user-facing; none needs operator action.

### Added

- **"Wave to say hi" plays a big wave animation.** Clicking the enclave-welcome wave now floats a large waving 👋 over the room for everyone viewing (the waver included), on top of the existing 👋 reaction. Respects reduced-motion.
- **Active voice rooms show a live participant count in the sidebar.** A voice channel with people on the call now carries an in-call badge, Discord-style, updated live as people join and leave, so you can see which call is active without opening it.

### Fixed

- **Add room creates the room in the enclave you are viewing.** After navigating between enclaves, the add-room dialog could post to a stale enclave, creating the room in the wrong place (e.g. General) and jumping you there. It now targets the current enclave.

## [v0.7.0] - 2026-10-20

Seventh tagged release, cut from `main` on top of v0.6.0. One entry is operator-facing: the GIF picker can now be configured from the admin panel instead of only a startup env var.

### Changed

- **An incoming 1-1 call auto-declines while you are already in a voice call.** In an enclave voice channel or huddle, a direct call no longer interrupts with the full-screen ring: the caller is told you are in a call and you get a quiet missed-call toast instead. An idle recipient still rings normally.

### Added

- **Configure the Giphy API key from Admin > Settings.** A GIF picker card sets or rotates the key at runtime, sealed at rest under `LETS_CHAT_SECRET_KEY`, taking effect with no redeploy. A stored key overrides the `LETS_CHAT_GIPHY_API_KEY` env var; with no key set the GIF button stays hidden.
- **1-1 call reactions, sounds, and a call-duration summary.** Floating emoji reactions in a direct call, a ringtone on an incoming call, join/leave cues in voice rooms, and a short duration panel when a call ends. Every sound follows the per-user notification-sound preference.
- **"Add chat" on the Rooms header.**

### Fixed

- **The sidebar no longer vanishes on enclave category changes.**
- **Seen-receipt timestamps show the full time on hover.**

## [v0.6.0] - 2026-10-20

Sixth tagged release, cut from `main` after 4 merged PRs on top of v0.5.0 (`git log --first-parent v0.5.0..v0.6.0`). One entry needs operator attention: transcription is now off after upgrade until a site admin enables it.

### Changed

- **Transcription is OFF after upgrade until a site admin enables it.** Live call transcription and voice-message / clip auto-transcripts are now behind a feature flag. **Action:** to keep transcription, a site admin sets it to Admins or Everyone on Admin > Feature flags. The AI and remote-control switches moved from Admin > Settings to that tab; their stored values are unchanged.
- **Presence is Discord-style.** Users go idle after 10 minutes without input (was 30), a closed or silent tab shows offline within about 90 seconds, and a reconnect no longer counts as activity. Status "Clear after" now resets the whole status (Away / Do not disturb back to Online, custom text cleared) and a running timer is kept when the status is saved again.

### Added

- **Admin > Feature flags tab.** Off / Admins only / Everyone rollouts for AI features, remote control and transcription.
- **Welcome message when a user joins an enclave.** A friendly system line posts in the enclave's welcome channel, with a "Wave to say hi" button for other members. On by default; enclave managers pick the channel or turn it off on enclave settings > General. Re-joins, startup General backfill and bot creation do not post.
- **Floating call controls.** The popped-out call panel has Back to call (navigates to the call's room without dropping it), Expand and Minimize buttons, on huddles and voice channels.

### Fixed

- **"Seen" times show in the viewer's local time instead of UTC.**
- **The status picker's Clear after dropdown works without custom text.**
- **"Bring back" on the floating call works from any page.**

## [v0.5.0] - 2026-10-19

Fifth tagged release, cut from `main` after 11 merged PRs on top of v0.4.1 (`git log --first-parent v0.4.1..v0.5.0`). No operator action is required; the entries below are the user-visible changes. Internal work (broadcast render performance, release CI, `common` submodule bumps) is omitted and lives in the git history.

### Added

- **Settings shows the linked Bunyip account.** A "Bunyip account" card lists the account's SSO subject and whether its email is verified, so users and admins can tell which identity a local account is tied to. No action required.

### Changed

- **Avatar initials come from the display name, not the handle.** Default avatars and actor badges now use the first letter of the user's display label. Handle collisions on SSO provisioning and admin setup now get a `{handle}_{n}` suffix (for example `admin_2`). Existing handles are unchanged.
- **The sidebar Navigation block shows only on Home and global pages.** Inside an enclave the sidebar shows that enclave's rooms only, and the room list keeps its scroll position across live sidebar refreshes.
- **The sidebar room-list controls are one labeled toolbar.** "Unread only" is a labeled pill toggle beside a mark-all-read button, every sidebar block shares one gutter, the active-room highlight spans the full row, and the duplicate ROOMS-header add button is gone. On desktop a starred room's star now shows on hover with the other row controls.

### Fixed

- **Mention autocomplete no longer suggests blocked users or users with a private profile.**
- **The settings, enclave settings and room info pages no longer collapse to a narrow column after in-app navigation.**

## [v0.4.1] - 2026-10-04

No operator-visible changes; this release contains only internal CI tooling.

## [v0.4.0] - 2026-10-03

Fourth tagged release, cut from `main` after ~76 commits (about two weeks) of work on top of the v0.3.0 baseline. The entries below are curated from the PR titles and descriptions merged since v0.3.0 (`git log --first-parent v0.3.0..v0.4.0`); internal work (refactors, test hygiene, CI changes with no operator impact) is intentionally omitted and lives in the git history.

### Changed

- **The desktop self-updater now pulls its binary from an OCI registry, authenticated as the signed-in user.** Let's Chat binaries are membership-gated, so the previous anonymous fetch of the Generic Packages URL could only ever answer 401. The updater now resolves `{registry}/v2/{repository}/manifests/latest-{platform}` and downloads the single artifact blob it names, using a registry credential the server hands the app after a Bunyip sign-in (`GET /desktop/registry-token`); there is no second sign-in and nothing to paste. The artifact's SHA-256 is still verified before the in-place replace, and the bearer is dropped on any cross-origin redirect. **Action:** the release still uploads binaries and `latest.json` to Forgejo Generic Packages for hand downloads, and since it also pushes each binary to the container registry as an OCI artifact tagged `latest-{os}-x86_64` (plus a `{version}-{os}-x86_64` rollback tag), which is what the updater resolves; the registry must serve those artifacts over the OCI distribution API and accept a signed-in user's token. Operators mirroring releases replace `LETS_CHAT_UPDATE_URL` with `LETS_CHAT_UPDATE_REGISTRY_URL` (plus optional `LETS_CHAT_UPDATE_REPOSITORY` / `_TAG` / `_TOKEN`); the old variable is no longer read.

- **Desktop update manifests are no longer Ed25519-signed.** The updater's manifest signature, the detached signature artifact published beside `latest.json`, and the public key embedded in the desktop binary are all removed. Desktop distribution is membership-gated and authenticated rather than public, so the signature is not what makes a download trustworthy; each artifact's SHA-256 is still recorded in `latest.json` and still checked before the in-place replace, which covers a corrupt or truncated download and a manifest that has drifted from the binaries it names, but not an attacker who controls the source. **Action:** the update-signing secret and public-key variable that the v0.1.0 Security entry below told you to provision are no longer read by anything; delete them from the org if you set them. Cutting a desktop release now needs no key material beyond the packages PAT.

## [v0.3.0] - 2026-08-14

Third tagged release, cut from `main` after ~198 commits (about three weeks) of work on top of the v0.2.0 baseline. The entries below are curated from the PR titles and descriptions merged since v0.2.0 (`git log --first-parent v0.2.0..v0.3.0`); internal work (UI polish, refactors, test hygiene, CI changes with no operator impact) is intentionally omitted and lives in the git history.

### Security

- **`GET /messages/{id}` now checks room membership before returning the message.** The single-message fetch looked the message up by id alone, so any authenticated user who knew or guessed a message id could read it regardless of room membership. It now runs the same room-access check as the room message list. **Upgrade promptly.**
- **Public-room WebSocket fan-out and subscribe are now scoped to the enclave, not the whole server.** Public-room chat events broadcast to every connected socket, and the `Subscribe` frame accepted any room id, so a signed-in user could subscribe to a public room outside their enclave and receive its message bodies. Both paths now check enclave membership. **Upgrade promptly** if you run more than one enclave.
- **SSO account adoption can no longer hijack an already-claimed identity.** A rotated `bunyip_sub` (an OP reseed) used to let a Bunyip sign-in re-adopt a local account whose subject had rotated, but in doing so it broadened the match past the original "unlinked row only" guard. This restores that guard and adds an explicit identity-conflict path (a bot row, an unverified-email match, or a row already linked to a different subject) that surfaces an actionable "contact an administrator" error instead of adopting the row or 500ing. No action required; a rotated-sub sign-in after an OP reseed still resolves correctly.

### Changed

- **The whole AI/LLM surface is now gated behind a runtime, role-scoped flag.** Setting `LETS_CHAT_LLM_URL` (or the embeddings/vision/STT endpoints) only makes the backing service available; the AI surface itself stays off until a site admin flips it on in Admin > Settings > "AI features" (default off, no restart to toggle). Once on, a "Who can use AI" audience setting (default **Everyone**) controls whether it's exposed to every user or scoped down to site admins, enclave owners/admins, and room moderators. **Action:** if you already had an LLM endpoint configured, AI features are OFF by default after this upgrade until an admin enables the flag.
- **Every boot backfills pre-existing users into the "General" default enclave.** lets-chat now consolidates on General as the default enclave; the SSO signup path auto-joins new users, and an idempotent startup backfill (`INSERT OR IGNORE`) joins every account that existed before this upgrade. No action required.
- **Liveness/readiness probes replace the old container healthcheck.** `GET /healthz` (dependency-free liveness) and `GET /readyz` (pings the auth/chat/settings SQLite pools, reports SSO-client presence, `503` when a store is down) are new, unauthenticated, and exempt from maintenance mode. **Action:** the container `HEALTHCHECK` now targets `/healthz` instead of the old check; point any external liveness gate at `/healthz` and readiness/load-balancer draining at `/readyz`, never the other way around, or a transient dependency blip restarts an otherwise-healthy process.

### Added

- **Image alt-text auto-draft via an operator vision model.** Set `LETS_CHAT_VISION_URL` (an OpenAI-vision-compatible endpoint, e.g. llava/llama3.2-vision) plus optional `LETS_CHAT_VISION_API_KEY` / `LETS_CHAT_VISION_MODEL` (default `llava`) to add an "Auto-draft" button to the image alt-text editor. Separate endpoint from the chat LLM; the image is sent only to this operator endpoint. Unset = the button stays hidden.
- **Local AI moderation triage.** With `LETS_CHAT_AI_MODERATION` set truthy and an LLM configured, posted messages are classified in the background and clear spam/harassment/inappropriate cases are flagged to the admin report queue for human review; nothing is auto-deleted or hidden. Content only reaches your own LLM.
- **Personal weekly recap DM.** With `LETS_CHAT_WEEKLY_RECAP` set truthy and an LLM configured, each active user is DMed a short AI-written weekly recap from the assistant bot once a week; quiet weeks are skipped.
- **Background embeddings backfill for pre-existing messages.** A new dispatcher embeds a small batch of un-embedded messages every 60s so semantic search and "Find related" cover history, not just messages posted after the embeddings endpoint was configured. No-op with no embeddings endpoint set; no action required.
- A cluster of AI-assistant features layered on the existing `LETS_CHAT_LLM_URL` / `LETS_CHAT_STT_URL` endpoints: per-bot AI persona, admin-picked assistant-bot identity, a translation target-language picker, an AI writing assistant, auto thread titles, a scheduled per-room AI digest, an AI gist subject for the email digest, and call-transcript recaps. No action required beyond the flag above; each is additional load/cost on whichever LLM/STT endpoint you have configured.

### Fixed

- **Bunyip-verified users are now marked email-verified.** SSO provisioning never stamped `email_verified_at`, which silently blocked call remote-control (gated on a verified email) for every SSO-only user. No action required.

## [v0.2.0] - 2026-07-22

Second tagged release, cut from `main` after ~508 commits (roughly seven weeks) of work on top of the v0.1.0 seed. Server deployments track the `latest` OCI image built off `main`, so a running server does not pick this up until its image is repulled and the container is restarted; the tag is the pinning + desktop-updater baseline. The entries below are curated from the `[operator-action]` markers in `git log v0.1.0..HEAD`; internal work (refactors, test hygiene, dependency hardening with no operator impact) is intentionally omitted and lives in the git history.

### Security

- **Session tokens are now hashed at rest.** The `sessions` table stored bearer cookies in plaintext; they are now stored hashed, and the first startup after this deploy runs a one-shot in-place re-hash of every existing row. Existing user sessions stay valid because the cookie value is the input to the new hashed lookup, so no one is logged out. **Action:** a database backup taken BEFORE this deploy still contains the plaintext cookies it captured; if that backup's cookie window has not expired (default cookie TTL is 30 days), rotate or invalidate it after deploying.
- **Security response headers are now emitted on every response.** lets-chat now sends HSTS (`max-age=31536000; includeSubDomains; preload`), Content-Security-Policy, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, Referrer-Policy and Permissions-Policy on every response. **Action:** if you terminate TLS at a fronting proxy that also injects these headers, reconcile them to avoid duplicates, and be aware the HSTS `includeSubDomains; preload` directive now applies to the whole domain for a year.

### Changed

- **GIF picker migrated from Tenor to Giphy.** Google's Tenor v2 API shut down, so the composer GIF picker now uses Giphy. **Action:** set `LETS_CHAT_GIPHY_API_KEY` in place of the old `LETS_CHAT_TENOR_API_KEY`; optional `LETS_CHAT_GIPHY_RATING` (`g`/`pg`/`pg-13`/`r`, default `pg-13`). If you never set the Tenor key the picker was hidden and stays hidden until you set the Giphy key.
- **Recorded video clips are now transcribed via the STT endpoint.** When `LETS_CHAT_STT_URL` is configured, video clips are sent to it in addition to call audio. No action required; this is a load/cost consideration on a metered or third-party STT engine, and an engine that rejects video containers simply yields no clip transcript (the clip still posts and plays).
- **Per-message translation sends message text to the LLM endpoint.** With `LETS_CHAT_LLM_URL` set, a per-message Translate action now sends that message's text to the endpoint (cached). No action required; load/cost/content consideration on metered or third-party engines.
- **Catch-me-up summaries send chat text to the LLM endpoint.** With `LETS_CHAT_LLM_URL` set, room and thread message text is now sent to that endpoint for on-demand summaries (cached). No action required; same consideration as above.
- **Voice messages are now transcribed via the STT endpoint.** With `LETS_CHAT_STT_URL` set, voice-message audio is sent to it in addition to call audio. No action required; load/cost consideration on a metered STT engine.

### Added

- **LiveKit SFU stage audio.** Optional large-audience stage audio backed by a self-hosted LiveKit server. **Action to enable:** run LiveKit and set `LETS_CHAT_LIVEKIT_URL` (`wss://...`), `LETS_CHAT_LIVEKIT_API_KEY`, `LETS_CHAT_LIVEKIT_API_SECRET`; the build must run `just vendor-js` to fetch the browser SDK (already wired into `just build` / `build-saas`). Left unset, stage roles and request-to-speak still work with no audio.
- **GIF picker in the composer.** Introduced against Tenor and migrated to Giphy within this release window; see the Giphy entry under Changed for the current env var.

### Deprecated

- **`LETS_CHAT_TENOR_*` env vars.** Replaced by `LETS_CHAT_GIPHY_*` after the Tenor API shutdown. The old vars are ignored.

## [v0.1.0] - 2026-06-24

First tagged release. lets-chat previously shipped only as the `latest` OCI image built off `main`; v0.1.0 is the seed version cut to a tag so deployments can pin a release (e.g. `lets-chat:v0.1.0` in your OCI registry) and the desktop self-updater has a baseline. This entry is the operator-visible snapshot of everything in `main` at the tag, folding the prior **Pre-release** seed (snapshot 2026-05-30) together with the operator-action changes that landed after it.

### Security

- **Authentication is Bunyip SSO only; local auth retired.** The standalone build refuses to start without all four `LETS_CHAT_BUNYIP_SSO_ISSUER` / `_CLIENT_ID` / `_CLIENT_SECRET` / `_REDIRECT_URI` vars set and the OP reachable for discovery + JWKS; there is no local username/password, registration, password reset, or 2FA. **Action:** land the bunyip-api `oauth_clients` seed migration first, set the four vars on every deployment, snapshot `auth.db` before deploy (the cutover migration is irreversible), then deploy. Existing local users cannot sign in post-cutover; re-graft a returning user's authored content manually once they come back via Bunyip.
- **Unified outbound SSRF guard; closed an unguarded Web Push SSRF.** All server-initiated outbound HTTP (outgoing webhooks, Web Push, bridge-avatar fetch) now routes through a single guarded client that refuses connections resolving to private / non-public addresses. The audit that motivated this found Web Push (`push/mod.rs`) had **no SSRF guard at all** in shipped versions, so a crafted push endpoint could reach internal-network addresses and exfiltrate response metadata. **Upgrade promptly** if your deployment has Web Push or outgoing webhooks enabled.
- **Bounded image decode closes an unbounded GIF decompression-bomb DoS (image-decode-limits).** Shipped versions decoded GIFs through an unbounded decoder; an attacker-supplied GIF bomb (small file, huge decoded size) via the foreign-avatar fetch or upload pipeline could exhaust server memory and crash the process (remote DoS). No configuration change is required; the fix is the explicit decode `Limits`. **Upgrade promptly.**
- **Signed desktop update manifest + binary-hash verification (binary-integrity).** The desktop updater now verifies an Ed25519-signed `latest.json` and each binary's SHA-256 before the in-place replace, and fails closed if unverified. **Action (before cutting desktop releases):** provision update signing - generate an Ed25519 keypair, set the `DESKTOP_UPDATE_SIGNING_KEY` secret (private PEM) and `DESKTOP_UPDATE_PUBLIC_KEY` variable (public key hex) per `docs/desktop-update-signing.md`. Vector: an unverified binary served via update-mirror compromise or a redirect to a public attacker host.

### Changed

- **Foreign bridge-avatar proxy fetching is default-ON (bridge-avatar-proxy).** When a protocol bridge submits a foreign avatar URL, the server now fetches it server-side (capped, SSRF-guarded, re-encoded) and serves it same-origin, instead of rejecting it. This means **outbound fetches to foreign homeservers happen by default** on bridge traffic. To restore the v1 reject-non-null behavior, set `LETS_CHAT_BRIDGE_AVATAR_PROXY_ENABLED=false` (or `0`).
- **Destructive message-retention sweep, gated default-OFF (`LETS_CHAT_RETENTION_SWEEP_ENABLED`).** A background sweep that **hard-deletes** messages past a room's `retention_days` is shipped but disabled unless you set `LETS_CHAT_RETENTION_SWEEP_ENABLED=1` (or `true`) and restart. It is irreversible; enable deliberately. Off by default while the thread-retention semantics question is open.
- **Email-ingress messages now fire `message.posted` outgoing webhooks.** If you run outgoing-webhook subscribers or bridge daemons, they now receive `message.posted` for messages that arrived via email ingress (previously these were silently not delivered). No action required unless your subscriber assumed email-ingress messages never fired webhooks.

### Added

- **Email ingress.** Optional IMAP-polled mailbox posts mail addressed to `<token>@<ingress-domain>` into rooms. Gated on `LETS_CHAT_SECRET_KEY` set + `imap_inbox_config.enabled` + an `ingress_domain`; enabling requires a restart. See `docs/email-ingress.md`.
- **Per-message notification emails + reply-by-email (email-reply).** Per-user opt-in (`notify_email_activity_enabled`, default off); replies via a `reply-<token>@<ingress-domain>` address post as the real user. Requires SMTP + ingress configured.
- **Bridge-avatar cache admin diagnostic page.** Read-only `/admin/bridges/avatars` shows cache stats and recent failed avatar fetches with reasons, so "why is this bridged user showing initials" is answerable without SQL. No action required.
- **Optional self-hosted server-side call transcription.** Set `LETS_CHAT_STT_URL` (+ optional `_API_KEY` / `_MODEL`) to an OpenAI-compatible `/v1/audio/transcriptions` endpoint to switch call transcription from the in-browser Web Speech engine to self-hosted STT (browser-agnostic, keeps audio off third-party clouds). Leave unset to keep the browser engine.
- **Optional AI transcript summaries.** Set `LETS_CHAT_LLM_URL` (+ optional `_API_KEY` / `_MODEL`) to an OpenAI-compatible `/v1/chat/completions` endpoint to enable the transcript "Summarize" action (markdown summary + action items, cached). Leave unset to hide the action.

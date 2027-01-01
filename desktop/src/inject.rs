// controlled-side OS input injection for remote control.
//
// The webview cannot inject OS input (browser sandbox), so the input stream
// that arrives on the WebRTC data channel is bridged to native Rust
// over Tauri IPC and synthesized here with OS APIs. Windows is the first
// target (`SendInput`); other platforms are `#[cfg(...)]` no-ops until their
// slice lands.
//
// Trust boundary: the bridge is reachable only from the configured server
// origin (a runtime remote capability scoped to that one URL in main.rs), and
// every event is gated on `ControlState.active`, which is flipped on only by
// the LOCAL user's explicit "Grant control" click (lc:control-start). A peer
// who floods the data channel without a live grant injects nothing because
// `active` is false. This does NOT defend against a compromised server page -
// that is the same trust the app already places in `LETS_CHAT_SERVER_URL`.
//
// this contract's JS side is the four `lc:control-*` DOM events
// (defined once in rtc_common.js's `LetsChatRtc.control.events`, dispatched by
// call.js and huddle_control.js): `lc:control-start` arms this module
// (ControlState.active = true), `lc:control-input` carries one frame to
// `rc_input`, `lc:control-end` disarms it on a clean revoke, and
// `lc:control-kill` (dispatched INTO the page by main.rs's global hotkey
// handler, not listened for here) is the JS side's own signal to end the
// session locally regardless of which surface granted it.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Mutex;

use serde::Deserialize;
use tauri::State;

/// One decoded input event from a controller data-channel frame. Field names
/// mirror the compact wire format produced by `call.js`:
/// `m` move, `d` button-down, `u` button-up, `w` wheel, `k`/`K` key down/up.
#[derive(Deserialize)]
struct InputFrame {
    t: String,
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
    #[serde(default)]
    b: i64,
    #[serde(default)]
    dx: f64,
    #[serde(default)]
    dy: f64,
    #[serde(default)]
    c: String,
}

/// Managed Tauri state: whether a control session is live, plus the keys and
/// mouse buttons currently held down so they can be force-released on any end
/// path (stuck-key prevention - design "Held-input cleanup").
#[derive(Default)]
pub struct ControlState(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    active: bool,
    /// Held keys, by `KeyboardEvent.code` (the platform-neutral wire value);
    /// each platform's `sys::key` maps the code to its own keycode.
    held_keys: HashSet<String>,
    /// Held mouse buttons, keyed by the controller's web button id (0/1/2).
    held_buttons: HashSet<i64>,
}

impl ControlState {
    /// Hard kill ( kill-switch): disarm + release everything held,
    /// independent of the webview. Called from the global-shortcut handler so
    /// a session is severed at the OS level even if the controlling peer holds
    /// the input focus or the page is unresponsive. Idempotent.
    pub fn kill(&self) {
        let mut inner = self.0.lock().unwrap();
        // Disarm first so the injector stops applying any input the controller
        // already enqueued; release_all's releases still apply (is_release).
        sys::set_armed(false);
        release_all(&mut inner);
        inner.active = false;
    }
}

/// maps a native notification's integer id to the in-app path a click
/// on it should open. `desktop_notify` reserves an id and stashes the target
/// here; the global `on_action` handler in main.rs drains it on a "tap" and
/// routes it through `navigate_to_path`. The plugin's desktop click report
/// (tauri-plugin-notification >= 2.6.0) carries only the integer id back - its
/// `tag` is Android-only - so the target has to live here, not on the
/// notification. Bounded: the map is pruned so an un-clicked notification cannot
/// leak memory over a long session.
#[derive(Default)]
pub struct NotifyTargets {
    map: Mutex<HashMap<i32, String>>,
    next_id: AtomicI32,
}

impl NotifyTargets {
    /// Highest number of pending (shown-but-unclicked) targets to retain. When
    /// exceeded, the oldest (lowest-id) half is dropped - those notifications are
    /// old enough that a click is no longer expected.
    const CAP: usize = 128;

    /// Reserve a fresh notification id, remembering `target` for it when present.
    pub fn allot(&self, target: Option<String>) -> i32 {
        // Monotonic, starting at 1 (0 is avoided so it never reads as "unset").
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if let Some(t) = target {
            if let Ok(mut m) = self.map.lock() {
                if m.len() >= Self::CAP {
                    let mut ids: Vec<i32> = m.keys().copied().collect();
                    ids.sort_unstable();
                    for old in ids.iter().take(ids.len() - Self::CAP / 2) {
                        m.remove(old);
                    }
                }
                m.insert(id, t);
            }
        }
        id
    }

    /// Take (and forget) the target for a clicked notification id, if any.
    pub fn take(&self, id: i32) -> Option<String> {
        self.map.lock().ok().and_then(|mut m| m.remove(&id))
    }
}

/// Arm / disarm the injector. Called from the bridge on `lc:control-start`
/// (active=true, after the local user granted) and `lc:control-end`
/// (active=false: a clean revoke, a call teardown, or an abrupt channel drop).
/// Disarming releases everything still held so no key/button is left stuck
/// down at the OS level.
#[tauri::command]
pub fn rc_session(active: bool, state: State<'_, ControlState>) {
    let mut inner = state.0.lock().unwrap();
    if active {
        // Refuse to arm when this platform cannot actually inject (macOS
        // Accessibility not granted, or a non-X11 Linux session). The page
        // learns this from `rc_injectable` and should not have offered control,
        // but gate here too so a stale grant never half-starts a dead session.
        if !sys::injectable() {
            eprintln!(
                "lets-chat-desktop: remote control not armed - input injection is \
                 unavailable (macOS: grant Accessibility in System Settings > \
                 Privacy & Security; Linux: an X11 session is required)"
            );
            sys::set_armed(false);
            release_all(&mut inner);
            inner.active = false;
            return;
        }
        // Start clean: drop any held state left over from a prior session that
        // never received a disarm (e.g. a missed lc:control-end). Stale entries
        // would otherwise only be flushed on the next disarm.
        release_all(&mut inner);
        inner.active = true;
        sys::set_armed(true);
    } else {
        sys::set_armed(false);
        release_all(&mut inner);
        inner.active = false;
    }
}

/// Whether this desktop client can actually inject OS input right now. The
/// page probes this to set its native-control capability: Windows always true,
/// macOS true only with the Accessibility grant, Linux true only in an X11
/// session. Reachable only from the configured server origin (same remote
/// capability as `rc_session`), so a plain/unmatched page gets a rejected IPC
/// and treats control as unavailable.
#[tauri::command]
pub fn rc_injectable() -> bool {
    sys::injectable()
}

/// Inject a single input frame. Drops the event unless a session is active -
/// the native re-assertion of the grant; the data channel alone is never
/// trusted.
#[tauri::command]
pub fn rc_input(frame: String, state: State<'_, ControlState>) {
    let f: InputFrame = match serde_json::from_str(&frame) {
        Ok(f) => f,
        Err(_) => return,
    };
    let mut inner = state.0.lock().unwrap();
    if !inner.active {
        return;
    }
    match f.t.as_str() {
        "m" => sys::move_mouse(f.x, f.y),
        "d" => {
            sys::mouse_button(f.x, f.y, f.b, true);
            inner.held_buttons.insert(f.b);
        }
        "u" => {
            sys::mouse_button(f.x, f.y, f.b, false);
            inner.held_buttons.remove(&f.b);
        }
        "w" => sys::wheel(f.x, f.y, f.dx, f.dy),
        "k" => {
            // Track only codes the platform actually synthesized, so release_all
            // never carries a code this OS does not map.
            if sys::key(&f.c, true) {
                inner.held_keys.insert(f.c.clone());
            }
        }
        "K" => {
            sys::key(&f.c, false);
            inner.held_keys.remove(&f.c);
        }
        _ => {}
    }
}

/// receive the update-registry token the page read from the server
/// route for the signed-in user, and persist it for the updater.
///
/// `--update` runs as its own process, so the token has to land in the config
/// file rather than in memory. The page can only reach this command from the
/// configured server origin (the runtime capability in main.rs), which is the
/// same origin that minted the token.
#[tauri::command]
pub fn set_registry_token(token: String) {
    let token = token.trim();
    if token.is_empty() {
        eprintln!("lets-chat-desktop: ignoring empty update-registry token from the page");
        return;
    }
    if let Err(e) = crate::config::save_registry_token(token) {
        eprintln!("lets-chat-desktop: could not store the update-registry token: {e}");
    }
}

/// Synthesize a key-up / button-up for everything currently held, then clear
/// the held sets. Runs at the start of every disarm.
fn release_all(inner: &mut Inner) {
    for code in inner.held_keys.iter() {
        sys::key(code, false);
    }
    inner.held_keys.clear();
    for &b in inner.held_buttons.iter() {
        // Button-up at the current cursor position (no move).
        sys::mouse_button_current(b, false);
    }
    inner.held_buttons.clear();
}

/// Map a `KeyboardEvent.code` (physical key, layout-independent) to a PS/2
/// set-1 scan code and whether it is an extended (0xE0-prefixed) key. Covers
/// the practical typing + navigation set; unknown codes are dropped (returns
/// `None`) rather than guessed. Modifier *state* is not consulted - the
/// controller sends discrete down/up for the modifier keys themselves, so the
/// OS tracks Shift/Ctrl/Alt from those injected events.
///
/// Kept module-level (not inside the Windows `sys` module) so its table is
/// unit-testable on any platform; only the Windows `sys::key` consumes it, so
/// off Windows it is dead code.
#[cfg_attr(not(windows), allow(dead_code))]
fn scan_code(code: &str) -> Option<(u16, bool)> {
    // (scan, extended)
    let v: (u16, bool) = match code {
        // Letters
        "KeyA" => (0x1E, false),
        "KeyB" => (0x30, false),
        "KeyC" => (0x2E, false),
        "KeyD" => (0x20, false),
        "KeyE" => (0x12, false),
        "KeyF" => (0x21, false),
        "KeyG" => (0x22, false),
        "KeyH" => (0x23, false),
        "KeyI" => (0x17, false),
        "KeyJ" => (0x24, false),
        "KeyK" => (0x25, false),
        "KeyL" => (0x26, false),
        "KeyM" => (0x32, false),
        "KeyN" => (0x31, false),
        "KeyO" => (0x18, false),
        "KeyP" => (0x19, false),
        "KeyQ" => (0x10, false),
        "KeyR" => (0x13, false),
        "KeyS" => (0x1F, false),
        "KeyT" => (0x14, false),
        "KeyU" => (0x16, false),
        "KeyV" => (0x2F, false),
        "KeyW" => (0x11, false),
        "KeyX" => (0x2D, false),
        "KeyY" => (0x15, false),
        "KeyZ" => (0x2C, false),
        // Number row
        "Digit1" => (0x02, false),
        "Digit2" => (0x03, false),
        "Digit3" => (0x04, false),
        "Digit4" => (0x05, false),
        "Digit5" => (0x06, false),
        "Digit6" => (0x07, false),
        "Digit7" => (0x08, false),
        "Digit8" => (0x09, false),
        "Digit9" => (0x0A, false),
        "Digit0" => (0x0B, false),
        // Whitespace / editing
        "Enter" => (0x1C, false),
        "Escape" => (0x01, false),
        "Backspace" => (0x0E, false),
        "Tab" => (0x0F, false),
        "Space" => (0x39, false),
        "CapsLock" => (0x3A, false),
        // Punctuation
        "Minus" => (0x0C, false),
        "Equal" => (0x0D, false),
        "BracketLeft" => (0x1A, false),
        "BracketRight" => (0x1B, false),
        "Backslash" => (0x2B, false),
        "Semicolon" => (0x27, false),
        "Quote" => (0x28, false),
        "Backquote" => (0x29, false),
        "Comma" => (0x33, false),
        "Period" => (0x34, false),
        "Slash" => (0x35, false),
        // Function keys
        "F1" => (0x3B, false),
        "F2" => (0x3C, false),
        "F3" => (0x3D, false),
        "F4" => (0x3E, false),
        "F5" => (0x3F, false),
        "F6" => (0x40, false),
        "F7" => (0x41, false),
        "F8" => (0x42, false),
        "F9" => (0x43, false),
        "F10" => (0x44, false),
        "F11" => (0x57, false),
        "F12" => (0x58, false),
        // Modifiers
        "ShiftLeft" => (0x2A, false),
        "ShiftRight" => (0x36, false),
        "ControlLeft" => (0x1D, false),
        "ControlRight" => (0x1D, true),
        "AltLeft" => (0x38, false),
        "AltRight" => (0x38, true),
        "MetaLeft" => (0x5B, true),
        "MetaRight" => (0x5C, true),
        "ContextMenu" => (0x5D, true),
        // Navigation (extended)
        "ArrowUp" => (0x48, true),
        "ArrowDown" => (0x50, true),
        "ArrowLeft" => (0x4B, true),
        "ArrowRight" => (0x4D, true),
        "Home" => (0x47, true),
        "End" => (0x4F, true),
        "PageUp" => (0x49, true),
        "PageDown" => (0x51, true),
        "Insert" => (0x52, true),
        "Delete" => (0x53, true),
        // Numpad
        "Numpad0" => (0x52, false),
        "Numpad1" => (0x4F, false),
        "Numpad2" => (0x50, false),
        "Numpad3" => (0x51, false),
        "Numpad4" => (0x4B, false),
        "Numpad5" => (0x4C, false),
        "Numpad6" => (0x4D, false),
        "Numpad7" => (0x47, false),
        "Numpad8" => (0x48, false),
        "Numpad9" => (0x49, false),
        "NumpadDecimal" => (0x53, false),
        "NumpadMultiply" => (0x37, false),
        "NumpadSubtract" => (0x4A, false),
        "NumpadAdd" => (0x4E, false),
        "NumpadDivide" => (0x35, true),
        "NumpadEnter" => (0x1C, true),
        _ => return None,
    };
    Some(v)
}

/// JS injected ahead of the page (runs at document start in every frame). It
/// forwards the control DOM events to the native injector. Uses the
/// internal IPC entrypoint so we do not have to expose the whole global Tauri
/// API surface to the remote page (`withGlobalTauri` stays off).
/// Desktop notification bridge (audit Phase 2): show an OS-native notification
/// on behalf of the web UI. The configured server origin reaches this over the
/// same runtime remote capability as the rc / update-token commands (see
/// `grant_native_notify_ipc` in main.rs). The web page builds the title/body
/// with its own, already-DND-gated notification logic and the shell renders it
/// natively; `BRIDGE_JS` shims the browser `Notification` away so only the
/// native one fires (no double notification). `target` is the in-app path the
/// notification refers to - carried through for the click-to-navigate handoff
/// to the deep-link ticket, not acted on here.
#[tauri::command]
pub fn desktop_notify(
    app: tauri::AppHandle,
    targets: State<NotifyTargets>,
    title: String,
    body: String,
    target: Option<String>,
) {
    use tauri_plugin_notification::NotificationExt;
    // `target` is the room/DM path a click should open. Reserve an id
    // for this notification and stash the target under it; the global `on_action`
    // handler (main.rs, registered in setup) looks the target up by id when the
    // notification is clicked and routes it through `navigate_to_path`. The
    // plugin (>= 2.6.0) reports only the id back on a desktop click. Focus-on-
    // click, where the OS provides it, still works regardless.
    let id = targets.allot(target);
    let title = if title.trim().is_empty() {
        "Let's Chat".to_string()
    } else {
        title
    };
    let mut builder = app.notification().builder().id(id).title(title);
    if !body.is_empty() {
        builder = builder.body(body);
    }
    if let Err(e) = builder.show() {
        eprintln!("lets-chat-desktop: native notification failed: {e}");
    }
}

/// Dock/taskbar unread badge (audit Phase 2): set the app icon's badge to the
/// web UI's current unread total. The web page already renders that total in its
/// title (`(N) ...`), driven by the same mute-gated `#lc-notify-bus` + `counts`
/// store as the sidebar's `@N` chips; `BRIDGE_JS` reads it and calls this, so
/// the badge mirrors what the UI shows and the two never disagree. Reached over
/// the same runtime remote capability as the other bridge commands.
///
/// Platform split (Tauri 2): `set_badge_count` shows the number on macOS (dock)
/// and Linux (Unity launcher, where the DE supports it - degrades to nothing
/// elsewhere); Windows does not support it, so there we set a small unread-dot
/// taskbar overlay instead (a numbered Windows overlay needs runtime glyph
/// rendering - deferred). macOS is coded here but validated under the macOS
/// parity ticket (no Mac runner yet).
#[tauri::command]
pub fn desktop_set_badge(app: tauri::AppHandle, count: i64) {
    use tauri::Manager;
    let Some(w) = app.get_webview_window("main") else {
        return;
    };
    let value = if count > 0 { Some(count) } else { None };
    if let Err(e) = w.set_badge_count(value) {
        eprintln!("lets-chat-desktop: set_badge_count failed: {e}");
    }
    #[cfg(target_os = "windows")]
    {
        let overlay = if count > 0 {
            Some(unread_overlay_icon())
        } else {
            None
        };
        if let Err(e) = w.set_overlay_icon(overlay) {
            eprintln!("lets-chat-desktop: set_overlay_icon failed: {e}");
        }
    }
}

// A small solid red dot as a Windows taskbar overlay "you have unread" marker.
// Built as a raw RGBA buffer (a filled circle) so it needs no image crate or
// font: Windows overlays are icons, not numbers, so this signals presence; the
// exact count still shows in-app (and on the macOS/Linux numeric badge).
#[cfg(target_os = "windows")]
fn unread_overlay_icon() -> tauri::image::Image<'static> {
    const S: u32 = 32;
    let center = (S as f32 - 1.0) / 2.0;
    let radius = S as f32 / 2.0 - 1.0;
    let mut px = vec![0u8; (S * S * 4) as usize];
    for y in 0..S {
        for x in 0..S {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            if (dx * dx + dy * dy).sqrt() <= radius {
                let i = ((y * S + x) * 4) as usize;
                px[i] = 0xEF; // red-500-ish
                px[i + 1] = 0x44;
                px[i + 2] = 0x44;
                px[i + 3] = 0xFF;
            }
        }
    }
    tauri::image::Image::new_owned(px, S, S)
}

pub const BRIDGE_JS: &str = r#"
(function () {
  // mark the page as running inside the desktop shell so the web app
  // can take WKWebView-only code paths (e.g. keeping the camera device open
  // across a video toggle, because WKWebView cannot re-acquire it after stop()).
  // A plain browser leaves this undefined.
  try { window.__lcDesktop = true; } catch (e) {}
  // advertise to the page that this client HAS a native
  // injector, so when it is the one being controlled it can tell the
  // controller their input will actually land. A plain browser leaves this
  // undefined (falsy). The advertisement has to be earned, not assumed: probe
  // `rc_injectable`, which both proves the origin holds the allow-rc-*
  // capability (the IPC rejects it otherwise - not every page this script runs
  // in has it, eg. a stale/unmatched origin after a URL change) AND reports
  // whether this platform can actually inject right now (Windows always; macOS
  // only with the Accessibility grant; Linux only in an X11 session). Flip the
  // flag on only when both hold.
  try { window.__lcNativeControl = false; } catch (e) {}
  function inv(cmd, args) {
    try {
      var t = window.__TAURI_INTERNALS__;
      if (t && typeof t.invoke === 'function') { return t.invoke(cmd, args); }
    } catch (e) {}
    return Promise.reject(new Error('Tauri IPC bridge not available'));
  }
  inv('rc_injectable', {}).then(function (ok) {
    // `ok` reflects real injectability (Windows: always; macOS: Accessibility
    // granted; Linux: X11 session), not merely that the IPC capability exists.
    // So an ungranted Mac or a Wayland session advertises native:false and the
    // controller is never told control will work when it cannot.
    try { window.__lcNativeControl = !!ok; } catch (e) {}
    if (!ok) {
      try {
        console.warn('Let\'s Chat: remote-control input is unavailable on this machine. ' +
          'On macOS, grant Accessibility to Let\'s Chat in System Settings > Privacy & Security. ' +
          'On Linux, an X11 session is required (Wayland is not supported).');
      } catch (e) {}
    }
  }).catch(function () {
    // No allow-rc-* grant on this origin (eg. a stale/unmatched origin):
    // leave the flag falsy.
  });
  document.addEventListener('lc:control-start', function () { inv('rc_session', { active: true }); });
  document.addEventListener('lc:control-end', function () { inv('rc_session', { active: false }); });
  document.addEventListener('lc:control-input', function (e) {
    var d = e && e.detail;
    inv('rc_input', { frame: typeof d === 'string' ? d : JSON.stringify(d) });
  });

  // hand the native updater a registry credential for the signed-in
  // user. The route is session-authenticated, so a signed-out page just gets a
  // 401 and we try again on the next load. Failures are logged rather than
  // swallowed: a silent one would look identical to "up to date" later.
  function pushRegistryToken() {
    if (location.protocol !== 'https:' && location.protocol !== 'http:') { return; }
    // Top frame only; the script runs in every frame and the token is one
    // per session, not one per iframe.
    if (window.top !== window.self) { return; }
    fetch('/desktop/registry-token', { credentials: 'same-origin' })
      .then(function (r) {
        if (!r.ok) { throw new Error('HTTP ' + r.status); }
        return r.json();
      })
      .then(function (d) {
        if (d && d.token) { inv('set_registry_token', { token: d.token }); }
        else { throw new Error('response carried no token'); }
      })
      .catch(function (e) {
        console.warn("Let's Chat: no update-registry credential yet:", e && e.message ? e.message : e);
      });
  }
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', pushRegistryToken);
  } else {
    pushRegistryToken();
  }

  // --- Native OS notifications (audit Phase 2) ------------------------------
  // Route the web UI's notifications to the OS instead of the browser. We reuse
  // the page's OWN logic and gating rather than re-deriving anything:
  //  - Mentions / DMs / reminders: the page's fireNotification() already honours
  //    the user's notification preference and DND/mute (the #lc-notify-bus child
  //    it reacts to is emitted by the server only when the mute gate allows it),
  //    builds the per-kind title + body, and calls `new Notification(...)`. We
  //    shim window.Notification so THAT call fires a native notification, never
  //    a browser one - so DND is respected for free and there is never a double
  //    notification.
  //  - Incoming calls do not go through Notification today (only an in-page ring
  //    dialog), yet they are the highest-value case (do not miss a huddle while
  //    backgrounded), so we watch the incoming-call dialog and fire natively.
  // Click-to-focus/navigate: `target` rides through to `desktop_notify`, which
  // stashes it by notification id; a click is routed back into the window and
  // navigated there by the native on_action handler, sharing the
  // deep-link scheme's `navigate_to_path` sink. Focus-on-click is OS-provided.
  function nativeNotify(title, body, target) {
    try { inv('desktop_notify', { title: String(title || ''), body: String(body || ''), target: target || null }); } catch (e) {}
  }
  // Shim the browser Notification API so the page's existing path renders
  // natively. permission is pre-granted so fireNotification() proceeds (the
  // real gate stays the user's notification preference + the server mute gate);
  // constructing one fires natively and nothing reaches the browser.
  function NativeNotification(title, opts) {
    opts = opts || {};
    // tag is 'lc-' + target_path (layout.html), so recover the target for the
    // click-to-navigate handoff without needing a separate field.
    var target = null;
    if (typeof opts.tag === 'string' && opts.tag.indexOf('lc-') === 0) target = opts.tag.slice(3);
    nativeNotify(title, opts.body, target);
    this.onclick = null; this.onclose = null; this.onerror = null; this.onshow = null;
  }
  NativeNotification.permission = 'granted';
  NativeNotification.requestPermission = function (cb) {
    if (typeof cb === 'function') { try { cb('granted'); } catch (e) {} }
    return Promise.resolve('granted');
  };
  NativeNotification.prototype.close = function () {};
  try { window.Notification = NativeNotification; } catch (e) {}

  function watchIncomingCall() {
    var dlg = document.querySelector('[data-lc-call-incoming]');
    if (!dlg || !window.MutationObserver) { return; }
    var shown = !dlg.classList.contains('hidden');
    new MutationObserver(function () {
      var nowShown = !dlg.classList.contains('hidden');
      if (nowShown && !shown) {
        var nameEl = dlg.querySelector('[data-lc-call-incoming-name]');
        var who = ((nameEl && nameEl.textContent) || '').trim();
        nativeNotify('Incoming call', who ? ('Call from ' + who) : 'Someone is calling you', location.pathname);
      }
      shown = nowShown;
    }).observe(dlg, { attributes: true, attributeFilter: ['class'] });
  }
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', watchIncomingCall);
  } else {
    watchIncomingCall();
  }

  // --- Dock/taskbar unread badge (audit Phase 2) ----------------------------
  // The page renders its unread total (mentions/DMs, mute-gated - the same
  // `counts` store behind the sidebar @N chips) as the title prefix "(N) ...".
  // Mirror that number to the native badge, so the dock/taskbar count matches
  // the title and sidebar exactly (one source of truth: the page's refresh()).
  function currentBadgeCount() {
    var m = /^\((\d+)\)/.exec(document.title || '');
    return m ? parseInt(m[1], 10) : 0;
  }
  var lastBadge = -1;
  function syncBadge() {
    var n = currentBadgeCount();
    if (n === lastBadge) { return; }
    lastBadge = n;
    try { inv('desktop_set_badge', { count: n }); } catch (e) {}
  }
  function watchBadge() {
    syncBadge(); // initial state (0 clears any stale badge)
    var titleEl = document.querySelector('title');
    if (titleEl && window.MutationObserver) {
      new MutationObserver(syncBadge).observe(titleEl, { childList: true, characterData: true, subtree: true });
    }
  }
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', watchBadge);
  } else {
    watchBadge();
  }
})();
"#;

// ---- platform synthesis -------------------------------------------------

#[cfg(windows)]
mod sys {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
        MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
    };

    const WHEEL_DELTA: f64 = 120.0;

    fn send(input: INPUT) {
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    // Normalized [0,1] -> 0..=65535 over the whole virtual desktop. With
    // MOUSEEVENTF_VIRTUALDESK the absolute range spans all monitors, so this
    // is DPI- and resolution-independent. Single-shared-surface assumption:
    // the controller's [0,1] is taken over the virtual desktop, which matches
    // a primary/full-screen share; per-monitor surface selection is out of
    // scope (see the design doc).
    fn abs(v: f64) -> i32 {
        (v.clamp(0.0, 1.0) * 65535.0).round() as i32
    }

    fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) {
        send(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    // mouseData is a DWORD; the wheel delta is a signed value
                    // reinterpreted as u32 (negative = scroll toward the user).
                    mouseData: data as u32,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }

    pub fn move_mouse(x: f64, y: f64) {
        mouse(
            abs(x),
            abs(y),
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        );
    }

    fn button_flags(b: i64, down: bool) -> MOUSE_EVENT_FLAGS {
        match (b, down) {
            (0, true) => MOUSEEVENTF_LEFTDOWN,
            (0, false) => MOUSEEVENTF_LEFTUP,
            (1, true) => MOUSEEVENTF_MIDDLEDOWN,
            (1, false) => MOUSEEVENTF_MIDDLEUP,
            (2, true) => MOUSEEVENTF_RIGHTDOWN,
            (2, false) => MOUSEEVENTF_RIGHTUP,
            // Unknown button -> no flag; the combined move still positions.
            _ => MOUSE_EVENT_FLAGS(0),
        }
    }

    // Position + press/release in one event so the click lands where the
    // controller pointed.
    pub fn mouse_button(x: f64, y: f64, b: i64, down: bool) {
        mouse(
            abs(x),
            abs(y),
            0,
            MOUSEEVENTF_MOVE
                | MOUSEEVENTF_ABSOLUTE
                | MOUSEEVENTF_VIRTUALDESK
                | button_flags(b, down),
        );
    }

    // Release at the current cursor position (used by stuck-key cleanup, which
    // has no coordinate).
    pub fn mouse_button_current(b: i64, down: bool) {
        mouse(0, 0, 0, button_flags(b, down));
    }

    pub fn wheel(x: f64, y: f64, dx: f64, dy: f64) {
        // Web wheel: deltaY > 0 scrolls down; Windows wheel positive scrolls
        // up, so invert. Treat ~100px of web delta as one notch.
        if dy != 0.0 {
            let data = (-dy / 100.0 * WHEEL_DELTA).round() as i32;
            mouse(
                abs(x),
                abs(y),
                data,
                MOUSEEVENTF_MOVE
                    | MOUSEEVENTF_ABSOLUTE
                    | MOUSEEVENTF_VIRTUALDESK
                    | MOUSEEVENTF_WHEEL,
            );
        }
        if dx != 0.0 {
            let data = (dx / 100.0 * WHEEL_DELTA).round() as i32;
            mouse(
                abs(x),
                abs(y),
                data,
                MOUSEEVENTF_MOVE
                    | MOUSEEVENTF_ABSOLUTE
                    | MOUSEEVENTF_VIRTUALDESK
                    | MOUSEEVENTF_HWHEEL,
            );
        }
    }

    // Map the neutral `KeyboardEvent.code` to a PS/2 scan code and synthesize
    // it. Returns whether the code was recognized (and thus synthesized), so
    // the caller only tracks keys this platform actually pressed.
    pub fn key(code: &str, down: bool) -> bool {
        let Some((scan, extended)) = super::scan_code(code) else {
            return false;
        };
        let mut flags = KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        send(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        true
    }

    // SendInput needs no runtime grant, so Windows can always inject.
    pub fn injectable() -> bool {
        true
    }

    // Windows injects synchronously under the caller's lock, so there is no
    // queued backlog to gate; the armed state is tracked by ControlState alone.
    pub fn set_armed(_on: bool) {}
}

// macOS + Linux/X11 controlled-side injection via enigo. The webview
// cannot inject OS input; the gated input stream is synthesized here. enigo's
// backends are not Send and may need their own run loop, so the single `Enigo`
// lives on a dedicated injector thread fed by a channel; the public seam
// functions (identical to the Windows module's) just enqueue plain-data
// messages, so `rc_input`/`release_all`/the kill path drive it unchanged.
#[cfg(not(windows))]
mod sys {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::sync::OnceLock;

    use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};

    // Plain-data events to the injector thread (all Send; the Enigo is not).
    pub(crate) enum Msg {
        Move(f64, f64),
        Button(f64, f64, i64, bool),
        ButtonCurrent(i64, bool),
        Wheel(f64, f64),
        Key(Key, bool),
    }

    // Mirrors ControlState.active across the thread boundary. The injector
    // reads it before applying any NEW input (move/press/wheel) so a kill that
    // flips it off stops the backlog the controller already enqueued from
    // injecting, even though those messages are still in the channel. Releases
    // always apply, so held keys/buttons are never stranded down.
    static ARMED: AtomicBool = AtomicBool::new(false);

    pub fn set_armed(on: bool) {
        ARMED.store(on, Ordering::SeqCst);
    }

    // A release (key-up / button-up) must apply regardless of ARMED; any new
    // input is gated. Pure; unit-tested.
    pub(crate) fn is_release(msg: &Msg) -> bool {
        matches!(
            msg,
            Msg::Key(_, false) | Msg::Button(_, _, _, false) | Msg::ButtonCurrent(_, false)
        )
    }

    static TX: OnceLock<Option<Sender<Msg>>> = OnceLock::new();

    // Lazily spawn the injector thread, returning its sender only once the
    // thread has actually constructed its Enigo. None if the thread or Enigo
    // could not start (headless, missing display, enigo backend failure), which
    // makes `injectable()` false so a session is never armed against a dead
    // injector that would drop input silently.
    fn tx() -> Option<&'static Sender<Msg>> {
        TX.get_or_init(spawn_injector).as_ref()
    }

    fn spawn_injector() -> Option<Sender<Msg>> {
        let (tx, rx) = mpsc::channel::<Msg>();
        // Synchronous construction handshake: the thread builds Enigo and
        // reports success before we hand back a usable sender.
        let (ready_tx, ready_rx) = mpsc::channel::<bool>();
        std::thread::Builder::new()
            .name("rc-injector".into())
            .spawn(move || {
                let mut enigo = match Enigo::new(&Settings::default()) {
                    Ok(e) => {
                        let _ = ready_tx.send(true);
                        e
                    }
                    Err(e) => {
                        eprintln!("lets-chat-desktop: remote-control injector unavailable: {e}");
                        let _ = ready_tx.send(false);
                        return;
                    }
                };
                while let Ok(msg) = rx.recv() {
                    // Drop queued new input once disarmed (kill / revoke); still
                    // apply releases so nothing is left held down.
                    if is_release(&msg) || ARMED.load(Ordering::SeqCst) {
                        apply(&mut enigo, msg);
                    }
                }
            })
            .ok()?;
        match ready_rx.recv() {
            Ok(true) => Some(tx),
            _ => None,
        }
    }

    fn apply(enigo: &mut Enigo, msg: Msg) {
        match msg {
            Msg::Move(x, y) => {
                let (px, py) = to_pixels(enigo, x, y);
                let _ = enigo.move_mouse(px, py, Coordinate::Abs);
            }
            Msg::Button(x, y, b, down) => {
                let (px, py) = to_pixels(enigo, x, y);
                let _ = enigo.move_mouse(px, py, Coordinate::Abs);
                if let Some(btn) = web_button(b) {
                    let _ = enigo.button(btn, dir(down));
                }
            }
            Msg::ButtonCurrent(b, down) => {
                if let Some(btn) = web_button(b) {
                    let _ = enigo.button(btn, dir(down));
                }
            }
            Msg::Wheel(dx, dy) => {
                let (v, h) = wheel_notches(dx, dy);
                if v != 0 {
                    let _ = enigo.scroll(v, Axis::Vertical);
                }
                if h != 0 {
                    let _ = enigo.scroll(h, Axis::Horizontal);
                }
            }
            Msg::Key(k, down) => {
                let _ = enigo.key(k, dir(down));
            }
        }
    }

    fn dir(down: bool) -> Direction {
        if down {
            Direction::Press
        } else {
            Direction::Release
        }
    }

    fn web_button(b: i64) -> Option<Button> {
        match b {
            0 => Some(Button::Left),
            1 => Some(Button::Middle),
            2 => Some(Button::Right),
            _ => None,
        }
    }

    fn to_pixels(enigo: &Enigo, x: f64, y: f64) -> (i32, i32) {
        let (w, h) = enigo.main_display().unwrap_or((1, 1));
        (norm_to_px(x, w), norm_to_px(y, h))
    }

    // Normalized [0,1] -> absolute pixel on an axis of `dim` pixels. v=1.0 maps
    // to the last pixel. Pure; unit-tested.
    pub(crate) fn norm_to_px(v: f64, dim: i32) -> i32 {
        (v.clamp(0.0, 1.0) * (dim.max(1) - 1) as f64).round() as i32
    }

    // Web wheel deltas -> integer scroll notches, (vertical, horizontal).
    // ~100px of web delta is one notch. enigo's positive vertical scroll is
    // toward the user (down), matching web deltaY>0, so no inversion. Pure;
    // unit-tested. (Sign/scale are a verify-on-a-real-display item.)
    pub(crate) fn wheel_notches(dx: f64, dy: f64) -> (i32, i32) {
        ((dy / 100.0).round() as i32, (dx / 100.0).round() as i32)
    }

    // KeyboardEvent.code -> enigo::Key. Named keys map to enigo variants;
    // printable physical codes map to their US character via Key::Unicode (the
    // controlled OS applies Shift from the separate modifier key events). enigo
    // offers no portable physical-keycode path, so a non-US layout on the
    // controlled machine types the US character for that physical key - the
    // documented layout caveat (see the design doc). Unknown codes return None and
    // are dropped, matching the Windows scan_code contract.
    pub(crate) fn map_key(code: &str) -> Option<Key> {
        let k = match code {
            // Letters (lowercase; Shift is sent as its own key event).
            _ if code.len() == 4 && code.starts_with("Key") => {
                Key::Unicode(code.as_bytes()[3].to_ascii_lowercase() as char)
            }
            // Number row.
            _ if code.len() == 6 && code.starts_with("Digit") => {
                Key::Unicode(code.as_bytes()[5] as char)
            }
            "Enter" | "NumpadEnter" => Key::Return,
            "Escape" => Key::Escape,
            "Backspace" => Key::Backspace,
            "Tab" => Key::Tab,
            "Space" => Key::Space,
            "CapsLock" => Key::CapsLock,
            // Punctuation (unshifted US character).
            "Minus" => Key::Unicode('-'),
            "Equal" => Key::Unicode('='),
            "BracketLeft" => Key::Unicode('['),
            "BracketRight" => Key::Unicode(']'),
            "Backslash" => Key::Unicode('\\'),
            "Semicolon" => Key::Unicode(';'),
            "Quote" => Key::Unicode('\''),
            "Backquote" => Key::Unicode('`'),
            "Comma" => Key::Unicode(','),
            "Period" => Key::Unicode('.'),
            "Slash" => Key::Unicode('/'),
            // Function keys.
            "F1" => Key::F1,
            "F2" => Key::F2,
            "F3" => Key::F3,
            "F4" => Key::F4,
            "F5" => Key::F5,
            "F6" => Key::F6,
            "F7" => Key::F7,
            "F8" => Key::F8,
            "F9" => Key::F9,
            "F10" => Key::F10,
            "F11" => Key::F11,
            "F12" => Key::F12,
            // Modifiers.
            "ShiftLeft" => Key::LShift,
            "ShiftRight" => Key::RShift,
            "ControlLeft" | "ControlRight" => Key::Control,
            "AltLeft" | "AltRight" => Key::Alt,
            "MetaLeft" | "MetaRight" => Key::Meta,
            // Navigation.
            "ArrowUp" => Key::UpArrow,
            "ArrowDown" => Key::DownArrow,
            "ArrowLeft" => Key::LeftArrow,
            "ArrowRight" => Key::RightArrow,
            "Home" => Key::Home,
            "End" => Key::End,
            "PageUp" => Key::PageUp,
            "PageDown" => Key::PageDown,
            // macOS keyboards have no Insert key; enigo::Key::Insert is not
            // defined on macOS, so there the code is dropped (falls to None).
            #[cfg(not(target_os = "macos"))]
            "Insert" => Key::Insert,
            "Delete" => Key::Delete,
            // macOS keyboards have no Menu key; enigo::Key::LMenu is not
            // defined on macOS, so there the code is dropped (falls to None).
            #[cfg(not(target_os = "macos"))]
            "ContextMenu" => Key::LMenu,
            // Numpad -> their character equivalents.
            _ if code.len() == 7
                && code.starts_with("Numpad")
                && code.as_bytes()[6].is_ascii_digit() =>
            {
                Key::Unicode(code.as_bytes()[6] as char)
            }
            "NumpadDecimal" => Key::Unicode('.'),
            "NumpadAdd" => Key::Unicode('+'),
            "NumpadSubtract" => Key::Unicode('-'),
            "NumpadMultiply" => Key::Unicode('*'),
            "NumpadDivide" => Key::Unicode('/'),
            _ => return None,
        };
        Some(k)
    }

    // Whether this platform can inject right now: the OS permits it (macOS
    // Accessibility grant; Linux X11 session, Wayland has no XTEST equivalent)
    // AND the injector thread actually constructed its Enigo. Requiring the
    // latter means an X11-present-but-enigo-fails host reports false rather
    // than arming a session that would drop input into a dead injector. Gates
    // both arming and the capability signal.
    pub fn injectable() -> bool {
        os_permits_injection() && tx().is_some()
    }

    fn os_permits_injection() -> bool {
        #[cfg(target_os = "macos")]
        {
            return macos_accessibility_trusted();
        }
        #[cfg(target_os = "linux")]
        {
            return linux_injectable();
        }
        #[allow(unreachable_code)]
        {
            true
        }
    }

    #[cfg(target_os = "macos")]
    fn macos_accessibility_trusted() -> bool {
        // AXIsProcessTrusted(): true once the user has granted Accessibility to
        // the app in System Settings > Privacy & Security. The only macOS FFI
        // we add - the permission probe, not input synthesis (that is enigo).
        #[link(name = "ApplicationServices", kind = "framework")]
        extern "C" {
            fn AXIsProcessTrusted() -> bool;
        }
        unsafe { AXIsProcessTrusted() }
    }

    #[cfg(target_os = "linux")]
    fn linux_injectable() -> bool {
        let session = std::env::var("XDG_SESSION_TYPE").ok();
        let wayland = std::env::var("WAYLAND_DISPLAY").ok();
        let x11 = std::env::var("DISPLAY").ok();
        is_x11(session.as_deref(), wayland.as_deref(), x11.as_deref())
    }

    // Pure session classification: X11 only when it is not a Wayland session
    // and an X DISPLAY exists. Unit-tested.
    #[cfg(target_os = "linux")]
    pub(crate) fn is_x11(
        session_type: Option<&str>,
        wayland_display: Option<&str>,
        display: Option<&str>,
    ) -> bool {
        let is_wayland =
            session_type == Some("wayland") || wayland_display.is_some_and(|w| !w.is_empty());
        !is_wayland && display.is_some_and(|d| !d.is_empty())
    }

    // ---- public seam (matches the Windows module) ----
    pub fn move_mouse(x: f64, y: f64) {
        if let Some(tx) = tx() {
            let _ = tx.send(Msg::Move(x, y));
        }
    }
    pub fn mouse_button(x: f64, y: f64, b: i64, down: bool) {
        if let Some(tx) = tx() {
            let _ = tx.send(Msg::Button(x, y, b, down));
        }
    }
    pub fn mouse_button_current(b: i64, down: bool) {
        if let Some(tx) = tx() {
            let _ = tx.send(Msg::ButtonCurrent(b, down));
        }
    }
    pub fn wheel(_x: f64, _y: f64, dx: f64, dy: f64) {
        if let Some(tx) = tx() {
            let _ = tx.send(Msg::Wheel(dx, dy));
        }
    }
    pub fn key(code: &str, down: bool) -> bool {
        match map_key(code) {
            Some(k) => {
                if let Some(tx) = tx() {
                    let _ = tx.send(Msg::Key(k, down));
                }
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Regression guard for the Task-1 seam refactor: the e.code -> (scan,
    // extended) table the Windows key path depends on is unchanged. A few
    // representative rows across the categories, plus the drop-the-unknown
    // contract.
    #[test]
    fn scan_code_maps_known_codes_and_drops_unknown() {
        assert_eq!(scan_code("KeyA"), Some((0x1E, false)));
        assert_eq!(scan_code("Digit0"), Some((0x0B, false)));
        assert_eq!(scan_code("Enter"), Some((0x1C, false)));
        assert_eq!(scan_code("NumpadEnter"), Some((0x1C, true)));
        assert_eq!(scan_code("ControlLeft"), Some((0x1D, false)));
        assert_eq!(scan_code("ControlRight"), Some((0x1D, true)));
        assert_eq!(scan_code("ArrowUp"), Some((0x48, true)));
        assert_eq!(scan_code("Numpad8"), Some((0x48, false)));
        // Unknown codes are dropped, never guessed.
        assert_eq!(scan_code("Nonexistent"), None);
        assert_eq!(scan_code(""), None);
    }

    // enigo (macOS/Linux) key mapping. Uses matches! so it does not rely on
    // enigo::Key's trait impls.
    #[cfg(not(windows))]
    #[test]
    fn map_key_covers_letters_named_and_unknown() {
        use enigo::Key;
        assert!(matches!(sys::map_key("KeyA"), Some(Key::Unicode('a'))));
        assert!(matches!(sys::map_key("KeyZ"), Some(Key::Unicode('z'))));
        assert!(matches!(sys::map_key("Digit7"), Some(Key::Unicode('7'))));
        assert!(matches!(sys::map_key("Enter"), Some(Key::Return)));
        assert!(matches!(sys::map_key("NumpadEnter"), Some(Key::Return)));
        assert!(matches!(sys::map_key("ShiftLeft"), Some(Key::LShift)));
        assert!(matches!(sys::map_key("ShiftRight"), Some(Key::RShift)));
        assert!(matches!(sys::map_key("ArrowUp"), Some(Key::UpArrow)));
        assert!(matches!(sys::map_key("Minus"), Some(Key::Unicode('-'))));
        assert!(matches!(sys::map_key("Numpad3"), Some(Key::Unicode('3'))));
        assert!(matches!(sys::map_key("F11"), Some(Key::F11)));
        assert!(sys::map_key("Nonexistent").is_none());
        assert!(sys::map_key("Key").is_none());
        assert!(sys::map_key("").is_none());
    }

    // The ContextMenu (Menu/Application) key: Windows maps it via scan_code
    // already (0x5D, extended); this asserts the enigo side mirrors that on
    // non-macOS, where enigo::Key::LMenu is defined.
    #[cfg(all(not(windows), not(target_os = "macos")))]
    #[test]
    fn map_key_maps_context_menu_on_non_macos() {
        use enigo::Key;
        assert!(matches!(sys::map_key("ContextMenu"), Some(Key::LMenu)));
    }

    // Parity guard: every key code `scan_code` (Windows) recognizes must also
    // be recognized by `map_key` (macOS/Linux), except a codes with no enigo
    // equivalent on macOS because the physical key does not exist on a Mac
    // keyboard - named here explicitly. Add a code to this exclusion list only
    // when that is true; otherwise a code added to one table and not its
    // sibling now fails here instead of silently dropping input.
    #[cfg(not(windows))]
    #[test]
    fn map_key_has_parity_with_scan_code_except_macos_exclusions() {
        const MACOS_ONLY_EXCLUSIONS: &[&str] = &["Insert", "ContextMenu"];
        const ALL_SCAN_CODES: &[&str] = &[
            "KeyA",
            "KeyB",
            "KeyC",
            "KeyD",
            "KeyE",
            "KeyF",
            "KeyG",
            "KeyH",
            "KeyI",
            "KeyJ",
            "KeyK",
            "KeyL",
            "KeyM",
            "KeyN",
            "KeyO",
            "KeyP",
            "KeyQ",
            "KeyR",
            "KeyS",
            "KeyT",
            "KeyU",
            "KeyV",
            "KeyW",
            "KeyX",
            "KeyY",
            "KeyZ",
            "Digit1",
            "Digit2",
            "Digit3",
            "Digit4",
            "Digit5",
            "Digit6",
            "Digit7",
            "Digit8",
            "Digit9",
            "Digit0",
            "Enter",
            "Escape",
            "Backspace",
            "Tab",
            "Space",
            "CapsLock",
            "Minus",
            "Equal",
            "BracketLeft",
            "BracketRight",
            "Backslash",
            "Semicolon",
            "Quote",
            "Backquote",
            "Comma",
            "Period",
            "Slash",
            "F1",
            "F2",
            "F3",
            "F4",
            "F5",
            "F6",
            "F7",
            "F8",
            "F9",
            "F10",
            "F11",
            "F12",
            "ShiftLeft",
            "ShiftRight",
            "ControlLeft",
            "ControlRight",
            "AltLeft",
            "AltRight",
            "MetaLeft",
            "MetaRight",
            "ContextMenu",
            "ArrowUp",
            "ArrowDown",
            "ArrowLeft",
            "ArrowRight",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "Insert",
            "Delete",
            "Numpad0",
            "Numpad1",
            "Numpad2",
            "Numpad3",
            "Numpad4",
            "Numpad5",
            "Numpad6",
            "Numpad7",
            "Numpad8",
            "Numpad9",
            "NumpadDecimal",
            "NumpadMultiply",
            "NumpadSubtract",
            "NumpadAdd",
            "NumpadDivide",
            "NumpadEnter",
        ];

        for &code in ALL_SCAN_CODES {
            assert!(
                scan_code(code).is_some(),
                "{code} is missing from this test's own copy of scan_code's table"
            );
            if cfg!(target_os = "macos") && MACOS_ONLY_EXCLUSIONS.contains(&code) {
                assert!(
                    sys::map_key(code).is_none(),
                    "{code} is named as a macOS exclusion but map_key still maps it there"
                );
            } else {
                assert!(
                    sys::map_key(code).is_some(),
                    "{code} is mapped by scan_code but not by map_key"
                );
            }
        }
    }

    // Normalized [0,1] -> pixel on an axis. Endpoints and clamping.
    #[cfg(not(windows))]
    #[test]
    fn norm_to_px_maps_endpoints_and_clamps() {
        assert_eq!(sys::norm_to_px(0.0, 1920), 0);
        assert_eq!(sys::norm_to_px(1.0, 1920), 1919);
        assert_eq!(sys::norm_to_px(0.5, 1921), 960);
        // Out-of-range is clamped, never negative or past the last pixel.
        assert_eq!(sys::norm_to_px(-0.5, 1920), 0);
        assert_eq!(sys::norm_to_px(2.0, 1920), 1919);
        // Degenerate dimension never divides by a negative.
        assert_eq!(sys::norm_to_px(0.5, 0), 0);
    }

    // Web wheel deltas -> integer notches: ~100px per notch, vertical not
    // inverted (web deltaY>0 == enigo scroll down).
    #[cfg(not(windows))]
    #[test]
    fn wheel_notches_bucket_deltas() {
        assert_eq!(sys::wheel_notches(0.0, 100.0), (1, 0));
        assert_eq!(sys::wheel_notches(0.0, -100.0), (-1, 0));
        assert_eq!(sys::wheel_notches(200.0, 0.0), (0, 2));
        assert_eq!(sys::wheel_notches(0.0, 40.0), (0, 0));
    }

    // Safety invariant for the kill-switch fix: releases (key-up / button-up)
    // always apply so nothing is left held, while new input (move / press /
    // wheel) is gated by ARMED and dropped after a kill.
    #[cfg(not(windows))]
    #[test]
    fn is_release_classifies_only_up_events() {
        use enigo::Key;
        use sys::Msg;
        assert!(sys::is_release(&Msg::Key(Key::Return, false)));
        assert!(sys::is_release(&Msg::Button(0.0, 0.0, 0, false)));
        assert!(sys::is_release(&Msg::ButtonCurrent(0, false)));
        assert!(!sys::is_release(&Msg::Key(Key::Return, true)));
        assert!(!sys::is_release(&Msg::Button(0.0, 0.0, 0, true)));
        assert!(!sys::is_release(&Msg::Move(0.1, 0.1)));
        assert!(!sys::is_release(&Msg::Wheel(0.0, 10.0)));
    }

    // Linux X11-vs-Wayland classification: inject only on a real X11 session.
    #[cfg(target_os = "linux")]
    #[test]
    fn is_x11_requires_x_display_and_no_wayland() {
        // Plain X11 session.
        assert!(sys::is_x11(Some("x11"), None, Some(":0")));
        // Wayland by session type, even with an Xwayland DISPLAY present.
        assert!(!sys::is_x11(Some("wayland"), Some("wayland-0"), Some(":0")));
        // Wayland by WAYLAND_DISPLAY alone.
        assert!(!sys::is_x11(None, Some("wayland-0"), Some(":0")));
        // No display at all (headless).
        assert!(!sys::is_x11(None, None, None));
        // Empty strings do not count as present.
        assert!(!sys::is_x11(None, Some(""), Some("")));
    }
}

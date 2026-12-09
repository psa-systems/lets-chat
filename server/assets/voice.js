// Enclave voice channels: multi-party WebRTC over a full mesh.
//
// Persistent-shell script: loaded once per page load from base.html. On a
// voice channel page ([data-lc-voice-root]) it lets the user join a channel
// and opens one RTCPeerConnection to every other participant.
//
// Signaling rides the chat WebSocket; the server is a dumb per-peer relay.
// Negotiation has no glare at setup: the newest joiner is the sole offerer
// to everyone already there (it receives a "roster"); existing members get
// a "joined" event and build their connection lazily from the joiner's
// offer. The "perfect negotiation" pattern still governs mid-call
// renegotiation (camera toggles) per peer.
//
// Mesh practically caps a channel at ~4-6 participants since there's no
// media server. LC-832: a swap that leaves no dock behind no longer ends the
// call - scan() hands the LIVE dock to huddle_popout.js floatOut(), which
// re-parents it outside #main as a floating panel and keeps the media session
// running. Since LC-837 that swap is every nav-panel navigation and every
// back/forward (scan runs on htmx:afterSettle and htmx:historyRestore). A swap
// that renders a DIFFERENT dock still leaves (bindRoot: one voice session per
// tab), the reconnect soft-refresh among them, and so does a full browser page
// load, which keeps no JS state to float; the server drops that connection
// from the roster when its socket closes.
(function () {
  'use strict';

  var root = null;        // current [data-lc-voice-root] element, or null
  var cfg = null;         // { roomId, selfId, selfName, iceServers, sfu }
  var joined = false;
  // LC-610: when the room's huddle runs over the SFU, media is owned by
  // huddle_sfu.js and this stays true for the session. The mesh branch below is
  // untouched; every mesh-only step is guarded on `!sfu`.
  var sfu = false;
  var localStream = null;
  var peers = {};         // user_id -> { pc, polite, makingOffer, name, pending: [] }

  // Screen-share state. While sharing, screenTrack is the live display
  // capture; it sits in localStream in place of the camera and feeds every
  // peer's video sender. restoreCameraAfterShare remembers that the camera
  // was on so the camera track is re-acquired when sharing ends.
  var screenTrack = null;
  var restoreCameraAfterShare = false;
  // LC-1165: in the desktop shell (WKWebView) a camera track cannot be
  // re-acquired with a fresh getUserMedia after it is stopped, so turning video
  // off then on would throw. On desktop we keep the camera open across the
  // toggle and stash the paused track here (removed from the local stream and
  // every peer, so nothing is transmitted - only the local device stays powered)
  // to reuse on re-enable. Always null in a browser, where stop()/re-acquire
  // works and the camera light should go out when video is off.
  var heldCameraTrack = null;
  // LC-1165: true inside the Tauri desktop webview (the bridge sets
  // window.__lcDesktop; __TAURI_INTERNALS__ is the fallback). Gates the
  // keep-camera-open path above so browser behaviour is unchanged.
  function isDesktopShell() {
    try {
      return !!(window.__lcDesktop || window.__TAURI_INTERNALS__);
    } catch (e) {
      return false;
    }
  }
  // Live snapshot of who is in the voice channel right now, keyed by user_id.
  // Kept in sync from the initial server-rendered preview plus VoiceJoined /
  // VoiceLeft / VoiceRoster events. The preview HTML is re-rendered from
  // this map so it never lies about who is on the line.
  var participants = {};  // user_id -> label
  // LC-1175: viewer-local tile order (user ids, left-to-right). Arrival order by
  // default; drag / arrow keys rearrange it. Ephemeral - reset when tiles rebuild.
  var tileOrder = [];
  // LC-784: user_id -> avatar version token. Seeded from the server-rendered
  // preview chips and each VoiceJoined / VoiceRoster event so avatarUrl() can
  // build an immutable `/avatars/{id}?v={token}` instead of the bare, per-
  // navigation-revalidating URL. A missing entry falls back to the bare URL,
  // which still resolves (no-cache) - so an unversioned path never breaks.
  var avatarVersions = {};
  var selfMuted = false;  // LC-402: our own mic state, broadcast to the channel
  var selfSharing = false; // LC-408: our own screen-share state, broadcast too
  var selfHandRaised = false; // LC-1232: our own raise-hand state, broadcast too
  // LC-1246: host force-mute. `forceMuted` is the set of user_ids a host has
  // force-muted (receiver enforcement silences them regardless of this viewer's
  // local pref); `selfForceMuted` is whether WE are force-muted (locks our own
  // unmute). Both seeded on join and cleared on leave.
  var forceMuted = {};
  var selfForceMuted = false;
  var handQueue = [];     // LC-1232: user_ids with a raised hand, in raise order
  var sfuCamOn = false;   // LC-610: our SFU camera state (localStream is null there)
  // LC-1129: per-REMOTE-peer screen-receive diagnostics. Keyed by user id, with
  // { recv, blackoutTimer, blackoutFired } per active share. The SFU path has no
  // peers[] entry, so this is its own map (not stored on peers). See
  // screenStarted / clearScreenRx / checkScreenBlackout below.
  var screenRx = {};
  var SCREEN_BLACKOUT_MS = 4000;
  // LC-1138: after a recovery attempt, wait a little longer before re-checking -
  // an ICE restart re-gathers candidates and a peer-connection rebuild has to
  // re-offer/answer, so frames take a few seconds to resume.
  var SCREEN_RECOVER_WAIT_MS = 6000;

  // Keep a handle on the chat socket wrapper regardless of page type.
  document.body.addEventListener('htmx:wsOpen', function (e) {
    if (e.detail && e.detail.socketWrapper) window.__lcWS = e.detail.socketWrapper;
    // LC-1201: a reconnect gives us a NEW server connection; the old one was
    // dropped from the voice roster on disconnect, so the server now undercounts
    // us (the "room shows 3 not 4" report) and we have fallen out of the room
    // fan-out ("doesn't catch him in the chat"). If we are still in a call,
    // re-assert our presence. The initial open fires before join() (joined is
    // false) and is skipped. voice_join re-registers us in the roster, which
    // also makes every peer re-announce THEIR mic/screen state to us via the
    // fresh-joiner path below (LC-402/408), so first drop our stale view of
    // other tiles' screen/mute - a share or mute that ENDED during the gap sent
    // no event we received, which is why a teammate's stopped share could leave
    // our tile stuck big - and let those re-announcements re-apply whatever is
    // still active. Then re-announce our OWN state for peers who stayed up.
    if (!joined || !cfg) return;
    resetRemoteCallState();
    wsSend({ type: 'voice_join', room_id: cfg.roomId });
    if (selfMuted) wsSend({ type: 'voice_mute', room_id: cfg.roomId, muted: true });
    if (selfSharing) wsSend({ type: 'voice_screen', room_id: cfg.roomId, sharing: true });
    if (selfHandRaised) wsSend({ type: 'voice_hand', room_id: cfg.roomId, raised: true }); // LC-1232
  });

  function wsSend(obj) {
    var ws = window.__lcWS;
    if (!ws) return;
    try { ws.send(JSON.stringify(obj)); } catch (e) { /* socket reconnecting */ }
  }
  function voiceSend(kind, targetUserId, payload) {
    if (!cfg) return;
    wsSend({
      type: 'voice_signal',
      room_id: cfg.roomId,
      target_user_id: targetUserId,
      kind: kind,
      payload: payload || null,
    });
  }
  // LC-869: report a browser-observed voice connection error (ICE reaching
  // 'failed', a getUserMedia/addTrack error) to the server so it lands in the
  // same voice_events log (/admin/voice-log) an admin reads during the call.
  // Only sent while actually in a call; the server further gates on room
  // participation and length-bounds the detail. Fire-and-forget.
  // LC-1114: `level` is 'diag' for an informational signal (the ICE route), or
  // omitted for a failure (the server defaults an absent level to kind 'error').
  function voiceDiag(detail, level) {
    if (!cfg || !joined || !detail) return;
    var msg = { type: 'voice_diag', room_id: cfg.roomId, detail: String(detail).slice(0, 200) };
    if (level) msg.level = level;
    wsSend(msg);
  }

  // LC-1114: once a peer connection reaches 'connected', report which ICE route
  // carried it (host / srflx / relay) as an informational diag. `relay` means
  // TURN relayed it; its ABSENCE on a call that later fails is the signal that
  // there was no TURN (LC-1107). Reported once per connection.
  // LC-1154: pull a compact health summary out of a getStats() report (or any
  // forEach-able of plain stat records, so it is unit-testable). The old
  // diagnostics logged only the local candidate type ("via host") and degraded
  // to "frames ?/?" with no clue why, which was too thin to act on. This single
  // summary feeds the ice-ok / ice-failed / screen-blackout rows below so each
  // says which route, whether RTP is even arriving, and (on failure) what was
  // gathered. Every field is null when the report does not carry it.
  function summarizeStats(stats) {
    var pairs = {}, local = {}, remote = {}, transportSel = null, gathered = {};
    var vBytes = null, vFramesRecv = null, vFramesDec = null, vW = null, vH = null;
    stats.forEach(function (r) {
      if (!r || !r.type) return;
      if (r.type === 'transport' && r.selectedCandidatePairId) transportSel = r.selectedCandidatePairId;
      else if (r.type === 'candidate-pair') pairs[r.id] = r;
      else if (r.type === 'local-candidate') { local[r.id] = r; if (r.candidateType) gathered[r.candidateType] = 1; }
      else if (r.type === 'remote-candidate') remote[r.id] = r;
      else if (r.type === 'inbound-rtp' && (r.kind === 'video' || r.mediaType === 'video')) {
        // A peer may send camera AND screen; sum across video inbound streams so
        // "is any video arriving / decoding" is answered for the tile as a whole.
        if (typeof r.bytesReceived === 'number') vBytes = (vBytes || 0) + r.bytesReceived;
        if (typeof r.framesReceived === 'number') vFramesRecv = (vFramesRecv || 0) + r.framesReceived;
        if (typeof r.framesDecoded === 'number') vFramesDec = (vFramesDec || 0) + r.framesDecoded;
        if (typeof r.frameWidth === 'number' && r.frameWidth > (vW || 0)) { vW = r.frameWidth; vH = r.frameHeight || null; }
      }
    });
    var sel = (transportSel && pairs[transportSel]) || null;
    if (!sel) {
      for (var id in pairs) {
        var pr = pairs[id];
        if (pr.state === 'succeeded' && (pr.nominated || pr.selected)) { sel = pr; break; }
      }
    }
    return {
      localType: sel && local[sel.localCandidateId] ? local[sel.localCandidateId].candidateType : null,
      remoteType: sel && remote[sel.remoteCandidateId] ? remote[sel.remoteCandidateId].candidateType : null,
      rtt: sel && typeof sel.currentRoundTripTime === 'number' ? Math.round(sel.currentRoundTripTime * 1000) : null,
      hasPair: !!sel,
      pairState: sel ? sel.state : null,
      gathered: Object.keys(gathered),
      vBytes: vBytes, vFramesRecv: vFramesRecv, vFramesDec: vFramesDec, vW: vW, vH: vH,
    };
  }
  // LC-1154: "local/remote" candidate types for the selected pair (the real
  // route), e.g. "host/srflx". Null when no pair is selected yet.
  function routeLabel(s) {
    if (!s || (!s.localType && !s.remoteType)) return null;
    return (s.localType || '?') + '/' + (s.remoteType || '?');
  }
  function iceOkLabel(s) {
    return 'via ' + (routeLabel(s) || '?') + (s && s.rtt != null ? ' rtt ' + s.rtt + 'ms' : '');
  }
  // LC-1154: say WHY a connection failed. A selected-but-dead pair names the
  // route and its state; no pair at all lists the candidate types we gathered,
  // which reveals a missing srflx/relay (a STUN/TURN config gap - the exact
  // cause of the srflx-only failures in the field report).
  function iceFailLabel(s) {
    if (s && s.hasPair) return 'pair ' + (routeLabel(s) || '?') + ' ' + (s.pairState || 'down');
    var g = s && s.gathered && s.gathered.length ? s.gathered.join(',') : 'none';
    return 'no connected pair; gathered ' + g;
  }
  // LC-1154: frames + bytes + dimensions + route, so a black tile says whether
  // nothing is arriving (0 bytes = transport) or arriving but not decoding
  // (bytes > 0, 0 decoded = decode/codec), instead of a bare "frames ?/?".
  function framesLabel(s) {
    if (!s) return 'no stats';
    var out = 'frames ' + (s.vFramesDec == null ? '?' : s.vFramesDec) + '/' + (s.vFramesRecv == null ? '?' : s.vFramesRecv);
    if (s.vBytes != null) out += ' ' + Math.round(s.vBytes / 1024) + 'KB';
    if (s.vW) out += ' ' + s.vW + 'x' + (s.vH || '?');
    var route = routeLabel(s);
    if (route) out += ' via ' + route;
    return out;
  }

  function reportIceRoute(userId) {
    var p = peers[userId];
    if (!p || !p.pc || !p.pc.getStats || p.diagRoute) return;
    p.pc.getStats().then(function (stats) {
      var s = summarizeStats(stats);
      if (routeLabel(s) && peers[userId] && !peers[userId].diagRoute) {
        peers[userId].diagRoute = true;
        voiceDiag('ice ok: peer ' + String(userId).slice(0, 8) + ' ' + iceOkLabel(s), 'diag');
      }
    }).catch(function () {});
  }

  // LC-764: opt-in call diagnostics for the mesh path (the SFU path logs from
  // huddle_sfu.js). Set `window.__lcCallDebug = true` in the console before
  // reproducing to log each local audio track's real state on both sides of a
  // mute toggle. Off by default, so a normal call logs nothing.
  function dbg() {
    if (!window.__lcCallDebug || !window.console || !console.log) return;
    try { console.log.apply(console, ['[lc-call mesh]'].concat([].slice.call(arguments))); } catch (e) {}
  }
  function audioTrackStates() {
    if (!localStream) return 'no local stream';
    return localStream.getAudioTracks().map(function (t) {
      return { enabled: t.enabled, muted: t.muted, readyState: t.readyState };
    });
  }

  // ---- dom -----------------------------------------------------------
  function q(sel) { return root ? root.querySelector(sel) : null; }
  function grid() { return q('[data-lc-voice-grid]'); }

  // LC-875: shared with call.js, huddle_popout.js and huddle_control.js so the
  // visible label, the tooltip and the accessible name never drift apart.
  var setLabel = window.LetsChatRtc.setLabel;

  // LC-402: build a participant tile. Theme-token styling lives in main.css
  // (.lc-voice-tile and friends); JS only sets the data-lc-* hooks + content.
  // LC-784: build a versioned avatar URL from the id + the tracked version
  // token. With a token the route answers `immutable` and the browser skips
  // revalidation; without one (an SFU tile whose identity came from LiveKit, or
  // an older frame) it falls back to the bare URL, which still resolves.
  function avatarUrl(uid) {
    var v = avatarVersions[uid];
    return '/avatars/' + encodeURIComponent(uid) + (v ? '?v=' + encodeURIComponent(v) : '');
  }

  // LC-1245: per-listener volume + local "mute for me" for each remote
  // participant. Private to this viewer, persisted per participant in
  // localStorage, and applied as playback gain/mute on whatever element plays
  // that participant - the tile <video> on the mesh path, the SFU audio-sink
  // <audio> (tagged data-lc-audio-uid) on the SFU path - so one code path
  // covers both engines with no server or signaling involvement.
  var AUDIO_PREF_KEY = 'lc-voice-audio:'; // + userId -> {v:0-100, m:bool}
  function audioPref(uid) {
    try {
      var o = JSON.parse(localStorage.getItem(AUDIO_PREF_KEY + uid) || '{}');
      var v = typeof o.v === 'number' ? Math.max(0, Math.min(100, o.v)) : 100;
      return { v: v, m: !!o.m };
    } catch (e) { return { v: 100, m: false }; }
  }
  function saveAudioPref(uid, p) {
    try { localStorage.setItem(AUDIO_PREF_KEY + uid, JSON.stringify({ v: p.v, m: p.m })); } catch (e) {}
  }
  // Every element that plays this participant's audio, across both engines.
  function audioElementsFor(uid) {
    var els = [];
    var g = grid();
    var t = g && g.querySelector('[data-lc-voice-tile="' + cssEscape(uid) + '"]');
    var v = t && t.querySelector('[data-lc-voice-video]');
    if (v) els.push(v);
    var sinks = document.querySelectorAll('[data-lc-audio-uid="' + cssEscape(uid) + '"]');
    for (var i = 0; i < sinks.length; i++) els.push(sinks[i]);
    return els;
  }
  function applyAudioPrefs(uid) {
    if (!uid || (cfg && uid === cfg.selfId)) return; // never gate our own audio
    var p = audioPref(uid);
    var els = audioElementsFor(uid);
    // LC-1246: a host force-mute silences the target for everyone, over and
    // above this viewer's own volume/mute preference.
    var muted = p.m || !!forceMuted[uid];
    for (var i = 0; i < els.length; i++) {
      try { els[i].volume = p.v / 100; els[i].muted = muted; } catch (e) {}
    }
  }
  function closeAudioMenu(menu, btn) {
    if (!menu || menu.hidden) return;
    menu.hidden = true;
    if (btn) btn.setAttribute('aria-expanded', 'false');
    var d = menu.ownerDocument || document;
    if (menu.__lcClose) { d.removeEventListener('click', menu.__lcClose, true); menu.__lcClose = null; }
    if (menu.__lcKey) { d.removeEventListener('keydown', menu.__lcKey, true); menu.__lcKey = null; }
  }
  function toggleAudioMenu(menu, btn) {
    if (!menu.hidden) { closeAudioMenu(menu, btn); return; }
    menu.hidden = false;
    if (btn) btn.setAttribute('aria-expanded', 'true');
    var d = menu.ownerDocument || document;
    // Capture-phase, added mid-dispatch so the opening click (which stops its own
    // propagation) never self-closes. ownerDocument so it also works in the
    // pop-out dock window.
    menu.__lcClose = function (e) { if (!menu.contains(e.target) && e.target !== btn && !btn.contains(e.target)) closeAudioMenu(menu, btn); };
    menu.__lcKey = function (e) { if (e.key === 'Escape') { closeAudioMenu(menu, btn); try { btn.focus(); } catch (x) {} } };
    d.addEventListener('click', menu.__lcClose, true);
    d.addEventListener('keydown', menu.__lcKey, true);
  }

  function createTile(userId, label, isSelf) {
    var g = grid();
    if (!g) return;
    if (g.querySelector('[data-lc-voice-tile="' + cssEscape(userId) + '"]')) return;
    var tile = document.createElement('div');
    tile.setAttribute('data-lc-voice-tile', userId);
    tile.className = 'lc-voice-tile';
    var video = document.createElement('video');
    video.setAttribute('data-lc-voice-video', '');
    video.autoplay = true;
    video.playsInline = true;
    if (isSelf) video.muted = true;
    video.style.display = 'none';
    // Shown whenever this participant has no live camera track - including
    // for users on the default avatar, since /avatars/{id} always resolves.
    var avatar = document.createElement('img');
    avatar.setAttribute('data-lc-voice-avatar', '');
    avatar.className = 'lc-voice-avatar';
    avatar.src = avatarUrl(userId);
    avatar.alt = label;
    // Mute indicator, revealed via [data-muted] on the tile.
    var mute = document.createElement('span');
    mute.className = 'lc-voice-mute-badge';
    mute.setAttribute('aria-hidden', 'true');
    mute.innerHTML = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor"><path d="M7 4a3 3 0 016 0v4a3 3 0 01-.13.87L7.13 4.13A3 3 0 017 4z"/><path d="M5.5 9.5a.75.75 0 00-1.5 0 6 6 0 002.62 4.96l1.1-1.1A4.5 4.5 0 015.5 9.5z"/><path fill-rule="evenodd" d="M3.28 2.22a.75.75 0 10-1.06 1.06l14.5 14.5a.75.75 0 101.06-1.06l-2.3-2.3A5.98 5.98 0 0016 9.5a.75.75 0 00-1.5 0 4.5 4.5 0 01-.84 2.62l-1.1-1.1c.28-.46.44-1 .44-1.52V9.4l-1.5-1.5v.1l-2.9-2.9L3.28 2.22zM10 16.5a6 6 0 003-.8l-1.13-1.13a4.5 4.5 0 01-4.62-1.08l-1.06 1.06A6 6 0 0010 16.5z" clip-rule="evenodd"/></svg>';
    // LC-408: "presenting" badge, revealed via [data-screen] on the tile.
    var screen = document.createElement('span');
    screen.className = 'lc-voice-screen-badge';
    screen.innerHTML = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true"><path d="M3 4a2 2 0 00-2 2v6a2 2 0 002 2h5v2H6a1 1 0 100 2h8a1 1 0 100-2h-2v-2h5a2 2 0 002-2V6a2 2 0 00-2-2H3z"/></svg>';
    var screenLabel = document.createElement('span');
    screenLabel.textContent = window.__lcS('voicePresenting', 'Presenting');
    screen.appendChild(screenLabel);
    // LC-1232: raised-hand badge, revealed via [data-hand] on the tile.
    var hand = document.createElement('span');
    hand.className = 'lc-voice-hand-badge';
    hand.setAttribute('aria-hidden', 'true');
    hand.innerHTML = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor"><path d="M7 3a1 1 0 112 0v5a.5.5 0 001 0V2a1 1 0 112 0v6a.5.5 0 001 0V4a1 1 0 112 0v7a6 6 0 01-6 6 6 6 0 01-4.243-1.757l-2.83-2.83a1 1 0 011.415-1.414L7 10.586V3z"/></svg>';
    var name = document.createElement('span');
    name.className = 'lc-voice-name';
    // LC-410: per-peer connection-quality glyph. Hidden until the tile gets a
    // data-quality (set by the quality monitor). Signal bars, recoloured by CSS
    // per state. LC-1218: the self tile gets one too, driven by an aggregate of
    // the peer connections (your own link has no single pc to measure, but a bad
    // local uplink/downlink shows up across every peer - see updateSelfQuality).
    var quality = document.createElement('span');
    quality.className = 'lc-voice-quality';
    quality.setAttribute('data-lc-voice-quality', '');
    quality.innerHTML = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true"><rect x="2" y="12" width="3" height="6" rx="1"/><rect x="8.5" y="8" width="3" height="10" rx="1"/><rect x="15" y="3" width="3" height="15" rx="1"/></svg>';
    name.appendChild(quality);
    // LC-1134: the active-speaker cue is a live mic-level ring on the tile +
    // avatar (voice.js drives --lc-level from the analyser), not an equalizer in
    // the name pill - the old three-bar equalizer looked identical to the
    // connection-quality signal glyph beside it. See pollSpeaking + main.css.
    var nameText = document.createElement('span');
    nameText.className = 'lc-voice-name-text';
    nameText.textContent = label;
    name.appendChild(nameText);
    if (isSelf) {
      var you = document.createElement('span');
      you.className = 'lc-voice-you';
      you.textContent = window.__lcS('voiceYou', 'You');
      name.appendChild(you);
    }
    // LC-1174: viewer-local expand/minimize control. Clicking it makes this tile
    // the stage on the local screen (and picks which share wins when several are
    // live); clicking again restores the auto layout. Purely client-side - the
    // choice is never sent to peers. Hidden until the tile is hovered/focused
    // (and only while the grid carries video or a share; see main.css).
    var focusBtn = document.createElement('button');
    focusBtn.type = 'button';
    focusBtn.className = 'lc-voice-focus-btn';
    focusBtn.setAttribute('data-lc-voice-focus-btn', '');
    focusBtn.setAttribute('aria-pressed', 'false');
    focusBtn.setAttribute('aria-label', window.__lcS('voiceFocusTile', 'Expand tile'));
    // Two glyphs toggled by the tile's [data-lc-staged] state (CSS): arrows out
    // to expand (make this tile the stage), arrows in to shrink (LC-1193: collapse
    // the big tile - focused or the auto-staged sharer - to an equal gallery).
    focusBtn.innerHTML =
      '<svg class="lc-voice-focus-expand" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true"><path d="M4 4h5a1 1 0 010 2H6.41l3.3 3.29a1 1 0 11-1.42 1.42L5 7.41V10a1 1 0 11-2 0V5a1 1 0 011-1zm12 12h-5a1 1 0 010-2h2.59l-3.3-3.29a1 1 0 111.42-1.42L15 12.59V10a1 1 0 112 0v5a1 1 0 01-1 1z"/></svg>' +
      '<svg class="lc-voice-focus-collapse" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true"><path d="M9 5v2.59L5.71 4.29A1 1 0 004.29 5.71L7.59 9H5a1 1 0 000 2h5a1 1 0 001-1V5a1 1 0 00-2 0zm2 10v-2.59l3.29 3.3a1 1 0 001.42-1.42L12.41 11H15a1 1 0 000-2h-5a1 1 0 00-1 1v5a1 1 0 002 0z"/></svg>';
    focusBtn.addEventListener('click', function (e) {
      e.preventDefault();
      e.stopPropagation();
      // LC-1193: the big (staged) tile's button shrinks the whole grid to an equal
      // gallery; any other tile's button expands it to the stage.
      if (tile.hasAttribute('data-lc-staged')) setGallery(true);
      else setFocus(userId);
    });
    // LC-1175: viewer-local drag-to-reorder handle. Dragging it (pointer: mouse,
    // touch, Safari 15) rearranges the tiles on THIS viewer's screen; arrow keys
    // move the tile one slot when the handle is focused (the keyboard path). The
    // order is never sent to peers and resets when the tiles rebuild.
    var dragHandle = document.createElement('button');
    dragHandle.type = 'button';
    dragHandle.className = 'lc-voice-reorder-handle';
    dragHandle.setAttribute('data-lc-voice-reorder', '');
    dragHandle.setAttribute('aria-label', window.__lcS('voiceReorderTile', 'Reorder tile'));
    dragHandle.setAttribute('aria-keyshortcuts', 'ArrowLeft ArrowRight');
    dragHandle.innerHTML = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true"><path d="M7 4a1.25 1.25 0 11-2.5 0A1.25 1.25 0 017 4zm0 6a1.25 1.25 0 11-2.5 0A1.25 1.25 0 017 10zm0 6a1.25 1.25 0 11-2.5 0A1.25 1.25 0 017 16zm8.5-12a1.25 1.25 0 11-2.5 0 1.25 1.25 0 012.5 0zM15.5 10a1.25 1.25 0 11-2.5 0 1.25 1.25 0 012.5 0zm0 6a1.25 1.25 0 11-2.5 0 1.25 1.25 0 012.5 0z"/></svg>';
    dragHandle.addEventListener('pointerdown', function (e) { startTileDrag(e, userId); });
    dragHandle.addEventListener('keydown', function (e) { onReorderKey(e, userId); });
    tile.appendChild(video);
    tile.appendChild(avatar);
    tile.appendChild(mute);
    tile.appendChild(screen);
    tile.appendChild(hand);
    tile.appendChild(name);
    tile.appendChild(focusBtn);
    tile.appendChild(dragHandle);
    // LC-1245: per-participant local audio menu (volume + mute-for-me). Not on
    // the self tile - you do not volume-control yourself. Private + client-side.
    if (!isSelf) tile.appendChild(buildAudioMenu(userId, label));
    g.appendChild(tile);
    pushOrder(userId); // LC-1175: track arrival order; applyOrder() keeps CSS in sync
    if (!isSelf) applyAudioPrefs(userId); // restore this viewer's saved volume/mute
    updateWaiting();
  }

  // LC-1251: popover iconography. All decorative (aria-hidden); the controls
  // carry their own aria-label / text. The speaker icon's `wave`/`slash` parts
  // are shown per `data-level` in CSS, so one markup serves muted/low/high.
  var ICON_SPEAKER =
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">'
    + '<path d="M10 3.5a.75.75 0 00-1.26-.55L5.2 6.25H3.25A1.25 1.25 0 002 7.5v5a1.25 1.25 0 001.25 1.25H5.2l3.54 3.3A.75.75 0 0010 16.5v-13z"/>'
    + '<path class="wave wave1" d="M12.7 7.9a.75.75 0 011.06.04 2.75 2.75 0 010 3.74.75.75 0 11-1.1-1.02 1.25 1.25 0 000-1.7.75.75 0 01.04-1.06z"/>'
    + '<path class="wave wave2" d="M14.2 6.1a.75.75 0 011.06.03 5.25 5.25 0 010 7.18.75.75 0 11-1.1-1.02 3.75 3.75 0 000-5.13.75.75 0 01.04-1.06z"/>'
    + '<line class="slash" x1="12.4" y1="6.2" x2="17.6" y2="13.6" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/>'
    + '</svg>';
  var ICON_HEADPHONES =
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">'
    + '<path d="M10 3.5A5.5 5.5 0 004.5 9v4.25A1.25 1.25 0 005.75 14.5h1A1.25 1.25 0 008 13.25v-2.5A1.25 1.25 0 006.75 9.5H6V9a4 4 0 018 0v.5h-.75A1.25 1.25 0 0012 10.75v2.5a1.25 1.25 0 001.25 1.25h1A1.25 1.25 0 0015.5 13.25V9A5.5 5.5 0 0010 3.5z"/>'
    + '</svg>';
  var ICON_MIC =
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">'
    + '<path d="M10 3a2.25 2.25 0 00-2.25 2.25v4a2.25 2.25 0 004.5 0v-4A2.25 2.25 0 0010 3z"/>'
    + '<path d="M5.5 9.25a.75.75 0 00-1.5 0 6 6 0 005.25 5.95V17H7.5a.75.75 0 000 1.5h5a.75.75 0 000-1.5h-1.75v-1.8A6 6 0 0016 9.25a.75.75 0 00-1.5 0 4.5 4.5 0 01-9 0z"/>'
    + '</svg>';
  // Mic-off = the mic glyph plus a slash, both in currentColor so it stays legible
  // in every theme, on hover, and in the old desktop Safari webview (no CSS vars
  // in SVG attributes there).
  var ICON_MIC_OFF =
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">'
    + '<path d="M10 3a2.25 2.25 0 00-2.25 2.25v4a2.25 2.25 0 004.5 0v-4A2.25 2.25 0 0010 3z"/>'
    + '<path d="M5.5 9.25a.75.75 0 00-1.5 0 6 6 0 005.25 5.95V17H7.5a.75.75 0 000 1.5h5a.75.75 0 000-1.5h-1.75v-1.8A6 6 0 0016 9.25a.75.75 0 00-1.5 0 4.5 4.5 0 01-9 0z"/>'
    + '<line x1="3.6" y1="3.6" x2="16.4" y2="16.4" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>'
    + '</svg>';
  var ICON_QUESTION =
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">'
    + '<path d="M10 2a8 8 0 100 16 8 8 0 000-16zm0 11.4a1 1 0 110 2 1 1 0 010-2zM10 4.9a2.6 2.6 0 00-2.5 1.9.75.75 0 101.45.4A1.1 1.1 0 1110 9.1a.75.75 0 00-.75.75v1a.75.75 0 001.5 0v-.38A2.6 2.6 0 0010 4.9z"/>'
    + '</svg>';

  // LC-1245: the per-tile audio control - a speaker button that opens a popover
  // with a 0-100% volume slider and a "Mute for me" toggle. Everything here is
  // this viewer's private playback preference; nothing is sent to peers.
  // LC-1251: polished presentation - avatar+name header, a dynamic speaker icon
  // (click = local mute, kept in sync with the text toggle), a styled track with
  // a live % readout, and leading icons. Logic is unchanged.
  function buildAudioMenu(userId, label) {
    var pref = audioPref(userId);
    var wrap = document.createElement('div');
    wrap.className = 'lc-voice-audio';
    var btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'lc-voice-audio-btn';
    btn.setAttribute('data-lc-voice-audio-btn', '');
    btn.setAttribute('aria-haspopup', 'true');
    btn.setAttribute('aria-expanded', 'false');
    btn.setAttribute('aria-label', window.__lcS('voiceAudioMenu', 'Audio for %name%').replace('%name%', label));
    btn.innerHTML = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true"><path d="M10 3.5a.75.75 0 00-1.26-.55L5.2 6.25H3.25A1.25 1.25 0 002 7.5v5a1.25 1.25 0 001.25 1.25H5.2l3.54 3.3A.75.75 0 0010 16.5v-13z"/><path d="M13.5 6.2a.75.75 0 011.06.02 5.5 5.5 0 010 7.56.75.75 0 11-1.08-1.04 4 4 0 000-5.5.75.75 0 01.02-1.04z"/></svg>';
    var menu = document.createElement('div');
    menu.className = 'lc-voice-audio-menu';
    menu.hidden = true;

    // LC-1251: header - whose controls these are (avatar + name).
    var head = document.createElement('div');
    head.className = 'lc-voice-audio-head';
    var headAv = document.createElement('img');
    headAv.className = 'lc-voice-audio-head-avatar';
    headAv.src = avatarUrl(userId);
    headAv.alt = '';
    headAv.setAttribute('aria-hidden', 'true');
    var headName = document.createElement('span');
    headName.className = 'lc-voice-audio-head-name';
    headName.textContent = label;
    head.appendChild(headAv);
    head.appendChild(headName);

    // LC-1251: volume row - dynamic speaker icon (click = local mute) + styled
    // track + live % readout.
    var vrow = document.createElement('div');
    vrow.className = 'lc-voice-audio-vol';
    var volIcon = document.createElement('button');
    volIcon.type = 'button';
    volIcon.className = 'lc-voice-audio-volicon';
    volIcon.innerHTML = ICON_SPEAKER;
    var slider = document.createElement('input');
    slider.type = 'range';
    slider.min = '0'; slider.max = '100'; slider.step = '5';
    slider.value = String(pref.v);
    slider.setAttribute('data-lc-voice-vol', '');
    slider.setAttribute('aria-label', window.__lcS('voiceVolume', 'Volume'));
    var volPct = document.createElement('span');
    volPct.className = 'lc-voice-audio-volpct';
    volPct.setAttribute('aria-hidden', 'true');
    vrow.appendChild(volIcon);
    vrow.appendChild(slider);
    vrow.appendChild(volPct);

    var muteBtn = document.createElement('button');
    muteBtn.type = 'button';
    muteBtn.className = 'lc-voice-audio-mute';
    muteBtn.setAttribute('data-lc-voice-localmute', '');
    muteBtn.innerHTML = ICON_HEADPHONES;
    var muteLbl = document.createElement('span');
    muteBtn.appendChild(muteLbl);
    function muteText(m) { return m ? window.__lcS('voiceUnmuteForMe', 'Unmute for me') : window.__lcS('voiceMuteForMe', 'Mute for me'); }

    // LC-1251: one updater for all local-mute + volume presentation, so the
    // speaker icon and the "Mute for me" button can never disagree (they drive
    // the same stored preference, not two different mutes).
    function syncUI() {
      var p = audioPref(userId);
      var pct = p.v;
      slider.value = String(pct);
      slider.style.setProperty('--lc-vol', pct + '%');
      slider.setAttribute('aria-valuetext', pct + '%');
      volPct.textContent = pct + '%';
      var level = (p.m || pct === 0) ? 'muted' : (pct <= 50 ? 'low' : 'high');
      volIcon.setAttribute('data-level', level);
      volIcon.setAttribute('aria-pressed', p.m ? 'true' : 'false');
      volIcon.setAttribute('aria-label', muteText(p.m));
      muteBtn.setAttribute('aria-pressed', p.m ? 'true' : 'false');
      muteLbl.textContent = muteText(p.m);
    }

    menu.appendChild(head);
    menu.appendChild(vrow);
    menu.appendChild(muteBtn);
    // LC-1246: moderator force-mute actions, only for a viewer who can moderate.
    // Rebuilt each time the menu opens so the action matches the live state.
    var modActions = null;
    if (cfg && cfg.canModerate) {
      modActions = document.createElement('div');
      modActions.className = 'lc-voice-audio-mod';
      modActions.setAttribute('data-lc-mod-actions', '');
      menu.appendChild(modActions);
    }
    wrap.appendChild(btn);
    wrap.appendChild(menu);
    btn.addEventListener('click', function (e) {
      e.preventDefault();
      e.stopPropagation();
      if (modActions) renderModActions(userId, modActions);
      toggleAudioMenu(menu, btn);
    });
    slider.addEventListener('input', function () {
      var p = audioPref(userId);
      p.v = parseInt(slider.value, 10) || 0;
      saveAudioPref(userId, p);
      applyAudioPrefs(userId);
      syncUI();
    });
    function toggleLocalMute() {
      var p = audioPref(userId);
      p.m = !p.m;
      saveAudioPref(userId, p);
      applyAudioPrefs(userId);
      syncUI();
    }
    muteBtn.addEventListener('click', function (e) { e.preventDefault(); toggleLocalMute(); });
    volIcon.addEventListener('click', function (e) { e.preventDefault(); toggleLocalMute(); });
    syncUI();
    return wrap;
  }

  // LC-402: "Waiting for others" placeholder while joined but alone.
  function updateWaiting() {
    var g = grid();
    if (!g) return;
    var tiles = g.querySelectorAll('[data-lc-voice-tile]').length;
    var w = g.querySelector('[data-lc-voice-waiting]');
    if (joined && tiles <= 1) {
      if (!w) {
        w = document.createElement('div');
        w.setAttribute('data-lc-voice-waiting', '');
        w.className = 'lc-voice-waiting';
        w.textContent = window.__lcS('voiceWaiting', 'Waiting for others to join...');
        g.appendChild(w);
      }
    } else if (w) {
      w.remove();
    }
  }

  // LC-402: participant-count chip in the header.
  function updateCount() {
    var chip = q('[data-lc-voice-count]');
    if (!chip) return;
    var n = Object.keys(participants).length;
    var nEl = chip.querySelector('[data-lc-voice-count-n]');
    if (nEl) nEl.textContent = String(n);
    chip.classList.toggle('hidden', !(joined && n > 0));
  }

  // Show the camera feed when this participant has a live video track,
  // otherwise fall back to their avatar.
  function updateTileMedia(userId) {
    var g = grid();
    var t = g && g.querySelector('[data-lc-voice-tile="' + cssEscape(userId) + '"]');
    if (!t) return;
    var video = t.querySelector('[data-lc-voice-video]');
    var avatar = t.querySelector('[data-lc-voice-avatar]');
    if (!video || !avatar) return;
    // LC-610: on the SFU path the self tile's video is owned by huddle_sfu.js
    // (setHasVideo), driven by the LiveKit publications - `localStream` is null
    // there. The `voice_screen` echo of our own share re-enters this fn for the
    // self tile; recomputing from the null localStream would set hasVideo=false
    // and hide a live screen/camera that is actually attached (the black-out
    // bug). Leave the self tile alone in SFU; setHasVideo is authoritative.
    if (sfu && cfg && userId === cfg.selfId) return;
    var hasVideo;
    if (cfg && userId === cfg.selfId) {
      // Our own track: presence is authoritative (we fully remove it on
      // camera-off). Skip the `muted` check - it is briefly true on a
      // freshly-acquired local track, which would wrongly hide our video.
      hasVideo = !!(localStream && localStream.getVideoTracks().some(function (tr) {
        return tr.readyState === 'live';
      }));
    } else {
      var stream = video.srcObject;
      hasVideo = !!(stream && stream.getVideoTracks().some(function (tr) {
        return tr.readyState === 'live' && !tr.muted;
      }));
    }
    video.style.display = hasVideo ? '' : 'none';
    avatar.style.display = hasVideo ? 'none' : '';
    // LC-700: expose the tile's media state so the huddle dock can lay out
    // audio-only participants as compact chips (pure CSS :has() on the root)
    // and only grow to full tiles when a camera or screen-share is live.
    t.setAttribute('data-media', hasVideo ? 'video' : 'audio');
    // NOTE: do NOT clear data-screen here based on `hasVideo`. The screen-share
    // pin is owned solely by the explicit voice_screen signal (applyScreen). On
    // the RECEIVER the voice_screen=true signal lands before the screen video
    // track is live, and this fn runs from ontrack/onmute during that window -
    // clearing the pin here wiped it and the stage never engaged for peers
    // (LC-408 receiver-pin bug). Stop is handled by voice_screen=false; a
    // crashed sharer is handled by VoiceLeft removing the tile.
  }
  function tileVideo(userId) {
    var t = grid() && grid().querySelector('[data-lc-voice-tile="' + cssEscape(userId) + '"]');
    return t ? t.querySelector('[data-lc-voice-video]') : null;
  }

  // LC-818: bind a peer's tile to a stream that renders the RIGHT video track.
  // A <video> plays the first video track of its stream. After a screen-share
  // swap that took the addTrack fallback (replaceTrack rejected, common for
  // getDisplayMedia tracks), the peer's remote stream holds the old camera
  // track FIRST (muted, then ended) and the screen track second, so the tile
  // froze on the last camera frame. Re-assigning the same stream object is a
  // no-op, so derive a stream of the audio tracks plus the newest live, unmuted
  // video track (falling back to any live one) and bind that. Idempotent: when
  // the tile already renders exactly those tracks nothing is touched, so the
  // steady state never re-binds (no flicker) and a plain camera toggle still
  // goes through the mute/unmute path as before.
  function bindRemoteVideo(userId) {
    var p = peers[userId];
    var v = tileVideo(userId);
    if (!p || !v) return;
    var src = p.remoteStream;
    if (!src) { updateTileMedia(userId); return; }
    var vids = src.getVideoTracks();
    var chosen = null;
    for (var i = vids.length - 1; i >= 0 && !chosen; i--) {
      if (vids[i].readyState === 'live' && !vids[i].muted) chosen = vids[i];
    }
    for (var j = vids.length - 1; j >= 0 && !chosen; j--) {
      if (vids[j].readyState === 'live') chosen = vids[j];
    }
    var aud = src.getAudioTracks();
    var cur = v.srcObject;
    var curVids = cur ? cur.getVideoTracks() : [];
    var curAud = cur ? cur.getAudioTracks() : [];
    var same = !!cur &&
      curVids.length === (chosen ? 1 : 0) && (!chosen || curVids[0] === chosen) &&
      curAud.length === aud.length && aud.every(function (a, k) { return curAud[k] === a; });
    if (!same) {
      var tracks = aud.slice();
      if (chosen) tracks.push(chosen);
      v.srcObject = new MediaStream(tracks);
      // LC-144: route this peer's audio to the user's pinned speaker.
      if (window.LetsChatDevices) window.LetsChatDevices.applySpeaker(v);
      // LC-1245: a fresh srcObject keeps the element's volume/muted, but reassert
      // this viewer's saved preference so a reconnect/track-swap never drops it.
      applyAudioPrefs(userId);
    }
    updateTileMedia(userId);
  }
  function removeTile(userId) {
    clearScreenRx(userId); // LC-1129: a leaving peer cancels its blackout check
    var t = grid() && grid().querySelector('[data-lc-voice-tile="' + cssEscape(userId) + '"]');
    if (t) t.remove();
    dropOrder(userId); // LC-1175: forget the leaver's slot in the viewer order
    syncStage(); // LC-1174: drop the stage class if the focused/staged tile just left
    updateWaiting();
  }
  function cssEscape(s) { return String(s).replace(/["\\]/g, '\\$&'); }

  // LC-1174: viewer-local tile focus. setFocus(uid) promotes one tile to the
  // stage on THIS viewer's screen (overriding the sharer-driven data-screen auto
  // layout so the viewer can pick which share, or camera, fills the dock);
  // setFocus(null) restores the auto layout. The choice never leaves the client.
  function setFocus(userId) {
    var g = grid();
    if (!g) return;
    g.classList.remove('lc-voice-grid--gallery'); // LC-1193: focusing a tile leaves gallery
    Array.prototype.forEach.call(g.querySelectorAll('[data-lc-focus]'), function (t) {
      t.removeAttribute('data-lc-focus');
    });
    var target = userId && g.querySelector('[data-lc-voice-tile="' + cssEscape(userId) + '"]');
    if (target) target.setAttribute('data-lc-focus', '');
    syncStage();
  }
  // LC-1193: collapse the grid to an equal gallery, so the big tile (the sharer's
  // auto-stage or a focused tile) can be shrunk. Clears any focus; while gallery is
  // on, a new share no longer auto-takes the stage. setGallery(false) returns to the
  // auto layout. Viewer-local, never sent to peers.
  function setGallery(on) {
    var g = grid();
    if (!g) return;
    if (on) {
      Array.prototype.forEach.call(g.querySelectorAll('[data-lc-focus]'), function (t) {
        t.removeAttribute('data-lc-focus');
      });
    }
    g.classList.toggle('lc-voice-grid--gallery', !!on);
    syncStage();
  }
  // Re-derive the stage from the DOM: mark the currently-big tile [data-lc-staged]
  // (the focused tile, or - in the auto layout only - the data-screen sharer; none
  // in gallery), toggle the grid's focus class, and set each button's label/glyph
  // (Shrink on the staged tile, Expand elsewhere). Idempotent, so removeTile /
  // replaceChildren / a sharing change can leave the attributes authoritative.
  function syncStage() {
    var g = grid();
    if (!g) return;
    var focused = g.querySelector('[data-lc-focus]');
    g.classList.toggle('lc-voice-grid--focus', !!focused);
    var gallery = g.classList.contains('lc-voice-grid--gallery');
    // The big tile: the focused one, else (auto layout only) the sharer. None in gallery.
    var staged = focused || (gallery ? null : g.querySelector('.lc-voice-tile[data-screen]'));
    Array.prototype.forEach.call(g.querySelectorAll('[data-lc-voice-tile]'), function (t) {
      if (t === staged) t.setAttribute('data-lc-staged', '');
      else t.removeAttribute('data-lc-staged');
    });
    Array.prototype.forEach.call(g.querySelectorAll('[data-lc-voice-focus-btn]'), function (btn) {
      var tile = btn.closest('[data-lc-voice-tile]');
      var isStaged = !!(tile && tile.hasAttribute('data-lc-staged'));
      btn.setAttribute('aria-pressed', isStaged ? 'true' : 'false');
      btn.setAttribute('aria-label', isStaged
        ? window.__lcS('voiceUnfocusTile', 'Shrink tile')
        : window.__lcS('voiceFocusTile', 'Expand tile'));
    });
    applyOrder(); // LC-1175: a focus change frees/claims the stage slot (order:-1)
  }

  // LC-1201: on reconnect, drop our stale view of OTHER participants' screen /
  // mute state (never our own tile - our own re-announce restores that). Called
  // before peers re-announce their current state: a share or mute that ENDED
  // during the gap left no event to clear it, so without this the tile would
  // stay staged / the mute dot stuck. syncStage() then collapses any tile that
  // is no longer the auto-staged sharer back into the gallery; the subsequent
  // re-announcements re-pin / re-mark whatever is still active.
  function resetRemoteCallState() {
    var g = grid();
    if (!g || !cfg) return;
    Array.prototype.forEach.call(g.querySelectorAll('[data-lc-voice-tile]'), function (t) {
      if (t.getAttribute('data-lc-voice-tile') === cfg.selfId) return;
      t.removeAttribute('data-screen');
      t.removeAttribute('data-muted');
      t.removeAttribute('data-hand'); // LC-1232
      t.removeAttribute('data-force-muted'); // LC-1246
    });
    // LC-1232: drop other peers' raised hands; the server re-seeds the current
    // queue on the voice_join we send right after, and we re-announce our own.
    handQueue = handQueue.filter(function (uid) { return uid === cfg.selfId; });
    renderHandIndicator();
    // LC-1246: drop all force-mute enforcement; the server cleared our own flag
    // when the connection dropped and re-seeds the room's current force-mutes on
    // the voice_join we send right after.
    forceMuted = {};
    selfForceMuted = false;
    setMuteBtnLock();
    syncStage();
  }

  // ---- LC-1232: raise hand -------------------------------------------------
  // A persistent raised-hand badge on a participant's tile + an ordered host
  // queue (who raised first). `handQueue` holds user_ids in raise order.
  // Signalled over the chat WS (voice_hand), so it is engine-agnostic (mesh +
  // SFU) and the server seeds the current queue on join. Reactions (the smiley
  // tray, LC-825) stay separate and transient; this is the persistent flag.
  function canModerateHands() { return !!(cfg && cfg.canModerate); }
  function setTileHand(userId, raised) {
    var g = grid();
    var t = g && g.querySelector('[data-lc-voice-tile="' + cssEscape(userId) + '"]');
    if (!t) return;
    if (raised) t.setAttribute('data-hand', '');
    else t.removeAttribute('data-hand');
  }
  function handName(userId) {
    if (cfg && userId === cfg.selfId) return cfg.selfName || window.__lcS('voiceYou', 'You');
    return (participants && participants[userId]) || window.__lcS('voiceSomeone', 'Someone');
  }
  var lastHandAnnounce = 0;
  function announceHand(userId) {
    var live = document.querySelector('[data-lc-hands-live]');
    if (!live) return;
    var now = Date.now();
    if (now - lastHandAnnounce < 1500) return; // coalesce a burst, don't spam
    lastHandAnnounce = now;
    live.textContent = window.__lcS('callHandRaisedBy', '%name% raised their hand')
      .replace('%name%', handName(userId));
  }
  function renderHandList() {
    var list = document.querySelector('[data-lc-hands-list]');
    if (!list) return;
    var canMod = canModerateHands();
    list.replaceChildren();
    for (var i = 0; i < handQueue.length; i++) {
      var uid = handQueue[i];
      var li = document.createElement('li');
      li.className = 'lc-hands-row';
      var pos = document.createElement('span');
      pos.className = 'lc-hands-pos'; pos.setAttribute('aria-hidden', 'true');
      pos.textContent = (i + 1) + '.';
      var nm = document.createElement('span');
      nm.className = 'lc-hands-name'; nm.textContent = handName(uid);
      li.appendChild(pos); li.appendChild(nm);
      if (canMod) {
        var b = document.createElement('button');
        b.type = 'button'; b.className = 'lc-hands-lower';
        b.setAttribute('data-lc-hand-lower', ''); b.setAttribute('data-uid', uid);
        b.setAttribute('aria-label', window.__lcS('callLowerHand', 'Lower hand'));
        b.innerHTML = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true"><path d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z"/></svg>';
        li.appendChild(b);
      }
      list.appendChild(li);
    }
    var all = document.querySelector('[data-lc-hands-lower-all]');
    if (all) toggle(all, canMod && handQueue.length > 0);
  }
  function renderHandIndicator() {
    var ind = document.querySelector('[data-lc-hands-indicator]');
    var n = handQueue.length;
    if (ind) {
      toggle(ind, n > 0);
      var c = ind.querySelector('[data-lc-hands-count]');
      if (c) c.textContent = String(n);
      ind.setAttribute('aria-label',
        window.__lcS('callHandsRaisedN', '%n% hands raised').replace('%n%', n));
    }
    if (n === 0) {
      var pop = document.querySelector('[data-lc-hands-popover]');
      if (pop) pop.hidden = true;
    }
    renderHandList();
  }
  function handRaise(userId) {
    if (handQueue.indexOf(userId) === -1) handQueue.push(userId);
    setTileHand(userId, true);
    renderHandIndicator();
  }
  function handLower(userId) {
    var i = handQueue.indexOf(userId);
    if (i !== -1) handQueue.splice(i, 1);
    setTileHand(userId, false);
    renderHandIndicator();
  }
  function clearHandQueue() {
    handQueue = [];
    var g = grid();
    if (g) {
      Array.prototype.forEach.call(g.querySelectorAll('[data-hand]'), function (t) {
        t.removeAttribute('data-hand');
      });
    }
    renderHandIndicator();
  }
  // Receiver: a peer (or our own echo, or a moderator lowering someone) changed
  // hand state. Keeps our own button + flag in sync when the change is ours.
  function applyHand(userId, raised) {
    var was = handQueue.indexOf(userId) !== -1;
    if (raised) handRaise(userId); else handLower(userId);
    if (cfg && userId === cfg.selfId) { selfHandRaised = raised; setHandBtn(); }
    if (raised && !was && !(cfg && userId === cfg.selfId)) { announceHand(userId); handSound(); }
  }
  // LC-1232: the audible counterpart to announceHand - a soft chime when
  // SOMEONE ELSE raises a hand (never your own; applyHand already excludes
  // self). Suppressed while you are the active speaker so it never clips your
  // own sentence, and debounced on the same 1500ms window as the live region so
  // a burst of hands does not machine-gun. LetsChatSfx.playHandRaise self-gates
  // on the notify-sound preference (the same DND/mute gate as every call cue).
  var lastHandSound = 0;
  function handSound() {
    var sfx = window.LetsChatSfx;
    if (!sfx || !sfx.playHandRaise) return;
    var now = Date.now();
    if (now - lastHandSound < 1500) return;
    if (window.__lcLastLocalSpeechAt && now - window.__lcLastLocalSpeechAt < 1200) return;
    lastHandSound = now;
    sfx.playHandRaise();
  }
  // Our toggle: optimistic local update + broadcast; the server echoes it back.
  function toggleHand() {
    if (!joined || !cfg) return;
    selfHandRaised = !selfHandRaised;
    applyHand(cfg.selfId, selfHandRaised);
    wsSend({ type: 'voice_hand', room_id: cfg.roomId, raised: selfHandRaised });
    setHandBtn();
    voiceDiag(selfHandRaised ? 'hand: raised' : 'hand: lowered', 'diag');
  }
  function setHandBtn() {
    var btn = q('[data-lc-voice-hand]');
    if (!btn) return;
    btn.setAttribute('aria-pressed', selfHandRaised ? 'true' : 'false');
    setLabel(btn, selfHandRaised
      ? window.__lcS('callLowerHand', 'Lower hand')
      : window.__lcS('callRaiseHand', 'Raise hand'));
  }
  function toggleHandsPopover() {
    var pop = document.querySelector('[data-lc-hands-popover]');
    if (!pop) return;
    if (!pop.hidden) { closeHandsPopover(); return; }
    pop.hidden = false;
    var btn = q('[data-lc-hands-indicator]');
    if (btn) btn.setAttribute('aria-expanded', 'true');
    placeHandsPopover(pop);
  }
  // Mirrors reactions.js's close()/isOpen() pair so the raised-hands queue
  // popover dismisses the same way as the sibling reaction-tray popover.
  function closeHandsPopover() {
    var pop = document.querySelector('[data-lc-hands-popover]');
    if (!pop || pop.hidden) return;
    pop.hidden = true;
    var btn = q('[data-lc-hands-indicator]');
    if (btn) btn.setAttribute('aria-expanded', 'false');
  }
  document.addEventListener('pointerdown', function (e) {
    var pop = document.querySelector('[data-lc-hands-popover]');
    if (!pop || pop.hidden) return;
    var wrap = pop.closest('.lc-hands-wrap');
    if (wrap && wrap.contains(e.target)) return;
    closeHandsPopover();
  });
  document.addEventListener('keydown', function (e) {
    if (e.key !== 'Escape') return;
    var pop = document.querySelector('[data-lc-hands-popover]');
    if (!pop || pop.hidden) return;
    e.stopPropagation();
    closeHandsPopover();
  });
  // LC-1232: anchor the queue popover to its chip and keep it on-screen. The
  // popover is CSS-anchored above the chip by default (bottom-docked bars:
  // huddle, pop-out). On a top-docked bar (the voice page) there is no headroom,
  // so flip it below; then clamp horizontally if it would spill past either
  // window edge. Mirrors call_reactions.js placeTray so both call popovers
  // behave the same.
  function placeHandsPopover(pop) {
    var wrap = pop.closest('.lc-hands-wrap');
    if (!wrap) return;
    var r = wrap.getBoundingClientRect();
    pop.classList.toggle('lc-hands-popover--below', r.top < 300);
    // Default anchors to the chip's right edge; if that pushes it off the left
    // of a narrow window, re-anchor to the left edge instead.
    pop.classList.remove('lc-hands-popover--left');
    if (pop.getBoundingClientRect().left < 4) pop.classList.add('lc-hands-popover--left');
  }
  function lowerHand(uid) {
    if (cfg && uid) wsSend({ type: 'voice_lower_hand', room_id: cfg.roomId, target_user_id: uid });
  }
  function lowerAllHands() {
    if (cfg) wsSend({ type: 'voice_lower_all_hands', room_id: cfg.roomId });
  }

  // ---- LC-1175: viewer-local tile reorder --------------------------------
  // Order lives in `tileOrder` (user ids); applyOrder() writes it to each tile's
  // CSS `order` so the tile DOM - and its attached <video> - is never moved, only
  // repositioned. The focused tile (LC-1174) is left to the stylesheet's order:-1
  // so it always leads the stage; everyone else takes their slot in tileOrder.
  function pushOrder(userId) {
    if (userId && tileOrder.indexOf(userId) === -1) tileOrder.push(userId);
    applyOrder();
  }
  function dropOrder(userId) {
    var i = tileOrder.indexOf(userId);
    if (i !== -1) tileOrder.splice(i, 1);
    applyOrder();
  }
  function applyOrder() {
    var g = grid();
    if (!g) return;
    tileOrder.forEach(function (uid, i) {
      var t = g.querySelector('[data-lc-voice-tile="' + cssEscape(uid) + '"]');
      if (!t) return;
      // Clear the inline order on the focused tile so the CSS stage rule (order:-1)
      // wins; an inline value would outrank it and knock the stage out of first.
      t.style.order = t.hasAttribute('data-lc-focus') ? '' : String(i);
    });
  }
  // Move a tile `delta` slots within the viewer order (keyboard + drag share this).
  function moveTile(userId, delta) {
    var from = tileOrder.indexOf(userId);
    if (from === -1) return;
    var to = Math.max(0, Math.min(tileOrder.length - 1, from + delta));
    if (to === from) return;
    tileOrder.splice(from, 1);
    tileOrder.splice(to, 0, userId);
    applyOrder();
  }
  // Place a tile immediately before `beforeUserId` (drag drops onto a target).
  function moveTileBefore(userId, beforeUserId) {
    if (userId === beforeUserId) return;
    var from = tileOrder.indexOf(userId);
    if (from === -1) return;
    tileOrder.splice(from, 1);
    var to = beforeUserId == null ? tileOrder.length : tileOrder.indexOf(beforeUserId);
    if (to === -1) to = tileOrder.length;
    tileOrder.splice(to, 0, userId);
    applyOrder();
  }
  function onReorderKey(e, userId) {
    var k = e.key;
    if (k === 'ArrowLeft' || k === 'ArrowUp') { e.preventDefault(); moveTile(userId, -1); }
    else if (k === 'ArrowRight' || k === 'ArrowDown') { e.preventDefault(); moveTile(userId, 1); }
  }
  // Pointer drag: follow the pointer, and whenever it is over another tile, drop
  // the dragged tile into that slot live. Pointer events cover mouse + touch +
  // Safari 15; elementFromPoint resolves the tile under the finger/cursor.
  function startTileDrag(e, userId) {
    if (e.button != null && e.button !== 0) return; // primary button / touch only
    e.preventDefault();
    var g = grid();
    var tile = g && g.querySelector('[data-lc-voice-tile="' + cssEscape(userId) + '"]');
    if (!tile) return;
    tile.classList.add('lc-voice-tile--dragging');
    var handle = e.currentTarget;
    try { if (handle.setPointerCapture) handle.setPointerCapture(e.pointerId); } catch (err) {}
    function overUser(x, y) {
      if (!document.elementFromPoint) return null;
      var el = document.elementFromPoint(x, y);
      var t = el && el.closest && el.closest('[data-lc-voice-tile]');
      return t ? t.getAttribute('data-lc-voice-tile') : null;
    }
    function onMove(ev) {
      var over = overUser(ev.clientX, ev.clientY);
      if (!over || over === userId) return;
      // Drop before `over` when dragging left/up past it, after it otherwise, by
      // comparing current slots - keeps the swap stable as the pointer hovers.
      var a = tileOrder.indexOf(userId), b = tileOrder.indexOf(over);
      if (a === -1 || b === -1) return;
      moveTileBefore(userId, a < b ? nextUser(over) : over);
    }
    function nextUser(uid) {
      var i = tileOrder.indexOf(uid);
      return i === -1 || i + 1 >= tileOrder.length ? null : tileOrder[i + 1];
    }
    function onUp(ev) {
      tile.classList.remove('lc-voice-tile--dragging');
      handle.removeEventListener('pointermove', onMove);
      handle.removeEventListener('pointerup', onUp);
      handle.removeEventListener('pointercancel', onUp);
      try { if (handle.releasePointerCapture) handle.releasePointerCapture(ev.pointerId); } catch (err) {}
    }
    handle.addEventListener('pointermove', onMove);
    handle.addEventListener('pointerup', onUp);
    handle.addEventListener('pointercancel', onUp);
  }

  // LC-493: a huddle root ([data-lc-huddle]) stays hidden until the viewer is
  // on the line OR someone else is (so an idle group room shows nothing but the
  // header "Huddle" button). Voice-channel roots have no [data-lc-huddle] and
  // are always visible. Cheap + idempotent; called wherever join state or the
  // participant set changes.
  function applyHuddleVisibility() {
    if (!root || !root.hasAttribute('data-lc-huddle')) return;
    var active = joined || Object.keys(participants).length > 0;
    root.classList.toggle('hidden', !active);
  }

  function showJoinedUi(on) {
    var preview = q('[data-lc-voice-preview]');
    var g = grid();
    if (preview) preview.style.display = on ? 'none' : '';
    // LC-408: class toggle, not inline display, so the screen-share stage CSS
    // (which switches the grid to flex) is not overridden by an inline style.
    if (g) g.classList.toggle('lc-voice-grid--hidden', !on);
    toggle(q('[data-lc-voice-join]'), !on);
    toggle(q('[data-lc-voice-mute]'), on);
    toggle(q('[data-lc-voice-camera]'), on);
    toggle(q('[data-lc-voice-screen]'), on);
    toggle(q('[data-lc-voice-hand]'), on);          // LC-1232 raise hand
    toggle(q('[data-lc-voice-leave]'), on);
    toggle(q('[data-lc-huddle-popout]'), on);       // LC-822 pop-out
    toggle(q('[data-lc-react-wrap]'), on);          // LC-825 reactions
    if (on) setHandBtn();                            // LC-1232 initial label
    // LC-1232: leaving clears every raised hand + the queue indicator, so no
    // stale hand lingers into the lobby or the next call.
    if (!on) clearHandQueue();
    // LC-825: leaving tears the reaction layer down (no floats or badges linger
    // into the lobby, and nothing leaks into the next call).
    if (!on && window.LetsChatCallReactions) window.LetsChatCallReactions.reset(root);
    // LC-1240: the transcribe start/stop control moved into the transcript drawer
    // (shown when the drawer opens), so it is no longer a join-revealed call-bar
    // button. Only the Transcript opener is revealed on join now.
    toggle(q('[data-lc-voice-sep]'), on);              // LC-402 control grouping
    toggle(q('[data-lc-transcript-panel-toggle]'), on); // LC-402 transcript drawer
    toggle(q('[data-lc-chat-toggle]'), on);             // LC-1124 in-call chat
    updateCount();
    updateWaiting();
    applyHuddleVisibility(); // LC-493
  }
  function toggle(el, show) { if (el) el.classList[show ? 'remove' : 'add']('hidden'); }

  // Seed `participants` from the server-rendered preview so we know who is
  // already in the channel even before any WS event arrives.
  function seedParticipantsFromDom() {
    participants = {};
    if (!root) return;
    var names = root.querySelectorAll('[data-lc-voice-preview-name]');
    Array.prototype.forEach.call(names, function (el) {
      var uid = el.getAttribute('data-lc-voice-preview-name');
      // LC-416: chips carry the label in data-lc-label (was the text node).
      if (uid) participants[uid] = el.getAttribute('data-lc-label') || (el.textContent || '').trim() || uid;
      // LC-784: chips also carry the avatar version so a re-rendered preview
      // keeps immutable avatar URLs before any WS event arrives.
      var ver = el.getAttribute('data-lc-avatar-version');
      if (uid && ver) avatarVersions[uid] = ver;
    });
  }

  // Re-render the participants preview from the `participants` map. Called
  // on every join/leave event and just before showing the preview after the
  // local user leaves, so the line never shows stale data.
  function renderPreview() {
    var preview = q('[data-lc-voice-preview]');
    if (!preview) return;
    var empty = preview.querySelector('[data-lc-voice-preview-empty]');
    var list = preview.querySelector('[data-lc-voice-preview-list]');
    var names = preview.querySelector('[data-lc-voice-preview-names]');
    var heading = preview.querySelector('[data-lc-voice-preview-heading]');
    if (!empty || !list || !names) return;
    var ids = Object.keys(participants);
    updateCount(); // LC-402
    if (ids.length === 0) {
      empty.classList.remove('hidden');
      list.classList.add('hidden');
      names.replaceChildren();
      // LC-789: re-evaluate huddle-bar visibility on the empty path too. For a
      // member only VIEWING the room (never joined), the bar is shown purely by
      // applyHuddleVisibility() (visible while someone is on the line). When the
      // last participant left, this branch returned before that call, so the bar
      // hung open in the viewer's room after the huddle had emptied.
      applyHuddleVisibility(); // LC-493
      return;
    }
    empty.classList.add('hidden');
    list.classList.remove('hidden');
    // LC-416: heading templates come from the server-rendered data attrs, so
    // there is no separate JS i18n catalog to keep in step.
    if (heading) {
      if (ids.length === 1) {
        heading.textContent = preview.getAttribute('data-lc-lobby-one') || '';
      } else {
        heading.textContent = ids.length + ' ' + (preview.getAttribute('data-lc-lobby-other') || '');
      }
    }
    // LC-416: rebuild the avatar chips (same structure the server renders).
    // LC-884: the avatar itself (wrapper + img + presence dot) mirrors
    // partials/avatar.html so a live rebuild looks identical to the initial
    // server render. A participant showing up here is, by definition,
    // connected right now, so the dot defaults to online; ws/user_status_update.html
    // corrects it in place the moment a real status broadcast arrives.
    // LC-893: the huddle lobby (data-lc-preview-compact) renders small inline
    // avatars with no name caption; the voice lobby renders larger chips.
    var compact = preview.hasAttribute('data-lc-preview-compact');
    names.replaceChildren();
    ids.forEach(function (uid) {
      var label = participants[uid] || uid;
      var chip = document.createElement('span');
      if (!compact) chip.className = 'lc-voice-lobby-chip';
      else chip.title = label;
      chip.setAttribute('data-lc-voice-preview-name', uid);
      chip.setAttribute('data-lc-label', label);
      var avatarWrap = document.createElement('span');
      avatarWrap.className = 'relative inline-block shrink-0';
      var img = document.createElement('img');
      img.className = compact ? 'h-6 w-6 rounded-full object-cover' : 'lc-voice-lobby-avatar';
      img.loading = 'lazy';
      img.src = avatarUrl(uid);
      img.alt = '';
      var dot = document.createElement('span');
      dot.setAttribute('data-user-status', uid);
      dot.setAttribute('aria-label', 'Online');
      dot.className = 'absolute bottom-0 right-0 h-2.5 w-2.5 rounded-full ring-2 ring-surface-elevated bg-success';
      avatarWrap.appendChild(img);
      avatarWrap.appendChild(dot);
      var nm = document.createElement('span');
      nm.className = 'lc-voice-lobby-name';
      nm.textContent = label;
      chip.appendChild(avatarWrap);
      if (!compact) chip.appendChild(nm);
      names.appendChild(chip);
    });
    applyHuddleVisibility(); // LC-493
  }

  // ---- active-speaker detection (LC-402) -----------------------------
  // A single polling loop taps each tile's audio through a Web Audio analyser
  // and toggles data-speaking on the tile (CSS draws the highlight ring). Fully
  // self-contained and feature-detected so it can never break the call.
  var audioCtx = null;
  var analysers = {};   // MediaStream.id -> { an, data, src }
  var speakLoop = 0;
  function ensureAudioCtx() {
    if (audioCtx) return audioCtx;
    var AC = window.AudioContext || window.webkitAudioContext;
    if (!AC) return null;
    try { audioCtx = new AC(); } catch (e) { audioCtx = null; }
    return audioCtx;
  }
  function analyserFor(stream) {
    if (!stream || !stream.getAudioTracks || !stream.getAudioTracks().length) return null;
    if (analysers[stream.id]) return analysers[stream.id];
    var ctx = ensureAudioCtx();
    if (!ctx) return null;
    try {
      var src = ctx.createMediaStreamSource(stream);
      var an = ctx.createAnalyser();
      an.fftSize = 512;
      src.connect(an); // tap only - not connected to destination, so no echo
      analysers[stream.id] = { an: an, data: new Uint8Array(an.frequencyBinCount), src: src };
      return analysers[stream.id];
    } catch (e) { return null; }
  }
  function levelOf(stream) {
    var a = analyserFor(stream);
    if (!a) return 0;
    a.an.getByteFrequencyData(a.data);
    var sum = 0;
    for (var i = 0; i < a.data.length; i++) sum += a.data[i];
    return sum / a.data.length; // 0..255
  }
  function pollSpeaking() {
    var g = grid();
    if (!g) return;
    var tiles = g.querySelectorAll('[data-lc-voice-tile]');
    for (var i = 0; i < tiles.length; i++) {
      var tile = tiles[i];
      var isSelf = cfg && tile.getAttribute('data-lc-voice-tile') === cfg.selfId;
      var v = tile.querySelector('[data-lc-voice-video]');
      var stream = isSelf ? localStream : (v && v.srcObject);
      // LC-1134: drive a live mic-level ring. levelOf is a 0..255 average
      // magnitude; map it to a 0..1 intensity (`--lc-level`) with a small floor
      // so room noise stays flat and normal speech fills the ring well below max.
      // Muted or silent => 0 => the ring/glow collapses flat.
      var lvl = 0;
      if (stream && tile.getAttribute('data-muted') !== 'true') lvl = levelOf(stream);
      var speaking = lvl > 18;
      var norm = Math.max(0, Math.min(1, (lvl - 12) / 60));
      tile.style.setProperty('--lc-level', speaking ? norm.toFixed(3) : '0');
      tile.setAttribute('data-speaking', speaking ? 'true' : 'false');
      // LC-1131: stamp the last time OUR OWN (echo-cancelled) mic showed speech.
      // transcribe.js gates a browser Web Speech caption on this: the Web Speech
      // engine taps a raw mic that also hears other participants through the
      // speakers, so a caption produced while this value is stale came from that
      // bleed-through (e.g. a Firefox user whose own browser cannot transcribe)
      // and would otherwise be mis-attributed to us. localStream carries the
      // echoCancellation constraint, so its level reflects us, not the bleed.
      if (isSelf && speaking) window.__lcLastLocalSpeechAt = Date.now();
    }
    checkMutedSpeech(); // LC-1196: nudge us if we are talking while muted
  }
  function startSpeaking() {
    var ctx = ensureAudioCtx();
    if (ctx && ctx.state === 'suspended') { try { ctx.resume(); } catch (e) {} }
    // LC-1131: tell transcribe.js the local-speech gate is usable only when the
    // VAD actually works (a real AudioContext). Without one, levelOf() is always
    // 0 and would wrongly drop every caption, so the gate fails open instead.
    window.__lcLocalVadActive = !!ctx;
    if (speakLoop) return;
    // LC-1134: 120ms (was 250) so the live mic-level ring tracks speech smoothly;
    // a CSS transition eases between samples.
    speakLoop = setInterval(pollSpeaking, 120);
  }
  function stopSpeaking() {
    window.__lcLocalVadActive = false; // LC-1131: gate off once we stop monitoring
    if (speakLoop) { clearInterval(speakLoop); speakLoop = 0; }
    Object.keys(analysers).forEach(function (id) {
      try { analysers[id].src.disconnect(); } catch (e) {}
    });
    analysers = {};
    var g = grid();
    if (g) Array.prototype.forEach.call(g.querySelectorAll('[data-lc-voice-tile]'), function (t) {
      t.removeAttribute('data-speaking');
    });
  }

  // ---- muted-speech nudge (LC-1196) ----------------------------------
  // Detect that WE are talking while muted and nudge us to unmute. Mute sets the
  // mic track's `enabled = false`, which silences it to the active-speaker
  // analyser above and to peers - but leaves the track (and the mic hardware)
  // live. A clone of that track keeps an INDEPENDENT `enabled` flag while
  // sharing the same capture, so it stays audible to a dedicated analyser when
  // the real track is muted, adding no extra mic/hardware footprint. That
  // analyser is a tap only (never added to a peer connection or transmitted), so
  // this is purely on-device: when muted + sustained speech, we pulse the Mute
  // button, reveal a hint, and play an attention cue. Mesh only (the SFU owns
  // its own mic in huddle_sfu.js and localStream is null there).
  var MUTE_NUDGE_LEVEL = 20;          // 0..255 analyser average that counts as speech
  var MUTE_NUDGE_SUSTAIN_MS = 1500;   // sustained speech before the first nudge
  var MUTE_NUDGE_GAP_MS = 600;        // silence this long resets the sustain window (word gaps tolerated)
  var MUTE_NUDGE_COOLDOWN_MS = 12000; // minimum spacing between nudges
  var MUTE_NUDGE_HIDE_MS = 4000;      // how long the visual lingers after a nudge
  var muteMon = null;                 // { stream, track, an, data, src, speakSince, lastLoud, lastNudgeAt }
  var muteNudgeHideTimer = 0;

  // Pure decision: given the running state, a fresh level, the clock, and
  // whether we are muted, return the next state, whether to FIRE a nudge now,
  // and whether speech is currently sustained. No DOM / Web Audio, so it is
  // unit-tested directly (LC-1196).
  function muteNudgeStep(state, lvl, now, muted) {
    var s = {
      speakSince: state.speakSince || 0,
      lastLoud: state.lastLoud || 0,
      lastNudgeAt: state.lastNudgeAt || 0,
    };
    if (!muted) { s.speakSince = 0; s.lastLoud = 0; return { state: s, fire: false, active: false }; }
    if (lvl > MUTE_NUDGE_LEVEL) {
      if (!s.speakSince) s.speakSince = now;
      s.lastLoud = now;
    } else if (s.speakSince && now - s.lastLoud > MUTE_NUDGE_GAP_MS) {
      s.speakSince = 0;
    }
    var fire = false;
    if (s.speakSince && now - s.speakSince >= MUTE_NUDGE_SUSTAIN_MS
        && (!s.lastNudgeAt || now - s.lastNudgeAt >= MUTE_NUDGE_COOLDOWN_MS)) {
      s.lastNudgeAt = now;
      fire = true;
    }
    return { state: s, fire: fire, active: !!s.speakSince };
  }

  function startMuteMonitor() {
    if (sfu || muteMon || !localStream) return;
    var track = localStream.getAudioTracks()[0];
    if (!track || typeof track.clone !== 'function' || typeof MediaStream === 'undefined') return;
    var ctx = ensureAudioCtx();
    if (!ctx) return;
    try {
      var clone = track.clone(); // independent `enabled`; stays live while the real track is muted
      var stream = new MediaStream([clone]);
      var src = ctx.createMediaStreamSource(stream);
      var an = ctx.createAnalyser();
      an.fftSize = 512;
      src.connect(an); // tap only - never connected to destination, so no echo and nothing transmitted
      muteMon = {
        stream: stream, track: clone, an: an, data: new Uint8Array(an.frequencyBinCount),
        src: src, speakSince: 0, lastLoud: 0, lastNudgeAt: 0,
      };
    } catch (e) { muteMon = null; }
  }
  function monLevel() {
    if (!muteMon) return 0;
    muteMon.an.getByteFrequencyData(muteMon.data);
    var sum = 0;
    for (var i = 0; i < muteMon.data.length; i++) sum += muteMon.data[i];
    return sum / muteMon.data.length; // 0..255
  }
  function checkMutedSpeech() {
    if (!muteMon) return;
    var r = muteNudgeStep(muteMon, monLevel(), Date.now(), selfMuted);
    muteMon.speakSince = r.state.speakSince;
    muteMon.lastLoud = r.state.lastLoud;
    muteMon.lastNudgeAt = r.state.lastNudgeAt;
    if (r.fire) fireMutedNudge();
    else if (!selfMuted) clearMutedNudge();
  }
  function fireMutedNudge() {
    var btn = q('[data-lc-voice-mute]');
    if (btn) btn.classList.add('lc-cbtn--nudge');
    var pill = q('[data-lc-mute-nudge]');
    var live = q('[data-lc-mute-live]');
    if (live && pill) live.textContent = pill.textContent; // announce (pill itself is aria-hidden)
    if (window.LetsChatSfx && window.LetsChatSfx.playMutedNudge) window.LetsChatSfx.playMutedNudge();
    if (muteNudgeHideTimer) clearTimeout(muteNudgeHideTimer);
    muteNudgeHideTimer = setTimeout(clearMutedNudge, MUTE_NUDGE_HIDE_MS);
  }
  function clearMutedNudge() {
    if (muteNudgeHideTimer) { clearTimeout(muteNudgeHideTimer); muteNudgeHideTimer = 0; }
    var btn = q('[data-lc-voice-mute]');
    if (btn) btn.classList.remove('lc-cbtn--nudge');
    var live = q('[data-lc-mute-live]');
    if (live) live.textContent = '';
  }
  function stopMuteMonitor() {
    clearMutedNudge();
    if (muteMon) {
      try { muteMon.src.disconnect(); } catch (e) {}
      try { muteMon.track.stop(); } catch (e) {}
      muteMon = null;
    }
  }

  // ---- connection-quality monitor (LC-410) ---------------------------
  // Per-remote-peer health from RTCPeerConnection.connectionState refined by a
  // periodic getStats (packet loss + RTT). The tile carries data-quality
  // (good | degraded | reconnecting | failed); CSS draws the coloured signal
  // glyph. connectionstatechange updates immediately; the loop polls stats.
  var qualityLoop = 0;
  var QUALITY_LABEL = {
    good: 'connGood', degraded: 'connDegraded',
    reconnecting: 'connReconnecting', failed: 'connFailed',
  };
  function setQuality(userId, qval) {
    var t = grid() && grid().querySelector('[data-lc-voice-tile="' + cssEscape(userId) + '"]');
    if (!t || t.getAttribute('data-quality') === qval) return;
    t.setAttribute('data-quality', qval);
    var el = t.querySelector('[data-lc-voice-quality]');
    if (el) {
      var label = window.__lcS(QUALITY_LABEL[qval] || 'connGood', qval);
      el.setAttribute('title', label);
      el.setAttribute('aria-label', label);
    }
  }
  // LC-1218: the self tile has no RTCPeerConnection of its own to measure, so
  // derive its signal from the peer connections. Each peer records `selfSignal`
  // - what that path says about MY link: my receive loss/RTT from them PLUS the
  // loss the far end reports on the stream I SEND (remote-inbound-rtp = my
  // uplink, the "can they hear me" signal). We flag the self tile only when the
  // trouble is SHARED across at least half the peers; a single struggling remote
  // peer is their problem, not yours, so one bad path never reddens your own
  // indicator. Alone in the call there is nothing to measure, so it stays hidden.
  var SELF_SEV = { good: 0, degraded: 1, reconnecting: 2, failed: 3 };
  function setSelfQuality(q) {
    if (!cfg || !cfg.selfId) return;
    if (!q) {
      var t = grid() && grid().querySelector('[data-lc-voice-tile="' + cssEscape(cfg.selfId) + '"]');
      if (t) t.removeAttribute('data-quality'); // nothing to measure -> hide
      return;
    }
    setQuality(cfg.selfId, q); // same tile setter + tooltip as the remote tiles
  }
  // Pure aggregation (exported for unit testing): given each peer's selfSignal
  // vote, decide the self tile's bucket - null when there is nothing to show
  // (alone, or no measurement yet). Flagged only when at least half the peers
  // agree the path is bad, so one struggling remote peer can never redden your
  // own indicator; when flagged it shows the worst bucket seen.
  function selfQualityBucket(vals) {
    if (!vals || !vals.length) return null;
    var bad = 0, worst = 'good';
    vals.forEach(function (q) {
      if (SELF_SEV[q] > 0) bad += 1;
      if (SELF_SEV[q] > SELF_SEV[worst]) worst = q;
    });
    return bad * 2 >= vals.length ? worst : 'good';
  }
  function updateSelfQuality() {
    var vals = [];
    Object.keys(peers).forEach(function (uid) {
      var q = peers[uid] && peers[uid].selfSignal;
      if (q) vals.push(q);
    });
    setSelfQuality(selfQualityBucket(vals));
  }
  // Map a non-connected RTCPeerConnection state to a quality bucket.
  function stateQuality(state) {
    if (state === 'failed') return 'failed';
    if (state === 'disconnected' || state === 'connecting' || state === 'checking') return 'reconnecting';
    return null; // 'new' / 'closed' -> leave as-is
  }
  function applyConnectionState(userId, state) {
    if (state === 'connected') { setQuality(userId, 'good'); return; } // refined by stats
    var q = stateQuality(state);
    if (q) setQuality(userId, q);
  }
  function pollQuality() {
    Object.keys(peers).forEach(function (uid) {
      var p = peers[uid];
      if (!p || !p.pc) return;
      var state = p.pc.connectionState;
      if (state !== 'connected') {
        applyConnectionState(uid, state);
        // LC-1218: a non-connected peer also feeds the self aggregate.
        var sq = stateQuality(state);
        if (sq) { p.selfSignal = sq; updateSelfQuality(); }
        return;
      }
      p.pc.getStats().then(function (report) {
        var lost = 0, recv = 0, rtt = null;
        // LC-1218: uplink as the far end sees it (my send path = "can they hear me").
        var upLost = 0, sent = 0, upRtt = null;
        report.forEach(function (s) {
          if (s.type === 'inbound-rtp') {
            if (typeof s.packetsLost === 'number') lost += s.packetsLost;
            if (typeof s.packetsReceived === 'number') recv += s.packetsReceived;
          } else if (s.type === 'remote-inbound-rtp') {
            if (typeof s.packetsLost === 'number') upLost += s.packetsLost;
            if (typeof s.roundTripTime === 'number') upRtt = s.roundTripTime;
          } else if (s.type === 'outbound-rtp') {
            if (typeof s.packetsSent === 'number') sent += s.packetsSent;
          } else if (s.type === 'candidate-pair' && s.nominated &&
                     typeof s.currentRoundTripTime === 'number') {
            rtt = s.currentRoundTripTime;
          }
        });
        var prev = p.qstats || { lost: 0, recv: 0 };
        var dLost = Math.max(0, lost - prev.lost);
        var dRecv = Math.max(0, recv - prev.recv);
        p.qstats = { lost: lost, recv: recv };
        var lossRatio = (dLost + dRecv) > 0 ? dLost / (dLost + dRecv) : 0;
        var degraded = lossRatio > 0.03 || (rtt != null && rtt > 0.35);
        setQuality(uid, degraded ? 'degraded' : 'good');
        // LC-1218: fold in the uplink loss the peer reports for my stream, then
        // let this peer vote on the self tile's aggregate signal.
        var uprev = p.upstats || { lost: 0, sent: 0 };
        var dUpLost = Math.max(0, upLost - uprev.lost);
        var dSent = Math.max(0, sent - uprev.sent);
        p.upstats = { lost: upLost, sent: sent };
        var upRatio = (dUpLost + dSent) > 0 ? dUpLost / (dUpLost + dSent) : 0;
        var upDegraded = upRatio > 0.03 || (upRtt != null && upRtt > 0.35);
        p.selfSignal = (degraded || upDegraded) ? 'degraded' : 'good';
        updateSelfQuality();
      }).catch(function (e) {
        // getStats failed on this poll: the quality dot freezes at its last
        // value, so log rather than let it look like a steady connection.
        try { console.warn('[lc-call mesh] quality poll getStats failed', e); } catch (e2) {}
      });
    });
  }
  function startQuality() {
    if (qualityLoop) return;
    qualityLoop = setInterval(pollQuality, 3000);
  }
  function stopQuality() {
    if (qualityLoop) { clearInterval(qualityLoop); qualityLoop = 0; }
  }

  // ---- media ---------------------------------------------------------
  function getMedia(withVideo) {
    // LC-144: honor the user's pinned mic/camera via the shared module.
    if (window.LetsChatDevices) return window.LetsChatDevices.getUserMedia(withVideo);
    if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) {
      return Promise.reject(new Error('getUserMedia unavailable'));
    }
    // LC-628: keep the echo cancellation / noise suppression / auto gain trio
    // on this degraded path (LetsChatDevices absent) via the shared constraint.
    return navigator.mediaDevices.getUserMedia(
      withVideo
        ? { audio: window.LetsChatMedia.audio(), video: true }
        : { audio: window.LetsChatMedia.audio() }
    );
  }
  // LC-144: camera-only acquisition honoring the pinned camera.
  function getCamera() {
    if (window.LetsChatDevices) return window.LetsChatDevices.getCamera();
    return navigator.mediaDevices.getUserMedia({ video: true });
  }
  function hasLocalVideo() {
    return !!(localStream && localStream.getVideoTracks().length > 0);
  }
  function isSharingScreen() {
    return !!screenTrack;
  }
  function hasLocalCamera() {
    return hasLocalVideo() && !isSharingScreen();
  }

  // ---- per-peer connection ------------------------------------------
  function iceConfig() {
    try { return { iceServers: JSON.parse(cfg.iceServers) }; }
    catch (e) { return { iceServers: [{ urls: 'stun:stun.l.google.com:19302' }] }; }
  }

  function makePc(userId) {
    var p = peers[userId];
    var pc = new RTCPeerConnection(iceConfig());
    p.pc = pc;
    pc.onicecandidate = function (ev) {
      if (ev.candidate) voiceSend('ice', userId, JSON.stringify(ev.candidate));
    };
    pc.ontrack = function (ev) {
      // LC-818: keep the peer's remote stream on the peer record and let
      // bindRemoteVideo pick which of its video tracks the tile renders.
      var stream = ev.streams && ev.streams[0];
      if (stream) {
        p.remoteStream = stream;
        stream.onaddtrack = function () { bindRemoteVideo(userId); };
        stream.onremovetrack = function () { bindRemoteVideo(userId); };
      } else if (ev.track) {
        if (!p.remoteStream) p.remoteStream = new MediaStream();
        try { p.remoteStream.addTrack(ev.track); } catch (e) {}
      }
      if (ev.track) {
        ev.track.onmute = function () { bindRemoteVideo(userId); };
        ev.track.onunmute = function () { bindRemoteVideo(userId); };
        ev.track.onended = function () { bindRemoteVideo(userId); };
      }
      bindRemoteVideo(userId);
    };
    pc.onnegotiationneeded = function () {
      p.makingOffer = true;
      pc.setLocalDescription()
        .then(function () { voiceSend('offer', userId, JSON.stringify(pc.localDescription)); })
        .catch(function (e) { console.warn('voice: negotiation failed', e); })
        .finally(function () { p.makingOffer = false; });
    };
    pc.onconnectionstatechange = function () {
      // Do NOT remove the peer here. In a mesh, one participant leaving
      // closes their connections, which transiently flaps *other* peers'
      // connections through "failed" - auto-removing on that state would
      // cascade and drop everyone. Peers are removed only by the explicit
      // VoiceLeft event, which the server sends reliably on both a clean
      // leave and a disconnect. (The 1:1 DM call in call.js does tear down
      // on connection failure - that is correct there, but not for a mesh.)
      if (p.pc !== pc) return;
      applyConnectionState(userId, pc.connectionState); // LC-410: live quality
      if (pc.connectionState === 'failed') {
        console.warn('voice: connection to', userId, 'failed');
        // LC-869: report the ICE failure once per failure edge - the mesh can
        // flap a peer through 'failed' transiently, and the server rate-limits
        // anyway, but a client-side guard keeps a single flap to one row.
        if (!p.diagFailed) {
          p.diagFailed = true;
          // LC-1154: say WHY it failed from getStats (no connected pair + the
          // candidate types gathered, or a dead selected route), so the log is
          // actionable; fall back to the bare row if stats are unavailable.
          var sid = String(userId).slice(0, 8);
          if (pc.getStats) {
            pc.getStats().then(function (stats) {
              voiceDiag('ice failed: peer ' + sid + ' (' + iceFailLabel(summarizeStats(stats)) + ')');
            }).catch(function () { voiceDiag('ice failed: peer ' + sid); });
          } else {
            voiceDiag('ice failed: peer ' + sid);
          }
        }
        p.diagRoute = false; // a recovery should re-report its route
        // LC-1154: a failed mesh connection used to sit dead until the peer's
        // VoiceLeft or the user manually left and rejoined - the "late joiner
        // cannot hear anyone until they rejoin a couple of times" report. Auto-
        // recover with an ICE restart instead. Only the offerer (impolite) side
        // restarts, so the pair does not glare; once per failure edge; and after
        // a short settle delay, re-checking it is still failed, because the mesh
        // flaps a peer through 'failed' transiently when another participant
        // leaves (handled above by NOT removing the peer here).
        if (shouldAutoIceRestart(p.polite, p.iceRecoverTried, pc.connectionState)) {
          p.iceRecoverTried = true;
          setTimeout(function () {
            if (peers[userId] === p && p.pc === pc && pc.connectionState === 'failed') {
              voiceDiag('ice failed: peer ' + String(userId).slice(0, 8) + ' - recovering via ICE restart', 'diag');
              restartPeerIce(userId);
            }
          }, ICE_RECOVER_DELAY_MS);
        }
      } else if (pc.connectionState === 'connected') {
        p.diagFailed = false;
        p.iceRecoverTried = false; // a later failure may recover again
        reportIceRoute(userId); // LC-1114: report the host/srflx/relay route
      }
    };
    return pc;
  }

  function addLocalTracks(pc) {
    if (!pc || !localStream) return;
    var sharing = isSharingScreen();
    localStream.getTracks().forEach(function (t) {
      // Only one outgoing video track per peer. While sharing, the screen
      // track wins so a new joiner mid-share also receives the share rather
      // than the (transiently still present) camera.
      if (sharing && t.kind === 'video' && t !== screenTrack) return;
      // LC-869: a failed addTrack (audio especially) leaves a peer with no
      // media and is invisible server-side; report it to the voice log.
      try {
        pc.addTrack(t, localStream);
      } catch (e) {
        console.warn('voice: addLocalTracks addTrack failed', e);
        voiceDiag('addTrack ' + t.kind + ' failed: ' + (e && e.name ? e.name : 'error'));
      }
    });
  }

  function flushCandidates(userId) {
    var p = peers[userId];
    if (!p || !p.pc) return;
    var list = p.pending;
    p.pending = [];
    list.forEach(function (c) {
      p.pc.addIceCandidate(c).catch(function (e) {
        console.warn('voice: addIceCandidate failed', e);
      });
    });
  }

  // Register a peer. `iAmOfferer` => this side initiates (newest joiner
  // offering to an existing member); otherwise the pc is built lazily from
  // the peer's offer.
  function addPeer(userId, name, iAmOfferer) {
    if (peers[userId]) return;
    peers[userId] = { pc: null, polite: !iAmOfferer, makingOffer: false, name: name, pending: [] };
    createTile(userId, name, false);
    if (iAmOfferer) {
      makePc(userId);
      addLocalTracks(peers[userId].pc); // -> negotiationneeded -> offer
    }
  }

  function removePeer(userId) {
    var p = peers[userId];
    if (!p) return;
    if (p.pc) {
      p.pc.onicecandidate = p.pc.ontrack = p.pc.onnegotiationneeded = p.pc.onconnectionstatechange = null;
      try { p.pc.close(); } catch (e) {}
    }
    delete peers[userId];
    removeTile(userId);
    updateSelfQuality(); // LC-1218: a departed peer no longer votes on my signal
  }

  // LC-1138: tear down and rebuild one peer's RTCPeerConnection WITHOUT removing
  // its tile or peer record (unlike removePeer). Used by the screen-blackout
  // stage-2 recovery to reconnect a single pair with fresh ICE, the scoped
  // equivalent of a page reload. `iAmOfferer` picks who re-initiates: the side
  // that asked to renegotiate offers, the other answers lazily from that offer.
  function resetPeerConnection(userId, iAmOfferer) {
    var p = peers[userId];
    if (!p) return;
    if (p.pc) {
      p.pc.onicecandidate = p.pc.ontrack = p.pc.onnegotiationneeded = p.pc.onconnectionstatechange = null;
      try { p.pc.close(); } catch (e) {}
      p.pc = null;
    }
    p.makingOffer = false;
    p.ignoreOffer = false;
    p.polite = !iAmOfferer;
    p.pending = [];
    p.diagRoute = false;
    p.diagFailed = false;
    if (iAmOfferer) {
      makePc(userId);
      addLocalTracks(p.pc); // -> negotiationneeded -> offer
    }
    // else: the pc is rebuilt lazily from the incoming offer in onOffer.
  }

  // LC-1138: a peer whose screen we see as black asked us to rebuild our shared
  // connection. Reset our side as the ANSWERER (they offer) and keep the tile;
  // our addLocalTracks on their fresh offer re-publishes the screen track if we
  // are still sharing.
  function onRenegotiate(userId, name) {
    var p = peers[userId];
    if (!p) return; // not connected to this peer: nothing to rebuild
    if (name && !p.name) p.name = name;
    resetPeerConnection(userId, false);
  }

  function onOffer(userId, name, sdp) {
    var p = peers[userId];
    if (!p) { addPeer(userId, name, false); p = peers[userId]; }
    var desc;
    try { desc = JSON.parse(sdp); } catch (e) { return; }
    var firstOffer = !p.pc;
    if (firstOffer) makePc(userId);
    var pc = p.pc;
    var collision = p.makingOffer || pc.signalingState !== 'stable';
    p.ignoreOffer = !p.polite && collision;
    if (p.ignoreOffer) return;
    pc.setRemoteDescription(desc)
      .then(function () {
        if (firstOffer) addLocalTracks(pc);
        flushCandidates(userId);
        return pc.setLocalDescription();
      })
      .then(function () { voiceSend('answer', userId, JSON.stringify(pc.localDescription)); })
      .catch(function (e) { console.warn('voice: onOffer failed', e); });
  }

  function onAnswer(userId, sdp) {
    var p = peers[userId];
    if (!p || !p.pc) return;
    var desc;
    try { desc = JSON.parse(sdp); } catch (e) { return; }
    p.pc.setRemoteDescription(desc)
      .then(function () { flushCandidates(userId); })
      .catch(function (e) { console.warn('voice: onAnswer failed', e); });
  }

  function onIce(userId, payload) {
    var p = peers[userId];
    if (!p || !payload) return;
    var cand;
    try { cand = JSON.parse(payload); } catch (e) { return; }
    if (!p.pc || !p.pc.remoteDescription) { p.pending.push(cand); return; }
    p.pc.addIceCandidate(cand).catch(function (e) {
      if (!p.ignoreOffer) console.warn('voice: addIceCandidate failed', e);
    });
  }

  // ---- join / leave --------------------------------------------------
  function join() {
    if (joined || !cfg) return;
    if (cfg.sfu) { joinSfu(); return; }
    getMedia(false).then(function (stream) {
      localStream = stream;
      joined = true;
      selfMuted = false; // LC-402: fresh session starts unmuted
      selfSharing = false; // LC-408
      selfHandRaised = false; // LC-1232: a fresh session starts with hand down
      // Record ourselves so the preview is correct if we leave before any
      // VoiceJoined echoes back; the roster event will overwrite this.
      participants[cfg.selfId] = cfg.selfName;
      showJoinedUi(true);
      createTile(cfg.selfId, cfg.selfName, true);
      startSpeaking();
      startMuteMonitor(); // LC-1196: watch for talking-while-muted (mesh only)
      startQuality();
      var sv = tileVideo(cfg.selfId);
      // Re-assign (null first) so the <video> re-renders with the changed
      // track set - assigning the same stream object can be a no-op.
      if (sv) { sv.srcObject = null; sv.srcObject = localStream; }
      updateTileMedia(cfg.selfId);
      setCameraBtn();
      wsSend({ type: 'voice_join', room_id: cfg.roomId });
      // LC-393 Phase 2: publish the channel room so transcribe.js can open a
      // transcription session, and signal that we are in a live call.
      // LC-613: one shared session-room global + lifecycle event across the call
      // and huddle surfaces (was __lcVoiceRoom + lc:voice-joined).
      window.__lcSessionRoom = cfg.roomId;
      try { document.dispatchEvent(new CustomEvent('lc:rtc-session-started', { detail: { surface: 'voice', room: cfg.roomId } })); } catch (e) {}
    }).catch(function () {
      window.__lcNotify('err', window.__lcS('callNoMic', 'Could not access your microphone.'));
    });
  }

  // LC-610: the SFU join. Shares presence, the tile grid, and the control
  // buttons with the mesh path, but hands the media to huddle_sfu.js. The WS
  // `voice_join` still fires - it is what registers us in the hub roster (which
  // the token endpoint gates on) and what drives the ring + transcription gate.
  function joinSfu() {
    joined = true;
    sfu = true;
    selfMuted = false;
    selfSharing = false;
    selfHandRaised = false; // LC-1232
    sfuCamOn = false;
    participants[cfg.selfId] = cfg.selfName;
    showJoinedUi(true);
    createTile(cfg.selfId, cfg.selfName, true);
    setCameraBtn();
    // Presence first, so by the time huddle_sfu.js requests a token the server
    // has us in the roster. The token fetch retries to absorb the WS-vs-HTTP
    // ordering, so a small delay here is harmless.
    wsSend({ type: 'voice_join', room_id: cfg.roomId });
    window.__lcSessionRoom = cfg.roomId;
    try { document.dispatchEvent(new CustomEvent('lc:rtc-session-started', { detail: { surface: 'voice', room: cfg.roomId } })); } catch (e) {}
    window.LetsChatHuddleSfu.start(cfg, sfuHooks()).then(function (ok) {
      if (!ok) {
        // Media never came up (SDK, token, or connection). The mesh is not a
        // fallback here - the server told us this room is SFU - so surface it
        // and leave, rather than sit in a call that carries no audio.
        window.__lcNotify('err', window.__lcS('callConnectionFailed', 'The call connection failed.'));
        leave();
      }
    });
  }

  // The tile/grid callbacks huddle_sfu.js renders through, so an SFU huddle
  // reuses the exact mesh tiles rather than duplicating them.
  function sfuHooks() {
    return {
      selfId: cfg.selfId,
      // LC-840: the SFU ended the session under us. Run the ordinary leave
      // (voice_leave, tiles, the session event pair, the floating dock); its
      // stop() is a no-op because huddle_sfu.js has already dropped the
      // session. Tell the user, since the only other symptom is silence.
      onDisconnected: function () {
        if (!joined || !sfu) return;
        leave();
        var msg = window.__lcS('callConnectionFailed', 'The call connection failed.');
        window.__lcNotify('err', msg);
      },
      audioSink: function () {
        var el = document.getElementById('lc-huddle-sfu-audio-sink');
        if (!el) {
          el = document.createElement('div');
          el.id = 'lc-huddle-sfu-audio-sink';
          el.style.display = 'none';
          document.body.appendChild(el);
        }
        return el;
      },
      // LC-1245: after huddle_sfu.js tags a remote audio <audio> with its uid in
      // the sink, apply this viewer's saved volume/mute to it (the SFU engine
      // path for the local per-participant control).
      applyAudioPrefs: applyAudioPrefs,
      addTile: function (uid, label) {
        if (!uid || uid === cfg.selfId) return;
        participants[uid] = label;
        createTile(uid, label, false);
        updateCount();
      },
      removeTile: function (uid) {
        if (!uid) return;
        delete participants[uid];
        removeTile(uid);
        updateCount();
      },
      tileVideo: tileVideo,
      setHasVideo: function (uid, on) {
        var v = tileVideo(uid);
        var t = grid() && grid().querySelector('[data-lc-voice-tile="' + cssEscape(uid) + '"]');
        if (!v || !t) return;
        var avatar = t.querySelector('[data-lc-voice-avatar]');
        v.style.display = on ? '' : 'none';
        if (avatar) avatar.style.display = on ? 'none' : '';
        // LC-700: the huddle grid keeps a tile as a compact audio chip - and
        // CSS-hides its <video> (main.css) - until the tile carries
        // data-media="video". The mesh path sets this through updateTileMedia;
        // the SFU path renders video only through this hook, so it must set the
        // same attribute or a live camera/screen stays invisible behind the
        // chip layout. data-screen is owned separately (setScreen), so an
        // audio-only value here never un-pins an active share.
        t.setAttribute('data-media', on ? 'video' : 'audio');
      },
      setMuted: applyMute,
      setScreen: applyScreen,
      // LC-853: the SFU noticed our screen share ended outside toggleScreen()
      // (the browser's "Stop sharing" chrome). Announce over the WS so peers
      // unpin our tile and the server drops us as the room's sharer.
      screenEnded: function () {
        announceScreen(false);
        setScreenBtn();
        setCameraBtn();
      },
      setSpeaking: function (loud) {
        var g = grid();
        if (!g) return;
        var tiles = g.querySelectorAll('[data-lc-voice-tile]');
        for (var i = 0; i < tiles.length; i++) {
          var id = tiles[i].getAttribute('data-lc-voice-tile');
          tiles[i].setAttribute('data-speaking', loud[id] ? 'true' : 'false');
        }
      },
      // LC-764: huddle_sfu.js calls this when a mute toggle rejects or resolves
      // without flipping the track. Surface it instead of only correcting the
      // button label, so the user knows the change did not take (and peers are
      // not hearing them) rather than believing they are live.
      micError: function () {
        try {
          window.__lcNotify('err', window.__lcS('callMicToggleFailed',
            'Could not change your microphone. Try muting and unmuting again.'));
        } catch (e) {}
      },
    };
  }

  function leave() {
    if (!joined) return;
    // LC-1165: release the camera kept open across a video toggle (desktop), so
    // the device and its light are freed when the call ends, not just on a
    // browser stop() path that this track never went through.
    if (heldCameraTrack) {
      try { heldCameraTrack.stop(); } catch (e) {}
      heldCameraTrack = null;
    }
    // LC-1129: no screen blackout timer outlives the call (the SFU branch below
    // does not iterate removeTile over remote peers, so clear them all here).
    Object.keys(screenRx).forEach(clearScreenRx);
    // LC-610: SFU media is owned by huddle_sfu.js; tear it down, then run the
    // shared presence/UI cleanup (the mesh-specific steps below are skipped).
    if (sfu) {
      sfu = false;
      selfMuted = false;
      selfSharing = false;
      selfHandRaised = false; // LC-1232
      forceMuted = {}; selfForceMuted = false; // LC-1246
      sfuCamOn = false;
      window.LetsChatHuddleSfu.stop();
      wsSend({ type: 'voice_leave', room_id: cfg.roomId });
      removeTile(cfg.selfId);
      var gs = grid();
      if (gs) { gs.replaceChildren(); gs.classList.remove('lc-voice-grid--focus'); gs.classList.remove('lc-voice-grid--gallery'); } // LC-1174/1193
      tileOrder = []; // LC-1175: the next call rebuilds tiles in arrival order
      joined = false;
      var sss = q('[data-lc-voice-screen]');
      if (sss) { setLabel(sss, window.__lcS('callShareScreen', 'Share screen')); sss.setAttribute('aria-pressed', 'false'); }
      if (cfg) delete participants[cfg.selfId];
      renderPreview();
      showJoinedUi(false);
      window.__lcSessionRoom = null;
      try { document.dispatchEvent(new CustomEvent('lc:rtc-session-ended', { detail: { surface: 'voice' } })); } catch (e) {}
      releasePopout(); // LC-823
      return;
    }
    selfMuted = false;
    selfSharing = false;
    selfHandRaised = false; // LC-1232
    forceMuted = {}; selfForceMuted = false; setMuteBtnLock(); // LC-1246
    clearHandQueue();       // LC-1232: drop every raised-hand badge on leave
    stopSpeaking();
    stopMuteMonitor(); // LC-1196
    stopQuality();
    wsSend({ type: 'voice_leave', room_id: cfg.roomId });
    Object.keys(peers).forEach(removePeer);
    stopScreen();
    if (localStream) {
      localStream.getTracks().forEach(function (t) { try { t.stop(); } catch (e) {} });
      localStream = null;
    }
    removeTile(cfg.selfId);
    var g = grid();
    if (g) { g.replaceChildren(); g.classList.remove('lc-voice-grid--focus'); g.classList.remove('lc-voice-grid--gallery'); } // LC-1174/1193
    tileOrder = []; // LC-1175: the next call rebuilds tiles in arrival order
    joined = false;
    var ss = q('[data-lc-voice-screen]');
    if (ss) { setLabel(ss, window.__lcS('callShareScreen', 'Share screen')); ss.setAttribute('aria-pressed', 'false'); }
    // Drop ourselves from the participants map and re-render the preview
    // before un-hiding it. Otherwise the leaver would see whatever was
    // server-rendered at page load, which is often "no one is here yet" even
    // when the call is still busy.
    if (cfg) delete participants[cfg.selfId];
    renderPreview();
    showJoinedUi(false);
    // LC-393 Phase 2: we left the channel - transcribe.js stops our local
    // capture (the session itself continues for whoever is still here).
    // LC-613: `surface: 'voice'` tells transcribe.js the shared session may
    // outlive us, so it stops local capture without finalizing (a 'call' end
    // finalizes, being sole-participant).
    window.__lcSessionRoom = null;
    try { document.dispatchEvent(new CustomEvent('lc:rtc-session-ended', { detail: { surface: 'voice' } })); } catch (e) {}
    releasePopout(); // LC-823
  }

  // LC-626: tell transcribe.js our mic state so it stops/resumes its own
  // (separate) transcription capture. Muting the RTC track alone silences peers
  // but leaves live transcription recording, so a muted speaker's words still
  // land in the transcript - a privacy leak.
  function emitMicMuted(muted) {
    try { document.dispatchEvent(new CustomEvent('lc:mic-muted', { detail: { muted: !!muted } })); } catch (e) {}
  }

  function toggleMute() {
    // LC-1246: while a host has force-muted us, we cannot unmute ourselves until
    // they lift it. The button is also disabled; this guards the keyboard/API path.
    if (selfForceMuted) {
      window.__lcNotify('warn', window.__lcS('callMutedByHost', 'You were muted by the host.'));
      return;
    }
    // LC-610: on the SFU, huddle_sfu.js owns the mic and reflects the tile +
    // remote peers; just sync the button off the state it returns.
    if (sfu) {
      window.LetsChatHuddleSfu.toggleMute().then(function (muted) {
        selfMuted = muted;
        var b = q('[data-lc-voice-mute]');
        if (b) {
          setLabel(b, muted ? window.__lcS('callUnmute', 'Unmute') : window.__lcS('callMute', 'Mute'));
          b.setAttribute('aria-pressed', muted ? 'true' : 'false');
        }
        emitMicMuted(muted);
      });
      return;
    }
    if (!localStream) return;
    dbg('toggle: before', audioTrackStates());
    var on = true;
    localStream.getAudioTracks().forEach(function (t) { t.enabled = !t.enabled; on = t.enabled; });
    var muted = !on;
    dbg('toggle: after', audioTrackStates());
    selfMuted = muted;
    if (!muted) clearMutedNudge(); // LC-1196: unmuting resolves the nudge at once
    var btn = q('[data-lc-voice-mute]');
    if (btn) {
      setLabel(btn, on ? window.__lcS('callMute', 'Mute') : window.__lcS('callUnmute', 'Unmute'));
      btn.setAttribute('aria-pressed', muted ? 'true' : 'false'); // LC-402 on/off state
    }
    // LC-402: reflect our own mute on our tile and tell the channel so peers
    // light the mute indicator on our remote tile too.
    applyMute(cfg.selfId, muted);
    wsSend({ type: 'voice_mute', room_id: cfg.roomId, muted: muted });
    emitMicMuted(muted);
  }

  // LC-402: set the mute indicator on a participant's tile (self or remote).
  function applyMute(userId, muted) {
    if (!userId) return;
    var t = grid() && grid().querySelector('[data-lc-voice-tile="' + cssEscape(userId) + '"]');
    if (t) t.setAttribute('data-muted', muted ? 'true' : 'false');
  }

  // LC-1246: a host force-muted (or lifted it on) a participant. For a remote
  // target, enforce the silence this receiver-side (mesh has no server media to
  // stop). For OURSELVES, stop our own mic and lock the unmute until the host
  // lifts it; who muted us is shown in a toast + the tile badge.
  function applyForceMute(uid, on, by) {
    if (!uid) return;
    if (on) forceMuted[uid] = true; else delete forceMuted[uid];
    var t = grid() && grid().querySelector('[data-lc-voice-tile="' + cssEscape(uid) + '"]');
    if (t) { if (on) t.setAttribute('data-force-muted', ''); else t.removeAttribute('data-force-muted'); }
    if (cfg && uid === cfg.selfId) {
      if (on) {
        // Stop our mic while we still can (toggleMute refuses once the lock is
        // on), then lock the unmute. A failure to flip the mic must not skip the
        // lock, so guard it.
        if (!selfMuted) { try { toggleMute(); } catch (e) {} }
        selfForceMuted = true;
        var who = by && by !== 'Someone' ? by : window.__lcS('callAHost', 'A host');
        window.__lcNotify('warn', window.__lcS('callForceMutedBy', '%by% muted you for everyone.').replace('%by%', who));
      } else {
        selfForceMuted = false;
        window.__lcNotify('info', window.__lcS('callForceUnmuted', 'The host let you unmute - unmute when you are ready.'));
      }
      setMuteBtnLock();
    } else {
      applyAudioPrefs(uid); // receiver enforcement: (un)silence their playback
    }
  }
  // LC-1246: a host asked a (self-muted) participant to unmute. Advisory only -
  // never changes the mic. Shown just to the target.
  function applyUnmuteRequest(uid, by) {
    if (!cfg || uid !== cfg.selfId) return;
    var who = by && by !== 'Someone' ? by : window.__lcS('callAHost', 'A host');
    window.__lcNotify('info', window.__lcS('callUnmuteRequested', '%by% asked you to unmute.').replace('%by%', who));
  }
  // LC-1246: while force-muted, our own mute button cannot unmute us. Disable it
  // so the lock is visible + keyboard-safe; toggleMute also refuses as a guard.
  function setMuteBtnLock() {
    var b = q('[data-lc-voice-mute]');
    if (!b) return;
    if (selfForceMuted) { b.setAttribute('disabled', ''); b.setAttribute('data-lc-host-muted', ''); }
    else { b.removeAttribute('disabled'); b.removeAttribute('data-lc-host-muted'); }
  }
  // LC-1246: moderator actions - send the gated frames; the server enforces
  // is_room_moderator and broadcasts the change back, which drives the UI.
  function forceMute(uid) { if (cfg && uid) wsSend({ type: 'voice_force_mute', room_id: cfg.roomId, target_user_id: uid }); }
  function forceUnmute(uid) { if (cfg && uid) wsSend({ type: 'voice_force_unmute', room_id: cfg.roomId, target_user_id: uid }); }
  function askUnmute(uid) { if (cfg && uid) wsSend({ type: 'voice_unmute_request', room_id: cfg.roomId, target_user_id: uid }); }
  // LC-1246: (re)populate a tile's moderator actions from the live state: lift if
  // force-muted, else offer force-mute (plus "ask to unmute" when the target has
  // self-muted). The server re-gates every action, so this is presentation only.
  function renderModActions(uid, container) {
    container.replaceChildren();
    var tile = grid() && grid().querySelector('[data-lc-voice-tile="' + cssEscape(uid) + '"]');
    function act(key, fb, danger, fn, icon) {
      var b = document.createElement('button');
      b.type = 'button';
      b.className = 'lc-voice-audio-mod-btn' + (danger ? ' lc-voice-audio-mod-btn--danger' : '');
      if (icon) b.innerHTML = icon;
      var lbl = document.createElement('span');
      lbl.textContent = window.__lcS(key, fb);
      b.appendChild(lbl);
      b.addEventListener('click', function (e) { e.preventDefault(); fn(uid); });
      container.appendChild(b);
    }
    if (forceMuted[uid]) {
      act('callLetUnmute', 'Let them unmute', false, forceUnmute, ICON_MIC);
    } else {
      act('callMuteForEveryone', 'Mute for everyone', true, forceMute, ICON_MIC_OFF);
      if (tile && tile.getAttribute('data-muted') === 'true') act('callAskUnmute', 'Ask to unmute', false, askUnmute, ICON_QUESTION);
    }
  }

  // LC-1129: a REMOTE peer's screen became active. Log that we are receiving it
  // (once per share), then arm a one-shot blackout check: a few seconds on, if
  // this viewer is decoding no frames, that is the per-viewer black-out fault.
  function screenBlackoutMs() {
    return (window.__lcScreenBlackoutMs != null) ? window.__lcScreenBlackoutMs : SCREEN_BLACKOUT_MS;
  }
  function screenStarted(userId) {
    if (!cfg || userId === cfg.selfId) return;
    var s = screenRx[userId];
    if (s && s.recv) return; // already tracking this share - do not repeat
    // LC-1138: `stage` drives the auto-heal ladder (0 = none yet, 1 = ICE
    // restart tried, 2 = peer-connection rebuild tried); `done` stops the
    // one-shot checks once the share is healthy, recovered, or given up on.
    s = screenRx[userId] = { recv: true, blackoutTimer: 0, stage: 0, done: false };
    voiceDiag('screen: receiving from peer ' + String(userId).slice(0, 8), 'diag');
    s.blackoutTimer = setTimeout(function () { checkScreenBlackout(userId); }, screenBlackoutMs());
  }
  // LC-1138: is this peer's screen tile currently rendering no frames? Mirrors
  // the original LC-1129 test: zero decoded dimensions, or no live/unmuted
  // video track backing the tile.
  function screenTileBlack(userId) {
    var v = tileVideo(userId);
    if (!v) return false; // tile gone (peer left / share stopped): not a fault
    // Decoding real frames (non-zero dimensions) is the ground truth for "not
    // black"; a wedged media path leaves videoWidth/Height at 0.
    return !(v.videoWidth > 0 && v.videoHeight > 0);
  }
  // LC-1138: inbound-video frame counters + selected ICE route for a peer, so a
  // blackout row says WHY (e.g. "frames 0/0 via host"), not just "no frames".
  // Resolves to null if stats are unavailable.
  // LC-1154: the screen-blackout "why" now rides the shared summarizeStats, so
  // it reports decoded/received frames, bytes arriving, the decoded dimensions
  // and the local/remote route instead of a bare "frames ?/?".
  function screenRxStats(userId) {
    var p = peers[userId];
    if (!p || !p.pc || !p.pc.getStats) return Promise.resolve(null);
    return p.pc.getStats().then(function (stats) {
      return summarizeStats(stats);
    }).catch(function () { return null; });
  }
  function screenStatsLabel(st) {
    return framesLabel(st);
  }
  function checkScreenBlackout(userId) {
    var s = screenRx[userId];
    if (!s || s.done) return;
    s.blackoutTimer = 0;
    if (!tileVideo(userId)) { s.done = true; return; } // tile gone
    if (!screenTileBlack(userId)) {
      // Frames are flowing. If this followed a recovery attempt, say so.
      if (s.stage > 0) {
        voiceDiag('screen recovered: peer ' + String(userId).slice(0, 8) + ' after recovery', 'diag');
      }
      s.done = true;
      return;
    }
    // Still black. Capture why, then climb the recovery ladder.
    screenRxStats(userId).then(function (st) {
      if (!s || s.done || !screenRx[userId]) return;
      var why = screenStatsLabel(st);
      var short = String(userId).slice(0, 8);
      // The auto-heal ladder is mesh-only: it acts on a peer RTCPeerConnection.
      // The SFU path (no peers[] entry) owns its own media in huddle_sfu.js, so
      // there we keep the original LC-1129 behavior - one enriched blackout row,
      // no recovery.
      var canRecover = !sfu && peers[userId] && peers[userId].pc;
      if (!canRecover) {
        voiceDiag('screen blackout: peer ' + short + ' (no frames)', 'error');
        s.done = true;
        return;
      }
      if (s.stage === 0) {
        s.stage = 1;
        voiceDiag('screen blackout: peer ' + short + ' (no frames; ' + why + ') - recovering via ICE restart', 'error');
        restartPeerIce(userId);
        s.blackoutTimer = setTimeout(function () { checkScreenBlackout(userId); }, SCREEN_RECOVER_WAIT_MS);
      } else if (s.stage === 1) {
        s.stage = 2;
        voiceDiag('screen blackout: peer ' + short + ' (still black; ' + why + ') - rebuilding peer connection', 'error');
        recoverScreenRebuild(userId);
        s.blackoutTimer = setTimeout(function () { checkScreenBlackout(userId); }, SCREEN_RECOVER_WAIT_MS);
      } else {
        voiceDiag('screen blackout: peer ' + short + ' persists after recovery (' + why + ')', 'error');
        s.done = true;
        window.__lcNotify('err', window.__lcS('callScreenBlackout',
          "A shared screen is black for you. Leave and rejoin the call to fix it."));
      }
    });
  }
  // LC-1154: how long to let a 'failed' connection settle before auto-restarting
  // ICE. The mesh flaps 'failed' transiently when a participant leaves, so a
  // brief wait avoids restarting a connection that would recover on its own.
  var ICE_RECOVER_DELAY_MS = 2500;
  // LC-1154: pure - should this side auto-restart ICE for a peer right now? Only
  // when the connection is 'failed', this side is the OFFERER (impolite, so the
  // pair does not both restart and glare), and we have not already tried for
  // this failure edge. Exported for unit testing.
  function shouldAutoIceRestart(polite, tried, state) {
    return state === 'failed' && !polite && !tried;
  }
  // LC-1138 / LC-1154: restart ICE on one peer connection. Re-gathers candidates
  // and renegotiates through the existing offer/answer relay (no new signal),
  // which clears a wedged media path (e.g. a dead host-candidate pair). Used by
  // the screen-blackout ladder (stage 1) and by the connection-failed
  // auto-recovery, which is why it is peer-generic rather than screen-specific.
  function restartPeerIce(userId) {
    var p = peers[userId];
    if (!p || !p.pc) return;
    p.diagRoute = false; // let the recovered route re-report
    try {
      if (typeof p.pc.restartIce === 'function') {
        p.pc.restartIce(); // -> onnegotiationneeded -> fresh offer
        return;
      }
    } catch (e) { /* fall through to the explicit offer */ }
    // Older engines without restartIce(): force an ICE-restart offer directly.
    try {
      p.makingOffer = true;
      p.pc.createOffer({ iceRestart: true })
        .then(function (o) { return p.pc.setLocalDescription(o); })
        .then(function () { voiceSend('offer', userId, JSON.stringify(p.pc.localDescription)); })
        .catch(function (e) { console.warn('voice: ICE restart failed', e); })
        .finally(function () { p.makingOffer = false; });
    } catch (e) { console.warn('voice: ICE restart threw', e); }
  }
  // LC-1138: stage 2 - rebuild just this one peer connection (the scoped
  // equivalent of a page reload for this pair). We tell the sharer to reset the
  // same peer via a `renegotiate` signal, then both sides tear down and rebuild
  // their RTCPeerConnection with deterministic roles (the viewer offers), while
  // KEEPING the tile. The sharer re-adds its screen track on the fresh offer, so
  // the media path starts over with new ICE.
  function recoverScreenRebuild(userId) {
    if (!peers[userId]) return;
    voiceSend('renegotiate', userId, null);
    resetPeerConnection(userId, true); // viewer initiates -> offerer
  }
  function clearScreenRx(userId) {
    var s = screenRx[userId];
    if (!s) return;
    if (s.blackoutTimer) { clearTimeout(s.blackoutTimer); s.blackoutTimer = 0; }
    delete screenRx[userId];
  }

  // LC-408: pin/unpin a participant's tile as the screen-share stage (the CSS
  // `:has([data-screen])` grid rule reshapes the layout when any tile is set).
  function applyScreen(userId, sharing) {
    if (!userId) return;
    var t = grid() && grid().querySelector('[data-lc-voice-tile="' + cssEscape(userId) + '"]');
    if (!t) return;
    if (sharing) t.setAttribute('data-screen', 'true');
    else t.removeAttribute('data-screen');
    // LC-1193: the sharer is the auto-staged tile, so a sharing change moves the
    // big tile - re-sync so [data-lc-staged] and the Expand/Shrink buttons follow.
    syncStage();
    // LC-1129: receiver diagnostics, only for a REMOTE peer's share.
    if (cfg && userId !== cfg.selfId) {
      if (sharing) {
        screenStarted(userId);
      } else {
        clearScreenRx(userId); // share stopped: drop the armed blackout check
        // LC-1172: a screen-only stop swaps the sender's video to null
        // (replaceTrack), which some browsers leave as a live-but-frozen track
        // on the receiver - so bindRemoteVideo keeps rendering the last screen
        // frame and the tile stays frozen. The voice_screen=false signal is the
        // authoritative "stopped" cue, so drop the video from the tile now (keep
        // audio); the avatar shows. If the peer swapped back to a camera, that
        // is a fresh track whose ontrack/onunmute re-binds and re-shows it.
        var v = tileVideo(userId);
        if (v && v.srcObject && v.srcObject.getAudioTracks && typeof MediaStream !== 'undefined') {
          v.srcObject = new MediaStream(v.srcObject.getAudioTracks());
          if (window.LetsChatDevices && window.LetsChatDevices.applySpeaker) {
            window.LetsChatDevices.applySpeaker(v);
          }
        }
        // Always re-evaluate the tile (an ended/muted track reverts to audio);
        // the rebind above additionally drops a live-but-frozen screen track.
        updateTileMedia(userId);
      }
    }
  }
  // Mark our own tile and tell the channel so peers pin our share too.
  function announceScreen(sharing) {
    var was = selfSharing;
    selfSharing = !!sharing;
    applyScreen(cfg.selfId, selfSharing);
    wsSend({ type: 'voice_screen', room_id: cfg.roomId, sharing: selfSharing });
    // LC-1129: one line per transition, as the sharer.
    if (selfSharing && !was) voiceDiag('screen: started sharing', 'diag');
    else if (!selfSharing && was) voiceDiag('screen: stopped sharing', 'diag');
  }

  function setCameraBtn() {
    var btn = q('[data-lc-voice-camera]');
    if (!btn) return;
    var on = sfu ? sfuCamOn : hasLocalCamera();
    setLabel(btn, on ? window.__lcS('callStopVideo', 'Stop video') : window.__lcS('callStartVideo', 'Start video'));
    btn.setAttribute('aria-pressed', on ? 'true' : 'false'); // LC-402 on/off state
    // While the screen-share track owns the video sender on every peer,
    // toggling the camera would race for the same outgoing slot.
    if (isSharingScreen()) btn.setAttribute('disabled', '');
    else btn.removeAttribute('disabled');
  }
  function setScreenBtn() {
    var btn = q('[data-lc-voice-screen]');
    if (!btn) return;
    var on = sfu ? selfSharing : isSharingScreen();
    setLabel(btn, on ? window.__lcS('callStopSharing', 'Stop sharing') : window.__lcS('callShareScreen', 'Share screen'));
    btn.setAttribute('aria-pressed', on ? 'true' : 'false'); // LC-402 on/off state
    // LC-1226: the "Change source" control shows only while a share is live, and
    // only where the native picker exists (so it never appears on a webview with
    // no getDisplayMedia - which also cannot start a share in the first place).
    var sw = q('[data-lc-voice-screen-switch]');
    if (sw) toggle(sw, on && !!(navigator.mediaDevices && navigator.mediaDevices.getDisplayMedia));
  }

  // Camera on/off mid-call: acquire or release the video track and add it to
  // (or remove it from) every peer connection, which renegotiates each.
  function toggleCamera() {
    if (sfu) {
      window.LetsChatHuddleSfu.toggleCamera().then(function (on) {
        sfuCamOn = on;
        setCameraBtn();
      });
      return;
    }
    if (!joined || !localStream) return;
    if (isSharingScreen()) return;  // setCameraBtn disables the control; guard the dispatch path too.
    var existing = localStream.getVideoTracks()[0];
    if (existing) {
      Object.keys(peers).forEach(function (uid) {
        var pc = peers[uid].pc;
        if (!pc) return;
        var sender = pc.getSenders().find(function (s) { return s.track === existing; });
        if (sender) pc.removeTrack(sender);
      });
      // LC-1165: on desktop keep the device open and reuse it on re-enable
      // (WKWebView cannot re-acquire a camera after stop()); in a browser stop
      // it so the camera light goes out.
      if (isDesktopShell()) {
        heldCameraTrack = existing;
      } else {
        existing.stop();
      }
      localStream.removeTrack(existing);
      var sv = tileVideo(cfg.selfId);
      // Re-assign (null first) so the <video> re-renders with the changed
      // track set - assigning the same stream object can be a no-op.
      if (sv) { sv.srcObject = null; sv.srcObject = localStream; }
      updateTileMedia(cfg.selfId);
      setCameraBtn();
    } else if (heldCameraTrack && heldCameraTrack.readyState === 'live') {
      // LC-1165 (desktop): reuse the camera kept open on the last toggle-off,
      // so re-enabling never calls getUserMedia again (which WKWebView rejects).
      var held = heldCameraTrack;
      heldCameraTrack = null;
      localStream.addTrack(held);
      Object.keys(peers).forEach(function (uid) {
        if (peers[uid].pc) peers[uid].pc.addTrack(held, localStream);
      });
      var svh = tileVideo(cfg.selfId);
      if (svh) { svh.srcObject = null; svh.srcObject = localStream; }
      updateTileMedia(cfg.selfId);
      setCameraBtn();
    } else {
      getCamera().then(function (vstream) {
        var vtrack = vstream.getVideoTracks()[0];
        if (!vtrack) return;
        if (!joined || !localStream) { try { vtrack.stop(); } catch (e) {} return; }
        localStream.addTrack(vtrack);
        Object.keys(peers).forEach(function (uid) {
          if (peers[uid].pc) peers[uid].pc.addTrack(vtrack, localStream);
        });
        var sv = tileVideo(cfg.selfId);
        // Re-assign (null first) so the <video> re-renders with the changed
        // track set - assigning the same stream object can be a no-op.
        if (sv) { sv.srcObject = null; sv.srcObject = localStream; }
        updateTileMedia(cfg.selfId);
        setCameraBtn();
      }).catch(function () { window.__lcNotify('err', window.__lcS('callNoCamera', 'Could not access your camera.')); });
    }
  }

  // Find the sender on one peer connection that transports our outgoing
  // video track (camera or screen). Walks transceivers because removeTrack
  // leaves the sender in place with a null track, and we still want to
  // reuse that slot.
  function findVideoSenderOn(pc) {
    if (!pc || !pc.getTransceivers) return null;
    var ts = pc.getTransceivers();
    for (var i = 0; i < ts.length; i++) {
      var t = ts[i];
      if (t.receiver && t.receiver.track && t.receiver.track.kind === 'video') {
        return t.sender;
      }
      if (t.sender && t.sender.track && t.sender.track.kind === 'video') {
        return t.sender;
      }
    }
    return null;
  }

  // Swap one peer's outgoing video track to `track`. Prefer replaceTrack to
  // avoid renegotiation; fall back to removeTrack + addTrack so the peer
  // actually receives the new track when the browser rejects the swap
  // (codec/parameter mismatch is the common case for getDisplayMedia).
  // When `track` is null and no sender exists yet, this is a no-op.
  function swapPeerVideo(pc, track) {
    if (!pc) return Promise.resolve();
    var sender = findVideoSenderOn(pc);
    if (sender && sender.track) {
      return sender.replaceTrack(track).catch(function (e) {
        console.warn('voice: replaceTrack failed, falling back to addTrack', e);
        try { pc.removeTrack(sender); } catch (ee) {}
        if (track) {
          try { pc.addTrack(track, localStream); } catch (ee) {}
        }
      });
    }
    if (sender && !sender.track && track) {
      return sender.replaceTrack(track).catch(function (e) {
        console.warn('voice: replaceTrack on idle sender failed', e);
        try { pc.addTrack(track, localStream); } catch (ee) {}
      });
    }
    if (track) {
      try { pc.addTrack(track, localStream); } catch (e) {
        console.warn('voice: addTrack failed', e);
      }
    }
    return Promise.resolve();
  }

  // Acquire screen capture and route it to every peer.
  function toggleScreen() {
    // LC-1166: screen capture needs getDisplayMedia, which the macOS <= 12
    // desktop webview does not expose at all (Apple added it to WKWebView in
    // macOS 13). Starting a share there used to fail with no response - the SFU
    // path swallowed the LiveKit error, and the mesh path toasted but logged
    // nothing. Guard both engines up front (only when STARTING; a stop needs no
    // capture): respond with a clear, desktop-aware message AND a voice-log entry.
    if (!selfSharing && (!navigator.mediaDevices || !navigator.mediaDevices.getDisplayMedia)) {
      var onDesktop = isDesktopShell();
      window.__lcNotify('err', onDesktop
        ? window.__lcS('callNoScreenshareDesktop', 'Screen sharing is not available in the desktop app on this version of macOS (it needs macOS 13 or newer). Open Let’s Chat in a web browser to share your screen.')
        : window.__lcS('callNoScreenshare', 'Screen sharing is not supported by your browser.'));
      voiceDiag('screen: getDisplayMedia unavailable' + (onDesktop ? ' (desktop webview; needs macOS 13+)' : ''), 'error');
      return;
    }
    if (sfu) {
      window.LetsChatHuddleSfu.toggleScreen().then(function (on) {
        // LC-853: announce over the WS too, not only the LiveKit track. Peers
        // pin the tile from this signal (the mesh path always did), and the
        // server tracks the room's sharer from it to route remote-control
        // requests. announceScreen also sets selfSharing.
        announceScreen(on);
        setScreenBtn();
      }).catch(function (e) {
        // LC-1166: a real SFU screen-share failure (not a user-cancel - those are
        // swallowed in huddle_sfu) used to vanish silently. Surface it the way the
        // mesh path does (LC-1173), so e.g. a Linux user missing GStreamer/PipeWire
        // sees why. The shared callScreenshareFailed string carries the Linux hint.
        var name = e && e.name ? e.name : 'error';
        console.warn('voice: SFU screen share failed', e);
        voiceDiag('screen share failed: ' + name, 'error');
        window.__lcNotify('err', window.__lcS('callScreenshareFailed', 'Screen sharing failed (%error%).').replace('%error%', name));
      });
      return;
    }
    if (!joined || !localStream) return;
    if (isSharingScreen()) { endScreenShare(); return; }
    navigator.mediaDevices.getDisplayMedia({ video: true, audio: false }).then(function (dstream) {
      var dtrack = dstream.getVideoTracks()[0];
      if (!dtrack) return;
      if (!joined || !localStream) { try { dtrack.stop(); } catch (e) {} return; }
      // Hint the encoder that this is mostly static content with sharp
      // edges; browsers that honor this bias toward higher resolution /
      // lower frame rate, which is what screen content actually wants.
      try { dtrack.contentHint = 'detail'; } catch (e) {}
      var camera = localStream.getVideoTracks()[0];
      restoreCameraAfterShare = !!camera;
      // Stamp the screen-share state before the async swaps so any peer
      // added during the renegotiation window (addLocalTracks() observes
      // screenTrack and localStream) also picks up the screen track.
      localStream.addTrack(dtrack);
      screenTrack = dtrack;
      // User clicks "Stop sharing" in the browser chrome -> end the share.
      dtrack.onended = function () { endScreenShare(); };
      var sv = tileVideo(cfg.selfId);
      if (sv) { sv.srcObject = null; sv.srcObject = localStream; }
      updateTileMedia(cfg.selfId);
      setCameraBtn();
      setScreenBtn();
      announceScreen(true); // LC-408: pin our tile + tell peers
      // Swap every existing peer's outgoing video slot to the screen track
      // while the camera is still alive (replaceTrack must not race a stop).
      // After all peers settle, drop the camera.
      var swaps = Object.keys(peers).map(function (uid) {
        return swapPeerVideo(peers[uid].pc, dtrack);
      });
      Promise.all(swaps).then(function () {
        if (camera) {
          try { camera.stop(); } catch (e) {}
          try { localStream.removeTrack(camera); } catch (e) {}
        }
        // LC-818: re-bind the self tile now that the camera is gone. The
        // re-bind above ran while the camera was still the stream's FIRST
        // video track - the one a <video> renders - so the sharer's own tile
        // froze on the last camera frame instead of showing the share.
        if (!localStream) return;
        var sv2 = tileVideo(cfg.selfId);
        if (sv2) { sv2.srcObject = null; sv2.srcObject = localStream; }
        updateTileMedia(cfg.selfId);
      });
    }).catch(function (e) {
      // User-cancel from the picker lands here too; nothing to undo. Only a real
      // failure (not the user dismissing the picker) is a fault worth logging.
      var name = e && e.name ? e.name : 'error';
      if (name !== 'NotAllowedError' && name !== 'AbortError') {
        console.warn('voice: getDisplayMedia failed', e);
        voiceDiag('getDisplayMedia failed: ' + name); // LC-1114
        // LC-1173: a silent failure left Linux users with no clue (missing GStreamer/PipeWire).
        window.__lcNotify('err', window.__lcS('callScreenshareFailed', 'Screen sharing failed (%error%).').replace('%error%', name));
      }
    });
  }

  // LC-1226: change what's being shared mid-share without stopping. Re-invokes
  // the native OS/webview picker and swaps the shared track via replaceTrack, so
  // viewers see the new source without the share dropping. Screen track ONLY: the
  // camera is never touched here, so this never hits the WKWebView
  // camera-reacquire bug (LC-1165). The old track is stopped only AFTER the swaps
  // settle, reusing toggleScreen's ordering so no black frame is sent. The picker
  // offers whatever the environment has (screen/window, plus a tab in a Chromium
  // browser; screen/window only in the native webviews) - we never render our own
  // source list, so we never promise a source the environment cannot capture.
  function switchScreenSource() {
    // Gate identically to starting a share: no getDisplayMedia -> nothing to pick
    // (e.g. the macOS <=12 desktop webview, LC-1166 - which cannot share at all).
    if (!navigator.mediaDevices || !navigator.mediaDevices.getDisplayMedia) {
      var onDesktop = isDesktopShell();
      window.__lcNotify('err', onDesktop
        ? window.__lcS('callNoScreenshareDesktop', 'Screen sharing is not available in the desktop app on this version of macOS (it needs macOS 13 or newer). Open Let’s Chat in a web browser to share your screen.')
        : window.__lcS('callNoScreenshare', 'Screen sharing is not supported by your browser.'));
      return;
    }
    if (sfu) {
      if (!selfSharing) return;
      window.LetsChatHuddleSfu.switchScreen().then(function () {
        setScreenBtn();
        voiceDiag('screen: switched source', 'diag');
      }).catch(function (e) {
        var name = e && e.name ? e.name : 'error';
        console.warn('voice: SFU switch screen failed', e);
        voiceDiag('switch screen failed: ' + name, 'error');
        window.__lcNotify('err', window.__lcS('callScreenshareFailed', 'Screen sharing failed (%error%).').replace('%error%', name));
      });
      return;
    }
    if (!joined || !localStream || !isSharingScreen()) return;
    var oldTrack = screenTrack;
    navigator.mediaDevices.getDisplayMedia({ video: true, audio: false }).then(function (dstream) {
      var dtrack = dstream.getVideoTracks()[0];
      if (!dtrack) return;
      // Share ended while the picker was open: discard the new pick, change nothing.
      if (!joined || !localStream || !isSharingScreen()) { try { dtrack.stop(); } catch (e) {} return; }
      try { dtrack.contentHint = 'detail'; } catch (e) {}
      // Detach the OLD track's auto-end handler first, so stopping it below is not
      // read as the user clicking the browser's "Stop sharing".
      if (oldTrack) oldTrack.onended = null;
      localStream.addTrack(dtrack);
      screenTrack = dtrack;
      dtrack.onended = function () { endScreenShare(); };
      var sv = tileVideo(cfg.selfId);
      if (sv) { sv.srcObject = null; sv.srcObject = localStream; }
      updateTileMedia(cfg.selfId);
      // Swap every peer's outgoing video slot to the new track (replaceTrack, no
      // renegotiation) while the old track is still live, then drop the old one.
      var swaps = Object.keys(peers).map(function (uid) {
        return swapPeerVideo(peers[uid].pc, dtrack);
      });
      Promise.all(swaps).then(function () {
        if (oldTrack) {
          try { oldTrack.stop(); } catch (e) {}
          try { if (localStream) localStream.removeTrack(oldTrack); } catch (e) {}
        }
        if (!localStream) return;
        var sv2 = tileVideo(cfg.selfId);
        if (sv2) { sv2.srcObject = null; sv2.srcObject = localStream; }
        updateTileMedia(cfg.selfId);
      });
      voiceDiag('screen: switched source', 'diag');
    }).catch(function (e) {
      // User-cancel from the picker: keep the current share unchanged.
      var name = e && e.name ? e.name : 'error';
      if (name !== 'NotAllowedError' && name !== 'AbortError') {
        console.warn('voice: switch getDisplayMedia failed', e);
        voiceDiag('switch screen failed: ' + name, 'error');
        window.__lcNotify('err', window.__lcS('callScreenshareFailed', 'Screen sharing failed (%error%).').replace('%error%', name));
      }
    });
  }

  function stopScreen() {
    if (screenTrack) {
      screenTrack.onended = null;
      try { screenTrack.stop(); } catch (e) {}
      screenTrack = null;
    }
    restoreCameraAfterShare = false;
  }

  // Drop the screen track from every peer. If the camera was on when sharing
  // started, re-acquire it and swap it back in; otherwise leave the senders
  // with null tracks so each peer's tile drops back to the avatar.
  function endScreenShare() {
    if (!isSharingScreen()) return;
    announceScreen(false); // LC-408: unpin our tile + tell peers
    var oldScreen = screenTrack;
    var wantCamera = restoreCameraAfterShare;
    // Remove the screen track from localStream first so the self tile reflects
    // reality immediately even if camera re-acquisition takes a moment.
    try { localStream.removeTrack(oldScreen); } catch (e) {}
    stopScreen();
    var sv = tileVideo(cfg.selfId);
    if (sv) { sv.srcObject = null; sv.srcObject = localStream; }
    updateTileMedia(cfg.selfId);

    function swapAllTo(track) {
      var swaps = Object.keys(peers).map(function (uid) {
        return swapPeerVideo(peers[uid].pc, track);
      });
      return Promise.all(swaps);
    }

    if (wantCamera) {
      getCamera().then(function (vstream) {
        var vtrack = vstream.getVideoTracks()[0];
        if (!vtrack) return swapAllTo(null);
        if (!joined || !localStream) { try { vtrack.stop(); } catch (e) {} return; }
        localStream.addTrack(vtrack);
        return swapAllTo(vtrack).then(function () {
          var sv2 = tileVideo(cfg.selfId);
          if (sv2) { sv2.srcObject = null; sv2.srcObject = localStream; }
          updateTileMedia(cfg.selfId);
        });
      }).catch(function () {
        // Camera unavailable on the way back: leave senders empty.
        swapAllTo(null);
      }).finally(function () {
        setCameraBtn();
        setScreenBtn();
      });
    } else {
      swapAllTo(null).finally(function () {
        setCameraBtn();
        setScreenBtn();
      });
    }
  }

  // ---- inbound dispatch ---------------------------------------------
  function handleEvent(node) {
    if (!cfg) return;
    var roomId = node.getAttribute('data-room-id');
    if (String(cfg.roomId) !== String(roomId)) return; // not this channel
    var kind = node.getAttribute('data-kind');
    var userId = node.getAttribute('data-user-id');
    var username = node.getAttribute('data-username') || 'Someone';
    var payload = node.getAttribute('data-payload');

    if (kind === 'roster') {
      if (!joined) return;
      var list;
      try { list = JSON.parse(node.getAttribute('data-peers') || '[]'); } catch (e) { list = []; }
      // Rebuild the participants map from the authoritative server roster
      // plus ourselves; the preview will reflect this once we leave.
      participants = {};
      participants[cfg.selfId] = cfg.selfName;
      list.forEach(function (pair) {
        participants[pair[0]] = pair[1];
        // LC-784: pair[2] is the peer's avatar version (roster tuples became
        // triples). Record it before addPeer -> createTile builds the URL.
        if (pair[2]) avatarVersions[pair[0]] = pair[2];
        // We are the newest joiner: offer to everyone already here.
        addPeer(pair[0], pair[1], true);
      });
      renderPreview();
      return;
    }
    if (kind === 'joined') {
      // Track the new participant for the preview regardless of whether we
      // are joined to the call ourselves.
      if (userId) participants[userId] = username;
      // LC-784: record their avatar version before addPeer/createTile below.
      var joinedVersion = node.getAttribute('data-avatar-version');
      if (userId && joinedVersion) avatarVersions[userId] = joinedVersion;
      renderPreview();
      // Someone joined after us; they will offer, we answer. Skip when the
      // event is about us (we already created our own tile in join()).
      if (joined && userId !== cfg.selfId) {
        // LC-1063: a short cue when a REMOTE participant joins while we are in
        // the call. Never for our own join (guarded above) and never during the
        // initial roster rebuild (that path returns before here).
        if (window.LetsChatSfx) window.LetsChatSfx.playJoin();
        addPeer(userId, username, false);
        // LC-402/408: a fresh joiner has no record of our current mic / screen
        // state, so re-announce whatever is active (broadcast reaches them too).
        if (selfMuted) wsSend({ type: 'voice_mute', room_id: cfg.roomId, muted: true });
        if (selfSharing) wsSend({ type: 'voice_screen', room_id: cfg.roomId, sharing: true });
      }
      return;
    }
    if (kind === 'left') {
      if (userId) delete participants[userId];
      renderPreview();
      // LC-1063: distinct falling cue when a remote participant leaves, only
      // while we are in the call and never for our own departure echo.
      if (joined && userId && userId !== cfg.selfId && window.LetsChatSfx) window.LetsChatSfx.playLeave();
      removePeer(userId);
      return;
    }
    if (kind === 'mute') { // LC-402: a peer toggled their mic
      applyMute(userId, payload === '1');
      return;
    }
    if (kind === 'screen') { // LC-408: a peer started/stopped screen-sharing
      applyScreen(userId, payload === '1');
      // LC-1110: re-DERIVE the peer's bound stream here, not just toggle the
      // camera-vs-avatar display. On start, the screen track can arrive via a
      // renegotiation whose ontrack we already drained, so the tile never picks
      // it up and stays blank (bug C); on stop, the peer drops the screen track
      // and re-deriving reverts the frozen frame even if the track's own
      // onmute/onremovetrack was missed (bug D). bindRemoteVideo is idempotent
      // (LC-818) and ends in updateTileMedia, so it is strictly more thorough
      // than the previous updateTileMedia-only call and cannot re-bind in the
      // steady state.
      // LC-610: never do this for our OWN echo. The self tile's video is owned
      // by the local media path (on SFU by huddle_sfu setHasVideo, with a null
      // localStream), so recomputing here reads that null stream and hides a
      // live screen share (the black-out bug); gate on identity directly since
      // the `sfu` flag is unreliable in this bus echo.
      if (!(cfg && userId === cfg.selfId)) {
        if (payload === '1') {
          // LC-1110: on START, re-derive the mesh peer's bound stream so a screen
          // track that arrived on a renegotiation whose ontrack we already drained
          // still shows (bug C). bindRemoteVideo ends in updateTileMedia.
          bindRemoteVideo(userId);
        } else {
          // LC-1155: on STOP, do NOT re-derive. applyScreen() has already cleared
          // this tile (LC-1172 force-clear). Re-deriving here would re-pick the
          // peer's still-live-but-frozen screen track from remoteStream - the mesh
          // keeps the SAME track object through a replaceTrack(null) stop, so the
          // track is often live (and, on some engines, not even muted), and
          // bindRemoteVideo would re-add that frozen frame, undoing the clear. This
          // was the mesh-only freeze (SFU has no peers[] entry, so bindRemoteVideo
          // was already a no-op there, which is why LC-1172 looked fixed on SFU). A
          // camera the peer swaps back in returns via the track's own onunmute ->
          // bindRemoteVideo. updateTileMedia keeps SFU tiles covered.
          updateTileMedia(userId);
        }
      }
      return;
    }
    if (!joined) return;
    if (kind === 'reaction') { // LC-825: an ephemeral floating reaction
      // Name via the roster (the same resolution the tiles use), falling back
      // to the display label the frame carries - never the raw id.
      var reactName = participants[userId] || username;
      if (window.LetsChatCallReactions) window.LetsChatCallReactions.receive(root, userId, reactName, payload || '');
      return;
    }
    if (kind === 'hand') { // LC-1232: a participant raised/lowered their hand
      applyHand(userId, payload === '1');
      return;
    }
    if (kind === 'forcemute') { // LC-1246: host force-muted/unmuted a participant
      applyForceMute(userId, payload === '1', username);
      return;
    }
    if (kind === 'unmuterequest') { // LC-1246: host asked a participant to unmute
      applyUnmuteRequest(userId, username);
      return;
    }
    if (kind === 'offer') onOffer(userId, username, payload);
    else if (kind === 'answer') onAnswer(userId, payload);
    else if (kind === 'ice') onIce(userId, payload);
    else if (kind === 'renegotiate') onRenegotiate(userId, username); // LC-1138
  }

  // LC-616: the drain loop is shared with call.js (rtc_common.js).
  function watchBus() {
    window.LetsChatRtc.watchBus('lc-voice-bus', 'data-lc-voice-event', handleEvent);
  }

  // ---- wiring --------------------------------------------------------
  function bindRoot(el) {
    if (el === root) return;
    if (joined) leave(); // navigated to a different voice page
    root = el;
    cfg = {
      roomId: parseInt(el.getAttribute('data-room-id'), 10),
      selfId: el.getAttribute('data-self-id'),
      selfName: el.getAttribute('data-self-name') || 'You',
      selfVersion: el.getAttribute('data-self-version') || '', // LC-784
      iceServers: el.getAttribute('data-ice-servers') || '[]',
      // LC-610: the server sets this from `livekit::available()`. Absent (an
      // enclave voice channel page, or an older render) reads as mesh.
      sfu: el.getAttribute('data-lc-huddle-sfu') === '1',
      // LC-1232: whether THIS viewer may lower other people's hands. Server sets
      // it from is_room_moderator (the same gate the lower frames enforce), so a
      // non-moderator never sees the lower controls. The server rejects the frame
      // regardless, so this is UX only.
      canModerate: el.getAttribute('data-lc-can-manage') === '1',
    };
    joined = false;
    if (cfg.selfId && cfg.selfVersion) avatarVersions[cfg.selfId] = cfg.selfVersion; // LC-784
    seedParticipantsFromDom();
    applyHuddleVisibility(); // LC-493: reveal the bar if a huddle is already live
    // LC-931: a genuinely new dock (not a pop-out/float reparent, which keeps
    // the same node) - point huddle_control.js's captured root at it too.
    if (window.LetsChatHuddleControl) window.LetsChatHuddleControl.bindRoot(el);
  }

  function scan() {
    var el = document.querySelector('[data-lc-voice-root]');
    // LC-823: while the huddle is popped out its root lives outside #main (in a
    // pop-out window or a floating panel), so a page swap must not read the
    // page's own dock as "a different voice page" and leave. Keep the live
    // binding; the controller dresses the page's dock instead (a bring-back
    // placeholder for this room, a busy note for another).
    var pop = window.LetsChatHuddlePopout;
    if (pop && pop.isPopped() && root && joined) {
      if (el && el !== root) pop.adoptPageDock(el);
      return;
    }
    // LC-870/LC-1199: a swap landed on a fresh voice dock while a call is live.
    // The fresh dock is a NEW element even when it is the SAME room re-rendered -
    // a boosted navigation back to the voice channel you are already in - so
    // without this, bindRoot() below sees `el !== root` and LEAVES, ending the
    // call (LC-1199: "clicking the voice room I'm already in kicks me out of the
    // meeting"). Preserve the call instead: float the live dock out of #main and
    // hand the fresh dock to the controller, which brings it back as a "pop out"
    // placeholder for the SAME room (LC-1199) or a "you are in a call in another
    // room" busy note for a DIFFERENT one (LC-870; one session per tab). Fall
    // through to bindRoot only if the float did not take (a live mic with no UI
    // is how people stay accidentally unmuted).
    if (el && root && joined && el !== root) {
      if (pop && pop.floatOut) {
        pop.floatOut(root);
        if (pop.isPopped()) { pop.adoptPageDock(el); return; }
      }
    }
    if (el) {
      bindRoot(el);
    } else if (root) {
      // LC-832: the swap left no dock in the page. Lift the LIVE one out instead
      // of ending the call: floatOut() re-parents it outside #main with the media
      // session and every element reference intact, and the popped branch above
      // owns it from the next scan on. Fall through to leave() if that did not
      // take - a live mic with no UI is how people stay accidentally unmuted.
      if (joined && pop && pop.floatOut) {
        pop.floatOut(root);
        if (pop.isPopped()) return;
      }
      if (joined) leave();
      root = null;
      cfg = null;
      if (window.LetsChatHuddleControl) window.LetsChatHuddleControl.bindRoot(null);
    }
  }

  // LC-823: after leaving, hand the dock back from the pop-out. The controller
  // re-docks it into this room's placeholder when we are on that page, else
  // drops the element; either way rebind from the page so a later Join targets
  // the room being viewed, not the detached old root.
  // LC-832: isPopped() covers the floated dock too, so every leave (the Leave
  // button, a different call, call.js accepting a 1:1 DM) takes the auto-floated
  // panel down with it rather than orphaning it over the next page.
  function releasePopout() {
    var pop = window.LetsChatHuddlePopout;
    if (!pop || !pop.isPopped()) return;
    pop.release();
    root = null;
    cfg = null;
    scan();
  }

  // LC-616: delegated control-bar dispatch via the shared binder (rtc_common.js).
  window.LetsChatRtc.bindControls({
    '[data-lc-voice-join]': function () { join(); },
    '[data-lc-voice-leave]': function () { leave(); },
    '[data-lc-voice-mute]': function () { toggleMute(); },
    '[data-lc-voice-camera]': function () { toggleCamera(); },
    '[data-lc-voice-screen]': function () { toggleScreen(); },
    '[data-lc-voice-screen-switch]': function () { switchScreenSource(); },
    // LC-1232: raise-hand toggle, the hands-queue popover, and the moderator
    // lower controls. All delegated, so they work in the pop-out dock too.
    '[data-lc-voice-hand]': function () { toggleHand(); },
    '[data-lc-hands-indicator]': function () { toggleHandsPopover(); },
    '[data-lc-hand-lower]': function (el) { lowerHand(el.getAttribute('data-uid')); },
    '[data-lc-hands-lower-all]': function () { lowerAllHands(); },
  });

  function onReady(fn) {
    if (document.readyState !== 'loading') fn();
    else document.addEventListener('DOMContentLoaded', fn);
  }
  // LC-611: the huddle ring's Join link lands here as /room/{id}?huddle=1.
  // Auto-joining makes Join genuinely one click from wherever the ring was
  // shown, rather than dropping the user on the room to find the huddle bar.
  // Guarded on the bound root's own id so a stale or hand-edited query string
  // cannot join a different room than the one being viewed, and the param is
  // stripped so a refresh (or a shared URL) does not silently re-join.
  function autoJoinFromQuery() {
    if (!root || !cfg || joined) return;
    var params = new URLSearchParams(window.location.search);
    if (params.get('huddle') !== '1') return;
    params.delete('huddle');
    var qs = params.toString();
    try {
      window.history.replaceState({}, '',
        window.location.pathname + (qs ? '?' + qs : '') + window.location.hash);
    } catch (e) {}
    join();
  }

  onReady(function () {
    watchBus();
    scan();
    autoJoinFromQuery();
    document.body.addEventListener('htmx:afterSettle', scan);
    // LC-832/LC-837: back/forward. htmx restores #main from the server and
    // fires htmx:historyRestore INSTEAD of afterSettle, so without this the
    // restore would detach the dock and never float it (a live mic with no
    // UI), or render the call room's fresh dock beside the floating one.
    document.body.addEventListener('htmx:historyRestore', scan);
  });

  // LC-144: re-route every peer tile's audio when the speaker is changed
  // mid-call from the device picker.
  document.addEventListener('lc:speaker-change', function () {
    if (!window.LetsChatDevices) return;
    Object.keys(peers).forEach(function (uid) {
      window.LetsChatDevices.applySpeaker(tileVideo(uid));
    });
  });

  // Exposed so the 1:1 DM call (call.js) can drop us out of an enclave
  // voice channel when accepting an incoming DM call - otherwise the
  // browser would hold two simultaneous mics/cameras open.
  window.LetsChatVoice = {
    leave: function () { if (joined) leave(); },
    isJoined: function () { return joined; },
    // LC-1174: viewer-local tile focus (expand/minimize). Exposed so the per-tile
    // button and unit tests can drive it; pass null to restore the auto layout.
    setFocus: setFocus,
    // LC-1193: collapse the grid to an equal gallery (shrink the big tile) /
    // setGallery(false) to restore the auto layout. Exposed for tests.
    setGallery: setGallery,
    // LC-1175: viewer-local tile order. `ids()` reads it; `move(uid, delta)` and
    // `moveBefore(uid, beforeUid)` rearrange it (the drag + keyboard paths, and
    // unit tests, share these). The order never leaves the client.
    reorder: {
      ids: function () { return tileOrder.slice(); },
      move: moveTile,
      moveBefore: moveTileBefore,
    },
    // LC-1154: pure guard + diagnostic summarizers, exported for unit testing.
    shouldAutoIceRestart: shouldAutoIceRestart,
    // LC-1196: pure muted-speech nudge decision, exported for unit testing.
    muteNudgeStep: muteNudgeStep,
    // LC-1218: pure self-tile connection-quality aggregation, for unit testing.
    selfQualityBucket: selfQualityBucket,
    summarizeStats: summarizeStats,
    iceOkLabel: iceOkLabel,
    iceFailLabel: iceFailLabel,
    framesLabel: framesLabel,
    // Raise-hand queue order, exported for unit testing.
    handQueue: function () { return handQueue.slice(); },
  };
})();

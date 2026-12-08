// LC-393: call transcription (1:1 DM calls + enclave voice channels).
//
// Call media is peer-to-peer - the server never sees the audio - so each
// participant's browser captures its OWN microphone. There are two engines:
//  - browser: the Web Speech API (SpeechRecognition) transcribes locally and
//    POSTs final text. Near-instant (results stream as you speak), but only
//    Chromium browsers have it and it sends audio to the browser vendor's cloud.
//  - server (Phase 3): MediaRecorder captures short audio clips and POSTs them
//    to /audio; the server forwards each to the operator's STT endpoint. This
//    is browser-agnostic (Firefox/Safari) and keeps audio off third-party
//    clouds, but is clip-batched so captions lag several seconds.
// Engine choice is HYBRID and per-client (not the old global sttServer flag):
// prefer the browser engine whenever this browser has SpeechRecognition, so
// capable browsers keep the low-latency experience, and fall back to the server
// engine only when it does not (or when the browser engine errors at runtime,
// e.g. its cloud is unreachable) so those clients still get captions instead of
// nothing. `sttServer` (from /call/config) now just says whether that server
// fallback is available. LC-843: a client with BOTH engines can override the
// automatic choice via the drawer's Fast/Accurate control (persisted per
// browser in localStorage). Either way speaker attribution is automatic: a
// segment's speaker is whoever's browser produced it, so a call can mix engines
// across participants and they all append to the one transcript.
//
// Lifecycle: the toggle button POSTs /start; the server opens a session and
// broadcasts TranscriptStarted to BOTH members (consent banner + each client
// auto-starts its own capture). On hangup (or toggle off) /end finalizes it and
// the server posts a linked "transcript saved" notice into the DM. The display
// of caption lines is pure server-rendered OOB swaps into #lc-caption-log; this
// module only handles capture, the POSTs, and the banner/toggle state.
(function () {
  'use strict';

  var SR = window.SpeechRecognition || window.webkitSpeechRecognition;
  var MR = window.MediaRecorder;

  function q(sel) { return document.querySelector(sel); }

  var transcriptId = null; // active session id, set from the TranscriptStarted bus event
  // PMS-1632: the id whose caption lines are currently in #lc-caption-log. The
  // log is a persistent shell element (layout.html), appended to by OOB swaps
  // and otherwise never cleared, so without this a second call - even the next
  // day - stacked its captions under the previous call's. Clear the log only
  // when a DIFFERENT session's lines would mix in (a new call), never on a
  // reconnect to the same still-open session.
  var loggedSessionId = null;
  function clearCaptionLog() {
    var log = document.getElementById('lc-caption-log');
    if (log) log.replaceChildren();
  }
  // Call right after transcriptId is set for a session this client is in.
  function noteLogSession(id) {
    if (id == null || id === loggedSessionId) return;
    clearCaptionLog();
    loggedSessionId = id;
  }
  // LC-597: room id when the active session was started from a stage panel,
  // else null. A stage grants and revokes the floor at runtime, so the capture
  // has to be reconciled against the panel rather than run until a click.
  var stageRoom = null;
  var recog = null;        // SpeechRecognition instance while capturing (browser engine)
  var capturing = false;
  // LC-626: our own mic mute state, learned from the RTC layer's lc:mic-muted
  // event. While muted we must not capture: the transcription tap is separate
  // from the RTC audio track, so muting the call alone would still transcribe.
  var micMuted = false;

  // LC-393 Phase 3: when the operator has configured a server-side STT endpoint,
  // we capture short audio clips with MediaRecorder and POST them instead of
  // using the in-browser Web Speech API (browser-agnostic + keeps audio local).
  // Learn which engine to use from /call/config (server-wide config; same for
  // every participant). Until it resolves we assume the browser engine.
  var sttServer = false;
  // LC-859: true once the server-side transcription AGENT (LC-814) is live for
  // this session. The agent transcribes every track server-side, so our own
  // per-client clip capture (the MediaRecorder "server" engine) must stand down
  // or the same speaker goes through whisper twice. Learned from the bus 'agent'
  // control event and from the .../transcript/active adoption response. Does NOT
  // affect the browser Web Speech engine (that runs off-box and is a user's
  // deliberate "Fast" choice); only the server-clip path yields.
  var agentActive = false;
  var CLIP_MS = 5000;      // length of each server-STT audio clip
  var sttStream = null;    // mic stream for MediaRecorder
  var sttRecorder = null;
  var sttTimer = null;
  // Sticky within a capture: set when the browser engine failed at runtime (its
  // cloud recognizer was unreachable/blocked) and we fell back to the server
  // engine, so we don't keep retrying the dead browser engine. Reset on stop.
  var serverFallback = false;
  // LC-1244: sticky within a capture, set the first time the browser engine
  // hits a TERMINAL error (not-allowed / audio-capture / network /
  // service-not-allowed). It stops onend from restarting a recognizer that will
  // only fail again (the "speech error not-allowed" storm: a dozen identical
  // errors a second), and de-dups the diag so one line, not a flood, explains
  // it. Reset on stop.
  var browserEngineDead = false;
  // LC-1172: back off the server-STT audio upload when the server rejects it,
  // so a rate-limited (429) or gone (404) transcript is not hammered once per
  // clip (the console filled with repeated 404/429). `audioBackoffUntil` pauses
  // uploads after a 429; `audioNotFound` counts consecutive 404s and stops the
  // server capture after a few (the transcript is gone, retrying is pointless).
  var audioBackoffUntil = 0;
  var audioNotFound = 0;

  // LC-1129: client transcription diagnostics onto the same voice_events log the
  // per-call voice log renders (/admin/voice-log). transcribe.js POSTs segments
  // over fetch, but a diag rides the shared chat socket (window.__lcWS) like
  // voice.js's voiceDiag - fire-and-forget, length-bounded, emitted once per
  // event (the server rate-limits per minute). `level` is 'diag' for an
  // informational line, or 'error' (the server also defaults an absent level to
  // error). The room is the active session room; no room or no socket -> no-op.
  function callDiag(detail, level, roomOverride) {
    var ws = window.__lcWS;
    if (!ws || !detail) return;
    var room = (roomOverride != null) ? roomOverride : window.__lcSessionRoom;
    if (room == null) return;
    try {
      var msg = { type: 'voice_diag', room_id: Number(room), detail: String(detail).slice(0, 200) };
      if (level) msg.level = level;
      ws.send(JSON.stringify(msg));
    } catch (e) { /* socket reconnecting */ }
  }

  // LC-1129: "talking but not picked up" watchdog for the browser (Web Speech)
  // engine. While capturing with a LIVE mic, if no caption (recog.onresult) has
  // arrived for the window, emit ONE line; re-arm only once the next caption
  // lands, so a continuously-silent room logs a single line, not a stream. The
  // server engine does not use this (its captions come back as server-rendered
  // OOB swaps, and its clip path has its own upload-failure signals).
  // LC-1227: logged at 'diag', not 'error' - a live mic with no captions is
  // usually just a quiet participant, not a fault, so it does not belong in the
  // error view; it stays as a breadcrumb for "why were there no captions".
  var SILENCE_MS = 60000;
  var silenceTimer = null;
  var silenceFired = false;
  function silenceMs() {
    return (window.__lcSilenceMs != null) ? window.__lcSilenceMs : SILENCE_MS;
  }
  function clearSilenceWatchdog() {
    if (silenceTimer) { clearTimeout(silenceTimer); silenceTimer = null; }
  }
  function armSilenceWatchdog() {
    clearSilenceWatchdog();
    if (!capturing || micMuted) return;
    silenceTimer = setTimeout(function () {
      silenceTimer = null;
      if (!capturing || micMuted || silenceFired) return;
      silenceFired = true;
      callDiag('transcribe: no captions in 60s (mic live)', 'diag');
    }, silenceMs());
  }
  // A caption arrived: clear any fired latch and re-arm for the next gap.
  function noteCaption() {
    silenceFired = false;
    armSilenceWatchdog();
  }

  // LC-843: per-browser engine preference. 'fast' = browser engine, 'accurate' =
  // server engine, null = automatic (today's behavior: fast when SR exists).
  // localStorage rather than a server-side setting because availability is
  // per-browser: the same account's Firefox has no SR, so a roaming preference
  // would be wrong there. The auto default is unchanged for everyone who never
  // touches the control.
  var PREF_KEY = 'lc-transcribe-engine';
  function readPref() {
    try {
      var v = localStorage.getItem(PREF_KEY);
      return (v === 'fast' || v === 'accurate') ? v : null;
    } catch (e) { return null; }
  }
  function savePref(v) {
    try { localStorage.setItem(PREF_KEY, v); } catch (e) {}
  }
  var enginePref = readPref();

  // LC-1243: a once-per-browser consent confirm before the FIRST start. Turning
  // transcription on starts it for everyone in the call (and later joiners), so
  // the first start swaps in an inline confirm instead of starting straight
  // away; a stored flag means it never nags again. Per-browser (localStorage),
  // like the engine preference, since there is no per-call server state for it.
  var CONSENT_KEY = 'lc-transcribe-consent';
  function consentGiven() {
    try { return localStorage.getItem(CONSENT_KEY) === '1'; } catch (e) { return false; }
  }
  function rememberConsent() {
    try { localStorage.setItem(CONSENT_KEY, '1'); } catch (e) {}
  }
  // The toggle whose start we are holding while the confirm is up, so the start
  // keeps that toggle's room / stage scope (data-lc-room, data-lc-stage-transcribe).
  var pendingStartToggle = null;
  function showConfirm(on) {
    var box = q('[data-lc-transcribe-confirm]');
    if (box) box.hidden = !on;
    document.body.classList.toggle('lc-transcribe-confirming', !!on);
    if (on) { var b = q('[data-lc-transcribe-confirm-start]'); if (b) { try { b.focus(); } catch (e) {} } }
  }

  // LC-843: the one engine decision, pure so the matrix is unit-testable.
  // Priority: a dead browser engine always yields to the server fallback (a
  // 'fast' preference cannot resurrect a recognizer whose cloud is
  // unreachable); then the explicit preference, each honored only when its
  // engine is actually available on this client; then the automatic default
  // (browser when SR exists, server when it does not and the operator has STT).
  function chooseEngine(pref, hasSR, hasMR, server, fallback) {
    var serverOk = server && hasMR;
    if (fallback && serverOk) return 'server';
    if (pref === 'accurate' && serverOk) return 'server';
    if (pref === 'fast' && hasSR) return 'browser';
    if (!hasSR && serverOk) return 'server';
    return 'browser';
  }
  function loadConfig() {
    fetch('/call/config', { credentials: 'same-origin' })
      .then(function (r) { return r.ok ? r.json() : null; })
      .then(function (j) {
        if (j && typeof j.sttServer === 'boolean') sttServer = j.sttServer;
        // LC-1056: outside the transcription rollout every Transcribe toggle is
        // hidden (main.css keys on this root attribute); start would 403 anyway.
        if (j && j.transcribe === false) document.documentElement.setAttribute('data-lc-transcribe-off', '');
        disableIfUnsupported();
      })
      .catch(function (e) {
        // The /call/config fetch failed: sttServer keeps its default, which may
        // pick the wrong engine. Proceed, but do not do it silently.
        try { console.warn('lets-chat: transcription config fetch failed; using defaults', e); } catch (e2) {}
      });
  }

  // ---- UI state ---------------------------------------------------------
  // LC-402: "active" UI = the recording pill (awareness) + the transcript
  // drawer. They were one toggle before; split so the drawer can be closed /
  // reopened independently while a session stays live.
  // LC-416: the floating "being transcribed" pill was removed (it overlapped the
  // header and duplicated the Transcribe toggle's red recording state). Recording
  // awareness now lives in that toggle (setToggle) + the drawer header dot, so
  // this only drives the drawer + its action links now.
  function showBanner(on) {
    // LC-411: the in-call open/copy/download actions track the session. By the
    // time showBanner runs, transcriptId is already set (start) or null (stop).
    if (on && transcriptId != null) setActions(transcriptId); else hideActions();
    showPanel(on);
  }
  // LC-411: point the drawer's action links at the live transcript and reveal
  // them. Every participant can open/download the saved record, not just the
  // initiator; the server access-gates /transcripts/{id} to call participants.
  function setActions(id) {
    var box = q('[data-lc-transcript-actions]');
    if (!box || id == null) return;
    var base = '/transcripts/' + encodeURIComponent(id);
    var open = box.querySelector('[data-lc-transcript-open]');
    var txt = box.querySelector('[data-lc-transcript-dl-txt]');
    var vtt = box.querySelector('[data-lc-transcript-dl-vtt]');
    if (open) open.setAttribute('href', base);
    if (txt) txt.setAttribute('href', base + '/export?format=txt');
    if (vtt) vtt.setAttribute('href', base + '/export?format=vtt');
    box.removeAttribute('hidden');
  }
  function hideActions() {
    var box = q('[data-lc-transcript-actions]');
    if (box) box.setAttribute('hidden', '');
  }
  // Copy the visible captions (speaker: text per line) to the clipboard.
  function copyTranscript(btn) {
    var log = document.getElementById('lc-caption-log');
    if (!log) return;
    var out = [];
    Array.prototype.forEach.call(log.querySelectorAll('.lc-cap-line'), function (line) {
      var sp = line.querySelector('.lc-cap-speaker');
      var tx = line.querySelector('.lc-cap-text');
      var speaker = sp ? sp.textContent.trim() : '';
      var text = tx ? tx.textContent.trim() : '';
      out.push(speaker ? (speaker + ': ' + text) : text);
    });
    var blob = out.join('\n');
    function flash() {
      if (!btn) return;
      var copied = btn.getAttribute('data-lc-copied') || 'Copied';
      var label = btn.getAttribute('data-lc-label') || btn.textContent;
      btn.textContent = copied;
      setTimeout(function () { btn.textContent = label; }, 1500);
    }
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(blob).then(flash).catch(function (e) {
        // Copy failed: the button keeps its normal label, so a failed copy
        // would otherwise look identical to a successful one.
        try { console.warn('lets-chat: transcript copy to clipboard failed', e); } catch (e2) {}
      });
    } else {
      try {
        var ta = document.createElement('textarea');
        ta.value = blob;
        document.body.appendChild(ta);
        ta.select();
        document.execCommand('copy');
        document.body.removeChild(ta);
        flash();
      } catch (e) {}
    }
  }
  function showPanel(on) {
    var w = q('[data-lc-caption-wrap]');
    if (w) {
      w.classList.toggle('hidden', !on);
      w.setAttribute('aria-hidden', on ? 'false' : 'true');
    }
    document.body.classList.toggle('lc-transcript-open', !!on);
    var pt = q('[data-lc-transcript-panel-toggle]');
    if (pt) pt.setAttribute('aria-pressed', on ? 'true' : 'false');
    if (on) scrollToLive();
  }
  function setToggle(on) {
    // LC-1240: there are now several transcribe toggles that must stay in sync -
    // the transcript panel's start/stop control, the panel empty-state start
    // button, and the stage-mode control - so set aria-pressed on all of them,
    // not just the first match. CSS keys the recording state off aria-pressed.
    var toggles = document.querySelectorAll('[data-lc-transcribe-toggle]');
    for (var i = 0; i < toggles.length; i++) {
      toggles[i].setAttribute('aria-pressed', on ? 'true' : 'false');
    }
    // LC-1209: a body-level flag for "transcription is recording for this call"
    // (set on local start AND on the auto-activation when another participant
    // turns it on, since both go through setToggle). CSS reveals the in-call chat
    // "messages are saved to the transcript" notice only while this is set, which
    // is exactly when LC-1198 mirrors a sent message into the transcript.
    document.body.classList.toggle('lc-transcribing', !!on);
  }

  // ---- caption scroll / jump-to-live (LC-402 / LC-847) ------------------
  function transcriptBody() { return q('[data-lc-transcript-body]'); }
  function nearBottom(el) { return el.scrollHeight - el.scrollTop - el.clientHeight < 48; }
  // LC-847: follow intent, not position. onNewCaptions runs AFTER the line is
  // in the DOM, so a batch taller than the nearBottom band (one Accurate-mode
  // 5s clip easily is) used to fail the check and strand the view above the
  // live captions forever. Only a deliberate user scroll clears this flag.
  var followLive = true;
  function scrollToLive() {
    var el = transcriptBody();
    if (el) el.scrollTop = el.scrollHeight;
    followLive = true;
    document.body.classList.remove('lc-transcript-scrolled');
  }
  function onNewCaptions() {
    var el = transcriptBody();
    if (!el) return;
    if (followLive) scrollToLive();
    else document.body.classList.add('lc-transcript-scrolled');
  }

  // ---- live transcript search (LC-1133) ---------------------------------
  // Pure: does `text` contain `query` (case-insensitive)? An empty query
  // matches everything (no filtering).
  function capLineMatches(text, query) {
    if (!query) return true;
    return String(text).toLowerCase().indexOf(String(query).toLowerCase()) !== -1;
  }
  function escHtml(s) {
    return String(s).replace(/[&<>"']/g, function (c) {
      return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c];
    });
  }
  // Pure: `text` as escaped HTML with every case-insensitive occurrence of
  // `query` wrapped in <mark class="lc-cap-hit">. All text is escaped, so a
  // caption containing markup cannot inject anything.
  function highlightHtml(text, query) {
    text = String(text);
    if (!query) return escHtml(text);
    var lc = text.toLowerCase();
    var ql = String(query).toLowerCase();
    var out = '';
    var i = 0;
    while (true) {
      var idx = lc.indexOf(ql, i);
      if (idx === -1) { out += escHtml(text.slice(i)); break; }
      out += escHtml(text.slice(i, idx));
      out += '<mark class="lc-cap-hit">' + escHtml(text.slice(idx, idx + ql.length)) + '</mark>';
      i = idx + ql.length;
    }
    return out;
  }

  var searchQuery = '';
  // Filter #lc-caption-log to lines matching searchQuery, highlight the matched
  // text, and update the match count. An empty query restores every line. Reads
  // each line's current textContent as the source of truth, so it is idempotent
  // across re-applies (the <mark> wrappers flatten back to plain text).
  function applyTranscriptFilter() {
    var log = document.getElementById('lc-caption-log');
    if (!log) return;
    var query = searchQuery.trim();
    var lines = log.querySelectorAll('.lc-cap-line');
    var count = 0;
    for (var i = 0; i < lines.length; i++) {
      var line = lines[i];
      var textEl = line.querySelector('.lc-cap-text');
      if (!textEl) continue;
      var raw = textEl.textContent;
      if (query) {
        var match = capLineMatches(raw, query);
        textEl.innerHTML = highlightHtml(raw, query);
        if (line.classList.toggle) line.classList.toggle('lc-cap-hidden', !match);
        if (match) count++;
      } else {
        textEl.textContent = raw;
        if (line.classList.remove) line.classList.remove('lc-cap-hidden');
      }
    }
    document.body.classList.toggle('lc-transcript-searching', !!query);
    var countEl = q('[data-lc-transcript-match-count]');
    var nEl = q('[data-lc-transcript-match-n]');
    var clearBtn = q('[data-lc-transcript-search-clear]');
    if (nEl) nEl.textContent = String(count);
    if (countEl) countEl.hidden = !query;
    if (clearBtn) clearBtn.hidden = !query;
  }

  // ---- segment POST -----------------------------------------------------
  function postSegment(text) {
    if (transcriptId == null || !text) return;
    // LC-626: never submit while muted. Tearing the capture down on mute is not
    // enough on its own - a Web Speech recognizer finalizes the buffered
    // utterance when stop() is called, so the last thing said at the mute moment
    // can still fire onresult after micMuted is set. Gate the submission itself
    // so muted speech never reaches the transcript, whatever the capture timing.
    if (micMuted) return;
    // LC-1131: drop a bleed-through caption instead of mis-attributing it. The
    // browser Web Speech engine taps a raw mic that also hears other participants
    // through the speakers, so a caption produced while OUR OWN echo-cancelled
    // mic was silent came from that bleed (e.g. a Firefox user whose browser
    // cannot transcribe their own voice) and is not ours to claim. voice.js
    // stamps `__lcLastLocalSpeechAt` from the AEC'd local mic's VAD and sets
    // `__lcLocalVadActive` only when that VAD genuinely works; when it does not
    // (no AudioContext, or a surface without voice.js) we fail OPEN so a real
    // caption is never silenced on a guess.
    var speechWin = (window.__lcLocalSpeechWindowMs != null) ? window.__lcLocalSpeechWindowMs : 3000;
    if (bleedGateDrops(window.__lcLocalVadActive, window.__lcLastLocalSpeechAt || 0, Date.now(), speechWin)) {
      dbg('dropping caption with no recent local speech (bleed-through): ' + text);
      return;
    }
    var body = new URLSearchParams();
    body.set('text', text);
    fetch('/call/transcript/' + transcriptId + '/segment', {
      method: 'POST',
      headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
      body: body.toString(),
      credentials: 'same-origin'
    }).catch(function (e) {
      // A dropped segment POST loses that piece of the transcript; log it so
      // the gap is explainable rather than silent.
      try { console.warn('lets-chat: transcript segment POST failed', e); } catch (e2) {}
      callDiag('transcribe: segment upload failed', 'error'); // LC-1129
    });
  }

  // ---- local mic capture ------------------------------------------------
  // Pick the engine per the server config; each captures the user's own mic.
  // LC-764: opt-in diagnostics. Set `window.__lcCallDebug = true` before
  // reproducing to log when the transcription capture opens and releases the
  // microphone relative to a mute toggle - the prime suspect for the unmute
  // regression, since this is the only mic acquisition LC-626 tied to mute.
  function dbg() {
    if (!window.__lcCallDebug || !window.console || !console.log) return;
    try { console.log.apply(console, ['[lc-call transcribe]'].concat([].slice.call(arguments))); } catch (e) {}
  }

  // Hybrid engine choice, evaluated per client. Prefer the browser engine (SR)
  // whenever this browser has it, because it is near-instant. Use the server
  // engine only when SR is absent (Firefox/Safari) and the operator configured
  // server STT, once the browser engine has failed at runtime (serverFallback),
  // or when the user picked Accurate in the drawer (LC-843).
  function useServerEngine() {
    return chooseEngine(enginePref, !!SR, !!MR, sttServer, serverFallback) === 'server';
  }
  function startLocalCapture() {
    if (capturing) return;
    // LC-626: a muted session opens no mic. Unmuting resumes capture via the
    // lc:mic-muted handler (which re-calls this once a session is live).
    if (micMuted) return;
    var server = useServerEngine();
    dbg('startLocalCapture: acquiring mic', server ? 'server-engine' : 'browser-engine');
    callDiag('transcribe: started (' + (server ? 'server' : 'browser') + ')', 'diag'); // LC-1129
    if (server) startServerCapture(); else startBrowserCapture();
  }
  function stopLocalCapture() {
    dbg('stopLocalCapture: releasing mic', useServerEngine() ? 'server-engine' : 'browser-engine');
    clearSilenceWatchdog();  // LC-1129: no watchdog outlives the capture
    silenceFired = false;
    stopBrowserCapture();
    stopServerCapture();
    capturing = false;
    // Re-arm the browser engine for the next capture; a fresh mic (or a recovered
    // network) deserves another shot at the low-latency path.
    serverFallback = false;
    browserEngineDead = false; // LC-1244
  }

  // Browser engine: Web Speech API, final results posted as text (Phase 1/2).
  function startBrowserCapture() {
    if (!SR) return;
    browserEngineDead = false; // LC-1244: a fresh recognizer starts clean
    try { recog = new SR(); } catch (e) { return; }
    recog.continuous = true;
    recog.interimResults = false;
    recog.lang = navigator.language || 'en-US';
    recog.onresult = function (ev) {
      noteCaption(); // LC-1129: captions are flowing - reset the silence watchdog
      for (var i = ev.resultIndex; i < ev.results.length; i++) {
        var r = ev.results[i];
        if (r.isFinal) {
          var t = (r[0] && r[0].transcript || '').trim();
          if (t) postSegment(t);
        }
      }
    };
    // 'no-speech' / 'aborted' fire routinely; onend below restarts so a long
    // silence doesn't permanently stop capture. But 'network' /
    // 'service-not-allowed' mean the browser's cloud recognizer is unreachable
    // or disabled: it will never produce text this session, so fall back to the
    // server engine when the operator has one, rather than capture nothing.
    recog.onerror = function (ev) {
      var err = ev && ev.error;
      // 'no-speech' / 'aborted' fire routinely and recover via onend's restart;
      // ignore them. The rest are terminal for this session: the browser engine
      // will not produce text until the user re-grants / the network recovers,
      // and a continuous recognizer re-fires them on every restart, so handle
      // them ONCE and stop the restart loop (LC-1244).
      var terminal = err === 'not-allowed' || err === 'audio-capture'
        || err === 'network' || err === 'service-not-allowed';
      if (!terminal || browserEngineDead) return;
      browserEngineDead = true; // onend will not restart past this; log once
      // The server engine captures the same (already-granted) call mic via
      // MediaRecorder, so it recovers every terminal browser error EXCEPT
      // 'audio-capture', which means there is no working input device at all.
      var canFallback = err !== 'audio-capture' && sttServer && !!MR && !serverFallback;
      // LC-1129/LC-1227: a condition we auto-handle (fall back) is a diag, not a
      // scary error; a dead browser engine with nothing to fall back to is a
      // real error - but only logged once now, not once per futile restart.
      callDiag('transcribe: speech error ' + err, canFallback ? 'diag' : 'error');
      if (canFallback) {
        serverFallback = true;
        dbg('browser engine error (' + err + '); falling back to server engine');
        stopBrowserCapture();   // clears onend + nulls recog, so it will not restart
        startServerCapture();   // capturing stays true; begins clip capture
      } else {
        stopBrowserCapture();   // stop the futile restart loop; one error logged
      }
    };
    recog.onend = function () {
      if (capturing && !serverFallback && !browserEngineDead) { try { recog.start(); } catch (e) {} }
    };
    capturing = true;
    try { recog.start(); } catch (e) { capturing = false; }
    // LC-1129: arm the "talking but not picked up" watchdog for this capture. A
    // recognizer restart (onend) deliberately does NOT reset it - only a real
    // caption does - so a silent restart loop still trips once.
    silenceFired = false;
    armSilenceWatchdog();
  }
  function stopBrowserCapture() {
    if (recog) {
      try { recog.onend = null; recog.stop(); } catch (e) {}
      recog = null;
    }
  }

  // Server engine: record fixed-length mic clips with MediaRecorder and POST
  // each to /audio for server-side STT. Each clip is a complete, independently
  // decodable file (start->stop per clip), which the engine can transcribe;
  // recording the next clip starts immediately so gaps at the boundary are tiny.
  function pickMime() {
    var types = ['audio/webm;codecs=opus', 'audio/webm', 'audio/ogg;codecs=opus', 'audio/mp4'];
    for (var i = 0; i < types.length; i++) {
      try { if (MR.isTypeSupported(types[i])) return types[i]; } catch (e) {}
    }
    return '';
  }
  function startServerCapture() {
    if (!MR) return;
    // LC-859: the server-side agent already transcribes every track, so do not
    // also POST our own clips. This is the single choke point for the "server"
    // engine, so it covers the Accurate choice, the Web-Speech fallback, and
    // unmute alike. Web Speech (browser engine) is unaffected and still runs.
    if (agentActive) { dbg('server capture suppressed: transcription agent active'); return; }
    capturing = true;
    acquireSttMic(0);
  }
  // LC-866: open the STT mic tap, retrying once. Switching Fast -> Accurate hands
  // the mic over from the browser engine (Web Speech), whose recognizer can still
  // hold the device for a beat after recog.stop() - so this getUserMedia races
  // that release and throws (NotReadableError / AbortError). The old bare .catch
  // swallowed it and never retried, so the switch silently stopped capturing
  // while the toggle still read "on" (LC-866). Retry once after a short delay (by
  // then Web Speech has let go), then surface the failure rather than dying
  // quietly. Starting fresh in Accurate mode never hit this - no recognizer held
  // the mic - which is exactly why only the switch broke, not a cold start.
  function acquireSttMic(attempt) {
    if (!capturing) return;
    // LC-628: this STT tap is a second mic open alongside the call; request the
    // same echo cancellation / noise suppression / auto gain so the clip we POST
    // is not the caller's own echo.
    navigator.mediaDevices.getUserMedia({ audio: window.LetsChatMedia.audio() }).then(function (stream) {
      if (!capturing) { stream.getTracks().forEach(function (t) { try { t.stop(); } catch (e) {} }); return; }
      sttStream = stream;
      recordClip();
    }).catch(function (e) {
      dbg('stt mic acquire failed (attempt ' + attempt + '): ' + (e && e.name));
      if (attempt < 1 && capturing) {
        setTimeout(function () { acquireSttMic(attempt + 1); }, 250);
        return;
      }
      capturing = false;
      window.__lcNotify('err', window.__lcS('sttMicFailed', 'Could not start transcription. Try again.'));
    });
  }
  function recordClip() {
    if (!capturing || !sttStream) return;
    var mime = pickMime();
    try { sttRecorder = mime ? new MR(sttStream, { mimeType: mime }) : new MR(sttStream); }
    catch (e) { capturing = false; return; }
    var chunks = [];
    sttRecorder.ondataavailable = function (e) { if (e.data && e.data.size) chunks.push(e.data); };
    sttRecorder.onstop = function () {
      var type = (sttRecorder && sttRecorder.mimeType) || mime || 'audio/webm';
      var blob = new Blob(chunks, { type: type });
      if (capturing) recordClip();       // begin the next clip right away
      if (blob.size > 0) postAudio(blob); // ...and ship this one
    };
    try { sttRecorder.start(); } catch (e) { capturing = false; return; }
    sttTimer = setTimeout(function () { try { sttRecorder.stop(); } catch (e) {} }, CLIP_MS);
  }
  // LC-590: reveal / clear the drawer's "some audio could not be transcribed"
  // line. The server retries transient failures itself, so reaching here means
  // three attempts failed (or the request never left the browser).
  function setClipFailed(failed) {
    var el = q('[data-lc-caption-error]');
    if (!el) return;
    if (failed) el.removeAttribute('hidden');
    else el.setAttribute('hidden', '');
  }
  function postAudio(blob) {
    if (transcriptId == null || !blob.size) return;
    // LC-626: same submission-point guard as postSegment. A server-STT clip that
    // straddled the mute moment must not be shipped even if it finished decoding.
    if (micMuted) return;
    // LC-1172: skip while backing off from a recent 429 so we stop hammering a
    // rate-limited endpoint once per clip.
    if (Date.now() < audioBackoffUntil) return;
    var tid = transcriptId;
    fetch('/call/transcript/' + tid + '/audio', {
      method: 'POST',
      headers: { 'Content-Type': blob.type || 'audio/webm' },
      body: blob,
      credentials: 'same-origin'
    }).then(function (resp) {
      // A later clip succeeding clears the warning, so a one-off hiccup does
      // not leave a permanent scare message on the drawer.
      setClipFailed(!resp.ok);
      if (resp.ok) { audioNotFound = 0; return; }
      // LC-1172: the server rejected the clip - back off rather than retry every
      // clip. 429 (rate-limited / transcription overloaded): pause uploads for a
      // cooldown. 404 (transcript gone): give up on the server engine after a
      // few in a row so we do not keep posting to a dead transcript.
      if (resp.status === 429) {
        audioBackoffUntil = Date.now() + 30000;
        // LC-1227: a 429 is the server-side STT rate caps (LETS_CHAT_STT_RATE_*)
        // doing their job - expected load-shedding under concurrent speakers, not
        // a fault. The client just backs off and resumes, so log it as a diag
        // (still visible for capacity tuning) rather than an error.
        callDiag('transcribe: server rate-limited audio (429), backing off 30s', 'diag', window.__lcSessionRoom);
      } else if (resp.status === 404) {
        audioNotFound += 1;
        if (audioNotFound >= 3 && transcriptId === tid) {
          callDiag('transcribe: transcript ' + tid + ' not found (404), stopping server capture', 'error', window.__lcSessionRoom);
          stopServerCapture();
        }
      }
    }).catch(function () { setClipFailed(true); });
  }
  function stopServerCapture() {
    // LC-590: a stale failure line must not greet the next session.
    setClipFailed(false);
    // LC-1172: clear the audio-upload backoff so the next session starts fresh.
    audioBackoffUntil = 0;
    audioNotFound = 0;
    if (sttTimer) { clearTimeout(sttTimer); sttTimer = null; }
    if (sttRecorder) { try { sttRecorder.onstop = null; sttRecorder.stop(); } catch (e) {} sttRecorder = null; }
    if (sttStream) { sttStream.getTracks().forEach(function (t) { try { t.stop(); } catch (e) {} }); sttStream = null; }
  }

  // ---- session control --------------------------------------------------
  // The room comes from the clicked toggle's data-lc-room (voice channel, where
  // the room is static + server-rendered), else the active real-time session
  // room published by call.js / voice.js.
  //
  // LC-613: this used to coalesce two globals (__lcCallRoom || __lcVoiceRoom),
  // one per surface. Both are now the single __lcSessionRoom, so the
  // reconciliation is gone.
  function startSession(toggleEl) {
    var room = (toggleEl && toggleEl.getAttribute('data-lc-room')) ||
      window.__lcSessionRoom;
    if (room == null) return;
    // LC-597: remember when the session was opened from a stage, so losing the
    // floor can stop the capture. Cleared on any end.
    stageRoom = (toggleEl && toggleEl.hasAttribute('data-lc-stage-transcribe')) ? room : null;
    // Block only when NEITHER engine is available: the browser engine (SR, our
    // preference) or the server engine (MediaRecorder) as the fallback when the
    // operator has configured server STT.
    var ok = !!SR || (sttServer && !!MR);
    if (!ok) {
      var msg = (toggleEl && toggleEl.getAttribute('data-lc-unsupported')) ||
        window.__lcS('sttUnsupported', 'Live transcription is not supported in this browser.');
      window.__lcNotify('err', msg);
      // LC-1129: record why this client produced no captions at all. `room` is
      // resolved above, so this lands even when __lcSessionRoom is not yet set.
      callDiag('transcribe: unsupported (no browser STT, no server)', 'error', room);
      return;
    }
    // LC-396: drive OUR OWN UI directly from the response (it returns
    // {transcript_id}) - do NOT depend on receiving our own TranscriptStarted
    // event back over the WebSocket. That self-echo was an extra, fragile hop
    // and when it didn't arrive the starter saw nothing at all (notably on 1:1
    // calls). The #lc-transcript-bus event still drives the OTHER participants;
    // the two paths are idempotent (capture guards on `capturing`, the banner
    // toggle is a no-op when already shown). Failures are surfaced, not swallowed.
    fetch('/call/' + room + '/transcript/start', {
      method: 'POST',
      credentials: 'same-origin'
    }).then(function (r) {
      if (!r.ok) {
        try { console.warn('lets-chat: transcription start failed', r.status); } catch (e) {}
        window.__lcNotify('err', window.__lcS('sttStartFailed', 'Could not start transcription (error %status%).').replace('%status%', r.status));
        return null;
      }
      return r.json();
    }).then(function (j) {
      if (j && j.transcript_id != null) {
        transcriptId = parseInt(j.transcript_id, 10);
        noteLogSession(transcriptId);
        showBanner(true);
        setToggle(true);
        startLocalCapture();
      }
    }).catch(function () {
      window.__lcNotify('err', window.__lcS('sttNetworkError', 'Could not start transcription (network error).'));
    });
  }
  function endSession() {
    var id = transcriptId;
    transcriptId = null;
    stageRoom = null;
    stopLocalCapture();
    showBanner(false);
    setToggle(false);
    if (id != null) {
      fetch('/call/transcript/' + id + '/end', {
        method: 'POST',
        credentials: 'same-origin'
      }).catch(function (e) {
        // A failed /end leaves the transcript open server-side; log it so the
        // orphaned session is traceable.
        try { console.warn('lets-chat: transcript end failed; may stay open server-side', e); } catch (e2) {}
      });
    }
  }

  // ---- toggle button ----------------------------------------------------
  // LC-822: both click delegations go through the shared registry so the
  // huddle dock's transcription controls still work inside a pop-out window.
  var regClick = window.LetsChatDelegate
    ? window.LetsChatDelegate.onClick
    : function (fn) { document.addEventListener('click', fn); };
  regClick(function (e) {
    // LC-1243: the inline first-time consent confirm.
    if (e.target.closest && e.target.closest('[data-lc-transcribe-confirm-cancel]')) {
      pendingStartToggle = null; showConfirm(false); return;
    }
    if (e.target.closest && e.target.closest('[data-lc-transcribe-confirm-start]')) {
      rememberConsent(); showConfirm(false);
      var held = pendingStartToggle; pendingStartToggle = null; startSession(held); return;
    }
    var t = e.target.closest && e.target.closest('[data-lc-transcribe-toggle]');
    if (!t) return;
    if (transcriptId != null) { endSession(); return; }
    // Starting: gate the first start per browser on the consent confirm.
    if (!consentGiven()) { pendingStartToggle = t; showConfirm(true); return; }
    startSession(t);
  });

  // ---- transcript control bus (started / ended) -------------------------
  function drainBus() {
    var bus = q('#lc-transcript-bus');
    if (!bus) return;
    var nodes = bus.querySelectorAll('[data-lc-transcript-event]');
    for (var i = 0; i < nodes.length; i++) {
      var n = nodes[i];
      var kind = n.getAttribute('data-kind');
      var id = n.getAttribute('data-transcript-id');
      n.remove();
      if (kind === 'started') {
        transcriptId = id ? parseInt(id, 10) : null;
        noteLogSession(transcriptId);
        // LC-859: a fresh session has no confirmed agent yet; the 'agent' event
        // follows only if dispatch succeeds. Clear any stale flag first so this
        // session's capture is not wrongly suppressed by the last one's agent.
        agentActive = false;
        showBanner(true);
        setToggle(true);
        startLocalCapture();
      } else if (kind === 'agent') {
        // LC-859: the server-side agent came up for this session. Stand our own
        // clip capture down (the agent covers every track); a client on the
        // browser Web Speech engine keeps that running.
        agentActive = true;
        stopServerCapture();
      } else if (kind === 'ended') {
        transcriptId = null;
        agentActive = false;
        stopLocalCapture();
        showBanner(false);
        setToggle(false);
        // PMS-1632: the call ended, so close its live transcript. The saved
        // transcript is persisted server-side and linked separately; the next
        // call (a different session id) starts from an empty panel.
        clearCaptionLog();
        loggedSessionId = null;
      }
    }
  }
  var bus = q('#lc-transcript-bus');
  if (bus && window.MutationObserver) {
    new MutationObserver(drainBus).observe(bus, { childList: true });
  }
  // Belt-and-braces: also drain after each WS frame settles. Caption
  // grouping/timestamping + jump-to-live are handled by the observer below.
  document.body.addEventListener('htmx:wsAfterMessage', drainBus);

  // ---- caption decoration: timestamp + speaker grouping (LC-402) --------
  // Each line arrives as server-rendered HTML (ws/transcript_segment.html) with
  // an empty .lc-cap-time and a data-lc-speaker. Stamp the local receipt time
  // and collapse consecutive lines from one speaker (CSS hides the repeat head).
  function decorateLine(line) {
    if (!line || line.nodeType !== 1 || !line.classList.contains('lc-cap-line')) return;
    if (line.getAttribute('data-lc-decorated')) return;
    line.setAttribute('data-lc-decorated', '1');
    var t = line.querySelector('.lc-cap-time');
    if (t && !t.textContent) {
      try {
        t.textContent = new Date().toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
      } catch (e) {}
    }
    var prev = line.previousElementSibling;
    if (prev && prev.classList.contains('lc-cap-line') &&
        prev.getAttribute('data-lc-speaker') === line.getAttribute('data-lc-speaker')) {
      line.classList.add('lc-cap-cont');
    }
  }
  var log = document.getElementById('lc-caption-log');
  if (log && window.MutationObserver) {
    // Decorate anything already present, then watch for appended lines.
    Array.prototype.forEach.call(log.querySelectorAll('.lc-cap-line'), decorateLine);
    new MutationObserver(function (muts) {
      for (var i = 0; i < muts.length; i++) {
        Array.prototype.forEach.call(muts[i].addedNodes, decorateLine);
      }
      onNewCaptions();
      // LC-1133: a new line that arrives while a search is active must be
      // filtered/highlighted in step, so a match shows and a non-match hides.
      if (searchQuery.trim()) applyTranscriptFilter();
    }).observe(log, { childList: true });
  }
  // Track scroll position so the jump-to-live affordance reveals when scrolled
  // up. LC-847: this is also the only place follow intent is decided - scrolling
  // up releases the live view, scrolling back to the bottom re-engages it.
  // (scrollToLive's own scrollTop write lands here too, but it lands at the
  // bottom, so it re-confirms follow rather than fighting it.)
  document.addEventListener('scroll', function (e) {
    var el = transcriptBody();
    if (!el || e.target !== el) return;
    followLive = nearBottom(el);
    document.body.classList.toggle('lc-transcript-scrolled', !followLive);
  }, true);

  // LC-1133: live transcript search box -> filter + highlight on every keystroke.
  document.addEventListener('input', function (e) {
    var t = e.target;
    if (t && t.matches && t.matches('[data-lc-transcript-search]')) {
      searchQuery = t.value || '';
      applyTranscriptFilter();
    }
  });

  // ---- transcript drawer controls (LC-402) ------------------------------
  regClick(function (e) {
    if (!e.target.closest) return;
    if (e.target.closest('[data-lc-transcript-close]')) { showPanel(false); return; }
    if (e.target.closest('[data-lc-jump-live]')) { scrollToLive(); return; }
    if (e.target.closest('[data-lc-transcript-search-clear]')) { // LC-1133
      searchQuery = '';
      var input = q('[data-lc-transcript-search]');
      if (input) { input.value = ''; input.focus(); }
      applyTranscriptFilter();
      return;
    }
    var copy = e.target.closest('[data-lc-transcript-copy]');
    if (copy) { copyTranscript(copy); return; } // LC-411
    var pt = e.target.closest('[data-lc-transcript-panel-toggle]');
    if (pt) {
      var w = q('[data-lc-caption-wrap]');
      showPanel(!w || w.classList.contains('hidden'));
    }
  });

  // ---- call lifecycle ---------------------------------------------------
  // Disable every transcription toggle only when NEITHER engine is available:
  // the browser engine (SpeechRecognition, preferred) or the server engine
  // (MediaRecorder) as the fallback when the operator has configured server STT.
  function disableIfUnsupported() {
    var supported = !!SR || (sttServer && !!MR);
    var toggles = document.querySelectorAll('[data-lc-transcribe-toggle]');
    for (var i = 0; i < toggles.length; i++) {
      toggles[i].disabled = !supported;
      if (!supported) toggles[i].title = toggles[i].getAttribute('data-lc-unsupported') || '';
    }
    syncEngineControl();
  }

  // LC-843: the drawer's Fast/Accurate control only appears when this client
  // genuinely has both engines (SR for fast, MediaRecorder + operator STT for
  // accurate). Firefox/Safari (no SR) and installs without server STT have no
  // choice to offer, so they keep an uncluttered drawer.
  function syncEngineControl() {
    var wrap = q('[data-lc-engine-wrap]');
    var sel = q('[data-lc-engine-pref]');
    if (!wrap || !sel) return;
    if (!!SR && sttServer && !!MR) wrap.removeAttribute('hidden');
    else wrap.setAttribute('hidden', '');
    sel.value = enginePref || 'fast';
  }
  document.addEventListener('change', function (e) {
    var sel = e.target.closest && e.target.closest('[data-lc-engine-pref]');
    if (!sel) return;
    var v = sel.value === 'accurate' ? 'accurate' : 'fast';
    enginePref = v;
    savePref(v);
    // Mid-session: restart our own capture on the newly chosen engine. The
    // shared transcript session stays open (no /end); only the local mic tap is
    // cycled, exactly like the mute/unmute path. While muted, startLocalCapture
    // no-ops and the lc:mic-muted unmute handler brings the new engine up.
    if (transcriptId != null && capturing) {
      dbg('engine preference changed to ' + v + '; restarting local capture');
      stopLocalCapture();
      startLocalCapture();
    }
  });

  // LC-613: one lifecycle event pair for both surfaces (was lc:call-ended /
  // lc:voice-left and lc:call-active / lc:voice-joined). `detail.surface`
  // preserves the one behaviour that genuinely differs between them: a 1:1
  // call is sole-participant, so its end finalizes the shared transcript for
  // everyone; a voice/huddle end only stops OUR capture, because the session
  // continues for whoever is still on the line.
  // Late-joiner catch-up. TranscriptStarted is a one-shot broadcast, so a client
  // that joins a call already being transcribed never receives it and would
  // never start capturing its own mic. On joining, ask whether a session is open
  // for this room and, if so, adopt it exactly as the bus 'started' event would
  // (set the id, show the banner + toggle, start our own capture). Guarded so it
  // never double-starts if a real bus event and this response race.
  function adoptActiveSession(room) {
    if (transcriptId != null || room == null) return;
    fetch('/call/' + room + '/transcript/active', { credentials: 'same-origin' })
      .then(function (r) { return r.ok ? r.json() : null; })
      .then(function (j) {
        if (!j || j.transcript_id == null || transcriptId != null) return;
        transcriptId = parseInt(j.transcript_id, 10);
        noteLogSession(transcriptId);
        // LC-859: adopt the agent-active state too, so a late joiner never opens
        // its own clip capture for a session the agent already covers.
        agentActive = !!j.agent_active;
        showBanner(true);
        setToggle(true);
        startLocalCapture();
      })
      .catch(function () {});
  }

  document.addEventListener('lc:rtc-session-ended', function (e) {
    var surface = e && e.detail && e.detail.surface;
    if (surface === 'call') {
      if (transcriptId != null) endSession();
      else { stopLocalCapture(); showBanner(false); setToggle(false); }
    } else {
      transcriptId = null;
      agentActive = false;
      stopLocalCapture();
      showBanner(false);
      setToggle(false);
    }
  });
  document.addEventListener('lc:rtc-session-started', function (e) {
    // LC-626: a fresh RTC session starts unmuted (mirrors voice.js selfMuted),
    // so clear any mute carried over from a previous call before capture begins.
    micMuted = false;
    disableIfUnsupported();
    // Auto-join an already-open transcription session (late-joiner catch-up).
    adoptActiveSession((e && e.detail && e.detail.room) || window.__lcSessionRoom);
  });

  // LC-626: mute/unmute the local transcription capture in lockstep with the
  // RTC mic (call.js / voice.js dispatch lc:mic-muted). On mute we tear the
  // capture down entirely (Web Speech recognizer stopped, or MediaRecorder mic
  // stream released); on unmute we reopen it only if a session is still live.
  document.addEventListener('lc:mic-muted', function (e) {
    var muted = !!(e && e.detail && e.detail.muted);
    if (muted === micMuted) return;
    micMuted = muted;
    if (muted) {
      stopLocalCapture();
    } else if (transcriptId != null) {
      startLocalCapture();
    }
  });

  // LC-597: the stage panel is swapped in over the WebSocket (StageChanged), so
  // its transcribe toggle can appear after load - re-run the support gate for it.
  //
  // It can also DISAPPEAR: a host demoting a speaker, or the speaker stepping
  // down, re-renders the panel with data-lc-stage-speaker="0". The server would
  // then refuse their segments (require_participant), but the microphone would
  // have kept recording regardless - a hot mic feeding a session that no longer
  // accepts it. Stop our capture and reset our own UI, but do NOT call /end:
  // the session belongs to the stage and the remaining speakers are still on it.
  // Same reasoning as the voice-surface lc:rtc-session-ended (LC-613).
  function reconcileStage() {
    disableIfUnsupported();
    if (stageRoom == null) return;
    var panel = document.querySelector('[data-lc-stage][data-room-id="' + stageRoom + '"]');
    if (panel && panel.getAttribute('data-lc-stage-speaker') === '1') return;
    stageRoom = null;
    transcriptId = null;
    stopLocalCapture();
    showBanner(false);
    setToggle(false);
  }
  document.body.addEventListener('htmx:afterSettle', reconcileStage);

  // LC-1131: pure decision for the bleed-through gate (exported for the test).
  // Drop a browser Web Speech caption only when the local-mic VAD is active AND
  // our own echo-cancelled mic has not shown speech within `windowMs` - that
  // caption came from another participant's audio bleeding into our raw mic (the
  // Web Speech engine taps a non-echo-cancelled mic). Fails OPEN (never drops)
  // when the VAD is inactive, so a surface with no working VAD keeps every
  // caption rather than silencing real speech on a guess.
  function bleedGateDrops(vadActive, lastSpeechAt, now, windowMs) {
    if (!vadActive) return false;
    return now - (lastSpeechAt || 0) > windowMs;
  }

  // LC-1195: the unified call dock (voice_dock.js) drives the shared transcript
  // drawer as its Transcript tab, so expose a deterministic open/close + a read
  // of the current open state. The drawer markup stays shared (layout.html), used
  // by 1:1 calls and huddles unchanged; this is just a programmatic handle on the
  // same showPanel() the toggle/close clicks already use.
  function isPanelOpen() {
    var w = q('[data-lc-caption-wrap]');
    return !!w && !w.classList.contains('hidden');
  }

  // LC-843/LC-1131: the pure decisions, exported for transcribe.test.js.
  window.LetsChatTranscribe = {
    chooseEngine: chooseEngine,
    nearBottom: nearBottom,
    bleedGateDrops: bleedGateDrops,
    capLineMatches: capLineMatches,
    highlightHtml: highlightHtml,
    // LC-1195: container controls for the call dock.
    showPanel: showPanel,
    isPanelOpen: isPanelOpen,
  };

  // Learn the engine (browser vs server STT) up front, then keep toggles in step.
  loadConfig();
})();

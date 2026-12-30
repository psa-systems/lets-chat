// run with `just test-js` (node --test). Drives the real voice.js and
// the real huddle_popout.js together in one VM sandbox over the shared DOM stub
// (test_dom.js), so what is asserted is the seam between them rather than a
// mock of it. The SFU huddle is the join path used here: joinSfu() hands media
// to huddle_sfu.js (stubbed), so a call can be joined and left without
// getUserMedia or RTCPeerConnection, while sharing every presence/UI/teardown
// step with the mesh path.
//
// Covered: which branch scan() takes on a swap (float on an empty swap, float-
// and-mark-busy on a different room's dock, plain unbind), that leave()
// takes the floating panel down with it (the
// Leave button, and call.js accepting a 1:1 DM call), and that the teardown is
// a real one - `voice_leave` on the wire and the SFU session stopped.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const { El } = require('./test_dom.js');

// The room huddle dock as room/huddle.html renders it. `sfu` picks the join
// path; the enclave voice channel page (voice/page.html) differs only in the
// attributes it omits, which voice.js reads as mesh.
// The raised-hands chip + popover, as room/huddle.html renders it. A bare
// subset - just the bits toggleHandsPopover/closeHandsPopover and the
// dismissal listeners touch.
function makeHandsWrap() {
  const wrap = new El('div');
  wrap.className = 'lc-hands-wrap';
  const chip = new El('button');
  chip.setAttribute('data-lc-hands-indicator', '');
  chip.setAttribute('aria-expanded', 'false');
  wrap.appendChild(chip);
  const pop = new El('div');
  pop.setAttribute('data-lc-hands-popover', '');
  pop.hidden = true;
  wrap.appendChild(pop);
  return wrap;
}

function makeDock(roomId, sfu) {
  const root = new El('div');
  root.setAttribute('data-lc-voice-root', '');
  root.setAttribute('data-lc-huddle', '');
  root.setAttribute('data-room-id', String(roomId));
  root.setAttribute('data-self-id', 'u1');
  root.setAttribute('data-self-name', 'Alice');
  root.setAttribute('data-ice-servers', '[]');
  root.setAttribute('data-lc-huddle-sfu', sfu === false ? '0' : '1');
  root.className = 'lc-huddle';
  const bar = new El('div');
  bar.className = 'lc-huddle-bar';
  const join = new El('button');
  join.setAttribute('data-lc-voice-join', '');
  bar.appendChild(join);
  bar.appendChild(makeHandsWrap());
  root.appendChild(bar);
  root.appendChild(new El('video'));
  // The tile grid: createTile / updateTileMedia render into this, so a test
  // that inspects the self tile needs it present.
  const grid = new El('div');
  grid.setAttribute('data-lc-voice-grid', '');
  root.appendChild(grid);
  return root;
}

// The enclave voice channel page root (voice/page.html): the same
// [data-lc-voice-root] contract minus the huddle opt-ins, and no SFU attribute,
// which voice.js reads as mesh. Its bar is .lc-callbar, not .lc-huddle-bar.
function makeVoicePage(roomId) {
  const root = new El('div');
  root.setAttribute('data-lc-voice-root', '');
  root.setAttribute('data-room-id', String(roomId));
  root.setAttribute('data-self-id', 'u1');
  root.setAttribute('data-self-name', 'Alice');
  root.setAttribute('data-ice-servers', '[]');
  const bar = new El('header');
  bar.className = 'lc-callbar';
  root.appendChild(bar);
  root.appendChild(new El('video'));
  return root;
}

// One sandbox holding both modules, with the page structure that matters here:
// the swapped <main id="main"> plus the persistent body a floated dock is
// re-parented into. Document order is real - the page's own dock is inside
// #main and so precedes a floating panel appended to the body.
function load(opts) {
  opts = opts || {};
  const body = new El('body');
  const main = new El('main');
  main.setAttribute('id', 'main');
  body.appendChild(main);
  const bodyListeners = {};
  const documentListeners = {};
  const sent = [];
  const sfuCalls = [];
  const toasts = [];
  let sfuHooks = null;
  let busCb = null;
  const tracks = [{ kind: 'audio', enabled: true, stopped: false, stop() { this.stopped = true; } }];
  const store = new Map();
  let controls = {};

  const document = {
    readyState: 'complete',
    body,
    documentElement: { attributes: [] },
    styleSheets: [],
    createElement: (t) => new El(t),
    getElementById: () => null,
    addEventListener: (type, fn) => { (documentListeners[type] = documentListeners[type] || []).push(fn); },
    dispatchEvent: () => true,
    querySelector: (sel) => body.querySelector(sel),
    querySelectorAll: (sel) => body.querySelectorAll(sel),
  };
  body.addEventListener = (type, fn) => { (bodyListeners[type] = bodyListeners[type] || []).push(fn); };

  const window = {
    innerWidth: 1280,
    innerHeight: 800,
    __lcS: (k, fb) => fb,
    location: { pathname: '/room/7', search: '', hash: '' },
    history: { replaceState: () => {} },
    // every RTCPeerConnection voice.js opens (one per mesh peer) is
    // recorded here so a test can reach a peer's pc to drive its ontrack.
    __lcTestPcs: [],
    // voice.js takes its control-bar dispatch and event bus from here.
    LetsChatRtc: {
      bindControls: (map) => { controls = map; },
      // Capture the inbound-event callback so a test can drive server frames
      // (roster/joined/screen/...) the way the real bus delivers them.
      watchBus: (_bus, _attr, cb) => { busCb = cb; },
      // the shared label setter voice.js (and huddle_popout.js's
      // adopted placeholder) now use instead of a local copy.
      setLabel: (btn, text) => {
        if (!btn) return;
        const l = btn.querySelector('.lc-cbtn-label');
        if (l) l.textContent = text; else btn.textContent = text;
        btn.setAttribute('aria-label', text);
        btn.setAttribute('data-lc-tip', text);
      },
    },
    // the SFU owns media on this path.
    LetsChatHuddleSfu: {
      // keep the hooks so a test can fire onDisconnected as the SFU would.
      start: (_cfg, hooks) => { sfuCalls.push('start'); sfuHooks = hooks; return Promise.resolve(true); },
      stop: () => { sfuCalls.push('stop'); },
      // the SFU screen toggle. `sfuScreenError` makes it reject (a real
      // failure, e.g. Linux missing GStreamer/PipeWire); otherwise it resolves.
      toggleScreen: () => (opts.sfuScreenError ? Promise.reject(opts.sfuScreenError) : Promise.resolve(true)),
      // mid-share source switch. Records the call so a test can assert the
      // Change-source control delegates to it; `sfuSwitchError` makes it reject.
      switchScreen: () => { sfuCalls.push('switch-screen'); return opts.sfuSwitchError ? Promise.reject(opts.sfuSwitchError) : Promise.resolve(true); },
    },
    __lcToast: (kind, msg) => { toasts.push([kind, msg]); },
    __lcNotify: (kind, msg) => { toasts.push([kind, msg]); },
    // the mesh path takes its mic through the pinned-device module.
    LetsChatDevices: {
      getUserMedia: () => Promise.resolve({
        id: 'stream-1',
        getTracks: () => tracks.slice(),
        getAudioTracks: () => tracks.filter((t) => t.kind === 'audio'),
        // A mesh screen share adds/removes its video track on this same local
        // stream (toggleScreen/switchScreenSource), so the mock needs to track
        // that, not just the fixed audio track the mic tests use.
        getVideoTracks: () => tracks.filter((t) => t.kind === 'video'),
        addTrack: (t) => { if (tracks.indexOf(t) === -1) tracks.push(t); },
        removeTrack: (t) => { const i = tracks.indexOf(t); if (i >= 0) tracks.splice(i, 1); },
      }),
      applySpeaker: () => {},
    },
  };

  const sandbox = {
    window,
    document,
    navigator: {
      // `noScreenshare` drops getDisplayMedia entirely, as the macOS <= 12
      // desktop webview does (it exposes no screen capture at all).
      mediaDevices: opts.noScreenshare ? {} : {
        getDisplayMedia: opts.getDisplayMedia || (() => new Promise(() => {})),
      },
    },
    localStorage: {
      getItem: (k) => (store.has(k) ? store.get(k) : null),
      setItem: (k, v) => store.set(k, String(v)),
    },
    console: { warn: () => {}, log: () => {}, error: () => {} },
    alert: () => {},
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    Promise,
    URLSearchParams,
    CustomEvent: class { constructor(t, o) { this.type = t; this.detail = o && o.detail; } },
    // minimal WebRTC stubs so a test can drive the mesh receiver path
    // (createTile/bindRemoteVideo/applyScreen over a peer's remoteStream). Only
    // the methods voice.js actually calls are present.
    MediaStream: class {
      constructor(tracks) { this._tracks = tracks ? tracks.slice() : []; }
      getTracks() { return this._tracks.slice(); }
      getVideoTracks() { return this._tracks.filter((t) => t.kind === 'video'); }
      getAudioTracks() { return this._tracks.filter((t) => t.kind === 'audio'); }
      addTrack(t) { if (this._tracks.indexOf(t) === -1) this._tracks.push(t); }
      removeTrack(t) { const i = this._tracks.indexOf(t); if (i >= 0) this._tracks.splice(i, 1); }
    },
    RTCPeerConnection: class {
      constructor() {
        this._senders = [];
        this.connectionState = 'new';
        this.localDescription = {};
        this.ontrack = this.onicecandidate = this.onnegotiationneeded = this.onconnectionstatechange = null;
        try { window.__lcTestPcs.push(this); } catch (e) {}
      }
      addTrack(track) { const s = { track, replaceTrack(t) { this.track = t; return Promise.resolve(); } }; this._senders.push(s); return s; }
      getSenders() { return this._senders.slice(); }
      addIceCandidate() { return Promise.resolve(); }
      setLocalDescription() { return Promise.resolve(); }
      setRemoteDescription() { return Promise.resolve(); }
      createOffer() { return Promise.resolve({}); }
      createAnswer() { return Promise.resolve({}); }
      close() {}
    },
  };
  sandbox.globalThis = sandbox;
  vm.createContext(sandbox);
  // Load order matches base.html: voice.js, then huddle_popout.js.
  for (const f of ['voice.js', 'huddle_popout.js']) {
    vm.runInContext(fs.readFileSync(path.join(__dirname, f), 'utf8'), sandbox);
  }

  const fire = (type, detail) => {
    (bodyListeners[type] || []).forEach((fn) => fn({ type, detail, target: body }));
  };
  // Drives the document-level pointerdown/keydown listeners (the
  // close-on-outside-click / close-on-Escape behavior) with a fake event
  // carrying whatever target/key a test needs.
  const fireDoc = (type, evt) => {
    (documentListeners[type] || []).forEach((fn) => fn(Object.assign({ type, stopPropagation: () => {} }, evt)));
  };
  // A live socket, as layout.html's htmx:wsOpen handler supplies one.
  fire('htmx:wsOpen', { socketWrapper: { send: (s) => sent.push(JSON.parse(s)) } });

  return {
    body,
    main,
    sent,
    sfuCalls,
    tracks,
    fire,
    fireDoc,
    win: window,
    localStorage: sandbox.localStorage, // voice.js reads the bare global
    voice: window.LetsChatVoice,
    popout: window.LetsChatHuddlePopout,
    join: () => controls['[data-lc-voice-join]'](),
    screenClick: () => controls['[data-lc-voice-screen]'](),
    switchClick: () => controls['[data-lc-voice-screen-switch]'](), //
    handClick: () => controls['[data-lc-voice-hand]'](), //
    handsChipClick: () => controls['[data-lc-hands-indicator]'](),
    toasts,
    sfuHooks: () => sfuHooks,
    // Deliver one inbound server frame as a bus node (data-* attributes), the
    // way LetsChatRtc.watchBus would hand it to voice.js's handleEvent.
    event: (attrs) => {
      const n = new El('div');
      Object.keys(attrs).forEach((k) => n.setAttribute(k, String(attrs[k])));
      if (busCb) busCb(n);
    },
    leaveClick: () => controls['[data-lc-voice-leave]'](),
    // htmx swapped #main: the old dock is gone from the document, and whatever
    // the new page rendered is in its place. A floating panel lives on the body,
    // outside #main, so the swap does not touch it.
    swap: (next) => {
      main.replaceChildren();
      if (next) main.appendChild(next);
      fire('htmx:afterSettle');
    },
  };
}

// A joined call on room 7's dock, as the page it was joined from.
function joined(opts) {
  const h = load(opts);
  const dock = makeDock(7);
  h.main.appendChild(dock);
  h.fire('htmx:afterSettle');           // scan() binds the page's dock
  h.join();
  assert.equal(h.voice.isJoined(), true, 'setup: the call is live');
  return Object.assign(h, { dock });
}

test('a swap with no dock in the page floats the live one instead of leaving', () => {
  const h = joined();

  h.swap(null);                         // navigated to a page with no voice root

  assert.equal(h.voice.isJoined(), true, 'the call outlives the page it started on');
  assert.equal(h.popout.isPopped(), true);
  assert.equal(h.popout.roomId(), '7');
  assert.equal(h.dock.parentNode, h.body, 'the LIVE dock is re-parented outside #main');
  assert.equal(h.dock.classList.contains('lc-huddle--float'), true);
  assert.deepEqual(h.sfuCalls, ['start'], 'no teardown ran');
  assert.equal(h.sent.filter((f) => f.type === 'voice_leave').length, 0);
});

test('the floated dock survives further swaps, and its own room shows the bring-back placeholder', () => {
  const h = joined();
  h.swap(null);

  // Another room with a huddle: busy note, nothing joined and nothing dropped.
  const other = makeDock(9);
  h.main.appendChild(other);
  h.fire('htmx:afterSettle');
  assert.equal(other.hasAttribute('data-lc-huddle-busy'), true);
  assert.equal(h.voice.isJoined(), true);
  assert.equal(h.popout.roomId(), '7', 'still bound to the live room');

  // Back to room 7: its re-rendered dock becomes the bring-back placeholder.
  other.remove();
  const fresh = makeDock(7);
  h.main.appendChild(fresh);
  h.fire('htmx:afterSettle');
  assert.equal(fresh.parentNode, null, 'no second dock for the live room');
  assert.ok(h.body.querySelector('[data-lc-huddle-placeholder][data-room-id="7"]'));
  assert.equal(h.voice.isJoined(), true);

  // Bringing it back re-docks the same live element.
  h.popout.bringBack();
  assert.equal(h.popout.isPopped(), false);
  assert.equal(h.dock.parentNode, h.main, 'the live dock goes back into the page');
  assert.equal(h.dock.classList.contains('lc-huddle--float'), false);
  assert.equal(h.voice.isJoined(), true);
});

// clicking the voice channel you are ALREADY in (a boosted nav back to
// the same room, with the call live and NOT yet floated) used to leave the call -
// bindRoot saw a fresh dock element and ended the session. It must preserve the
// call by floating it out, exactly like navigating to a text room or another
// enclave, leaving a bring-back placeholder in the page.
test('re-entering the voice room you are in floats the call instead of leaving it', () => {
  const h = joined();                   // live on room 7's dock, in the page (not floated)

  const fresh = makeDock(7);            // a boosted nav re-renders room 7's dock as a NEW element
  h.swap(fresh);

  assert.equal(h.voice.isJoined(), true, 'the call is NOT left when re-entering its own room');
  assert.equal(h.popout.isPopped(), true, 'the live call floated (popped out)');
  assert.equal(h.sent.filter((f) => f.type === 'voice_leave').length, 0, 'no voice_leave was sent');
  assert.equal(fresh.parentNode, null, 'the fresh same-room dock is not kept as a second dock');
  assert.ok(h.body.querySelector('[data-lc-huddle-placeholder][data-room-id="7"]'),
    'the page shows a bring-back placeholder for the room');
});

test('leaving from the floating dock tears the call down and removes the panel', () => {
  const h = joined();
  h.swap(null);

  h.leaveClick();                       // Leave, pressed on the floating dock

  assert.equal(h.voice.isJoined(), false);
  assert.deepEqual(h.sfuCalls, ['start', 'stop'], 'media is stopped');
  assert.equal(h.sent.filter((f) => f.type === 'voice_leave').length, 1, 'the roster is told');
  assert.equal(h.popout.isPopped(), false);
  assert.equal(h.body.contains(h.dock), false, 'no orphaned panel outlives the call');
});

test('accepting a 1:1 DM call ends the voice channel and leaves no orphaned panel', () => {
  const h = joined();
  h.swap(null);                         // reading another page, call floating

  // call.js:552-555, verbatim.
  if (h.voice && h.voice.isJoined()) h.voice.leave();

  assert.equal(h.voice.isJoined(), false);
  assert.deepEqual(h.sfuCalls, ['start', 'stop']);
  assert.equal(h.sent.filter((f) => f.type === 'voice_leave').length, 1);
  assert.equal(h.popout.isPopped(), false, 'the float is released, not left behind');
  assert.equal(h.body.contains(h.dock), false, 'no orphaned panel over the DM call');
});

test('a DM call accepted while the dock is still docked leaves exactly as before', () => {
  const h = joined();

  if (h.voice && h.voice.isJoined()) h.voice.leave();

  assert.equal(h.voice.isJoined(), false);
  assert.deepEqual(h.sfuCalls, ['start', 'stop']);
  assert.equal(h.sent.filter((f) => f.type === 'voice_leave').length, 1);
  assert.equal(h.popout.isPopped(), false);
});

test('the enclave voice channel page floats too, and its mesh leave releases the float', async () => {
  const h = load();
  h.main.appendChild(makeVoicePage(7));
  h.fire('htmx:afterSettle');
  h.join();
  await Promise.resolve();              // getUserMedia resolves
  await Promise.resolve();
  assert.equal(h.voice.isJoined(), true, 'setup: the mesh call is live');
  const page = h.main.childNodes[0];

  h.swap(null);

  assert.equal(h.voice.isJoined(), true, 'the voice channel outlives its page');
  assert.equal(page.parentNode, h.body);
  assert.equal(page.classList.contains('lc-huddle--float'), true);

  h.leaveClick();

  // leave()'s mesh branch is a different function body from the SFU one above:
  // it must release the float as well, and stop the local tracks.
  assert.equal(h.voice.isJoined(), false);
  assert.equal(h.popout.isPopped(), false, 'no orphaned panel on the mesh path');
  assert.equal(h.body.contains(page), false);
  assert.equal(h.sent.filter((f) => f.type === 'voice_leave').length, 1);
  assert.equal(h.tracks[0].stopped, true, 'the microphone is released');
});

// a getDisplayMedia failure other than the user cancelling the
// picker (e.g. missing GStreamer/PipeWire packages on Linux) used to only
// console.warn + voiceDiag, so the share button just did nothing with no
// clue why.
test('a getDisplayMedia failure other than cancel notifies the call UI', async () => {
  const err = Object.assign(new Error('not found'), { name: 'NotFoundError' });
  const h = load({ getDisplayMedia: () => Promise.reject(err) });
  h.main.appendChild(makeVoicePage(7));
  h.fire('htmx:afterSettle');
  h.join();
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(h.voice.isJoined(), true, 'setup: the mesh call is live');

  h.screenClick();
  await Promise.resolve();
  await Promise.resolve();

  const errs = h.toasts.filter((t) => t[0] === 'err');
  assert.equal(errs.length, 1, 'exactly one error notification');
  assert.match(errs[0][1], /Screen sharing failed/);
  h.leaveClick(); // voice.js intervals keep the node test runner alive otherwise
});

// the user dismissing the picker (NotAllowedError/AbortError) is not
// a fault - no notification for that case.
test('cancelling the screen picker does not notify', async () => {
  const err = Object.assign(new Error('cancelled'), { name: 'NotAllowedError' });
  const h = load({ getDisplayMedia: () => Promise.reject(err) });
  h.main.appendChild(makeVoicePage(7));
  h.fire('htmx:afterSettle');
  h.join();
  await Promise.resolve();
  await Promise.resolve();

  h.screenClick();
  await Promise.resolve();
  await Promise.resolve();

  assert.equal(h.toasts.length, 0, 'a user cancel is not a fault');
  h.leaveClick();
});

// the "Change source" control swaps the shared source mid-share. On the
// SFU path it delegates to LetsChatHuddleSfu.switchScreen (which replaceTracks the
// published screen track). Here we assert the dispatch + the while-sharing gate.
test('Change source delegates to the SFU switch, but only while sharing', async () => {
  const h = joined(); // SFU call live
  await Promise.resolve();

  // Not sharing yet: the control is a no-op (no switch, no error toast).
  h.switchClick();
  await Promise.resolve();
  assert.ok(!h.sfuCalls.includes('switch-screen'), 'no switch when nothing is shared');
  assert.equal(h.toasts.length, 0, 'the no-op path never toasts');

  // Start a share, then switch: it delegates to the SFU switch.
  h.screenClick();
  await Promise.resolve();
  await Promise.resolve();
  h.switchClick();
  await Promise.resolve();
  await Promise.resolve();
  assert.ok(h.sfuCalls.includes('switch-screen'), 'Change source delegates to the SFU switch while sharing');

  h.leaveClick();
});

test('a Change-source failure (not a user cancel) notifies the call UI', async () => {
  const err = Object.assign(new Error('switch failed'), { name: 'NotFoundError' });
  const h = joined({ sfuSwitchError: err });
  await Promise.resolve();
  h.screenClick();
  await Promise.resolve();
  await Promise.resolve();
  h.switchClick();
  await Promise.resolve();
  await Promise.resolve();
  const errs = h.toasts.filter((t) => t[0] === 'err');
  assert.equal(errs.length, 1, 'exactly one error notification');
  assert.match(errs[0][1], /Screen sharing failed/);
  h.leaveClick();
});

// The huddle's mesh transport (no SFU) gets the same Change-source control as
// the SFU path above. Here the picker re-invoke swaps localStream's screen
// track via addTrack/removeTrack (this harness's RTCPeerConnection stub has no
// getTransceivers, so swapPeerVideo falls to its addTrack fallback rather than
// replaceTrack - the local-stream/self-tile swap under test is transport-
// agnostic either way); the old source is stopped only once the swap settles,
// never before, so the share never drops in between.
test('a huddle screen-share session on the mesh path can switch source without dropping', async () => {
  const sources = [];
  function newSource() {
    const t = { kind: 'video', readyState: 'live', stopped: false, onended: null, stop() { this.stopped = true; } };
    sources.push(t);
    return t;
  }
  const h = load({ getDisplayMedia: () => Promise.resolve({ getVideoTracks: () => [newSource()] }) });
  const dock = makeDock(7, false); // sfu=false -> the mesh path
  h.main.appendChild(dock);
  h.fire('htmx:afterSettle');
  h.join();
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(h.voice.isJoined(), true, 'setup: the mesh huddle call is live');

  h.screenClick(); // start sharing
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(sources.length, 1, 'setup: the first source is captured');
  const first = sources[0];
  assert.equal(first.stopped, false, 'the first source is live');

  h.switchClick(); // switch source mid-share, same control as the 1:1 bar
  await Promise.resolve();
  await Promise.resolve();

  assert.equal(sources.length, 2, 'the picker was re-invoked for the switch');
  const second = sources[1];
  assert.equal(first.stopped, true, 'the old source is stopped once the new one is in place');
  assert.equal(second.stopped, false, 'the new source stays live - the share never dropped');
  assert.equal(h.toasts.length, 0, 'switching source is not a fault');

  h.leaveClick();
});

// a peer's raise-hand event sets a persistent badge on their tile, and
// lowering clears it. The badge rides the same voice bus as mute/screen.
test('a hand event toggles the raised-hand badge on a peer tile', () => {
  const h = joined();
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  h.sfuHooks().addTile('u2', 'Bob');
  const tile = grid.querySelector('[data-lc-voice-tile="u2"]');
  assert.equal(tile.hasAttribute('data-hand'), false, 'no hand to start');

  h.event({ 'data-room-id': 7, 'data-kind': 'hand', 'data-user-id': 'u2', 'data-payload': '1' });
  assert.equal(tile.hasAttribute('data-hand'), true, 'the raised hand shows on the tile');

  h.event({ 'data-room-id': 7, 'data-kind': 'hand', 'data-user-id': 'u2', 'data-payload': '0' });
  assert.equal(tile.hasAttribute('data-hand'), false, 'lowering clears the badge');
  h.leaveClick();
});

// A flaky reconnect can make LiveKit evict and re-admit our own identity; a
// stray ParticipantDisconnected carrying our id must never drop our own card
// (the "can't see my own tile" report). The remote-participant removeTile hook
// ignores self, the same way addTile does.
test('a stray SFU removeTile for your own id never drops your card', () => {
  const h = joined();
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  assert.ok(grid.querySelector('[data-lc-voice-tile="u1"]'), 'setup: our own tile exists');

  h.sfuHooks().removeTile('u1'); // our own id, as a reconnect eviction echo would carry it
  assert.ok(grid.querySelector('[data-lc-voice-tile="u1"]'), 'the self tile survives');

  // a genuine remote removeTile still removes that peer's tile.
  h.sfuHooks().addTile('u2', 'Bob');
  assert.ok(grid.querySelector('[data-lc-voice-tile="u2"]'), 'setup: a remote tile');
  h.sfuHooks().removeTile('u2');
  assert.ok(!grid.querySelector('[data-lc-voice-tile="u2"]'), 'a remote tile is still removable');
  h.leaveClick();
});

// If the self card goes missing mid-call (an OOB re-render of the grid, or a
// stray removal during a flaky session), the next WS reconnect heals it. Remote
// tiles get re-seeded by the roster/participant events, but the self tile is
// only built in join(), which does not re-run, so without this the user stares
// at a call showing everyone's card but their own.
test('a reconnect rebuilds the self card when it went missing mid-call', () => {
  const h = joined();
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  grid.querySelector('[data-lc-voice-tile="u1"]').remove();
  assert.ok(!grid.querySelector('[data-lc-voice-tile="u1"]'), 'setup: the self card is gone');

  h.fire('htmx:wsOpen', { socketWrapper: { send: (s) => h.sent.push(JSON.parse(s)) } });
  assert.ok(grid.querySelector('[data-lc-voice-tile="u1"]'), 'the reconnect rebuilds the self card');
  h.leaveClick();
});

// A dropped-then-reconnected hand must not lose its queue position on the
// client either: a reconnect clears the local queue down to self (as every
// reconnect already does for peer mute/screen state) and the server reseeds
// the rest, but the resent self raise must land back where it was, not
// behind peers who raised after the drop.
test('a reconnect while selfHandRaised is true does not reorder the local handQueue', () => {
  const h = joined();
  h.handClick(); // self (u1) raises first
  assert.equal(h.voice.handQueue().join(','), 'u1', 'setup: self raised first');

  // A peer raises after us.
  h.event({ 'data-room-id': 7, 'data-kind': 'hand', 'data-user-id': 'u2', 'data-payload': '1' });
  assert.equal(h.voice.handQueue().join(','), 'u1,u2', 'setup: u2 queued behind self');

  // The socket drops and reopens. Like every other reconnect, the client
  // drops its view of peer state (resetRemoteCallState) down to just itself
  // and resends its own raise.
  const before = h.sent.filter((f) => f.type === 'voice_hand').length;
  h.fire('htmx:wsOpen', { socketWrapper: { send: (s) => h.sent.push(JSON.parse(s)) } });
  const hands = h.sent.filter((f) => f.type === 'voice_hand');
  assert.equal(hands.length, before + 1, 'the reconnect resends our raise');
  assert.equal(hands[hands.length - 1].raised, true);

  // The server reseeds the queue it still holds for everyone but self (u2,
  // who never dropped), then the resent raise comes back restored to its
  // held index rather than appended behind u2.
  h.event({ 'data-room-id': 7, 'data-kind': 'hand', 'data-user-id': 'u2', 'data-payload': '1' });
  h.event({ 'data-room-id': 7, 'data-kind': 'hand', 'data-user-id': 'u1', 'data-payload': '1' });

  assert.equal(h.voice.handQueue().join(','), 'u1,u2',
    'the reconnect must not push self behind a peer who kept their place');
  h.leaveClick();
});

// our own raise-hand toggle broadcasts a voice_hand frame and flips the
// button's pressed state; toggling again lowers it.
test('the raise-hand control broadcasts and toggles', () => {
  const h = joined();
  h.handClick();
  let hands = h.sent.filter((f) => f.type === 'voice_hand');
  assert.equal(hands.length, 1, 'one voice_hand frame');
  assert.equal(hands[0].raised, true, 'raised');

  h.handClick();
  hands = h.sent.filter((f) => f.type === 'voice_hand');
  assert.equal(hands.length, 2, 'a second frame on the second toggle');
  assert.equal(hands[1].raised, false, 'lowered');
  h.leaveClick();
});

// a peer raising a hand rings the soft cue for everyone else; raising
// your OWN hand stays silent (no need to beep at yourself). The cue reuses
// LetsChatSfx, which self-gates on the notify-sound preference.
test('a peer hand plays the cue, your own hand is silent', () => {
  const h = joined();
  let plays = 0;
  h.win.LetsChatSfx = { playHandRaise: () => { plays += 1; } };

  h.event({ 'data-room-id': 7, 'data-kind': 'hand', 'data-user-id': 'u2', 'data-payload': '1' });
  assert.equal(plays, 1, 'a peer raising a hand rings the cue');

  h.handClick();
  assert.equal(plays, 1, 'raising your own hand does not ring the cue');
  h.leaveClick();
});

// Escape closes the open raised-hands popover and drops aria-expanded,
// mirroring reactions.js's keydown handler.
test('Escape closes the open hands popover', () => {
  const h = joined();
  const chip = h.dock.querySelector('[data-lc-hands-indicator]');
  const pop = h.dock.querySelector('[data-lc-hands-popover]');
  h.handsChipClick();
  assert.equal(pop.hidden, false, 'setup: the chip opened the popover');
  assert.equal(chip.getAttribute('aria-expanded'), 'true');

  h.fireDoc('keydown', { key: 'Escape' });

  assert.equal(pop.hidden, true, 'Escape closed it');
  assert.equal(chip.getAttribute('aria-expanded'), 'false');
  h.leaveClick();
});

// A pointerdown outside .lc-hands-wrap closes the open popover without
// touching any hand state, mirroring reactions.js's pointerdown handler.
test('an outside pointerdown closes the open hands popover without raising or lowering a hand', () => {
  const h = joined();
  const chip = h.dock.querySelector('[data-lc-hands-indicator]');
  const pop = h.dock.querySelector('[data-lc-hands-popover]');
  h.handsChipClick();
  assert.equal(pop.hidden, false, 'setup: the chip opened the popover');

  h.fireDoc('pointerdown', { target: h.body });

  assert.equal(pop.hidden, true, 'the outside pointerdown closed it');
  assert.equal(chip.getAttribute('aria-expanded'), 'false');
  assert.equal(h.sent.filter((f) => f.type === 'voice_hand').length, 0, 'no hand was raised or lowered');
  h.leaveClick();
});

// A pointerdown inside the wrap (e.g. on the trigger chip itself) is left
// alone by the new outside-pointerdown listener; the existing click handler
// on the chip still toggles the popover closed, so there is no regression of
// the pre-existing toggle behavior.
test('clicking the hands chip itself still toggles the popover closed', () => {
  const h = joined();
  const chip = h.dock.querySelector('[data-lc-hands-indicator]');
  const pop = h.dock.querySelector('[data-lc-hands-popover]');
  h.handsChipClick();
  assert.equal(pop.hidden, false, 'setup: open');

  h.fireDoc('pointerdown', { target: chip });
  assert.equal(pop.hidden, false, 'a pointerdown on the chip itself does not close it early');

  h.handsChipClick();
  assert.equal(pop.hidden, true, 'the click still toggles it closed');
  assert.equal(chip.getAttribute('aria-expanded'), 'false');
  h.leaveClick();
});

test('switching enclaves mid-call floats the live dock and marks the new room busy, never leaves', () => {
  const h = joined();

  const other = makeDock(9);
  h.swap(other);                        // room 9's page, rendered by the enclave switch

  // The call is preserved, not ended: the live dock is lifted out of #main and
  // keeps running, exactly like the swap-left-no-dock path.
  assert.equal(h.voice.isJoined(), true, 'the call survives the enclave switch');
  assert.deepEqual(h.sfuCalls, ['start'], 'no teardown ran');
  assert.equal(h.sent.filter((f) => f.type === 'voice_leave').length, 0, 'the roster is not told we left');
  assert.equal(h.popout.isPopped(), true, 'the live dock floated');
  assert.equal(h.popout.roomId(), '7', 'still bound to the room the call is in');
  assert.equal(h.dock.parentNode, h.body, 'the LIVE dock is re-parented outside #main');
  assert.equal(h.dock.classList.contains('lc-huddle--float'), true);

  // The destination room's own dock gets the busy note (one session per tab):
  // its Join is inert while a call is live elsewhere.
  assert.equal(other.hasAttribute('data-lc-huddle-busy'), true, 'the new room shows the busy note');
  assert.equal(other.querySelector('[data-lc-voice-join]').hasAttribute('disabled'), true, 'its Join is disabled');
});

test('a swap with no dock and no live call just unbinds - nothing floats', () => {
  const h = load();
  const dock = makeDock(7);
  h.main.appendChild(dock);
  h.fire('htmx:afterSettle');           // bound, never joined

  h.swap(null);

  assert.equal(h.popout.isPopped(), false);
  assert.equal(dock.classList.contains('lc-huddle--float'), false);
  assert.equal(h.voice.isJoined(), false);
});

test('a float that does not take falls back to leaving, never a live mic with no UI', () => {
  const h = joined();
  h.popout.floatOut = () => {};         // controller present but the lift fails

  h.swap(null);

  assert.equal(h.voice.isJoined(), false, 'the call ends rather than going invisible');
  assert.deepEqual(h.sfuCalls, ['start', 'stop']);
  assert.equal(h.sent.filter((f) => f.type === 'voice_leave').length, 1);
});

// made back/forward an htmx history restore of #main, which fires
// htmx:historyRestore and NOT htmx:afterSettle. scan() must run on both, or a
// restore detaches the dock without floating it (a live mic with no UI) and a
// restore back into the call room renders a second dock beside the float.
test('a history restore that leaves no dock floats the live one, exactly like a swap', () => {
  const h = joined();

  h.main.replaceChildren();             // back/forward restored a page with no voice root
  h.fire('htmx:historyRestore');

  assert.equal(h.voice.isJoined(), true, 'the call outlives the restore');
  assert.equal(h.popout.isPopped(), true, 'the dock floated on htmx:historyRestore');
  assert.equal(h.dock.parentNode, h.body, 'the LIVE dock is re-parented outside #main');
  assert.deepEqual(h.sfuCalls, ['start'], 'no teardown ran');
  assert.equal(h.sent.filter((f) => f.type === 'voice_leave').length, 0);
});

test('a history restore back into the call room shows the placeholder, not a second dock', () => {
  const h = joined();
  h.swap(null);
  assert.equal(h.popout.isPopped(), true);

  const fresh = makeDock(7);
  h.main.replaceChildren();
  h.main.appendChild(fresh);
  h.fire('htmx:historyRestore');

  assert.equal(fresh.parentNode, null, 'no second dock for the live room');
  assert.ok(h.body.querySelector('[data-lc-huddle-placeholder][data-room-id="7"]'));
  assert.equal(h.voice.isJoined(), true);
  assert.equal(h.popout.roomId(), '7');
});

// an SFU-side disconnect the client did not ask for must end the
// huddle, or voice.js keeps `joined` true with no media.
test('an SFU disconnect leaves the huddle, releases the float and tells the user', () => {
  const h = joined();
  h.swap(null);                         // floated, as after a navigation
  assert.equal(h.popout.isPopped(), true);

  h.sfuHooks().onDisconnected('SERVER_SHUTDOWN');

  assert.equal(h.voice.isJoined(), false);
  assert.equal(h.sent.filter((f) => f.type === 'voice_leave').length, 1, 'the server roster is told');
  assert.equal(h.popout.isPopped(), false, 'the floating dock is released');
  assert.equal(h.body.querySelector('.lc-huddle--float'), null, 'no floating panel remains');
  assert.equal(h.toasts.length, 1, 'the user is told');
  assert.equal(h.toasts[0][0], 'err');
});

test('a disconnect after the user already left runs nothing twice', () => {
  const h = joined();
  h.leaveClick();
  assert.equal(h.voice.isJoined(), false);
  const before = h.sent.filter((f) => f.type === 'voice_leave').length;

  h.sfuHooks().onDisconnected('CLIENT_INITIATED');

  assert.equal(h.sent.filter((f) => f.type === 'voice_leave').length, before, 'no second voice_leave');
  assert.equal(h.toasts.length, 0, 'nothing to tell: the user chose to leave');
});

test('the voice_screen echo of our own share does not hide the SFU self tile', () => {
  const h = joined();
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  const tile = grid.querySelector('[data-lc-voice-tile="u1"]');
  const video = tile.querySelector('[data-lc-voice-video]');

  // huddle_sfu.js attached our live screen track and marked the tile as video.
  h.sfuHooks().setHasVideo('u1', true);
  h.sfuHooks().setScreen('u1', true);
  assert.equal(video.style.display, '', 'precondition: the share is visible');
  assert.equal(tile.getAttribute('data-media'), 'video');

  // The server echoes our own voice_screen back to us; handleEvent runs
  // updateTileMedia(self). In SFU it must NOT recompute from the null
  // localStream and hide the live share (the black-out bug).
  h.event({ 'data-room-id': 7, 'data-kind': 'screen', 'data-user-id': 'u1', 'data-payload': '1' });

  assert.equal(video.style.display, '', 'the self share stays visible after its own echo');
  assert.equal(tile.getAttribute('data-media'), 'video', 'the self tile stays a video tile');
  assert.equal(tile.getAttribute('data-screen'), 'true', 'the share pin is still set');
});

test('the screen echo still nudges a REMOTE peer tile (the self skip is self-only)', () => {
  const h = joined();
  const grid = h.dock.querySelector('[data-lc-voice-grid]');

  // A remote peer marked as video, whose track has since gone dead (a frozen
  // last frame after they stopped sharing). Their voice_screen=false echo must
  // still run updateTileMedia for them and revert the frozen frame - the self
  // skip added for the black-out fix must not swallow the remote nudge.
  h.sfuHooks().addTile('u2', 'Bob');
  const tile = grid.querySelector('[data-lc-voice-tile="u2"]');
  const video = tile.querySelector('[data-lc-voice-video]');
  h.sfuHooks().setHasVideo('u2', true);
  video.srcObject = { getVideoTracks: () => [{ readyState: 'ended', muted: false }] };
  assert.equal(tile.getAttribute('data-media'), 'video', 'precondition: shown as video');

  h.event({ 'data-room-id': 7, 'data-kind': 'screen', 'data-user-id': 'u2', 'data-payload': '0' });

  assert.equal(tile.getAttribute('data-media'), 'audio', 'the remote peer nudge still fires');
});

// a REMOTE peer's share logs that we are receiving it, once, over the
// voice_diag socket frame the admin voice log renders. A healthy tile (frames
// decoding, track live) produces no blackout error.
test('a remote peer screen share sends a "receiving" diag and no blackout when healthy', async () => {
  const h = joined();
  h.win.__lcScreenBlackoutMs = 5; // keep the one-shot check short so no real 4s timer lingers
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  h.sfuHooks().addTile('u2', 'Bob');
  const tile = grid.querySelector('[data-lc-voice-tile="u2"]');
  const video = tile.querySelector('[data-lc-voice-video]');
  video.videoWidth = 640;
  video.videoHeight = 480;
  video.srcObject = { getVideoTracks: () => [{ muted: false, readyState: 'live' }] };

  h.event({ 'data-room-id': 7, 'data-kind': 'screen', 'data-user-id': 'u2', 'data-payload': '1' });

  const diag = h.sent.filter((f) => f.type === 'voice_diag');
  assert.ok(diag.some((f) => f.detail === 'screen: receiving from peer u2' && f.level === 'diag'),
    'the receiving line is logged as an informational diag');

  await new Promise((r) => setTimeout(r, 30)); // let the blackout check run
  assert.equal(h.sent.filter((f) => f.detail === 'screen blackout: peer u2 (no frames)').length, 0,
    'a healthy tile does not log a blackout');
});

// the per-viewer black-out signal. A few seconds after a remote share
// goes active, a tile that decoded no frames logs one error, as kind error.
test('a remote screen that renders no frames logs a blackout error once', async () => {
  const h = joined();
  h.win.__lcScreenBlackoutMs = 5;
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  h.sfuHooks().addTile('u2', 'Bob');
  const tile = grid.querySelector('[data-lc-voice-tile="u2"]');
  const video = tile.querySelector('[data-lc-voice-video]');

  h.event({ 'data-room-id': 7, 'data-kind': 'screen', 'data-user-id': 'u2', 'data-payload': '1' });
  // This viewer decodes nothing (videoWidth/Height stay 0).
  video.videoWidth = 0;
  video.videoHeight = 0;

  await new Promise((r) => setTimeout(r, 30));
  const black = h.sent.filter((f) => f.detail === 'screen blackout: peer u2 (no frames)');
  assert.equal(black.length, 1, 'exactly one blackout error for the share');
  assert.equal(black[0].level, 'error', 'logged as an error, not a diag');

  // The share stopping clears the record so a later re-check cannot double-log.
  h.event({ 'data-room-id': 7, 'data-kind': 'screen', 'data-user-id': 'u2', 'data-payload': '0' });
  await new Promise((r) => setTimeout(r, 10));
  assert.equal(h.sent.filter((f) => f.detail === 'screen blackout: peer u2 (no frames)').length, 1,
    'no second blackout after the share stopped');
});

// a failed mesh connection auto-restarts ICE instead of waiting for
// the user to rejoin - but only on the offerer (impolite) side, once per
// failure edge, and only while actually 'failed'. This pins that guard.
test('selfQualityBucket flags the self tile only on shared trouble', () => {
  const b = load().voice.selfQualityBucket;
  // Nothing to measure (alone, or no stats yet) -> hidden.
  assert.equal(b([]), null, 'no peers -> no self signal');
  assert.equal(b(undefined), null, 'undefined -> no self signal');
  // All good -> good.
  assert.equal(b(['good', 'good', 'good']), 'good');
  // One bad of three is that peer's problem, not yours.
  assert.equal(b(['good', 'good', 'degraded']), 'good', 'a single bad peer does not redden self');
  // A majority bad means the trouble is shared (your link) -> worst bucket.
  assert.equal(b(['good', 'degraded', 'degraded']), 'degraded', 'majority degraded flags self');
  assert.equal(b(['failed', 'degraded', 'reconnecting']), 'failed', 'shows the worst shared bucket');
  // Your only peer path being bad is, by definition, your shared path.
  assert.equal(b(['degraded']), 'degraded', 'a lone bad peer path flags self');
});

test('shouldAutoIceRestart gates the connection-failed auto-recovery', () => {
  const g = load().voice.shouldAutoIceRestart;
  // Offerer (impolite => polite=false), first failure: restart.
  assert.equal(g(false, false, 'failed'), true, 'offerer restarts a failed pc');
  // Polite side waits for the offerer's fresh offer (no glare).
  assert.equal(g(true, false, 'failed'), false, 'polite side does not restart');
  // Already tried this edge: do not restart again (no storm).
  assert.equal(g(false, true, 'failed'), false, 'one restart per failure edge');
  // Any non-failed state never restarts, whatever the role.
  for (const s of ['connected', 'connecting', 'disconnected', 'new', 'closed']) {
    assert.equal(g(false, false, s), false, `no restart while ${s}`);
  }
});

// the voice diagnostics were too thin to act on (bare "ice failed",
// "frames ?/?"). summarizeStats + the label builders turn a getStats() report
// into an actionable one-liner: the real route, whether RTP is arriving, and
// (on failure) what was gathered. These are pure, so they run on fixtures.
test('summarizeStats + labels read route, frames, and failure cause', () => {
  const v = load().voice;
  // A healthy pair: host(local) <-> srflx(remote), 42ms, video arriving+decoding.
  const ok = [
    { type: 'transport', selectedCandidatePairId: 'pair1' },
    { type: 'candidate-pair', id: 'pair1', state: 'succeeded', nominated: true, currentRoundTripTime: 0.042, localCandidateId: 'L', remoteCandidateId: 'R' },
    { type: 'local-candidate', id: 'L', candidateType: 'host' },
    { type: 'remote-candidate', id: 'R', candidateType: 'srflx' },
    { type: 'inbound-rtp', kind: 'video', framesDecoded: 90, framesReceived: 100, bytesReceived: 2048, frameWidth: 1280, frameHeight: 720 },
  ];
  const s = v.summarizeStats(ok);
  assert.equal(s.localType, 'host');
  assert.equal(s.remoteType, 'srflx');
  assert.equal(s.rtt, 42);
  assert.equal(v.iceOkLabel(s), 'via host/srflx rtt 42ms');
  assert.equal(v.framesLabel(s), 'frames 90/100 2KB 1280x720 via host/srflx');

  // Failure with NO connected pair: name the gathered candidate types, which
  // exposes a missing srflx/relay (STUN/TURN gap) - the field-report cause.
  const failHostOnly = [
    { type: 'local-candidate', id: 'L1', candidateType: 'host' },
  ];
  assert.equal(v.iceFailLabel(v.summarizeStats(failHostOnly)), 'no connected pair; gathered host');
  assert.equal(v.iceFailLabel(v.summarizeStats([])), 'no connected pair; gathered none');

  // Arriving but not decoding (bytes > 0, 0 decoded) vs the old bare "?/?".
  const stalled = [{ type: 'inbound-rtp', mediaType: 'video', framesDecoded: 0, framesReceived: 0, bytesReceived: 5120 }];
  assert.equal(v.framesLabel(v.summarizeStats(stalled)), 'frames 0/0 5KB');
  // No video stats at all -> frames ?/? (still honest, but now the ONLY ?/? case).
  assert.equal(v.framesLabel(v.summarizeStats([])), 'frames ?/?');
});

// viewer-local tile focus. setFocus promotes one tile to the stage on
// this viewer's screen and suspends the sharer-driven auto layout; the choice
// never goes on the wire. The per-tile button drives the same entry point (not
// exercised here: the DOM stub's addEventListener is a no-op).
test('setFocus stages one tile and setFocus(null) restores the auto layout', () => {
  const h = joined();
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  h.sfuHooks().addTile('u2', 'Bob');
  h.sfuHooks().addTile('u3', 'Cara');

  h.voice.setFocus('u2');
  assert.equal(grid.classList.contains('lc-voice-grid--focus'), true, 'the grid enters focus mode');
  assert.equal(grid.querySelector('[data-lc-voice-tile="u2"]').hasAttribute('data-lc-focus'), true, 'u2 is the stage');
  assert.equal(grid.querySelectorAll('[data-lc-focus]').length, 1, 'exactly one tile is focused');
  // The focus button reflects the state for the screen reader.
  const btn = grid.querySelector('[data-lc-voice-tile="u2"]').querySelector('[data-lc-voice-focus-btn]');
  assert.equal(btn.getAttribute('aria-pressed'), 'true');

  // Focusing another tile moves the stage, it does not add a second one.
  h.voice.setFocus('u3');
  assert.equal(grid.querySelector('[data-lc-voice-tile="u2"]').hasAttribute('data-lc-focus'), false, 'u2 released');
  assert.equal(grid.querySelector('[data-lc-voice-tile="u3"]').hasAttribute('data-lc-focus'), true, 'u3 is the stage');
  assert.equal(grid.querySelectorAll('[data-lc-focus]').length, 1);

  h.voice.setFocus(null);
  assert.equal(grid.classList.contains('lc-voice-grid--focus'), false, 'focus mode cleared');
  assert.equal(grid.querySelectorAll('[data-lc-focus]').length, 0, 'no tile stays focused');

  // Nothing about this left the client.
  assert.equal(h.sent.filter((f) => /focus/i.test(f.type || '')).length, 0, 'focus is never sent to peers');
});

test('a focused peer leaving drops the grid out of focus mode', () => {
  const h = joined();
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  h.sfuHooks().addTile('u2', 'Bob');
  h.voice.setFocus('u2');
  assert.equal(grid.classList.contains('lc-voice-grid--focus'), true, 'precondition: focused on u2');

  h.sfuHooks().removeTile('u2');
  assert.equal(grid.classList.contains('lc-voice-grid--focus'), false, 'the stage class is dropped with the tile');
  assert.equal(grid.querySelectorAll('[data-lc-focus]').length, 0);
});

// the equal-gallery state. The per-tile button shows Shrink on whichever
// tile is currently big (a focused tile, or - in the auto layout - the data-screen
// sharer) and Expand on the rest; Shrink collapses the grid to an equal gallery so
// the big tile can be made small. Viewer-local, never sent to peers.
test('setGallery collapses the grid to an equal gallery and clears focus', () => {
  const h = joined();
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  h.sfuHooks().addTile('u2', 'Bob');

  h.voice.setFocus('u2');
  const u2 = grid.querySelector('[data-lc-voice-tile="u2"]');
  assert.equal(u2.hasAttribute('data-lc-staged'), true, 'the focused tile is the staged tile');
  const u2btn = u2.querySelector('[data-lc-voice-focus-btn]');
  assert.equal(u2btn.getAttribute('aria-pressed'), 'true', 'its button offers Shrink');

  h.voice.setGallery(true);
  assert.equal(grid.classList.contains('lc-voice-grid--gallery'), true, 'gallery mode on');
  assert.equal(grid.classList.contains('lc-voice-grid--focus'), false, 'focus cleared by gallery');
  assert.equal(grid.querySelectorAll('[data-lc-staged]').length, 0, 'no tile is the stage in gallery');
  assert.equal(u2btn.getAttribute('aria-pressed'), 'false', 'its button now offers Expand');

  h.voice.setFocus('u2');
  assert.equal(grid.classList.contains('lc-voice-grid--gallery'), false, 'focusing a tile leaves gallery');
  assert.equal(u2.hasAttribute('data-lc-staged'), true, 'u2 is the stage again');

  assert.equal(h.sent.filter((f) => /gallery|focus/i.test(f.type || '')).length, 0, 'never sent to peers');
});

test('the auto-staged sharer is the staged tile, and gallery shrinks it', () => {
  const h = joined();
  h.win.__lcScreenBlackoutMs = 1000000; // keep the one-shot blackout check out of the test window
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  h.sfuHooks().addTile('u2', 'Bob');

  // u2 starts sharing: the sharer auto-takes the stage, so - with NO explicit focus
  // - its tile is the staged one and its button offers Shrink.
  h.event({ 'data-room-id': 7, 'data-kind': 'screen', 'data-user-id': 'u2', 'data-payload': '1' });
  const u2 = grid.querySelector('[data-lc-voice-tile="u2"]');
  assert.equal(u2.getAttribute('data-screen'), 'true', 'precondition: u2 is sharing');
  assert.equal(grid.classList.contains('lc-voice-grid--focus'), false, 'no explicit focus');
  assert.equal(u2.hasAttribute('data-lc-staged'), true, 'the sharer is the auto-staged tile');
  assert.equal(u2.querySelector('[data-lc-voice-focus-btn]').getAttribute('aria-pressed'), 'true');

  // Shrink the sharer -> equal gallery; it is no longer the stage.
  h.voice.setGallery(true);
  assert.equal(grid.classList.contains('lc-voice-grid--gallery'), true);
  assert.equal(u2.hasAttribute('data-lc-staged'), false, 'the sharing tile is shrunk to the gallery');

  // Stopping the share while in gallery leaves gallery untouched.
  h.event({ 'data-room-id': 7, 'data-kind': 'screen', 'data-user-id': 'u2', 'data-payload': '0' });
  assert.equal(grid.classList.contains('lc-voice-grid--gallery'), true, 'gallery survives a sharing change');
});

// viewer-local tile reorder. The drag + keyboard paths both funnel
// through moveTile / moveTileBefore (exposed as reorder.move / reorder.moveBefore);
// the pointer drag itself is not exercised here (the DOM stub has no pointer
// events or elementFromPoint). The order never goes on the wire.
test('reorder.move rearranges the viewer order and clamps at the ends', () => {
  const h = joined();
  h.sfuHooks().addTile('u2', 'Bob');
  h.sfuHooks().addTile('u3', 'Cara');
  h.sfuHooks().addTile('u4', 'Dan');
  assert.equal(h.voice.reorder.ids().join(','), 'u1,u2,u3,u4', 'arrival order to start');

  h.voice.reorder.move('u4', -2);
  assert.equal(h.voice.reorder.ids().join(','), 'u1,u4,u2,u3', 'u4 moved two slots earlier');

  h.voice.reorder.move('u1', -5); // already first
  assert.equal(h.voice.reorder.ids().join(','), 'u1,u4,u2,u3', 'clamped: no change at the start');

  h.voice.reorder.move('u3', 9); // already last
  assert.equal(h.voice.reorder.ids().join(','), 'u1,u4,u2,u3', 'clamped: no change at the end');

  // The order is applied as each non-focused tile's CSS order, in DOM-stable place.
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  assert.equal(grid.querySelector('[data-lc-voice-tile="u4"]').style.order, '1', 'u4 sits in slot 1');
  assert.equal(grid.querySelector('[data-lc-voice-tile="u2"]').style.order, '2');

  assert.equal(h.sent.filter((f) => /order|reorder/i.test(f.type || '')).length, 0, 'order is never sent to peers');
});

test('moveBefore drops a tile ahead of a target, and a leaver is forgotten', () => {
  const h = joined();
  h.sfuHooks().addTile('u2', 'Bob');
  h.sfuHooks().addTile('u3', 'Cara');

  h.voice.reorder.moveBefore('u3', 'u2');
  assert.equal(h.voice.reorder.ids().join(','), 'u1,u3,u2', 'u3 placed before u2');

  h.sfuHooks().removeTile('u3');
  assert.equal(h.voice.reorder.ids().join(','), 'u1,u2', 'a leaving peer drops out of the order');
});

test('a focused tile keeps the stage slot (CSS order:-1), not an inline order', () => {
  const h = joined();
  h.sfuHooks().addTile('u2', 'Bob');
  h.sfuHooks().addTile('u3', 'Cara');
  const grid = h.dock.querySelector('[data-lc-voice-grid]');

  h.voice.setFocus('u3');
  // The focused tile's inline order is cleared so the stylesheet's order:-1 wins;
  // the rest still carry their numeric slot.
  assert.equal(grid.querySelector('[data-lc-voice-tile="u3"]').style.order, '', 'focused tile yields to the CSS stage order');
  assert.equal(grid.querySelector('[data-lc-voice-tile="u1"]').style.order, '0');
  assert.equal(grid.querySelector('[data-lc-voice-tile="u2"]').style.order, '1');

  h.voice.setFocus(null);
  assert.equal(grid.querySelector('[data-lc-voice-tile="u3"]').style.order, '2', 'releasing focus restores its slot');
});

// the mesh-only frozen-frame-after-stop. A mesh share stops via
// replaceTrack(null) on the SAME sender, so the receiver keeps the same live
// (often not even muted) video track. applyScreen(false) force-clears the tile
//, but handleEvent used to then bindRemoteVideo() on the stop, which
// re-derived that still-live track from the peer's remoteStream and re-added the
// frozen frame. (SFU has no peers[] entry, so bindRemoteVideo was a no-op there -
// why the freeze was mesh-only.) The stop must NOT re-derive.
test('a mesh peer stopping a screen share clears the tile, not re-adds the frozen frame', async () => {
  const h = load();
  const dock = makeDock(7, false); // sfu=false -> the mesh path, and it has a grid
  h.main.appendChild(dock);
  h.fire('htmx:afterSettle');
  h.join();
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(h.voice.isJoined(), true, 'setup: the mesh call is live');
  h.win.__lcScreenBlackoutMs = 1000000; // keep the one-shot blackout check out of the test window

  // A remote peer joins; as the newest joiner we offer, which opens a pc.
  h.event({ 'data-room-id': 7, 'data-kind': 'roster', 'data-peers': JSON.stringify([['u2', 'Bob']]) });
  const grid = dock.querySelector('[data-lc-voice-grid]');
  const tile = grid.querySelector('[data-lc-voice-tile="u2"]');
  assert.ok(tile, 'the peer tile exists');
  const video = tile.querySelector('[data-lc-voice-video]');

  // The peer's media arrives: one live screen video track (+ audio). Mesh keeps
  // this same track object through the stop, still live and unmuted - the freeze.
  const pc = h.win.__lcTestPcs[h.win.__lcTestPcs.length - 1];
  const screenTrack = { kind: 'video', readyState: 'live', muted: false };
  const audioTrack = { kind: 'audio', readyState: 'live', muted: false };
  const remoteStream = { getVideoTracks: () => [screenTrack], getAudioTracks: () => [audioTrack] };
  pc.ontrack({ streams: [remoteStream], track: screenTrack });
  assert.equal(video.srcObject.getVideoTracks().length, 1, 'precondition: the peer video is bound');

  h.event({ 'data-room-id': 7, 'data-kind': 'screen', 'data-user-id': 'u2', 'data-payload': '1' });
  assert.equal(tile.getAttribute('data-screen'), 'true', 'precondition: the share is staged');

  // The peer stops sharing (no camera to swap back to).
  h.event({ 'data-room-id': 7, 'data-kind': 'screen', 'data-user-id': 'u2', 'data-payload': '0' });

  assert.equal(video.srcObject.getVideoTracks().length, 0, 'the frozen screen track is cleared, not re-added');
  assert.equal(video.style.display, 'none', 'the tile shows the avatar, not a frozen frame');
  assert.equal(tile.getAttribute('data-media'), 'audio');
  assert.equal(tile.hasAttribute('data-screen'), false, 'the share pin is cleared');

  h.voice.leave(); // stop the mesh speaking/quality intervals so the test process exits
});

// the macOS <= 12 desktop webview exposes no getDisplayMedia, so a
// screen share cannot start. On the SFU path this failed with NO response at
// all - huddle_sfu.toggleScreen swallowed the LiveKit error, so nothing was
// shown and nothing was logged. The share control must now respond and log, and
// must not fall through to the SFU toggle at all.
test('screen share with no getDisplayMedia responds and logs on the SFU path', () => {
  const h = load({ noScreenshare: true });
  const dock = makeDock(7); // SFU
  h.main.appendChild(dock);
  h.fire('htmx:afterSettle');
  h.join();
  assert.equal(h.voice.isJoined(), true, 'setup: the SFU call is live');

  // Without the guard this reaches the SFU toggleScreen (absent from the stub)
  // and throws; with it, the control returns after responding.
  h.screenClick();

  assert.ok(h.toasts.some((t) => t[0] === 'err'), 'the user gets an error notification');
  const diag = h.sent.filter((f) => f.type === 'voice_diag');
  assert.ok(
    diag.some((f) => /getDisplayMedia unavailable/.test(f.detail || '') && f.level === 'error'),
    'the voice log records the unsupported screen share (the SFU path used to be silent)',
  );
  assert.equal(h.voice.isJoined(), true, 'the call is unharmed');

  h.voice.leave();
});

// inside the desktop app the message is specific (macOS 13+ / use a browser),
// not the bare "your browser does not support it".
test('the desktop app shows a macOS-specific screen-share message', () => {
  const h = load({ noScreenshare: true });
  const dock = makeDock(7);
  h.main.appendChild(dock);
  h.fire('htmx:afterSettle');
  h.join();
  h.win.__lcDesktop = true; // the Tauri bridge sets this in the real app

  h.screenClick();

  const errs = h.toasts.filter((t) => t[0] === 'err');
  assert.equal(errs.length, 1, 'exactly one error notification');
  assert.match(errs[0][1], /macOS 13/);

  h.voice.leave();
});

// on a group (SFU) call, a real screen-share failure (not a user-cancel)
// used to be swallowed in huddle_sfu.toggleScreen with no toast and no voice-log
// entry - the Linux "missing GStreamer/PipeWire" case reported as "does nothing".
// voice.js now surfaces an SFU toggle rejection the way the mesh path does.
// detect talking-while-muted and nudge to unmute. The decision core is
// pure (a running state + a fresh mic level + the clock), so it runs here
// without Web Audio: a nudge fires only after sustained muted speech, holds off
// for the cooldown, tolerates word-length gaps, and resets after real silence.
test('muteNudgeStep fires after sustained muted speech, then respects the cooldown and word gaps', () => {
  const step = load().voice.muteNudgeStep;
  const LOUD = 200, QUIET = 5; // around the internal level threshold (20)
  let s = { speakSince: 0, lastLoud: 0, lastNudgeAt: 0 };

  // Unmuted speech never nudges and keeps the sustain window clear.
  let r = step(s, LOUD, 1000, false);
  assert.equal(r.fire, false);
  assert.equal(r.active, false);
  s = r.state;

  // Muted + loud starts the window but does not fire on the first frame.
  r = step(s, LOUD, 2000, true);
  assert.equal(r.fire, false, 'no nudge on the first loud frame');
  assert.equal(r.active, true, 'speech is now tracked');
  s = r.state;

  // Under the sustain threshold (1500ms): still no fire.
  r = step(s, LOUD, 3000, true);
  assert.equal(r.fire, false, 'under the sustain threshold');
  s = r.state;

  // Past 1500ms of sustained speech: fire once.
  r = step(s, LOUD, 3600, true);
  assert.equal(r.fire, true, 'fires after sustained muted speech');
  s = r.state;

  // Right after: the cooldown suppresses a second nudge while still talking.
  r = step(s, LOUD, 4000, true);
  assert.equal(r.fire, false, 'cooldown holds the next nudge');
  s = r.state;

  // A short word gap (<600ms silence) does NOT reset the window.
  r = step(s, QUIET, 4300, true);
  assert.equal(r.active, true, 'a short word gap keeps the window');
  s = r.state;
  r = step(s, LOUD, 4500, true); // speech resumes within the gap
  assert.equal(r.active, true);
  s = r.state;

  // A long silence (>600ms) resets the sustain window.
  r = step(s, QUIET, 6000, true);
  assert.equal(r.active, false, 'a long silence clears the window');
  s = r.state;

  // Unmuting clears any tracked speech immediately.
  r = step(s, LOUD, 6100, false);
  assert.equal(r.active, false);
  s = r.state;

  // Past the 12s cooldown, fresh sustained muted speech nudges again.
  r = step(s, LOUD, 18000, true); s = r.state;       // window restarts
  r = step(s, LOUD, 20000, true);                    // 2s sustained, >12s since last nudge
  assert.equal(r.fire, true, 'nudges again after the cooldown');
});

test('an SFU screen-share failure surfaces a toast and a voice-log entry', async () => {
  const err = Object.assign(new Error('no portal'), { name: 'NotFoundError' });
  const h = load({ sfuScreenError: err }); // getDisplayMedia present; the LiveKit toggle fails
  const dock = makeDock(7); // SFU
  h.main.appendChild(dock);
  h.fire('htmx:afterSettle');
  h.join();
  assert.equal(h.voice.isJoined(), true, 'setup: the SFU call is live');

  h.screenClick();
  await Promise.resolve();
  await Promise.resolve();

  const errs = h.toasts.filter((t) => t[0] === 'err');
  assert.equal(errs.length, 1, 'exactly one error notification');
  assert.match(errs[0][1], /Screen sharing failed/);
  const diag = h.sent.filter((f) => f.type === 'voice_diag');
  assert.ok(diag.some((f) => /screen share failed/.test(f.detail || '') && f.level === 'error'),
    'the failure is recorded in the voice log');

  h.voice.leave();
});

// a flaky connection that drops and reconnects used to silently fall
// out of the server voice roster (the "room counts 3 not 4" report) because
// voice.js never re-asserted its presence, and a teammate's screen share that
// stopped during the gap left the viewer's tile stuck big (the stop event was
// missed). On reconnect voice.js now re-sends voice_join (re-registering the
// roster) and resets its stale view of other tiles' screen state so a share
// that ended during the gap is dropped.
test('a reconnect re-asserts voice presence and clears a stale remote screen pin', async () => {
  const h = load();
  const page = makeVoicePage(7);
  const grid = new El('div');
  grid.setAttribute('data-lc-voice-grid', ''); // makeVoicePage omits it; tiles need it
  page.appendChild(grid);
  h.main.appendChild(page);
  h.fire('htmx:afterSettle');
  h.join();
  await Promise.resolve(); // getUserMedia resolves
  await Promise.resolve();
  const wasJoined = h.voice.isJoined();

  // A remote peer is screen-sharing, so their tile is the staged big tile.
  const peer = new El('div');
  peer.setAttribute('data-lc-voice-tile', 'u2');
  peer.setAttribute('data-screen', 'true');
  grid.appendChild(peer);

  const before = h.sent.filter((f) => f.type === 'voice_join').length;
  // The socket drops and reopens (reconnect). The peer stopped sharing during
  // the gap, so no screen=0 event is delivered here.
  h.fire('htmx:wsOpen', { socketWrapper: { send: (s) => h.sent.push(JSON.parse(s)) } });
  const after = h.sent.filter((f) => f.type === 'voice_join').length;
  const stillStaged = peer.hasAttribute('data-screen');

  h.voice.leave(); // stop the speak-poll interval before any assertion can throw

  assert.equal(wasJoined, true, 'setup: the mesh call is live');
  assert.equal(after, before + 1, 'reconnect re-sends voice_join so the server re-counts us');
  assert.equal(stillStaged, false,
    'a share that ended during the gap no longer leaves the tile stuck staged');
});

// the initial socket open (before the user has joined a call) must NOT
// send a spurious voice_join - only a reconnect while already in a call does.
test('the first socket open before joining does not re-assert presence', () => {
  const h = load();
  h.main.appendChild(makeVoicePage(7));
  h.fire('htmx:afterSettle');
  // Not joined yet: a socket (re)open must not send voice_join.
  h.fire('htmx:wsOpen', { socketWrapper: { send: (s) => h.sent.push(JSON.parse(s)) } });
  assert.equal(h.sent.filter((f) => f.type === 'voice_join').length, 0,
    'no voice_join until the user actually joins the call');
});

// a listener's saved per-participant volume + "mute for me" is private,
// client-side, and re-applied to that participant's tile audio when their tile
// is (re)created - so it sticks across the call and a rejoin. No WS frame.
test('a saved per-participant volume/mute applies to the tile audio on join', () => {
  const h = joined();
  // This viewer's stored preference for u2, set before their tile exists.
  h.localStorage.setItem('lc-voice-audio:u2', JSON.stringify({ v: 40, m: true }));
  const before = h.sent.length;

  h.sfuHooks().addTile('u2', 'Bob');

  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  const tile = grid.querySelector('[data-lc-voice-tile="u2"]');
  const video = tile.querySelector('[data-lc-voice-video]');
  assert.equal(video.volume, 0.4, 'the saved volume is applied as playback gain');
  assert.equal(video.muted, true, 'the saved local mute is applied');
  assert.ok(tile.querySelector('[data-lc-voice-vol]'), 'the volume slider control is present');
  assert.ok(tile.querySelector('[data-lc-voice-localmute]'), 'the mute-for-me toggle is present');
  assert.equal(h.sent.length, before, 'purely local - no WS frame is sent');
  h.leaveClick();
});

// the polished popover - an avatar+name header, a live % readout, and a
// speaker icon whose level reflects the saved volume. Presentation only, built
// from the same stored preference; still no WS frame.
test('the audio popover names the participant and shows the % and level', () => {
  const h = joined();
  h.localStorage.setItem('lc-voice-audio:u2', JSON.stringify({ v: 40, m: false }));
  const before = h.sent.length;
  h.sfuHooks().addTile('u2', 'Bob');

  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  const tile = grid.querySelector('[data-lc-voice-tile="u2"]');
  assert.equal(tile.querySelector('.lc-voice-audio-head-name').textContent, 'Bob',
    'the header names whose controls these are');
  assert.ok(tile.querySelector('.lc-voice-audio-head-avatar'), 'the header shows an avatar');
  assert.equal(tile.querySelector('.lc-voice-audio-volpct').textContent, '40%',
    'the live % readout matches the saved volume');
  const icon = tile.querySelector('.lc-voice-audio-volicon');
  assert.equal(icon.getAttribute('data-level'), 'low', 'a mid-low volume reads as the low level');
  assert.equal(icon.getAttribute('aria-pressed'), 'false', 'not muted');
  assert.equal(h.sent.length, before, 'purely local - no WS frame is sent');
  h.leaveClick();
});

// the speaker icon doubles as the local-mute toggle, so a muted
// participant must read as muted on BOTH the icon and the text button - they
// drive one shared state, not two different mutes.
test('local mute reads in sync on the speaker icon and the toggle', () => {
  const h = joined();
  h.localStorage.setItem('lc-voice-audio:u2', JSON.stringify({ v: 70, m: true }));
  h.sfuHooks().addTile('u2', 'Bob');

  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  const tile = grid.querySelector('[data-lc-voice-tile="u2"]');
  const icon = tile.querySelector('.lc-voice-audio-volicon');
  const mute = tile.querySelector('[data-lc-voice-localmute]');
  assert.equal(icon.getAttribute('data-level'), 'muted', 'the speaker icon shows the muted level');
  assert.equal(icon.getAttribute('aria-pressed'), 'true', 'the icon is a pressed mute toggle');
  assert.equal(mute.getAttribute('aria-pressed'), 'true', 'the text toggle agrees');
  h.leaveClick();
});

// the self tile never gets a per-participant audio menu (you do not
// volume-control yourself).
test('the self tile has no per-participant audio menu', () => {
  const h = joined();
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  const selfTile = grid.querySelector('[data-lc-voice-tile="u1"]');
  assert.ok(selfTile, 'the self tile exists');
  assert.equal(selfTile.querySelector('[data-lc-voice-audio-btn]'), null, 'no audio menu on the self tile');
  h.leaveClick();
});

// a host force-mute is enforced on every RECEIVER (mesh has no server
// media): the target's tile is marked and this viewer silences them; lifting it
// restores them. Rides the same voice bus as mute/hand.
test('a host force-mute silences a remote tile and marks it, lifting restores it', () => {
  const h = joined();
  h.sfuHooks().addTile('u2', 'Bob');
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  const tile = grid.querySelector('[data-lc-voice-tile="u2"]');
  const video = tile.querySelector('[data-lc-voice-video]');

  h.event({ 'data-room-id': 7, 'data-kind': 'forcemute', 'data-user-id': 'u2', 'data-username': 'Alice', 'data-payload': '1' });
  assert.equal(tile.hasAttribute('data-force-muted'), true, 'the tile is marked host-muted');
  assert.equal(video.muted, true, 'this receiver silences the target');

  h.event({ 'data-room-id': 7, 'data-kind': 'forcemute', 'data-user-id': 'u2', 'data-payload': '0' });
  assert.equal(tile.hasAttribute('data-force-muted'), false, 'the mark is cleared on lift');
  assert.equal(video.muted, false, 'the target is audible again');
  h.leaveClick();
});

// being force-muted marks OUR OWN tile (the self path runs: it also
// mutes our mic and locks the unmute, driven off the same selfForceMuted state).
test('being force-muted marks our own tile, cleared when the host lifts it', () => {
  const h = joined();
  const grid = h.dock.querySelector('[data-lc-voice-grid]');
  const selfTile = grid.querySelector('[data-lc-voice-tile="u1"]');
  assert.ok(selfTile, 'the self tile exists');

  h.event({ 'data-room-id': 7, 'data-kind': 'forcemute', 'data-user-id': 'u1', 'data-username': 'Alice', 'data-payload': '1' });
  assert.equal(selfTile.hasAttribute('data-force-muted'), true, 'our own tile shows host-muted');

  h.event({ 'data-room-id': 7, 'data-kind': 'forcemute', 'data-user-id': 'u1', 'data-payload': '0' });
  assert.equal(selfTile.hasAttribute('data-force-muted'), false, 'cleared when the host lifts it');
  h.leaveClick();
});

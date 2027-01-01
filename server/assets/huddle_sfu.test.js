// run with `just test-js` (node --test). huddle_sfu.js is a browser
// IIFE; it is evaluated in a VM sandbox with a fake LiveKit SDK on
// window.LivekitClient (so loadSdk() resolves without a script tag) and a fake
// token endpoint. Pins the one thing the SFU session must get right about
// disconnects: a disconnect the server or network caused reaches voice.js
// through hooks.onDisconnected, and a disconnect stop() asked for does not.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const { El } = require('./test_dom.js');

function load() {
  const src = fs.readFileSync(path.join(__dirname, 'huddle_sfu.js'), 'utf8');
  const rooms = [];
  function Room() {
    this.handlers = {};
    this.remoteParticipants = new Map();
    // Fake local publications: attach() records which element the self tile
    // was bound to (so a test can assert the right local video reached it) and
    // models LiveKit's real behavior of ADDING the track to the element's
    // existing srcObject stream - which is what makes clearing srcObject first
    // matter for the black-out fix.
    const attaches = [];
    function mkTrack(kind) {
      return {
        kind,
        attach: (el) => {
          attaches.push([kind, el]);
          if (!el.srcObject) el.srcObject = { _v: [], getVideoTracks() { return this._v; } };
          el.srcObject._v.push(kind);
        },
      };
    }
    const camTrack = mkTrack('camera');
    const screenTrack = mkTrack('screen');
    this.localParticipant = {
      attaches,
      setMicrophoneEnabled: async () => {},
      isMicrophoneEnabled: true,
      _cam: false,
      isCameraEnabled: false,
      setCameraEnabled: async function (on) { this._cam = on; this.isCameraEnabled = on; },
      setScreenShareEnabled: async () => {},
      getTrackPublication: (src) =>
        src === 'camera' ? { videoTrack: camTrack } : src === 'screenshare' ? { videoTrack: screenTrack } : null,
    };
    this.on = (ev, fn) => { this.handlers[ev] = fn; };
    this.connect = async () => {};
    // LiveKit fires Disconnected for a client-initiated disconnect too.
    this.disconnect = async () => { if (this.handlers.Disconnected) this.handlers.Disconnected('CLIENT_INITIATED'); };
    rooms.push(this);
  }
  const LK = {
    Room,
    RoomEvent: {
      ParticipantConnected: 'ParticipantConnected',
      ParticipantDisconnected: 'ParticipantDisconnected',
      TrackSubscribed: 'TrackSubscribed',
      TrackUnsubscribed: 'TrackUnsubscribed',
      ActiveSpeakersChanged: 'ActiveSpeakersChanged',
      TrackMuted: 'TrackMuted',
      TrackUnmuted: 'TrackUnmuted',
      LocalTrackUnpublished: 'LocalTrackUnpublished',
      Disconnected: 'Disconnected',
    },
    Track: { Source: { Microphone: 'microphone', Camera: 'camera', ScreenShare: 'screenshare' } },
  };
  const sink = new El('div');
  sink.setAttribute('id', 'lc-huddle-sfu-audio-sink');
  const window = { LivekitClient: LK, console };
  const document = {
    documentElement: { getAttribute: () => 'test' },
    getElementById: (id) => (id === 'lc-huddle-sfu-audio-sink' ? sink : null),
    createElement: (t) => new El(t),
  };
  const sandbox = {
    window,
    document,
    fetch: async () => ({ ok: true, status: 200, json: async () => ({ url: 'wss://sfu', token: 't', can_publish: true }) }),
    setTimeout,
    console,
  };
  vm.runInNewContext(src, sandbox);
  return { sfu: window.LetsChatHuddleSfu, rooms };
}

function hooks() {
  const calls = [];
  return {
    calls,
    selfId: 'me',
    audioSink: () => new El('div'),
    addTile: () => {},
    removeTile: () => {},
    tileVideo: () => null,
    setHasVideo: () => {},
    onDisconnected: (reason) => { calls.push(reason); },
  };
}

// A hooks object that records the self tile's video state, with a real element
// for tileVideo(self) so attachSelfVideo has something to attach to.
function videoHooks() {
  const selfVideo = new El('video');
  const hasVideo = [];
  return {
    selfVideo,
    hasVideo,
    selfId: 'me',
    audioSink: () => new El('div'),
    addTile: () => {},
    removeTile: () => {},
    tileVideo: (uid) => (uid === 'me' ? selfVideo : null),
    setHasVideo: (uid, on) => { if (uid === 'me') hasVideo.push(on); },
    setScreen: () => {},
    setMuted: () => {},
    onDisconnected: () => {},
  };
}

test('camera on renders the local camera on the self tile', async () => {
  const t = load();
  const h = videoHooks();
  await t.sfu.start({ roomId: 7 }, h);

  const on = await t.sfu.toggleCamera();

  assert.equal(on, true);
  assert.deepEqual(t.rooms[0].localParticipant.attaches, [['camera', h.selfVideo]]);
  assert.deepEqual(h.hasVideo, [true], 'the self tile is shown as video, not a compact audio chip');
});

test('screen share renders the local share and wins over a live camera', async () => {
  const t = load();
  const h = videoHooks();
  await t.sfu.start({ roomId: 7 }, h);
  await t.sfu.toggleCamera(); // camera already live
  t.rooms[0].localParticipant.attaches.length = 0;
  h.hasVideo.length = 0;

  await t.sfu.toggleScreen();

  assert.deepEqual(t.rooms[0].localParticipant.attaches, [['screen', h.selfVideo]],
    'the screen preview replaces the camera on the self tile');
  assert.deepEqual(h.hasVideo, [true]);
  // The black-out regression: the element must hold ONLY the screen track. If
  // the stale camera track were left first in the stream, the <video> would
  // render it and the share would show black.
  assert.deepEqual(h.selfVideo.srcObject.getVideoTracks(), ['screen'],
    'the stale camera track is cleared, not left ahead of the screen');
});

test('ending a screen share falls back to the still-live camera', async () => {
  const t = load();
  const h = videoHooks();
  await t.sfu.start({ roomId: 7 }, h);
  await t.sfu.toggleCamera();
  await t.sfu.toggleScreen();
  t.rooms[0].localParticipant.attaches.length = 0;
  h.hasVideo.length = 0;

  // The browser's own "Stop sharing" chrome ends the track outside toggleScreen.
  t.rooms[0].handlers.LocalTrackUnpublished({ source: 'screenshare' });

  assert.deepEqual(t.rooms[0].localParticipant.attaches, [['camera', h.selfVideo]],
    'the camera preview comes back');
  assert.deepEqual(h.hasVideo, [true]);
});

test('a disconnect the client did not ask for reaches voice.js and drops the session', async () => {
  const t = load();
  const h = hooks();
  assert.equal(await t.sfu.start({ roomId: 7 }, h), true);
  assert.equal(t.sfu.active(), true);

  t.rooms[0].handlers.Disconnected('SERVER_SHUTDOWN');

  assert.deepEqual(h.calls, ['SERVER_SHUTDOWN']);
  assert.equal(t.sfu.active(), false, 'the session is gone');
  // The leave that voice.js runs in response calls stop(): a no-op now, and
  // no second hook.
  await t.sfu.stop();
  assert.deepEqual(h.calls, ['SERVER_SHUTDOWN']);
});

test('a disconnect stop() asked for is not reported back', async () => {
  const t = load();
  const h = hooks();
  await t.sfu.start({ roomId: 7 }, h);

  await t.sfu.stop();

  assert.equal(t.sfu.active(), false);
  assert.deepEqual(h.calls, [], 'the user left; voice.js already knows');
});

test('a second session is not confused by the first room disconnecting late', async () => {
  const t = load();
  const first = hooks();
  await t.sfu.start({ roomId: 7 }, first);
  await t.sfu.stop();
  const second = hooks();
  await t.sfu.start({ roomId: 8 }, second);

  t.rooms[0].handlers.Disconnected('SERVER_SHUTDOWN'); // the old room, late

  assert.deepEqual(first.calls, []);
  assert.deepEqual(second.calls, []);
  assert.equal(t.sfu.active(), true, 'the live session is untouched');
});

// a real screen-share failure (not a user-cancel) must propagate so the
// call UI can surface it. A Linux user missing GStreamer/PipeWire hit this and
// toggleScreen used to swallow it, leaving the share button apparently dead.
test('a non-cancel screen-share failure rethrows out of toggleScreen', async () => {
  const t = load();
  const h = videoHooks();
  await t.sfu.start({ roomId: 7 }, h);
  const err = Object.assign(new Error('no portal'), { name: 'NotFoundError' });
  t.rooms[0].localParticipant.setScreenShareEnabled = async () => { throw err; };

  await assert.rejects(() => t.sfu.toggleScreen(), /no portal/);
});

// the user dismissing the OS picker (NotAllowedError/AbortError) is not
// a fault - it is swallowed and the state stays off.
test('a user-cancel of the screen picker is swallowed, not rethrown', async () => {
  const t = load();
  const h = videoHooks();
  await t.sfu.start({ roomId: 7 }, h);
  const err = Object.assign(new Error('cancelled'), { name: 'NotAllowedError' });
  t.rooms[0].localParticipant.setScreenShareEnabled = async () => { throw err; };

  const result = await t.sfu.toggleScreen();
  assert.equal(result, false, 'sharing stays off and no error propagates');
});

// A full reconnect on a weak link re-fires TrackSubscribed for a track we have
// already attached. The audio attach must be idempotent so the hidden sink does
// not accumulate duplicate <audio> for the same participant (a re-attach is how
// audio recovers on reconnect; duplicates would stack and misbehave).
test('a re-subscribed audio track does not accumulate duplicate sink elements', async () => {
  const t = load();
  const sink = new El('div');
  const h = Object.assign(hooks(), { audioSink: () => sink });
  await t.sfu.start({ roomId: 7 }, h);
  const room = t.rooms[0];

  // A remote audio track that models LiveKit attach()/detach(): attach() mints a
  // fresh element; detach() returns (and forgets) the ones it had attached.
  var attached = [];
  const track = {
    kind: 'audio',
    attach() { const el = new El('audio'); attached.push(el); return el; },
    detach() { const was = attached.slice(); attached = []; return was; },
  };
  const participant = { identity: 'u2', name: 'Bob' };

  room.handlers.TrackSubscribed(track, {}, participant);
  room.handlers.TrackSubscribed(track, {}, participant); // the reconnect re-fire

  assert.equal(sink.querySelectorAll('[data-lc-audio-uid]').length, 1,
    'exactly one audio element for the track, not one per re-subscribe');
});

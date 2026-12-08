# LC-361: strings used by client-side JS (calls, voice channels, uploads,
# offline outbox, reminders, device labels). Rendered into window.__lcI18n by
# base.html; the JS reads them with an English fallback. en/js.ftl and
# es/js.ftl must stay in lockstep (the i18n_catalog gate enforces parity).
# `%name%` / `%status%` / `%n%` are literal placeholders the JS substitutes.

# Toasts (toast.js)
js-dismiss = Dismiss

# Calls (call.js) + voice channels (voice.js)
js-call-mute = Mute
js-call-unmute = Unmute
js-call-start-video = Start video
js-call-stop-video = Stop video
js-call-share-screen = Share screen
js-call-stop-sharing = Stop sharing
js-call-calling = Calling %name%...
js-call-connecting = Connecting...
js-call-reconnecting = Reconnecting...
js-call-connection-failed = Connection failed
js-call-declined = Call declined
js-call-declined-by = %name% declined the call
js-call-missed-from = Missed call from %name%
js-call-no-answer = No answer
js-call-peer-left = %name% left the call
# LC-1064: the callee is already in a voice call/huddle, so the incoming 1-1
# call auto-declines. Caller-facing (busy), and the recipient's own quiet toast.
js-call-peer-busy = %name% is in a call
js-call-missed-while-busy = Missed call from %name% (you were in a call)
js-call-no-mic-camera = Could not access your microphone or camera.
js-call-no-camera = Could not access your camera.
js-call-no-mic = Could not access your microphone.
# LC-764: shown when a mute/unmute toggle fails to change the mic track, so the
# user knows the change did not take rather than trusting a self-corrected button.
js-call-mic-toggle-failed = Could not change your microphone. Try muting and unmuting again.
js-call-no-screenshare = Screen sharing is not supported by your browser.
js-call-no-screenshare-desktop = Screen sharing is not available in the desktop app on this version of macOS (it needs macOS 13 or newer). Open Let’s Chat in a web browser to share your screen.
# LC-1173: %error% is the getDisplayMedia error name. On Linux the usual cause is missing GStreamer/PipeWire packages.
js-call-screenshare-failed = Screen sharing failed (%error%). On Linux, install the GStreamer and PipeWire packages listed under "Linux screen sharing prerequisites" in the features docs.
# LC-1138: shown when a peer's shared screen stays black for this viewer even
# after the automatic recovery attempts (ICE restart, then a peer-connection
# rebuild), so the last resort is to rejoin the call.
js-call-screen-blackout = A shared screen is black for you. Leave and rejoin the call to fix it.
js-call-a-contact = A contact
js-call-request-control = Request control
js-call-requesting = Requesting...
js-call-stop-controlling = Stop controlling
js-call-control-no-answer = Control request not answered
js-call-control-denied = Control request denied
js-call-control-unavailable = Remote control is not available in this call

# LC-853: huddle remote-control consent flow (huddle_control.js)
js-huddle-control-granted = Control granted
js-huddle-control-busy = Someone else already has control
js-huddle-control-ended = Control ended
js-huddle-control-requested = requested control of your screen
js-huddle-control-active-suffix = is controlling your screen
js-huddle-control-refused = Control could not be granted

# Offline outbox (outbox.js)
js-outbox-offline-queued = Offline - %n% message(s) queued
js-outbox-offline-idle = Offline - messages will send when you reconnect
js-outbox-sending = Sending %n% queued message(s)...
js-outbox-queued-offline = %n% message(s) queued while offline
js-outbox-you-are-offline = You are offline
js-outbox-delivering = Delivering %n% queued message(s)...
js-outbox-failed = Failed (%status%):
js-outbox-retry = Retry
js-outbox-discard = Discard

# Uploads + voice recording (composer.html)
js-upload-failed = Upload failed
js-upload-failed-status = Upload failed: %status%
js-upload-bad-type = %name% is not a supported file type (images and PDF only).
js-upload-too-large = %name% is %size%, over the %limit% limit.
js-voice-rec-unsupported = Voice recording is not supported in this browser
js-voice-rec-mic-denied = Microphone access denied
js-voice-rec-mic-help = Allow microphone access in your browser's site settings, then try again.
js-voice-rec-start-failed = Could not start recording. Check that no other app is using the mic.
js-voice-rec-empty = Recording was empty
js-voice-recording = Recording
js-voice-rec-stop = Stop
js-voice-rec-cancel = Cancel
js-voice-play = Play voice message
js-voice-re-record = Re-record
js-voice-remove = Remove
js-voice-retry = Retry
js-voice-uploading = Uploading voice message...

# Reminders (reminders/picker.html)
js-reminder-invalid-time = Pick a valid time.
js-reminder-set-failed = Could not set reminder (%status%)
js-reminder-network-error = Network error.

# Device labels (devices.js)
js-device-microphone = Microphone
js-device-camera = Camera
js-device-speaker = Speaker
js-device-system-default = System default
js-device-dialog-title = Call devices
js-device-close = Close
js-device-permission-hint = Allow microphone or camera access to see device names.
js-device-show-names = Show device names
# LC-768: background-blur toggle in the call devices picker, and the toast shown
# when blur is dropped to protect frame rate.
js-device-blur = Blur my background
js-device-blur-slow = Background blur was turned off to keep your video smooth.

js-voice-you = You
js-voice-someone = Someone
js-call-raise-hand = Raise hand
js-call-lower-hand = Lower hand
js-call-hands-raised-n = %n% hands raised
js-call-hand-raised-by = %name% raised their hand
js-call-force-muted-by = %by% muted you for everyone.
js-call-force-unmuted = The host let you unmute - unmute when you are ready.
js-call-unmute-requested = %by% asked you to unmute.
js-call-muted-by-host = You were muted by the host.
js-call-a-host = A host
js-call-let-unmute = Let them unmute
js-call-mute-for-everyone = Mute for everyone
js-call-ask-unmute = Ask to unmute
js-voice-waiting = Waiting for others to join...
js-voice-presenting = Presenting
js-voice-focus-tile = Expand tile
js-voice-unfocus-tile = Shrink tile
js-voice-reorder-tile = Reorder tile
js-voice-audio-menu = Audio for %name%
js-voice-volume = Volume
js-voice-mute-for-me = Mute for me
js-voice-unmute-for-me = Unmute for me
js-conn-good = Connection: good
js-conn-degraded = Connection: degraded
js-conn-reconnecting = Reconnecting...
js-conn-failed = Connection lost
js-settings-save-error = Could not save. Please try again.

# LC-496: async video-clip recorder
js-clip-choose = Record a clip:
js-clip-camera = Camera
js-clip-screen = Screen
js-clip-unsupported = Video recording is not supported in this browser
js-clip-denied = Camera or screen access denied
js-clip-denied-help = Allow access in your browser's site settings, then try again.
js-clip-start-failed = Could not start recording.
js-clip-empty = Recording was empty
js-clip-uploading = Uploading clip...

# LC-611: huddle ring banner.
js-huddle-ring-started = started a huddle in
js-huddle-ring-join = Join
js-huddle-ring-ignore = Ignore

# LC-650: shown as a toast when an AI action fails (htmx does not swap the 4xx).
js-ai-failed = AI request failed. Please try again.
# LC-654: inline retry button on the AI summary error state.
js-ai-retry = Retry
# LC-655: after Accepting a writing-assistant rewrite, an inline Undo restores the draft.
js-compose-applied = Applied to your message
js-compose-undo = Undo
# LC-822: huddle pop-out (huddle_popout.js): button label in each state, the
# placeholder left in the room, and the note on another room's dock.
js-huddle-pop-out = Pop out
js-huddle-bring-back = Bring back
js-huddle-popped-out = Huddle is popped out
js-huddle-busy = You are in a huddle in another room
# LC-1058: floating-panel toolbar (huddle_popout.js).
js-huddle-back-to-call = Back to call
js-huddle-expand = Expand
js-huddle-minimize = Minimize
js-huddle-restore = Restore
# LC-825: polite screen-reader announcements for incoming call reactions,
# throttled and coalesced by call_reactions.js.
js-react-announce = %name% reacted %emoji%
js-react-announce-many = %name% and %n% others reacted %emoji%
# LC-867: toast when a shell navigation (enclave/room switch) is dropped by the
# network (htmx:sendError / htmx:timeout), so a failed click is not a silent
# no-op (nav.js).
js-nav-failed = Could not load - connection issue. Try again.
# LC-866: toast when the transcription mic tap cannot open after switching the
# Fast/Accurate engine (the browser engine had not released the device yet), so
# a switch that stopped capturing is not silent (transcribe.js).
js-stt-mic-failed = Could not start transcription. Try again.
# LC-888: the two remaining un-keyed transcribe.js alerts - unsupported browser
# engine, and the start-session request itself failing.
js-stt-unsupported = Live transcription is not supported in this browser.
js-stt-start-failed = Could not start transcription (error %status%).
js-stt-network-error = Could not start transcription (network error).

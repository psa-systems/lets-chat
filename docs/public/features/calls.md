# Calls

Voice and video across every room shape. The caller never leaves the chat UI.

## 1:1 audio and video

Direct calls go through WebRTC in a simple mesh. The caller sees a ring state and a running duration once the call starts.

Both sides pick mic, camera, and speaker in the pre-join sheet. Floating emoji reactions during a call are a lightweight way to signal without interrupting.

A separate Raise hand button puts a persistent marker on your tile, visible to everyone, until you lower it. A hands-raised chip shows the ordered queue of who raised first; a call moderator can lower one hand or all of them. Raising your hand survives muting and unmuting, and clears automatically when you leave the call.

## Huddles

A huddle is a multi-party voice channel inside a room. Starting a huddle rings the room's members so they can drop in - everyone except the starter, and skipping anyone whose room mute silences it; a later person joining an existing huddle does not re-ring. A persistent enclave voice channel never rings. A huddle persists until the last person leaves.

Huddles above a handful of participants require a LiveKit Selective Forwarding Unit (see `LETS_CHAT_LIVEKIT_*` in [Configuration](../configuration.md)). Without LiveKit the mesh path works for small huddles but degrades past a certain size.

## Stage mode

Stage mode puts the room into a one-to-many audio layout. Speakers hold the mic; listeners request to speak. Admins and moderators promote listeners into the speaker row. Stage mode uses the LiveKit path when configured.

## Screen share

Any call participant can share a window or an entire screen. The share stream rides alongside the audio and video streams.

While sharing, a Change source button lets you pick a different source with the browser/OS picker and swap to it without viewers seeing a drop. In the desktop app the picker offers screens and windows only; in a web browser it also offers tabs.

On Linux, screen share needs PipeWire and the right portal backend installed. See [Installation](../installation.md).

## Connection quality

Each tile in a mesh call (1:1 calls and small huddles) shows a signal-bars indicator worked out from that peer's connection stats. Your own tile shows one too, derived from what every other participant reports about your link, and only turns yellow or red when the trouble looks shared rather than tied to one peer.

## Local volume and mute-for-me

Each remote participant's tile has a speaker button that opens a volume slider (0-100%) and a "Mute for me" toggle. Both are private to you: nothing is sent to other participants, and the setting is remembered per participant across the call and future calls. This is separate from your own mic mute and from a room moderator's mute, which affect what others hear; this only affects what you hear. It is also separate from a room moderator's force-mute, which mutes you for everyone and can only be undone by a moderator; see the moderator actions in the participant popover.

## In-call chat

Chat is one tab in the call's unified dock, alongside Transcript and Diagnostics; selecting the Chat tab in the dock's tab strip shows the panel where anyone in the call can send and read messages. Those messages post to the voice room's own message channel so they persist after the call ends.

## Call transcription

Captions appear during a call either from the speaker's browser (Web Speech API, no server needed) or from a server-side transcription agent against an endpoint the operator runs. See [Transcription agent](transcription-agent.md).

## Remote control

During a 1:1 call or a huddle, one participant can request keyboard and mouse control of a peer's shared screen. Shipping constraints:

- Desktop app only, Windows only.
- Off by default. An administrator turns remote control on from `/admin/feature-flags` before any user can request control. (`/admin/remote-control` is the read-only consent audit, not the on/off switch.)
- Only verified-email accounts can request control.
- The controlling party can revoke control at any time.
- The admin can review every consent event on the audit page.

Treat remote control as a security-sensitive feature. The audit trail is the operator's record.

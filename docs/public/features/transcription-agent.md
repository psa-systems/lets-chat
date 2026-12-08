# Transcription agent

Server-side call transcription. Off by default. Only call captions and post-call transcripts rely on it; everything else works without the agent.

## What it does

The transcription agent joins a call as an invisible participant, captures the call audio, and posts short audio clips to the app. The app's own server-side speech-to-text (the `LETS_CHAT_STT_URL` endpoint) turns those clips into captions and fans them to the call; the agent itself does no transcription. Call participants see captions appear in the UI during the call; after the call ends, the app posts a short "transcript saved" notice in the voice room that links to the full transcript page.

## When to enable it

- You want captions to persist after the call, not only during it.
- Your users' browsers do not all support the Web Speech API path.
- You want a consistent engine across every call rather than relying on each participant's browser.

If none of those apply, leave the agent off and let the browser do captions.

## Requirements

- The Transcription feature flag turned on at `/admin/feature-flags`; it is off by default.
- A server-side speech-to-text endpoint, `LETS_CHAT_STT_URL`. The agent only captures audio; the app does the transcription, so without this endpoint there are no server-side captions.
- A configured LiveKit Selective Forwarding Unit (`LETS_CHAT_LIVEKIT_*` variables; see [Configuration](../configuration.md)).
- A shared token the app and the agent both hold: `LETS_CHAT_TRANSCRIBE_AGENT_TOKEN`.
- A matching agent identity name: `LETS_CHAT_TRANSCRIBE_AGENT_NAME`, which defaults to `transcriber` if unset.

The agent is its own container. The repo ships a compose overlay at `compose.transcription-agent.yml` that stands it up alongside the app:

```
docker compose -f compose.yml -f compose.transcription-agent.yml up
```

The overlay reads three LiveKit variables (`LETS_CHAT_LIVEKIT_URL`, `LETS_CHAT_LIVEKIT_API_KEY`, `LETS_CHAT_LIVEKIT_API_SECRET`) and the shared token, and refuses to start if any of those four is unset. The agent name is optional: left unset it defaults to `transcriber`.

## How it joins a call

The app dispatches the agent by name onto the LiveKit room a call creates. The agent authenticates to LiveKit with the API key and secret, authenticates to the app with the shared token, captures the call audio, and posts clips back to the app's API; the app runs speech-to-text on them and fans the captions to the room.

There is no direct caller-to-agent handshake. If dispatch fails (wrong agent name, wrong token, agent is down), captions do not appear; the call still works.

## Stopping the agent

`docker compose -f compose.yml -f compose.transcription-agent.yml stop transcription-agent`. The app recovers automatically: future calls fall back to no server-side captions. The browser path still works if you have not disabled it.

## Where captions live

During the call: in the caption bar of the call UI. After the call ends: the voice room gets a short "transcript saved" notice linking to the full transcript page, pinnable like any other message.

## What the agent does not do

- It does not store audio. The captured audio is transcribed into captions and then discarded; no recording is kept.
- It does not translate. Captions come out in the spoken language.
- It is not a call recorder. Recording calls is a separate feature outside this doc.

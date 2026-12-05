# Configuration

Every environment variable is listed here, grouped by subsystem. Four variables are mandatory. Everything else has a default or gates an optional feature.

## Bunyip Single Sign-On (required)

All four of these must be set or the server refuses to boot.

| Variable | Purpose |
|---|---|
| `LETS_CHAT_BUNYIP_SSO_ISSUER` | The Bunyip OP's HTTPS issuer URL. Discovery and JWKS are fetched at boot. |
| `LETS_CHAT_BUNYIP_SSO_CLIENT_ID` | Confidential client id registered on the OP. |
| `LETS_CHAT_BUNYIP_SSO_CLIENT_SECRET` | Confidential client secret for `client_secret_basic` auth. |
| `LETS_CHAT_BUNYIP_SSO_REDIRECT_URI` | Must equal `<base>/auth/bunyip/callback`. Registered on the OP's `redirect_uris`. |

A dev-only switch `LETS_CHAT_BUNYIP_SSO_INSECURE_TLS=1` disables issuer TLS verification. Never set in production.

## HTTP server

| Variable | Default | Purpose |
|---|---|---|
| `BIND_ADDR` | `0.0.0.0:8080` | Socket the server listens on. |
| `LETS_CHAT_BASE_URL` | `http://localhost:8080` | Public base URL used in redirect URIs and email links. |

Trusting reverse-proxy headers (`X-Forwarded-For` / `X-Real-IP`) is an admin-panel toggle, `trust_proxy_headers`, stored in the database, not an environment variable.

## Data directories

| Variable | Default | Purpose |
|---|---|---|
| `LETS_CHAT_DATA_DIR` | `/data` | Root under which the SQLite files and upload trees live. User-uploaded files are stored under `${LETS_CHAT_DATA_DIR}/uploads`; this is not independently configurable. |

The data directory is created on demand if it does not already exist.

## Email ingress (optional)

Mail-in replies and email-to-room ingestion live on an IMAP poll loop. See [operations/email-ingress.md](operations/email-ingress.md) for the full operator setup. IMAP connection details (host, username, password, ingress domain) are admin-panel, database-backed settings, not environment variables.

## Outbound email (optional)

Needed for digests, notification emails, and reply-by-email.

| Variable | Purpose |
|---|---|
| `LETS_CHAT_SMTP_HOST` | SMTP relay hostname. |
| `LETS_CHAT_SMTP_USERNAME` | Relay credentials. |
| `LETS_CHAT_SMTP_PASSWORD` | Relay credentials. |
| `LETS_CHAT_SMTP_FROM` | `From:` header for outbound mail. |

## Voice and video (optional)

Lets chat uses a direct WebRTC mesh for small calls and a self-hosted LiveKit Selective Forwarding Unit for huddles and stage mode.

| Variable | Purpose |
|---|---|
| `LETS_CHAT_LIVEKIT_URL` | LiveKit server URL. |
| `LETS_CHAT_LIVEKIT_API_KEY` | LiveKit API key. |
| `LETS_CHAT_LIVEKIT_API_SECRET` | LiveKit API secret. |
| `LETS_CHAT_ICE_SERVERS` | JSON array of `RTCIceServer` objects for WebRTC calls and voice channels. Defaults to a public STUN server. The `LETS_CHAT_TURN_URLS` / `LETS_CHAT_TURN_SECRET` pair below appends a TURN relay to this list automatically; a static `turn:` entry can also be put here directly, but the TURN variables are preferred. |
| `LETS_CHAT_TURN_URLS` | Comma-separated list of `turn:`/`turns:` URLs for a TURN relay, so peers behind symmetric NATs or UDP-restrictive firewalls still connect. Without a TURN relay, mesh calls can silently drop audio for those peers. Requires `LETS_CHAT_TURN_SECRET` to also be set. |
| `LETS_CHAT_TURN_SECRET` | coturn's `static-auth-secret` (the "TURN REST API" / `use-auth-secret` mode). The server uses it to mint a short-lived, per-user TURN credential for each client rather than serving a shared one. |
| `LETS_CHAT_TURN_TTL_SECS` | How long each minted TURN credential is valid, in seconds. Defaults to 3600. |

## Transcription agent (optional)

Enables the server-side transcription path for call captions. The agent runs as its own container alongside the app.

| Variable | Purpose |
|---|---|
| `LETS_CHAT_TRANSCRIBE_AGENT_TOKEN` | Shared token the agent presents on callback. |
| `LETS_CHAT_TRANSCRIBE_AGENT_NAME` | Agent identifier. Defaults to `transcriber`. |

See [features/transcription-agent.md](features/transcription-agent.md).

### Server-side speech-to-text tuning

These tune the server-side transcription endpoint named by `LETS_CHAT_STT_URL` (see [features/transcription-agent.md](features/transcription-agent.md)); they have no effect while that URL is unset.

| Variable | Purpose |
|---|---|
| `LETS_CHAT_STT_API_KEY` | Optional bearer token (`Token` scheme for Deepgram) for the transcription endpoint. |
| `LETS_CHAT_STT_MODEL` | Model name passed to the endpoint. Defaults to `whisper-1`. |
| `LETS_CHAT_STT_PROMPT` | Optional glossary/style hint to bias spelling of names and jargon. OpenAI-compatible endpoints only; Deepgram ignores it. |
| `LETS_CHAT_STT_PROVIDER` | Selects the wire shape: `openai` (default) for the OpenAI-compatible `/v1/audio/transcriptions`, or `deepgram` for Deepgram's prerecorded `/v1/listen`. |
| `LETS_CHAT_STT_TIMEOUT_SECS` | Request timeout for STT calls, scaled up by the recorded clip length. Defaults to 60, capped at 300. |
| `LETS_CHAT_STT_SCOPE` | Which stored attachments are transcribed: `both` (default), `voice` (voice notes only), `clips` (video clips only), or `none`. Call captions are unaffected either way. |
| `LETS_CHAT_STT_WORKERS` | Caps concurrent transcriptions, protecting a CPU-bound self-hosted engine. Defaults to 2. |
| `LETS_CHAT_STT_RATE_GLOBAL` | Server-wide STT submissions allowed per minute. Defaults to 30. |
| `LETS_CHAT_STT_RATE_ROOM` | Per-room STT submissions allowed per minute. Defaults to 10. |
| `LETS_CHAT_STT_LANGUAGE` | ISO-639-1 fallback language for clips with no per-speaker locale. Unset means autodetect. A per-speaker locale still wins. |
| `LETS_CHAT_STT_VAD_FILTER` | `1`/`true` asks the engine to run voice-activity detection, which suppresses transcripts hallucinated from silence. Off by default. |
| `LETS_CHAT_STT_MIN_LOGPROB` | Confidence gate: segments below this average-logprob floor are dropped. Built-in default if unset or unparseable. |
| `LETS_CHAT_STT_MAX_NO_SPEECH` | Confidence gate: segments above this no-speech probability ceiling are dropped. Built-in default if unset or unparseable. |

## LLM assistant (optional)

Configuring these only makes the capability available; an admin must also turn on "AI features" in Admin > Settings before anyone sees it. Every endpoint below is operator-trusted and not SSRF-filtered, so it may point at `localhost` or an internal host; never point one at an untrusted host.

| Variable | Purpose |
|---|---|
| `LETS_CHAT_LLM_URL` | OpenAI-compatible `/v1/chat/completions` endpoint (Ollama, llama.cpp server, vLLM, LocalAI, ...) used for the "Summarize" action on saved call transcripts. Unset hides the action. |
| `LETS_CHAT_LLM_API_KEY` | Optional bearer token for the LLM endpoint. |
| `LETS_CHAT_LLM_MODEL` | Model name passed to the LLM endpoint. Defaults to `gpt-4o-mini`. |

## Vision (optional)

Powers image alt-text auto-draft. Needs a multimodal model behind an OpenAI-vision-compatible endpoint. The image is sent only to this endpoint.

| Variable | Purpose |
|---|---|
| `LETS_CHAT_VISION_URL` | OpenAI-vision-compatible endpoint. Unset disables alt-text auto-draft. |
| `LETS_CHAT_VISION_API_KEY` | Optional bearer token for the vision endpoint. |
| `LETS_CHAT_VISION_MODEL` | Model name passed to the vision endpoint. Defaults to `llava`. |

## Semantic search (optional)

Lets chat's search is full-text by default; a configured embeddings endpoint adds semantic search and "Find related".

| Variable | Purpose |
|---|---|
| `LETS_CHAT_EMBEDDINGS_URL` | HTTP endpoint that returns a vector for text. |
| `LETS_CHAT_EMBEDDINGS_API_KEY` | Optional bearer token for the endpoint. |
| `LETS_CHAT_EMBEDDINGS_MODEL` | Model name passed to the embeddings endpoint. Defaults to `text-embedding-3-small`. |

## Protocol bridges (optional)

Register out-of-process bridge daemons. Each bridge gets a scoped API token and an outgoing webhook URL. See [operations/protocol-bridges.md](operations/protocol-bridges.md).

## Internationalization

The fallback locale is hardcoded to English; there is no environment variable to change it. The in-app picker and the browser's Accept-Language header take precedence over the fallback. English and Spanish ship today.

## Reference template

The `.env.standalone` file at the repo root is the annotated reference template: it names every variable with inline comments. Copy relevant values into your secrets store; do not deploy the file itself.

# Configuration

Every environment variable is listed here, grouped by subsystem. Four variables are mandatory. Everything else has a default or gates an optional feature.

## Bunyip Single Sign-On (required)

All four of these must be set or the server refuses to boot.

| Variable                             | Purpose                                                                           |
| ------------------------------------ | --------------------------------------------------------------------------------- |
| `LETS_CHAT_BUNYIP_SSO_ISSUER`        | The Bunyip OP's HTTPS issuer URL. Discovery and JWKS are fetched at boot.         |
| `LETS_CHAT_BUNYIP_SSO_CLIENT_ID`     | Confidential client id registered on the OP.                                      |
| `LETS_CHAT_BUNYIP_SSO_CLIENT_SECRET` | Confidential client secret for `client_secret_basic` auth.                        |
| `LETS_CHAT_BUNYIP_SSO_REDIRECT_URI`  | Must equal `<base>/auth/bunyip/callback`. Registered on the OP's `redirect_uris`. |

A dev-only switch `LETS_CHAT_BUNYIP_SSO_INSECURE_TLS=1` disables issuer TLS verification. Never set in production. `LETS_CHAT_DEV_NO_SSO=1` is another dev-only switch: it boots with no Bunyip client at all, so nobody can sign in; never set it on a real deployment.

## HTTP server

| Variable                | Default                 | Purpose                                                                                                                                                                                                                                                                               |
| ----------------------- | ----------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `BIND_ADDR`             | `0.0.0.0:8080`          | Socket the server listens on.                                                                                                                                                                                                                                                         |
| `LETS_CHAT_BASE_URL`    | `http://localhost:8080` | Public base URL used in redirect URIs and email links.                                                                                                                                                                                                                                |
| `LETS_CHAT_ENVIRONMENT` | (unset = production)    | Deployment label shown in the shell badge and on the sign-in, first-entry and invitation surfaces, so a dogfooding user can tell which deployment they are on. Empty, `production` or `prod` (any case) shows nothing; any other value (`staging`, `dev`, ...) is displayed verbatim. |

Trusting reverse-proxy headers (`X-Forwarded-For` / `X-Real-IP`) is an admin-panel toggle, `trust_proxy_headers`, stored in the database, not an environment variable.

## Secret key (optional, recommended)

| Variable               | Default | Purpose                                                                                                                                                                                                                                                                                                                                                                                              |
| ---------------------- | ------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `LETS_CHAT_SECRET_KEY` | (none)  | Encrypts at-rest secrets: the Web Push VAPID private key and the sealed IMAP password for email ingress. Without it, Web Push and encrypted email ingress are silently disabled (Settings shows the relevant checkboxes as disabled). Rejected if it is a known placeholder, shorter than 16 characters, or a single repeated character; use at least 32 random bytes, e.g. `head -c 32 /dev/urandom | base64`. |

## Data directories

| Variable             | Default | Purpose                                                                                                                                                                |
| -------------------- | ------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `LETS_CHAT_DATA_DIR` | `/data` | Root under which the SQLite files and upload trees live. User-uploaded files are stored under `${LETS_CHAT_DATA_DIR}/uploads`; this is not independently configurable. |

The data directory is created on demand if it does not already exist.

## Email ingress (optional)

Mail-in replies and email-to-room ingestion live on an IMAP poll loop. See [operations/email-ingress.md](operations/email-ingress.md) for the full operator setup. IMAP connection details (host, username, password, ingress domain) are admin-panel, database-backed settings, not environment variables.

## Outbound email (optional)

Needed for digests, notification emails, and reply-by-email.

| Variable                  | Purpose                             |
| ------------------------- | ----------------------------------- |
| `LETS_CHAT_SMTP_HOST`     | SMTP relay hostname.                |
| `LETS_CHAT_SMTP_PORT`     | SMTP relay port.                    |
| `LETS_CHAT_SMTP_TLS`      | One of `tls` / `starttls` / `none`. |
| `LETS_CHAT_SMTP_USERNAME` | Relay credentials.                  |
| `LETS_CHAT_SMTP_PASSWORD` | Relay credentials.                  |
| `LETS_CHAT_SMTP_FROM`     | `From:` header for outbound mail.   |

`LETS_CHAT_SMTP_HOST`, `_PORT`, `_TLS`, and `_FROM` must be set together to enable outbound mail; username and password are an optional pair.

## Voice and video (optional)

Lets chat uses a direct WebRTC mesh for small calls and a self-hosted LiveKit Selective Forwarding Unit for huddles and stage mode.

| Variable                       | Purpose                                                                                                                                                                                                                                               |
| ------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `LETS_CHAT_LIVEKIT_URL`        | LiveKit server URL.                                                                                                                                                                                                                                   |
| `LETS_CHAT_LIVEKIT_API_KEY`    | LiveKit API key.                                                                                                                                                                                                                                      |
| `LETS_CHAT_LIVEKIT_API_SECRET` | LiveKit API secret.                                                                                                                                                                                                                                   |
| `LETS_CHAT_ICE_SERVERS`        | JSON array of `RTCIceServer` objects for the WebRTC mesh and voice channels. Defaults to a public STUN server. The TURN variables below append a TURN relay to this list automatically; a static `turn:` entry can also be added here directly.       |
| `LETS_CHAT_TURN_URLS`          | Comma-separated list of `turn:`/`turns:` URLs for a TURN relay (e.g. coturn), so peers behind symmetric NATs or UDP-restrictive firewalls can still connect. Without it, mesh calls can silently drop audio for those peers.                          |
| `LETS_CHAT_TURN_SECRET`        | The TURN server's `static-auth-secret` (coturn's "TURN REST API" / `use-auth-secret` mode). Required together with `_URLS`; the server mints a short-lived, per-user credential from it rather than sharing one static credential with every browser. |
| `LETS_CHAT_TURN_TTL_SECS`      | How long each minted TURN credential is valid, in seconds. Defaults to `3600`.                                                                                                                                                                        |

## Transcription agent (optional)

Enables the server-side transcription path for call captions. The agent runs as its own container alongside the app.

| Variable                           | Purpose                                      |
| ---------------------------------- | -------------------------------------------- |
| `LETS_CHAT_TRANSCRIBE_AGENT_TOKEN` | Shared token the agent presents on callback. |
| `LETS_CHAT_TRANSCRIBE_AGENT_NAME`  | Agent identifier. Defaults to `transcriber`. |

See [features/transcription-agent.md](features/transcription-agent.md).

Server-side speech-to-text itself (which turns the agent's captured clips into captions) is tuned by a separate family of variables, below.

### Speech-to-text tuning (optional)

These only take effect once `LETS_CHAT_STT_URL` is set (see [features/transcription-agent.md](features/transcription-agent.md)) and the Transcription feature flag is on in Admin > Feature flags.

| Variable                                       | Purpose                                                                                                                                                                                                     |
| ---------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `LETS_CHAT_STT_API_KEY`                        | Optional token for the transcription endpoint (Bearer for an OpenAI-compatible endpoint, `Token` scheme for Deepgram).                                                                                      |
| `LETS_CHAT_STT_MODEL`                          | Model name passed to the endpoint. Defaults to `whisper-1`.                                                                                                                                                 |
| `LETS_CHAT_STT_PROVIDER`                       | Wire shape of the endpoint: `openai` (default) for the OpenAI-compatible `/v1/audio/transcriptions`, or `deepgram` for Deepgram's prerecorded `/v1/listen`.                                                 |
| `LETS_CHAT_STT_PROMPT`                         | Optional glossary/style hint to bias spelling of names and jargon. OpenAI only; Deepgram ignores it.                                                                                                        |
| `LETS_CHAT_STT_TIMEOUT_SECS`                   | Per-request timeout, scaled up by the recorded clip length and capped at 300s. Defaults to 60.                                                                                                              |
| `LETS_CHAT_STT_SCOPE`                          | Which stored attachments are transcribed: `both` (default), `voice` (voice notes only), `clips` (video clips only), or `none`. Call captions are unaffected either way.                                     |
| `LETS_CHAT_STT_WORKERS`                        | Caps concurrent transcriptions, protecting a CPU-bound self-hosted engine. Defaults to 2.                                                                                                                   |
| `LETS_CHAT_STT_RATE_GLOBAL`                    | Caps transcription submissions per minute deployment-wide, to bound the bill on a metered endpoint. Defaults to 30/min.                                                                                     |
| `LETS_CHAT_STT_RATE_ROOM`                      | Caps transcription submissions per minute per room. Defaults to 10/min.                                                                                                                                     |
| `LETS_CHAT_STT_LANGUAGE`                       | ISO-639-1 fallback language for clips with no per-speaker locale, so the engine skips its per-clip detection pass. A per-speaker locale still wins. Unset = autodetect.                                     |
| `LETS_CHAT_STT_VAD_FILTER`                     | `1`/`true` asks the engine to run voice-activity detection, which suppresses transcripts hallucinated from silence. Unset = off.                                                                            |
| `LETS_CHAT_STT_MIN_LOGPROB` / `_MAX_NO_SPEECH` | Confidence gate: segments below the average-logprob floor, or above the no-speech probability ceiling, are dropped. An unparseable value falls back to the built-in default rather than disabling the gate. |

## Semantic search (optional)

Lets chat's search is full-text by default; a configured embeddings endpoint adds semantic search and "Find related".

| Variable                       | Purpose                                                                                                                  |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------------------ |
| `LETS_CHAT_EMBEDDINGS_URL`     | HTTP endpoint that returns a vector for text.                                                                            |
| `LETS_CHAT_EMBEDDINGS_API_KEY` | Optional bearer token for the endpoint.                                                                                  |
| `LETS_CHAT_EMBEDDINGS_MODEL`   | Embedding model to request from the endpoint. Defaults to `text-embedding-3-small`; set it to whatever model you pulled. |

## LLM assistant (optional)

Configuring this only makes the capability available: AI features stay off deployment-wide until an admin flips "AI features" in Admin > Settings, and the endpoint is operator-trusted and not SSRF-filtered, so it may be `localhost` or internal, but should never point at an untrusted host.

| Variable                  | Purpose                                                                                                                                                                                                                   |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `LETS_CHAT_LLM_URL`       | OpenAI-compatible `/v1/chat/completions` endpoint (Ollama, llama.cpp server, vLLM, LocalAI, ...), used for AI summaries (summary + action items) of saved call transcripts. Unset = the "Summarize" action stays hidden.  |
| `LETS_CHAT_LLM_API_KEY`   | Optional bearer token for the endpoint.                                                                                                                                                                                   |
| `LETS_CHAT_LLM_MODEL`     | Model name passed to the endpoint. Defaults to `gpt-4o-mini`.                                                                                                                                                             |
| `LETS_CHAT_AI_MODERATION` | Truthy and an LLM configured: posted messages are classified in the background and clear spam / harassment / inappropriate cases are flagged to the admin report queue for human review, never auto-deleted. Unset = off. |
| `LETS_CHAT_WEEKLY_RECAP`  | Truthy and an LLM configured: each active user is DMed a short weekly recap from the assistant bot. Quiet weeks are skipped. Unset = off.                                                                                 |

## Vision (optional)

Image alt-text auto-draft. Needs a multimodal model behind an OpenAI-vision-compatible endpoint. The image is sent only to this endpoint, which is operator-trusted and not SSRF-filtered.

| Variable                   | Purpose                                                                      |
| -------------------------- | ---------------------------------------------------------------------------- |
| `LETS_CHAT_VISION_URL`     | OpenAI-vision-compatible endpoint. Unset = alt-text auto-draft stays hidden. |
| `LETS_CHAT_VISION_API_KEY` | Optional bearer token for the endpoint.                                      |
| `LETS_CHAT_VISION_MODEL`   | Model name passed to the endpoint. Defaults to `llava`.                      |

## GIF picker (optional)

Composer GIF picker, backed by Giphy. The server proxies search to Giphy and re-hosts the chosen GIF same-origin, never hotlinked into messages.

| Variable                  | Default | Purpose                                            |
| ------------------------- | ------- | -------------------------------------------------- |
| `LETS_CHAT_GIPHY_API_KEY` | (none)  | Giphy API key. Unset = the GIF button is hidden.   |
| `LETS_CHAT_GIPHY_RATING`  | `pg-13` | Content rating filter: `g` / `pg` / `pg-13` / `r`. |

An admin-stored key and rating set in Admin > Settings take precedence over these env vars when both are set.

## Notifications and retention (optional)

| Variable                            | Default                  | Purpose                                                                                                                                                                 |
| ----------------------------------- | ------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `LETS_CHAT_PUSH_CONTACT`            | `mailto:admin@localhost` | VAPID contact address sent with Web Push delivery requests.                                                                                                             |
| `LETS_CHAT_RETENTION_SWEEP_ENABLED` | (unset = disabled)       | Set to `1` or `true` to enable the destructive hard-delete sweep that enforces per-room message `retention_days`. Read once at startup; flipping it requires a restart. |

## Protocol bridges (optional)

Register out-of-process bridge daemons. Each bridge gets a scoped API token and an outgoing webhook URL. See [operations/protocol-bridges.md](operations/protocol-bridges.md).

| Variable                                | Default           | Purpose                                                                                                                                                                                                                                                                        |
| --------------------------------------- | ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `LETS_CHAT_BRIDGE_AVATAR_PROXY_ENABLED` | (unset = enabled) | When enabled (the default), a bridge daemon may submit a `foreign_avatar` URL: the server fetches it once, re-encodes it through the uploads pipeline, and serves it same-origin. Set to `false`/`0`/`no`/`off` to reject any non-null `foreign_avatar` with HTTP 400 instead. |

## Internationalization

The fallback locale is hardcoded to English; there is no environment variable to change it. The in-app picker and the browser's Accept-Language header take precedence over the fallback. English and Spanish ship today.

## Reference template

The `.env.standalone` file at the repo root is the annotated reference template: it names every variable with inline comments. Copy relevant values into your secrets store; do not deploy the file itself.

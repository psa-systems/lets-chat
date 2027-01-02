# Email ingress

Email ingress lets external senders mail a chat room directly. An operator-configured IMAP mailbox is polled every 5 minutes; messages addressed to `<token>@<ingress-domain>` post to their target room as a synthetic "Email" actor (no real user impersonation, no DM link, "email" badge in the rendered row).

**Notification emails and reply-by-email (shipped):** lets-chat sends per-message notification emails for mentions and DMs to users who opt in at `/settings` (stage 1), and the IMAP poll loop consumes replies to those notification emails and posts them to chat as the real user (stage 2). See "Notification emails" and "Reply-by-email" below.

## What this is, and what it isn't

**Is**: an inbound bridge. An external system (monitoring alert, ticketing tool, vendor system, occasional human-typed update from a colleague who only has email) mails the inbox address, the message appears in chat.

**Isn't**: an SMTP server. lets-chat does not bind port 25 or 587 and does not own MX for any domain. The operator provides a mailbox at their mail provider; lets-chat polls it via IMAP.

**Is also** (reply-by-email stage 2, shipped): a reply-by-email path. A user replying to a chat notification email has their reply posted to the room as themselves; see "Reply-by-email" below. This was the formerly-deferred half of the feature and is now shipped.

## Threat model

The secret in the inbox address is the entire authorization boundary. Concretely:

- **Identity is the secret, not the From header.** The `From:` of an inbound email is trivially forged. lets-chat does NOT trust `From:` for identity. A message addressed to `<token>@<ingress-domain>` posts as the inbox's configured display name and avatar, regardless of who claims to have sent it. Test: `email_ingress_threat_model::forged_from_still_posts_as_inbox_actor`.

- **The token's hash is the persistence boundary.** Only `HMAC-SHA256(LETS_CHAT_SECRET_KEY, plaintext_token)` is stored, in `email_inboxes.secret_hash`. The plaintext token lives in two places: the rendered HTML on the create-response page (shown ONCE) and the operator's mailbox (where the sender mailed it). A chat.db leak cannot reconstruct usable inbox addresses.

- **Magic-byte sniffing is the attachment trust boundary.** The sender's `Content-Type:` is informational only. The pipeline streams the decoded part to a temp file, calls `infer::get_from_path`, and rejects anything not in the allowlist (jpg / png / gif / webp / pdf). A JPEG header followed by zip bytes is rejected. Test: `email_ingress_attachments::jpeg_claiming_zip_dropped_at_sniff_message_still_posts`.

- **EXIF is stripped on image upload.** Images go through the same decode + re-encode pipeline the web upload path uses. The decoder discards EXIF / XMP / IPTC / PNG text chunks and the encoder writes none of them back. Test: `email_ingress_attachments::jpeg_re_encode_strips_exif_signature_from_stored_bytes`.

- **No raw HTML in body.** HTML-only messages fall through `mail-parser`'s text fallback (or drop with `ParseFail` if no text is recoverable). The chat markdown pipeline already strips raw HTML in user input; the email path never feeds it raw HTML in the first place. Test: `email_ingress_threat_model::raw_html_never_appears_in_stored_body`.

- **Revoked inboxes drop silently.** No bounce email; the operator's diagnostics are the structured `email_ingress::drop` log line and the drops panel on `/admin/settings` (see "Verifying it works"). Revealing whether an inbox address exists via a bounce would let an attacker enumerate live inboxes.

- **Per-inbox rate limit.** 60 messages per minute per inbox. Over-limit messages drop with `reason=rate_limited`.

- **Mailbox provider is the first line of spam defense.** lets-chat does NOT ship a content-filter layer. The expectation is that the operator's mailbox provider (Fastmail, Gmail, etc.) already filters junk; whatever reaches the poll is treated as intended for the room.

## Deployment

### What the operator owns

- **An MX-receiving domain.** Mail addressed to `*@<your-ingress-domain>` must reach a mailbox the server can poll. This is the operator's responsibility; lets-chat is not in the SMTP path.
- **A mailbox at any IMAP provider.** Fastmail, Gmail (with app password), Migadu, a self-hosted mailbox, anything that speaks IMAP over TLS on port 993.
- **The `LETS_CHAT_SECRET_KEY` environment variable.** Required for sealing the IMAP password at rest (AES-256-GCM under the SHA-256 of this key) and for HMAC-hashing inbox secrets.

### Header-precedence requirement (load-bearing)

This is the operational gotcha that decides whether email ingress works on a given deployment.

The poll loop reads the secret address from one of these headers, in priority order:

1. `Delivered-To`
2. `X-Original-To`
3. `To`
4. `Cc`

**Mail must arrive at the polled mailbox with `<token>@<ingress-domain>` present in one of those headers.**

If the operator forwards mail into the polled mailbox (rather than the mailbox being the direct MX), the forwarder must preserve at least one of those headers in the forwarded message. Most forwarders set `Delivered-To` and `X-Original-To` correctly; some rewrite `To:` to the forwarding-target address, which loses the original `<token>@<ingress-domain>` but is fine as long as `Delivered-To` or `X-Original-To` still carries it.

If a polled message has the token in NONE of those headers, the resolver returns `AddressNoMatch`, the message drops, and the log line includes `tried_addresses` listing exactly which addresses were checked. That list is the operator's diagnostic when "my email didn't post."

### Setup steps

1. **Provision the mailbox.** Create a dedicated mailbox at your IMAP provider for ingress. Do not reuse a human mailbox; the poll loop marks every processed message `\Seen` and the volume can be substantial.
2. **Set `LETS_CHAT_SECRET_KEY` if you haven't.** Generate a strong random string (`head -c 32 /dev/urandom | base64`) and put it in the server's environment. Restart the server.
3. **Configure the IMAP poll.** As an admin, visit `/admin/settings` and fill in the "Email ingress (IMAP poll)" section: host, port (993 for IMAPS, recommended), TLS on, username, password (write-only; sealed via AES-256-GCM under `LETS_CHAT_SECRET_KEY`), folder to poll (usually `INBOX`), ingress domain. Check "Enable IMAP poll" and save. **Restart the server.** The spawn gate is read at startup, not per tick.
4. **Create a per-room inbox.** As a room moderator, visit `/room/{id}/email-inboxes`, fill in a display name, optionally an avatar URL, and click Create. The full `<token>@<ingress-domain>` address is shown ONCE in a green banner; copy it now. It won't be shown again.
5. **Test.** Mail something to that address. Within 5 minutes (next poll tick), it should appear in the room.

### Verifying it works

If the test message does not post within ~5-10 minutes:

1. **Check the "Email ingress health" panel on `/admin/settings`.** This is the first stop and needs no container-log access: it shows the last poll time, the last successful poll time, the consecutive-failure count, the last tick's fetched / posted / dropped counts, and the last poll error (if any). Below that, a "drops in the last 24h" summary grouped by reason, and a table of the most recent 20 drops (time, reason, IMAP UID, detail).
2. **No poll has run yet** (`imap_poll_status` panel shows the not-run state): the spawn gate refused to start. Check the server logs for `target=email_ingress` at startup - a line starting `email ingress disabled: ...` names the missing piece (unset `LETS_CHAT_SECRET_KEY`, no `imap_inbox_config` row, poll disabled, or missing ingress domain).
3. **Consecutive failures > 0 or a last-error present**: the poll ran but could not complete (auth failure, network error, etc). The `last_error` field carries the underlying error string.
4. **The poll is healthy (last-ok is recent) but the message never posted**: check the drops panel / table for a matching row.
   - `address_no_match`: the mail reached the mailbox but the resolver could not find the token. The `detail` column lists the tried addresses; this tells you exactly which headers the operator's MTA preserved (or didn't). Fix the forwarder, OR mail directly to the polled mailbox without an intermediate forward.
   - Any other reason (`parse_fail`, `revoked_inbox`, `loop_detected`, `rate_limited`, etc): the taxonomy below names what each reason means.
5. **No admin UI access, or you need more detail than the panel's truncated `detail` field shows**: the underlying log lines are still there. Filter server logs to `target=email_ingress` for spawn-time and per-tick messages and `target=email_ingress::drop` for per-message drops.

## Failure-log taxonomy

Every dropped message logs at `WARN` with `target: "email_ingress::drop"`. The `reason` field is one of:

| `reason`              | What it means                                                                                                                                                  | Operator action                                                                                                                                                                                                                                                              |
| --------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `parse_fail`          | mail-parser returned no message OR the body + subject were empty and there were no attachments.                                                                | Almost always a malformed sender. Check `detail` for parser hints.                                                                                                                                                                                                           |
| `address_no_match`    | The token in none of Delivered-To / X-Original-To / To / Cc matched a known inbox secret.                                                                      | Check `detail` for the list of tried addresses. Usually a forwarder dropped the header that carried the original recipient.                                                                                                                                                  |
| `revoked_inbox`       | The token matched, but the inbox has been revoked by an admin.                                                                                                 | Tell the sender to use a fresh inbox (created via the per-room admin page).                                                                                                                                                                                                  |
| `loop_detected`       | The message looked machine-generated (Auto-Submitted, Precedence: bulk/list/junk, X-Autoreply, X-Autorespond, or List-Id).                                     | This is a deliberate drop. **`List-Id`-tagged mail is dropped even when the sender is a legitimate automated tool that happens to tag itself as a list** - that's the v1 posture; if your monitoring tool tags itself with `List-Id`, see the "Not supported" section below. |
| `rate_limited`        | Inbox exceeded 60 messages per minute.                                                                                                                         | The sender is misbehaving; throttle at the source.                                                                                                                                                                                                                           |
| `reply_expired`       | A `reply-<token>@<ingress-domain>` reply matched no live reply token: the 7-day TTL elapsed, or the token was already consumed by an earlier reply (one-shot). | The user replied too late, or replied twice to the same notification. They can post a fresh message or reply to a newer notification.                                                                                                                                        |
| `duplicate`           | The message's RFC 5322 `Message-ID:` was already processed (exactly-once dedup); nothing is posted.                                                            | Normal on a wire-identical replay (e.g. a crash between post and `\Seen`). No action - the dedup is working as designed.                                                                                                                                                     |
| `internal_error`      | Catch-all (DB, disk, IMAP transport).                                                                                                                          | Check `detail`; usually a transient. If persistent, investigate the lets-chat data dir or the IMAP provider.                                                                                                                                                                 |
| `link_filter_blocked` | The reply body (reply-by-email path only) matched a `Block` rule in the admin link filter.                                                                     | Deliberate drop, same policy as the HTTP post path. Check `detail` for the matched host and rule.                                                                                                                                                                            |

Attachment drops are logged separately at `INFO` with `target: "email_ingress::attachment_drop"` and `reason` ∈ {`over_size`, `disallowed_mime`, `sniff_failed`, `image_pipeline`, `io`, `db`}. The parent message still posts; the bad attachment is the only thing dropped.

## Limits

| Limit                                                                       | Value                        | Adjustable?                                                              |
| --------------------------------------------------------------------------- | ---------------------------- | ------------------------------------------------------------------------ |
| Poll interval                                                               | 5 minutes                    | Hardcoded                                                                |
| Per-inbox rate                                                              | 60 messages / minute         | Hardcoded                                                                |
| Raw RFC 822 size (per polled message)                                       | 5 MiB                        | Hardcoded                                                                |
| Chat-body size (subject + body, truncated with `_[truncated]_` marker over) | 64 KiB                       | Hardcoded                                                                |
| Attachments per message                                                     | 4                            | Hardcoded                                                                |
| Per-attachment size                                                         | 10 MiB                       | Set via admin settings `max_upload_bytes` (same setting web uploads use) |
| Attachment MIME allowlist                                                   | jpg / png / gif / webp / pdf | Hardcoded                                                                |

"Hardcoded" means: changing requires a code change + release. The admin UI does not expose these. If you need a different value, file a followup.

## Notification emails (stage 1)

lets-chat sends a notification email to a user for each `@username` mention or DM they receive, gated by per-user opt-in. The email body shows the sender, the room, a 140-char snippet, and a CTA link back to the message. If email-ingress is configured on the deployment, the email also carries a `Reply-To: reply-<token>@<ingress-domain>` header; the inbound resolver that consumes those replies is stage 2 (shipped; see "Reply-by-email" below).

### Opt-in

Per-user toggle at `/settings`: "Email me for each mention and direct message." OFF by default. Mirrors the existing digest opt-in's conservative default.

### Gates

The dispatcher short-circuits on first miss in this order:

1. Recipient has an email address.
2. Recipient's `email_verified_at` is non-NULL.
3. Recipient's `notify_email_activity_enabled = 1`.
4. SMTP mailer is configured.
5. Per-recipient rate limit (20 emails / minute / user, keyed on `RateLimitKind::EmailMentionNotification`).
6. The mentioned message still exists (race with delete).
7. Sender label resolvable.

### Outbound headers

- `From`: the operator's `LETS_CHAT_SMTP_FROM`.
- `To`: the recipient's verified email.
- `Subject`: `[lets-chat] {sender} mentioned you in #{room}` or `[lets-chat] {sender} sent you a direct message`.
- `Reply-To`: `reply-<token>@<ingress-domain>` when email-ingress is configured; omitted otherwise.
- `Auto-Submitted: auto-generated` (RFC 3834) on every notification so a recipient's auto-responder breaks the reciprocal loop.

### Reply tokens

When an email is dispatched, a row is inserted in `chat.db::reply_tokens` mapping the random 32-byte token to `(user_id, message_id, expires_at)`. TTL: 7 days. Expired rows are swept by the hourly orphan sweeper (`spawn_orphan_sweeper`). Deleting the original message CASCADEs and drops outstanding tokens.

### Threat model additions (over the v1 ingress threat model)

- **The reply token is a bearer credential.** A forwarded notification email lets the recipient of the forward post as the original user until the token expires. Mitigations: 7-day TTL, single `(user_id, message_id)` binding (token can't be replayed against other messages), per-user opt-in, per-user rate cap. The risk is acknowledged because the notification email is, by definition, sent to a verified address the user controls; forwarding is a user-side choice.
- **Outbound emails set `Auto-Submitted: auto-generated`** so the recipient's vacation responder won't reply. Catches the reciprocal-loop case symmetrically with the inbound v1 loop-detection.
- **No mention email rendering of HTML the sender provided**: the email body comes from the chat message's body text after the markdown pipeline already stripped raw HTML. The notification email NEVER echoes user-supplied HTML.

### Operator deployment

Same SMTP env vars as the digest and the other outbound email surfaces (mention/DM notifications). No new operator-side setup. The `Reply-To` header is automatic; if `imap_inbox_config.ingress_domain` is unset (no email-ingress configured), the notification email still sends without a Reply-To and the recipient can't reply-back.

## Reply-by-email (stage 2)

The IMAP poll loop now consumes replies to the stage-1 notification emails. A reply addressed to `reply-<token>@<ingress-domain>` is resolved against the `chat.db::reply_tokens` table, the user's quote/signature is stripped, and the reply posts to the original message's room as a real-user message (NOT as the email-inbox synthetic actor).

### Namespace fork

The poll resolver disambiguates two address namespaces on the local part:

- `reply-<token>@<ingress-domain>`: a reply-by-email token. Looked up against `chat.db::reply_tokens`; the row maps to `(user_id, message_id, expires_at)`. Active rows post as the real user.
- `<inbox-secret>@<ingress-domain>`: a per-room ingress inbox secret. HMAC-hashed against `chat.db::email_inboxes`; matching rows post as the email-inbox synthetic actor.

The two namespaces are structurally disjoint: per-room inbox secrets are minted with an `lc_` prefix by `auth::generate_api_token`, so a `reply-` address can never accidentally collide with an inbox secret. A `reply-<token>` whose token is unknown does NOT fall back to the HMAC path (and vice versa); the namespace is the discriminator.

### Posting gates

The reply actor mirrors the HTTP `post_message` path point-for-point:

1. Recipient user still exists (drops `address_no_match` if the token was minted for a since-deleted user).
2. User is neither banned nor muted (drops with a detail-tagged `internal_error`).
3. Per-user message rate limit (`RateLimitKind::Message`, cap from `rate_limit_messages` setting). Drops `rate_limited` on cap.
4. `is_room_accessible` (enclave membership / DM membership / public-eligible). Drops `address_no_match` if the user was removed from the enclave between mint and reply.
5. `can_post_with_policy` (read-only / moderators-only / admins-only gates). Drops `address_no_match` for non-eligible callers.
6. DM block (either direction). Drops `address_no_match` if either party blocked the other after mint.
7. The admin link filter, evaluated against the stripped reply body: a `Block` match drops `link_filter_blocked` before any row is inserted. A `Quarantine` or `Warn` match is applied after the insert, same as the HTTP post path.

A gate failure (1-6) does NOT consume the token, so a fixable error (rate limit, transient state) leaves the user's reply window intact. A `Block` link-filter match (7) behaves the same way: no row, token untouched. The token is consumed (`db::reply_tokens::consume`) only after a successful post - including a `Quarantine` match, where the row is inserted (invisible, pending review) but never broadcast, and a `Warn` match, which posts and broadcasts normally with a mod-action log entry. This is the one-shot replay defense.

### Quote and signature stripping

Conservative line-based heuristic (`email_ingress::reply_actor::strip_quoted_reply`):

- Cut at the first occurrence of an RFC 3676 signature delimiter (`-- ` on its own line, trailing space required).
- Cut at the first line matching `On ... wrote:` (Gmail / Apple Mail intro).
- After the cut, drop a trailing block of `>`-prefixed quote lines plus their preceding blank line.

Errs on the side of leaving extra text in chat (a missed strip is recoverable; an over-aggressive strip would lose the user's real reply). A reply that strips to empty drops with `parse_fail`.

### Threat model additions (over notification-email + v1 ingress)

- **The reply token is a bearer credential.** A forwarded notification email lets the recipient of the forward post as the original user until the token expires OR the token is consumed. Mitigations: 7-day TTL, single `(user_id, message_id)` binding (the token can't be replayed against other messages), per-user opt-in, per-user rate cap, AND one-shot consumption on success (the first successful reply burns the token; a forward racing the user loses).
- **Forged `From` cannot change identity.** The token determines the author, not the email's `From` header. An attacker who possesses the token can post as the token's `user_id` regardless of what `From` they craft; this is intentional and matches the v1 ingress posture for inbox secrets.
- **Gate failures cannot consume the token.** A banned user / blocked DM / removed-from-enclave drop leaves the token in place so the legitimate user can recover after the gating condition lifts.
- **`Auto-Submitted: auto-generated` on the OUTBOUND notification** prevents the recipient's auto-responder from triggering the poll loop's `Auto-Submitted` drop, which would otherwise look like a `loop_detected` to operators.

### Not consumed

- **Replies do not auto-quote the original.** A chat reply posts as a sibling of the original; threading the original into the chat row would surprise other room participants who never saw the email round trip.
- **Attachments in the reply are NOT processed.** Stage 2 v1 is text-only. An attachment in a reply is silently ignored; the body still posts. Tracked as a stage-2 follow-up if operator demand surfaces.
- **Slash commands in the reply are NOT dispatched.** `/me` in an email reply is treated as literal text; a polled email isn't an interactive surface and the surprise factor of executing commands via mail is high. The body posts verbatim.

## Not supported (deferred)

- **Mailing list ingestion.** Messages with `List-Id` are dropped. This is intentionally conservative: a sender that tags itself as a list is usually broadcasting, not communicating with a chat. If your monitoring tool sets `List-Id` and you NEED to ingest its mail, reconfigure the tool not to set `List-Id`, or wait for the follow-up that adds per-inbox loop-detection overrides.
- **Auto-responder ingestion.** Out-of-office replies and vacation messages drop with `loop_detected detail="Auto-Submitted: ..."`. Same posture as `List-Id`.
- **HTML email rich rendering.** HTML-only messages either drop with `parse_fail` (no text fallback recoverable) or post the stripped-to-text version. A dedicated HTML-to-Markdown converter is a follow-up.
- **Signature / quoted-history stripping for the per-room inbox actor.** Stripping is wired ONLY on the reply-by-email path (where humans actually quote). The synthetic-actor path posts the body verbatim to preserve external-sender output as-is.
- **Bouncing failed messages.** No bounce email is ever generated. The operator's diagnostics are the structured log and the `/admin/settings` drops panel. This is a deliberate security posture (no enumeration via bounces, no reciprocal loops).
- **Voice-format attachments.** Email attachments cannot be voice messages in v1; voice has a `MediaRecorder` origin emails don't produce.

## Dead-letter folder

Optional: if you set an IMAP folder name in the admin IMAP settings as the dead-letter folder, every dropped message is `UID COPY`d into that folder before being marked `\Seen` on the source UID. You then have a per-drop record of the raw message (headers, body, attachments) in the folder, recoverable via any IMAP client.

When the field is empty (the default), the v1 always-`\Seen` posture stands: dropped messages stay in the source folder marked Seen, and the structured WARN log under `target=email_ingress::drop` plus the `/admin/settings` drops panel are the only diagnostics; the raw dropped message itself is not recoverable.

### What gets dead-lettered

Every `ProcessOutcome::Dropped` from `process_polled_message` plus the two pre-process paths (FETCH failure, oversize raw payload). The `reason` tag passed to the COPY's log line tells you which drop kind triggered it.

### Operator setup

1. Create the dead-letter folder at your IMAP provider (e.g. `INBOX/lets-chat-rejected`). lets-chat does NOT auto-create it.
2. Enter the folder name in the IMAP settings admin form.
3. Restart the server. The poll loop reads `imap_inbox_config` once at startup, matching the existing pattern.

### Failure modes

- The dead-letter folder doesn't exist OR the IMAP server denies COPY. lets-chat logs at INFO under `target=email_ingress::dead_letter` with the error and proceeds with the `\Seen` STORE. A misconfigured dead-letter folder cannot block the queue.
- The dead-letter COPY succeeds but the `\Seen` STORE then fails (rare; FETCH succeeded so the session is alive). On the next tick the UID is UNSEEN again, gets re-fetched, re-processed (no double-post thanks to Message-ID dedup), re-dead-lettered. You'd see two copies in the dead-letter folder. Cost: storage, not correctness.

### Anti-scope

- No bounces. Senders never get feedback that their mail dropped.
- No auto-cleanup of the dead-letter folder. Configure your IMAP provider's retention if you want the folder pruned.
- Per-attachment drops (attachments rejected by the upload pipeline; the parent message still posts) are NOT dead-lettered. The dead-letter surface only covers message-level drops.

## Duplicate suppression

The poll loop's posture is still always-`\Seen`-after-attempt so a poison message never retries forever. The dedup layer is a SECOND defense for the rare race where a crash lands between (process) and (STORE +Seen) on the same UID: the next tick would re-fetch the same UID and otherwise re-post the message a second time.

### How it works

- Every successfully-posted message's RFC 5322 `Message-ID:` header is HMAC-SHA256-hashed under `LETS_CHAT_SECRET_KEY` and recorded in `chat.db::processed_message_ids` (only the hash is stored; the plaintext never persists).
- Before each post, the poll loop checks the table. If the Message-ID has been processed before, the message drops with `reason=duplicate` and posts nothing.
- The check runs BEFORE the resolver, so even if the inbox or reply token has changed state (revoked, expired) since the original post, a wire-byte-identical replay drops as `duplicate` rather than as the new state's failure reason. The operator log shows the dedup is doing its job.

### Coverage gaps

- **A message with no `Message-ID:` header cannot be deduped.** RFC 5322 says senders SHOULD include one; almost all real mail does. A polled message without a Message-ID falls back to v1 at-least-once behavior and would re-post on the crash-before-STORE-Seen race. If you see this happen, the sending system is non-compliant; consider raising it with the sender.
- **The Message-ID is sender-controlled.** A malicious or buggy sender that re-uses the same Message-ID across distinct messages would have the second message silently dropped as `duplicate`. The risk is low (Message-IDs are typically opaque, timestamp + nonce constructions that never recur for any sane sender), but worth knowing.
- **30-day TTL.** Hashes older than 30 days are swept by the hourly orphan sweeper. A sender that re-issues the same Message-ID after that window is treated as a fresh message. This matches typical mail-system Message-ID lifetimes.

### Operator surface

The table is opaque (only HMAC hashes; nothing is operator-visible by inspecting the rows). If you need to force a re-process for a specific Message-ID, drop the row:

```sql
DELETE FROM processed_message_ids WHERE message_id_hash = ?;
```

The hash is computed as `HMAC-SHA256(LETS_CHAT_SECRET_KEY, message_id_plaintext)`; the same primitive `auth::hash_api_token` uses elsewhere. There is no `forget by Message-ID plaintext` admin endpoint in v1.

## Privacy notes

- **EXIF stripped on image upload.** Same pipeline web uploads use. GPS, camera-model, capture-time, and software-version metadata are all discarded on the decode-then-re-encode round-trip.
- **The sender's From address is NOT stored anywhere chat-visible.** The synthetic actor's display name is the inbox's configured `name`, never the sender's. If you need to know who sent a particular polled message, check the IMAP mailbox directly.
- **Polled mail stays in the IMAP mailbox.** lets-chat does not delete it; it just marks `\Seen`. Configure your provider's retention if you want it cleaned up.

## Security notes

- **The ingress address is a bearer secret.** Anyone who learns it can post to the room. Treat it like a webhook URL: don't paste it into shared docs without thinking, don't log it in your monitoring tool's outbound history.
- **To rotate**: create a new inbox in the per-room admin page, then revoke the old one. Mail to the old address starts dropping with `reason=revoked_inbox` on the next poll tick.
- **The IMAP password is stored AES-256-GCM-sealed in `settings.db`.** Same pattern as the VAPID keypair. A `settings.db` leak does not yield a usable IMAP password without `LETS_CHAT_SECRET_KEY` from the operator's environment.
- **SMTP credentials (outbound digest / verification / notification mail) are configured via environment variables (`LETS_CHAT_SMTP_*`), not stored at rest.** The SMTP-seal change (shipped) removed the legacy plaintext SMTP columns from `settings.db` (migration `settings/0006_drop_smtp_settings.sql`), so there is no SMTP secret in the database to leak. Email ingress reads the AES-256-GCM-sealed IMAP password separately, under `LETS_CHAT_SECRET_KEY`.

## Related modules

- `crate::email_ingress::poll`: the IMAP poll loop + `process_polled_message` per-message handler.
- `crate::email_ingress::resolve`: header-precedence address-to-inbox resolution.
- `crate::email_ingress::parse`: MIME body + attachment-candidate extraction.
- `crate::email_ingress::attachments`: per-attachment upload pipeline.
- `crate::email_ingress::actor`: synthetic-actor post orchestration.
- `crate::db::email_inbox`: per-room inbox CRUD.
- `crate::db::imap_config`: AES-256-GCM-sealed IMAP creds.
- `crate::routes::email_inboxes`: per-room admin HTTP routes.
- `crate::routes::admin::post_imap_settings`: admin IMAP-settings HTTP route.

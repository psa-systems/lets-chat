# Search

Two kinds of search in one box: lexical by default, semantic when the operator wires it.

## Lexical search

Every message you can read is indexed for full-text search as it posts. The search box at the top of the sidebar queries that index.

Supported syntax:

- `word` matches the word. Several words all have to match. Quotes are not a phrase operator: `"two words"` matches the two words separately, in any order, not as an exact phrase.
- `from:alice` scopes to one author by handle, with no `@`.
- `before:YYYY-MM-DD` and `after:YYYY-MM-DD` scope by date.
- `in:thread` limits to threaded replies. To scope to one room, use the search box in that room's header rather than an operator.
- `has:file` and `has:link` filter by attachment kind.

Results are a single flat list, each row labeled with the room it came from and the matching terms highlighted. Clicking a result jumps to the message in context.

## Semantic search

If the operator has set `LETS_CHAT_EMBEDDINGS_URL` and turned on the AI features flag, the server stores an embedding for every message and a "Semantic" toggle appears in a room's header search. A query like `the escalation runbook from last Thursday` returns messages whose meaning matches, not only their words.

Semantic is opt-in per search and scoped to the room you run it in: with the toggle on, it replaces the full-text ranking for that query rather than blending the two. It runs only on messages you can read, so it never surfaces content from rooms you are not in.

## Find related

The message action menu has a "Find related" item. That query is a semantic search seeded by the message's embedding. Useful for picking up a thread that is not strictly a reply, like earlier discussions of the same incident.

## What is not indexed

- File contents, file names, and link metadata. Only message text is indexed; lets chat does not extract text from uploaded PDFs or documents, and `has:file` / `has:link` filter by kind rather than searching names or previews.
- Deleted messages. A tombstone remains in the room but the body is gone.
- Direct messages you are not a party to. DMs are private to their participants.

## Index maintenance

The full-text index updates in-line as messages post. There is no reindex to run.

If you turn on an embeddings endpoint on an existing deployment, the server backfills embeddings on its own: a background task embeds up to 50 not-yet-embedded messages every 60 seconds until the backlog clears. There is no manual backfill route or command.

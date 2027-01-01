-- Covering index for the jump-to-date day scan (list_message_days) and the
-- jump resolution (first_message_on_or_after). Both filter a room's visible
-- top-level messages (room_id = ?, parent_id IS NULL, deleted_at IS NULL,
-- quarantined = 0) and then order by created_at, so this composite matches that
-- shape: the four equality columns lead, created_at is the ordered/ranged
-- suffix. Both queries select only created_at (and the rowid), which the index
-- already carries, so SQLite answers them as a single range scan over this
-- index with no per-row table lookup, instead of a full scan behind
-- idx_messages_room whose cost grew with the room's entire message history.
-- The single-column idx_messages_room / idx_messages_created_at stay for other
-- queries that still prefer them; this adds a composite, it does not replace.
CREATE INDEX IF NOT EXISTS idx_messages_room_visible_created
    ON messages (room_id, parent_id, deleted_at, quarantined, created_at);

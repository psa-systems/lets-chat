# Messaging

The core of lets chat. Rooms, direct messages, and the surfaces around them.

## Rooms

Public rooms are discoverable; any member of the enclave can join. Private rooms are hidden from the room list and require an admin or moderator to add a member, through a dedicated add-member picker in the room header. (Rooms are one of four kinds: public, private, direct message, or voice. There is no separate invite-only type.)

A room has a name, a topic, a wiki page, a member list, notification defaults, and a message history. Deleting a room removes it outright (a hard delete, not a tombstone); a site admin or an enclave manager can do it.

## Direct messages

A direct message is a two-person room with no name and no topic, reached at `/dm/{peer}`. Starting a DM uses the user picker at the top of the sidebar. DMs are not browsable; they appear in the DM list of each participant. There are no group DMs: for more than two people, use a private room.

## Message editing and history

Any message you sent can be edited. An edited message shows an edit indicator and a drawer reveals the edit history with timestamps. Anyone with access to the room can open that history for any message in it, not just admins.

Deleting a message is permitted for the author and for moderators and admins. The row remains with a deletion marker so thread continuity is not broken.

## Reactions, mentions, pins, bookmarks

- Emoji reactions, including custom emoji that any signed-in user can upload (Settings > Emoji).
- `@user` and `@group` mentions push a notification to the target.
- `@here` and `@channel` are broadcast mentions that notify everyone in the room. They are offered only where the room's broadcast policy allows them (all members, moderators only, or admins only), and never in a DM.
- Pinning a message keeps it in a per-room pinned list. Bookmarks are personal, not shared.

## Reading state

Messages carry read receipts. The right rail shows who has seen the most recent message in a room. Typing indicators show while any member has an open composer.

Message grouping collapses several messages from the same sender within a short window into one block.

## Composing

The composer accepts Markdown (bold, italic, links, lists, code), inline emoji shortcodes, slash commands, and file and image uploads. A link unfurls into a preview card on the posted message, not in the composer; there is no edit-or-dismiss step before it sends.

## Slash commands

`/help` lists the commands available in the current room. The built-ins are `/me`, `/shrug`, `/poll`, `/remind`, and `/kudos`; with AI features enabled, `/ask` and `/support` appear as well.

## Polls

A poll is a message with options and a vote count. Everyone in the room can vote and sees the per-option tally. A poll closes on its own if it was created with a closing time; a poll created without one stays open (there is no manual close).

## Scheduled messages

Pick a future time in the composer and the message delivers then. Pending sends live at `/scheduled`, where you can edit or cancel.

## Message reminders

Any message you want to come back to can be reminded. "Remind me about this" lets you choose a time; at that time the server posts a direct notification linking back to the message.

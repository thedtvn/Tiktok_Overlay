# Windows live recorder

## Run

```powershell
cargo run
```

The native GPUI Kit window asks for a TikTok username (an optional leading `@` is accepted). Press Connect to save the username and start recording. Stop finishes and saves the recording without claiming that the live itself ended.

The first build downloads the pinned DuckDB native library using the `duckdb` crate's `download-lib` feature. It needs internet access and the Windows Rust/MSVC build prerequisites used by GPUI Kit. This avoids compiling DuckDB's C++ source locally. `cargo run` supplies the downloaded library's runtime search path. If distributing the executable outside Cargo, ship the matching `duckdb.dll` beside it; do not distribute the `.exe` alone.

To build a distributable folder containing both the executable and DuckDB DLL:

```powershell
.\scripts\package.ps1
```

Output: `target\package\TTOverlay`. The packaging command is a release-build helper, not an installer.

The existing targeted development optimization settings must remain: large TikTok event values previously overflowed the Windows stack in unoptimized builds.

## Files

Default data directory: `%LOCALAPPDATA%\TTOverlay`.

Set `TTOVERLAY_DATA_DIR` to override it (useful for testing or portable data storage). **Settings → Open data folder** opens this folder in Explorer.

- `settings.duckdb`: app preferences, saved usernames and the last selected username. It holds no list of sessions.
- `sessions\`: one `.duckdb` file per session. **This folder is the session list**: every session file in it is shown (read from its own `session` table, newest first), a file copied in appears on the next refresh, and a file removed disappears. Files that aren't session databases, and the app's own temporary files (names starting with `.`), are ignored. Two files holding the same session are listed once. Older versions also kept a `recordings` index in `settings.duckdb`; it's no longer read.
- **Import:** *Import session* copies a session file from anywhere into `sessions\` (the original isn't changed). The copy is opened once first, so a pending write log is replayed and an older layout is brought up to date; a file that isn't a TTOverlay session, or a session already in the list, is refused.
- `sessions/<username>_<creation-ms>_<uuid>.duckdb`: one database per recording session.

Stop and confirmed `LiveEnded` finish a session. Starting again creates a new session database, even if the same broadcaster/room is still live. A transient disconnect reconnects within the active session and never creates a new file by itself. An interrupted recording without a recorded finish can be resumed on restart. A different room/live ID creates a different session. No recording file is created until the initial room lookup succeeds.

Only one recorder/app instance should use a data directory at a time. DuckDB's writer locking prevents independent app processes from writing those files concurrently; a locked/unwritable settings database produces a startup error.

## Recorded data

Each session database contains separate **physical tables**: `chats`, `joins`, `gifts`, and `follows`, plus a shared `users` table. There is no combined `events` table and these are not filtered views.

All four event tables share:

- `event_key`: primary key / idempotency key for events with a nonzero source message ID.
- `received_at`: UTC wall-clock receipt time, stored as a DuckDB `TIMESTAMP` at millisecond precision. This is the recommended time-series column. The app shows every time (tables, charts, session list) in the computer's own time zone, and reads typed start/end filter times as local time; the database itself always stays in UTC.
- `source_create_time`: original protobuf creation-time number, without guessing its units.
- `message_id`: original message ID when supplied.
- `user_id`: nullable foreign key to `users.user_id`.
- `payload_type`, `payload`: protobuf type name and a protobuf re-encoding of the library's decoded message, for chats, gifts and follows. This preserves exposed fields for later decoding; it is **not** a byte-for-byte capture of the original transport, and unknown protobuf fields may already have been discarded by the library. Encoded payloads can contain identity fields even though the queryable schema is normalized. Joins and likes keep no payload (NULL): a join's message is about 6 KB of badges and profile links, and everything shown is in its own columns.

`chats` additionally stores `comment`. `gifts` additionally stores `gift_id`, `gift_name`, `repeat_count`, `is_final`, `diamond_total`, and `accounting_key`. Missing gift details produce NULL value metadata, not an invented price.

`users` stores one row per numeric TikTok `user_id`, shared across all event types **within that live's database**: `username` (the @handle, searchable with or without `@`), `nickname` (the display name) and `first_seen_at`. Last seen is worked out from the events. Avatar links are not stored: they are long, signed and expire within days, so the overlay shows avatars from live events and a placeholder for reloaded history. Later non-empty profile fields update that row; missing fields never erase existing values. Event tables do not repeat username/nickname columns. Events without a usable user ID keep a NULL reference rather than creating fake or duplicate unknown-user records. Names reflect the latest observed profile, not a historical name snapshot for each event.

On opening an older recording created with the initial combined `events` schema, an atomic migration copies its users and events into these normalized tables and removes the old table/views. Recordings are not discarded.

`session` records the live identity, start/finish times, and latest completion status. `connection_events` records room resolution, reconnect notices, and completion reasons.

`audience_samples` is a viewer time series: one row each time TikTok sends a `RoomUserSeq` update (typically every few seconds). Columns: `received_at`, `viewers` (current viewers), `total_viewers`, `anonymous_viewers`, `popularity`, and `likes` (the latest like total at that moment). These readings are written in the same batches as events. They are snapshots, so if the queue is ever full a reading is skipped rather than stopping the recording.

Only the convenience `Join` and `Follow` variants are recorded; their raw `Member` and `Social` counterparts are ignored to avoid duplicate actions. Chat means `Chat` plus sticker-only `EmoteChat` messages (stored as chats with an empty comment).

All received gift streak updates are stored. The UI gift count counts final gift notifications, **not gift units or money**. For aggregate gift value, filter to `is_final = true` before summing; do not add intermediate streak values. Missing gift details limit the library's ability to identify combos. Diamond values are library metadata, not a cash payout calculation.

Deduplication uses event type + message ID, checked by the recorder itself: the tables have no key indexes (on a busy live they were most of the file), so the single writer keeps the stored keys and viewers in memory, loads them again when continuing a session, and updates them only after a batch is committed; gift keys additionally contain group ID, repeat count, and end marker so streak updates are retained. Analytics value totals further group final gift messages by `accounting_key` (sender, recipient, gift ID, and group ID when present, otherwise message ID) and take the latest final state per group. This avoids adding multiple completed notifications for one streak. Timeline gift rows also use these final deduplicated states; the raw `gifts` table still retains received intermediate updates. If a source message ID is absent, a UUID is used: those messages cannot reliably be deduplicated across reconnects. The app does not claim exactly-once delivery from TikTok.

Incoming events fan out to a bounded, non-blocking live broadcast channel and a separate FIFO database-writer queue. Live subscribers do not wait for analytics queries or disk commits. A lagging display subscriber receives a lag notification; it must skip stale display events rather than stall intake. The database writer processes records in order, committing batches of up to 128 events or roughly every 250 ms. If its 2,048-message queue fills or a database write fails, recording stops with an error rather than silently dropping recorded events or blocking live rendering indefinitely. Already queued records are drained on normal termination. Analytics queries and writes share the writer thread and cloned active database connections, avoiding concurrent DuckDB-instance locking conflicts.

Stop, confirmed stream end, and normal shutdown flush pending rows and checkpoint the database. A force kill/power loss can lose the most recent uncommitted batch; committed rows are managed by DuckDB's recovery/WAL behavior. A storage failure stops recording and surfaces an error instead of pretending it saved successfully.

## Interrupted sessions

A session that has no recorded finish and is not the writer's active session is shown as **Interrupted**, even if its stored status still says recording. This usually means the app or recorder exited before Stop/LiveEnded could save completion. Events already committed remain available.

- **Continue Recording** reopens the same session database and reconnects to its saved streamer. Events received while the app was not recording are not recovered.
- **Mark Stopped** records completion without deleting events.
- **Start Recording** still creates a new session.

These actions are unavailable while another recording is active.

**Resume** on a stopped or live-ended session continues recording into that same session. Its finish time is cleared and its status goes back to recording; the previous end time is kept in `connection_events` ("Resumed after it ended as …"). Events from the gap are not recovered. Each TikTok live has its own room ID: if the streamer is still in the same live, events go into the resumed session. If they have started a new live, the resumed session is closed again as stopped and the new live is recorded as a new session, so two lives never mix in one file.

## Delete a session

The session list and detail view show **DB size** as physical database plus current WAL bytes, formatted in binary units (KiB/MiB/GiB). It refreshes with session queries; this is disk usage, not the amount of uncompressed event data or memory usage.

**File size (layout version 2).** Session files record `schema_version = 2` in a `meta` table and use 16 KiB blocks, zstd compression on text and blob columns (DuckDB picks the compression for numbers and times), no primary or foreign keys except on the one-row `session` table, no stored avatars, no `last_seen_at`, and no raw join/like messages. Measured on real recordings:

| Session | Before | Version 2 |
|---|---|---|
| 32 min, quiet | 14.3 MiB | 0.43 MiB |
| 53 min | 2.4 MiB | 0.8 MiB |
| Busy (the 53 min ×12, ~39k events) | 118 MiB old layout / 22.9 MiB | 5.3 MiB recorded, 4.2 MiB after the end-of-session pass |

While nothing is recording, the app converts older session files one at a time in the background, and it re-packs each session right after it ends (sorted by time). Conversion first opens the file once so any unfinished write log is replayed, then copies every table into a new version-2 file, removing repeated events. Before swapping it checks each event table (rows, distinct viewers, latest time, gift coins, like taps) and the viewer count; then it moves the original aside, moves the copy in, checks that it opens, and only then deletes the original. If anything fails, the original file is left as it was. A session can't be converted while it is open in another program. Continuing (resuming) an older session converts it first. The file is checkpointed about once a minute while recording.

**Stickers and emoji.** Chat messages keep the stickers (emotes) sent with them in `chats.emotes` (JSON: character position and HTTPS image URL). Sticker-only messages (`WebcastEmoteChatMessage`) are recorded as chats with an empty comment. Chats recorded before this column existed get their stickers back from the stored message payload the first time the file is opened. TikTok `[code]` shortcodes in comments (for example `[thumb]`, `[laughcry]`, `[smile]`) are stored as typed and shown as emoji.

**Likes.** Every like batch from an identified viewer is a row in the `likes` table (`like_count` = taps in that batch; TikTok groups a viewer's taps, often 1–15). Like messages without a viewer only update the room total. Statistics shows them as LIKE rows in Events (with a Likes filter), a Likes card on Overview (taps and how many viewers liked), and a sortable LIKES column on Users. On the overlay, the heart counter is TikTok's room total; **Like Alerts** (off by default, because likes are very frequent) adds a feed row per viewer. A viewer's likes less than 30 seconds apart are one row on the overlay: the earlier row is removed and the new one, with the summed count ("liked ×12"), moves to the bottom, like a gift combo. Statistics still lists every like batch as its own row.

**Top contributors.** Each time TikTok's top-contributors list changes (rank, user or points), the full list is stored in `ranking_samples` with the time. Identical resends are not stored. Statistics shows the latest standings with each user's movement and every change between consecutive lists (moved up or down, entered, dropped out, gained points). Sessions recorded before this have no contributor history.

Use **Delete** on a session row and confirm the username/date in the modal popup. This permanently removes that session's database (and WAL if present) and its entry from settings. It does not delete saved usernames, app settings, or other sessions. The active recording/reconnecting session cannot be deleted until Stop finishes saving it. Deletion runs through the ordered writer so it cannot race an active write or dashboard query.

The file and its write log are first staged by rename; if either rename fails, both are restored. A locked/unwritable file or cleanup failure is reported as an error toast. Like any filesystem-plus-database operation, deletion is not crash-atomic across both stores: an abrupt process/power failure can leave a staged `.deleted-*` file requiring manual cleanup/recovery. This is ordinary file deletion, not a secure disk wipe.

## Appearance and layout

Appearance defaults to **System**, following the device's light/dark setting. Settings offers **System / Light / Dark** overrides saved in the settings database. The manual modes do not change the Windows preference. Device appearance changes are applied while System is selected.

Session metadata uses compact displayed timestamps and does not display the full database path; stored timestamp precision and file paths are unchanged. Gift rows show the gift name and quantity where provided, with an ID-based fallback when the source omitted the name. Gift-name and gift-ID search remain available.

## Live overlay and settings

The main toolbar opens/closes a separate live overlay and locks/unlocks its editing mode. Settings can enable/disable chat, join alerts, gift alerts/value, likes, and current-viewer/known-joiner counters. Interaction settings control click-through when locked, resize while unlocked, and topmost placement. Settings are stored as JSON in the settings database's `config` table.

The overlay receives newly ingested events from a broadcast channel rather than reading the database. It caps display history and skips events if the display falls behind. Its analytical totals may trail raw chat/alerts by one writer batch.

**Gift combos** show as one row: each new update of the same combo (same sender, recipient, gift and combo group) replaces the previous row and moves it to the bottom, so the count grows in place. A single gift reads "sent Rose"; a combo reads "sent Rose ×5". Every combo update is still stored; only the display is merged.

The overlay's position, size, open state and lock state are saved and restored on the next launch, along with all settings.

**Join alerts** have four modes in Settings:

- **Always show:** joins stay in the feed like chat messages, with no timer or line limit.
- **Time based:** each join shows for a set number of seconds (1–60), then disappears.
- **Line based:** at most N join messages are visible (1–20). A new join removes the oldest visible join. Chat, gift and follow rows are never removed by this limit.
- **Disabled:** joins are not shown in the overlay. They are still recorded and still count in analytics.

Scrolling the overlay feed upward loads older messages from the active session's database in pages, through the same ordered writer. History shows completed gifts only, and older joins only in Always show and Line based modes. History is unavailable when nothing is recording. Viewer counts come from TikTok's `RoomUserSeq` messages. Top contributors and their scores are TikTok's own ranking snapshot, not a value the app computes from gifts. “Unique” is known unique joining user IDs, not a guaranteed census of all viewers. Likes and current viewer counts come from the corresponding live server messages, not joins.

The Windows native layer changes only the overlay's own window styles. Locked click-through should let the app underneath receive mouse input. Choose **Unlock Overlay** in the main window to edit: drag the overlay header to move it, and drag an edge/corner grip to resize when resizing is enabled in Settings. The Windows implementation starts native move/size loops because this GPUI version's platform hooks are no-ops. The GPUI Kit outer surface and the overlay's main background are transparent; editing controls remain visible while unlocked. The overlay window has no frame at all. Windows 11's border, rounded corners and drop shadow are all turned off, so only the panels' glass shows. Resizing still works through the overlay's own edge grips while unlocked. The overlay stays fully on the monitor it is on: moving and resizing stop at the screen edge, and a display or DPI change moves it back into view. It can still be moved to another monitor. These behaviors need a manual check with the target borderless-fullscreen game/compositor. A topmost desktop window is not an injected game overlay or an exclusive-fullscreen guarantee.

Connection, validation, query, settings-save, and native configuration errors produce **in-app toasts**, not Windows Action Center notifications. A toast does not stop normal connection retries. The latest error also remains available as diagnostics.

## Reconnect and stop behavior

- The app owns an unlimited reconnect loop, including failed initial room lookups.
- Retry delay grows from 2 seconds to a maximum of 30 seconds; Stop remains available during lookup, receive, and retry waits.
- A network disconnect or exhausted single library attempt does **not** mean the live ended. It triggers another connection attempt.
- A received `LiveEnded` convenience event is the explicit end condition. It stops the recording and saves `live_ended`.
- Stop or application shutdown saves `stopped`.
- If a reconnect resolves a different room/live ID, the old file is finalized as `room_changed` and a separate live database is opened.

Important limitation: if the actual end-of-live notification is missed during an outage, an offline/not-found response is ambiguous. The app intentionally keeps retrying until Stop, rather than falsely declaring that the live ended. Neither this app nor the underlying library can guarantee recovering events missed while disconnected.

The library emits `Connected` **before** its WebSocket handshake. The UI therefore distinguishes connecting/waiting for data from recording activity; room resolution alone is not proof of a healthy stream.

## Session analytics

The session list opens a historical detail view with five tabs: **Overview** (totals and activity charts), **Events** (every event), **Chat** (messages only), **Users** and **Gifts**.

The **chart** covers the whole session (it ignores filters): current viewers over time, plus joins, chats, gifts and follows per time slot. Slot width grows with session length (10 s for short sessions, up to 1 h) so a session never has more than 240 slots. Viewer and like values are the last reading in each slot; event values are counts in the slot, and gift coins are deduplicated as in the totals.

The **Timeline** scrolls instead of paging: the newest events are at the bottom, scrolling up loads older ones, and new events appear at the bottom while the session is recording. It loads by position (time plus event key), so events in the same millisecond are never skipped or shown twice. Users and Gifts are paginated in 100-row pages. Search supports viewer username/nickname/numeric ID, chat text, and gift name/numeric ID. Type, start/end time (in your local time zone), and repeat-viewer filters can be combined. Metric cards describe the complete session; result rows/counts reflect the current filters.

- **Total joins:** distinct recorded join messages after message-ID deduplication.
- **Unique joiners:** distinct known TikTok user IDs in joins.
- **Repeat joins:** known-user join count minus unique joiners. Three joins by one user produce total 3, unique 1, repeats 2.
- **Unidentified joins:** joins with no usable user ID, not included in unique/repeat counts.
- **Gift value (the Coins card):** each distinct completed gift is counted once. Combo gifts are identified by sender, recipient, gift ID and TikTok's combo group ID; single gifts by message ID. Mid-streak updates are ignored and, if a finished update repeats, only the latest is counted. The total is coin value × quantity per gift, not cash payout. Gifts with no reported value add 0 and are tracked separately. The library calls the source field `diamond_count`; the interface's coin/value label is not a currency-conversion guarantee.

The **Gifts** tab lists every gift separately, newest first: when it was sent, who sent it, the gift, the quantity and its coin value. A combo appears once, with its final quantity.

The **Users** tab shows each viewer's joins, chats, follows, coins given, and first and last seen times. Any column can be sorted (click its header), the list can be limited to users who chatted, and a start/end time limits what is counted.

The repeat-viewer filter selects users with more than one join across the session; their other matching event types can also appear in the timeline. Separate user/gift search fields constrain identity/gift metadata rather than matching unrelated chat content.

## Example time-series queries

Run these in a DuckDB client against an individual session database:

```sql
-- Chat volume per minute.
SELECT date_trunc('minute', received_at) AS minute, count(*) AS chats
FROM chats
GROUP BY minute
ORDER BY minute;

-- Who joined, and when.
SELECT j.received_at, j.user_id, u.username, u.nickname
FROM joins AS j
LEFT JOIN users AS u USING (user_id)
ORDER BY j.received_at;

-- Final gifts: remove repeat completed notifications for the same combo too.
WITH final_gifts AS (
    SELECT * FROM gifts
    WHERE is_final = true
    QUALIFY row_number() OVER (
        PARTITION BY coalesce(accounting_key, event_key)
        ORDER BY received_at DESC, event_key DESC
    ) = 1
)
SELECT g.user_id, u.username, u.nickname,
       sum(greatest(g.repeat_count, 1)) AS reported_gift_units,
       sum(g.diamond_total) AS reported_diamonds
FROM final_gifts AS g
LEFT JOIN users AS u USING (user_id)
WHERE g.is_final = true
GROUP BY g.user_id, u.username, u.nickname
ORDER BY reported_diamonds DESC;

-- Follow history.
SELECT f.received_at, f.user_id, u.username, u.nickname
FROM follows AS f
LEFT JOIN users AS u USING (user_id)
ORDER BY f.received_at;

-- Viewers per minute (peak and last reading).
SELECT date_trunc('minute', received_at) AS minute,
       max(viewers) AS peak_viewers,
       arg_max(viewers, received_at) AS last_viewers
FROM audience_samples
GROUP BY minute
ORDER BY minute;

-- Why recording stopped and when the connection retried.
SELECT * FROM session;
SELECT * FROM connection_events ORDER BY recorded_at;
```

Store recordings responsibly: they contain viewer identifiers and chat text. Files stay local; this app does not upload the recordings.

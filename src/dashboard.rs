use duckdb::{Connection, params};

use crate::storage::StoreResult;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum DetailTab {
    #[default]
    Timeline,
    Users,
    Gifts,
}

#[derive(Clone, Default)]
pub struct DashboardRequest {
    pub session_id: Option<String>,
    pub tab: DetailTab,
    pub search: String,
    pub user_search: String,
    pub gift_search: String,
    pub event_type: Option<String>,
    pub start_time: String,
    pub end_time: String,
    pub repeat_only: bool,
    pub offset: u64,
    /// Timeline only. When set, return rows strictly older than this cursor
    /// (scrolling up for history). Takes precedence over `offset`.
    pub before: Option<TimelineCursor>,
    /// Timeline only. When set, return rows strictly newer than this cursor
    /// (new live rows to append at the bottom). Takes precedence over `before`.
    pub after: Option<TimelineCursor>,
    /// Timeline only: rows per request for cursor paging (capped at 500; 0 = 100).
    pub limit: u32,
    /// Users tab: sort column and direction.
    pub user_sort: UserSort,
    pub sort_descending: bool,
    /// Users tab: only users with at least this many chats in the filtered range
    /// (0 = everyone; 1 = "only users who chatted").
    pub min_chats: u32,
    /// Also load the top-contributor standings and their changes over the session.
    pub contributors: bool,
    /// With `contributors`: show the standings as they were at this moment (Unix ms) instead of
    /// the latest, e.g. after clicking a row in the changes list.
    pub contributors_at: Option<i64>,
    /// Zoomed chart: only this time range (Unix ms, inclusive), with buckets sized for it, so
    /// zooming in shows finer detail. `None` = the whole session.
    pub chart_range: Option<(i64, i64)>,
}

/// Where one top contributor stands in the latest list of the session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContributorStanding {
    pub rank: i64,
    /// Rank in the list before; `None` = new to the list.
    pub previous_rank: Option<i64>,
    pub score: i64,
    /// Points since the list before (the whole score for a newcomer).
    pub score_change: i64,
    /// Best (lowest) rank this user had in the session.
    pub best_rank: i64,
    pub first_ranked_ms: i64,
    pub user_id: i64,
    pub nickname: String,
    pub username: String,
    pub avatar_url: Option<String>,
}

/// One change between two consecutive top-contributor lists: a user moved, entered, dropped
/// out, or gained points.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContributorChange {
    pub at_ms: i64,
    pub timestamp: String,
    pub user_id: i64,
    pub nickname: String,
    pub username: String,
    /// `None` = entered the list.
    pub old_rank: Option<i64>,
    /// `None` = dropped out of the list.
    pub new_rank: Option<i64>,
    pub old_score: Option<i64>,
    pub new_score: Option<i64>,
}

/// Most contributor changes returned (the newest ones).
const MAX_CONTRIBUTOR_CHANGES: i64 = 500;

/// Users-tab sort column. Ties are broken by user ID so pages are stable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UserSort {
    #[default]
    Joins,
    Chats,
    Follows,
    Likes,
    Coins,
    LastSeen,
    FirstSeen,
}

impl UserSort {
    fn sql(self) -> &'static str {
        match self {
            Self::Joins => "joins",
            Self::Chats => "chats",
            Self::Follows => "follows",
            Self::Likes => "likes",
            Self::Coins => "coins",
            Self::LastSeen => "last_ms",
            Self::FirstSeen => "first_ms",
        }
    }
}

/// Stable position in the timeline: receipt time plus the unique event key, so
/// events sharing a millisecond are never skipped or repeated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimelineCursor {
    pub received_at_ms: i64,
    pub event_key: String,
}

#[derive(Clone, Default)]
pub struct SessionSummary {
    pub session_id: String,
    pub username: String,
    pub room_id: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub status: String,
    pub database_path: String,
    /// Physical session DB + current write-ahead log, not in-memory usage.
    pub database_size_bytes: u64,
}

#[derive(Clone, Default)]
pub struct SessionMetrics {
    pub total_joins: u64,
    pub unique_joiners: u64,
    pub repeat_joins: u64,
    pub unknown_joins: u64,
    pub chats: u64,
    pub follows: u64,
    pub gifts: u64,
    pub coins: i64,
    pub unknown_gift_values: u64,
    /// Taps recorded per viewer (sum of their like batches).
    pub like_taps: u64,
    /// Viewers who liked at least once.
    pub likers: u64,
}

#[derive(Clone, Default)]
pub struct DetailRow {
    /// Timeline rows: unique key + receipt time, usable as a `TimelineCursor`.
    /// Empty / 0 for Users and Gifts summary rows.
    pub event_key: String,
    pub received_at_ms: i64,
    pub timestamp: String,
    pub event_type: String,
    pub user_id: Option<i64>,
    pub username: String,
    pub nickname: String,
    pub text: String,
    pub gift_id: Option<i32>,
    pub gift_name: String,
    pub count: u64,
    pub coins: i64,
    /// Users tab only: per-user activity in the filtered range (0 elsewhere).
    pub chats: u64,
    pub follows: u64,
    /// Users tab only: like taps in the filtered range.
    pub likes: u64,
    /// Users tab only: first activity time in the filtered range (empty elsewhere).
    pub first_seen: String,
    /// Users tab only: `first_seen` as Unix ms (0 elsewhere). On the Users tab
    /// `received_at_ms` holds the last-seen time, so the two give "+10 min" spans.
    pub first_seen_ms: i64,
    /// Timeline chat rows: stickers sent with the message (empty elsewhere).
    pub emotes: Vec<crate::emoji::InlineEmote>,
}

#[derive(Clone, Default)]
pub struct DashboardData {
    pub sessions: Vec<SessionSummary>,
    pub selected: Option<SessionSummary>,
    pub metrics: SessionMetrics,
    pub rows: Vec<DetailRow>,
    pub total_rows: u64,
    /// Whole-session activity over time for charts (not affected by filters).
    pub chart: Vec<ChartPoint>,
    /// Width of each chart bucket in seconds.
    pub chart_bucket_secs: u32,
    /// The whole session's first and last activity (Unix ms), whatever `chart_range` was: the
    /// limits for zooming out and panning. `None` when nothing was recorded.
    pub chart_span: Option<(i64, i64)>,
    /// With `DashboardRequest::contributors`: the latest list, by rank.
    pub contributors: Vec<ContributorStanding>,
    /// With `DashboardRequest::contributors`: changes oldest → newest (the newest 500).
    pub contributor_changes: Vec<ContributorChange>,
}

/// One chart bucket. Viewer/like values are the **last** reading in the bucket
/// (`None` = no reading yet); event values are **counts** within the bucket.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChartPoint {
    pub bucket_start_ms: i64,
    pub viewers: Option<i64>,
    pub likes: Option<i64>,
    pub joins: u64,
    pub chats: u64,
    pub gifts: u64,
    pub follows: u64,
    /// Deduplicated completed-gift coin value inside the bucket.
    pub coins: i64,
    /// Like taps by identified viewers inside the bucket (a count, unlike `likes`).
    pub like_taps: u64,
}

/// Charts never draw more than this many buckets, whatever the session length.
const MAX_CHART_POINTS: i64 = 240;

// Keep value accounting separate from the raw gift-update timeline. Several
// completed messages can describe the same combo: take its latest completed state.
const GIFT_CTE: &str = "WITH final_gifts AS (
    SELECT * EXCLUDE (position) FROM (
        SELECT *, row_number() OVER (
            PARTITION BY coalesce(accounting_key, event_key)
            ORDER BY received_at DESC, event_key DESC
        ) AS position FROM gifts WHERE is_final = true
    ) WHERE position = 1
)";

pub fn query(
    settings: &Connection,
    root: &std::path::Path,
    active: Option<&crate::storage::SessionStore>,
    request: DashboardRequest,
) -> StoreResult<DashboardData> {
    let mut stmt = settings
        .prepare(
            "SELECT session_id, username, room_id, database_file,
        cast(created_at AS VARCHAR) FROM recordings ORDER BY created_at DESC, session_id DESC",
        )
        .map_err(|e| e.to_string())?;
    let entries = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut data = DashboardData::default();
    for entry in entries {
        let (session_id, username, room_id, filename, created) =
            entry.map_err(|e| e.to_string())?;
        // Filenames come only from our settings index; never accept a UI-provided path.
        if std::path::Path::new(&filename).components().count() != 1 {
            return Err("Invalid session database filename in settings".into());
        }
        let path = root.join("sessions").join(filename);
        if !path.is_file() {
            continue;
        }
        let db = if let Some(active) = active.filter(|db| db.path == path) {
            active.connection().try_clone().map_err(|e| e.to_string())?
        } else {
            crate::storage::open_session_db(&path)?
        };
        db.execute_batch("SET TimeZone = 'UTC'")
            .map_err(|e| e.to_string())?;
        crate::storage::prepare_analytics(&db)?;
        let mut summary = SessionSummary {
            session_id,
            username,
            room_id,
            started_at: created,
            database_path: path.display().to_string(),
            ..Default::default()
        };
        let info: (String, Option<String>, String) = db.query_row(
            "SELECT cast(started_at AS VARCHAR), cast(finished_at AS VARCHAR), status FROM session LIMIT 1", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).map_err(|e| e.to_string())?;
        summary.started_at = info.0;
        summary.finished_at = info.1;
        let active_session = active.is_some_and(|db| db.path == path);
        summary.status = if summary.finished_at.is_none() && !active_session {
            "interrupted".into()
        } else {
            info.2
        };
        summary.database_size_bytes = database_size_bytes(&path)?;
        data.sessions.push(summary);
    }
    let selected = match request.session_id.as_deref() {
        Some(id) => data.sessions.iter().find(|s| s.session_id == id).cloned(),
        None => data.sessions.first().cloned(),
    };
    let Some(selected) = selected else {
        return Ok(data);
    };
    let db = if let Some(active) =
        active.filter(|db| db.path == std::path::Path::new(&selected.database_path))
    {
        active.connection().try_clone().map_err(|e| e.to_string())?
    } else {
        crate::storage::open_session_db(std::path::Path::new(&selected.database_path))?
    };
    data.metrics = metrics(&db)?;
    data.selected = Some(selected);
    // Cursor requests (scrolling / live tail) only need rows, not the chart again.
    if request.before.is_none() && request.after.is_none() {
        let (points, bucket_secs, span) = chart(&db, request.chart_range)?;
        data.chart = points;
        data.chart_bucket_secs = bucket_secs;
        data.chart_span = span;
    }
    let (rows, total) = detail_rows(&db, &request)?;
    data.rows = rows;
    data.total_rows = total;
    if request.contributors {
        data.contributors = contributor_standings_at(&db, request.contributors_at)?;
        data.contributor_changes = contributor_changes(&db)?;
    }
    Ok(data)
}

/// Whether this session file has the contributors table (older recordings don't).
fn has_ranking_samples(db: &Connection) -> StoreResult<bool> {
    db.query_row(
        "SELECT count(*) > 0 FROM information_schema.tables WHERE table_name = 'ranking_samples'",
        [],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

/// Whether `table.column` exists in this file. Older (version-1) files stored avatar links;
/// version 2 doesn't, so readers ask for the column only where it is.
fn has_column(db: &Connection, table: &str, column: &str) -> StoreResult<bool> {
    db.query_row(
        "SELECT count(*) > 0 FROM information_schema.columns
         WHERE table_name = ? AND column_name = ?",
        params![table, column],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

/// `alias.avatar_url` where the file stores avatars, NULL otherwise.
fn avatar_sql(db: &Connection, table: &str, alias: &str) -> StoreResult<String> {
    Ok(if has_column(db, table, "avatar_url")? {
        format!("{alias}.avatar_url")
    } else {
        "NULL::VARCHAR".into()
    })
}

/// The latest top-contributors list, with each user's movement against the list before it.
#[cfg(test)]
pub fn contributor_standings(db: &Connection) -> StoreResult<Vec<ContributorStanding>> {
    contributor_standings_at(db, None)
}

/// The top-contributors list as it stood at `at_ms` (the last list recorded at or before it;
/// `None` = the latest), with movement against the list before that one. Best rank and first
/// time ranked only count up to that moment, so the past is shown as it was then.
pub fn contributor_standings_at(
    db: &Connection,
    at_ms: Option<i64>,
) -> StoreResult<Vec<ContributorStanding>> {
    if !has_ranking_samples(db)? {
        return Ok(Vec::new());
    }
    let avatar = avatar_sql(db, "ranking_samples", "cur")?;
    let mut stmt = db
        .prepare(&format!(
            "WITH upto AS (
                SELECT * FROM ranking_samples
                WHERE ?::BIGINT IS NULL OR epoch_ms(received_at) <= ?::BIGINT
             ),
             times AS (
                SELECT DISTINCT received_at FROM upto ORDER BY received_at DESC LIMIT 2
             ),
             latest AS (SELECT max(received_at) AS t FROM times),
             previous AS (SELECT min(received_at) AS t FROM times HAVING count(*) = 2),
             best AS (
                SELECT user_id, min(rank) AS best_rank, epoch_ms(min(received_at)) AS first_ms
                FROM upto GROUP BY user_id
             )
             SELECT cur.rank, prev.rank, cur.score, cur.score - coalesce(prev.score, 0),
                best.best_rank, best.first_ms, cur.user_id,
                coalesce(cur.nickname, ''), coalesce(cur.username, ''), {avatar}
             FROM ranking_samples cur
             JOIN latest ON cur.received_at = latest.t
             LEFT JOIN ranking_samples prev
                ON prev.user_id = cur.user_id AND prev.received_at = (SELECT t FROM previous)
             JOIN best ON best.user_id = cur.user_id
             ORDER BY cur.rank, cur.user_id"
        ))
        .map_err(|e| e.to_string())?;
    stmt.query_map(params![at_ms, at_ms], |r| {
        Ok(ContributorStanding {
            rank: r.get::<_, i32>(0)? as i64,
            previous_rank: r.get::<_, Option<i32>>(1)?.map(i64::from),
            score: r.get(2)?,
            score_change: r.get(3)?,
            best_rank: r.get::<_, i32>(4)? as i64,
            first_ranked_ms: r.get(5)?,
            user_id: r.get(6)?,
            nickname: r.get(7)?,
            username: r.get(8)?,
            avatar_url: r.get(9)?,
        })
    })
    .map_err(|e| e.to_string())?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| e.to_string())
}

/// Every change between consecutive lists (moved, entered, dropped out, points), oldest →
/// newest, capped to the newest `MAX_CONTRIBUTOR_CHANGES`.
pub fn contributor_changes(db: &Connection) -> StoreResult<Vec<ContributorChange>> {
    if !has_ranking_samples(db)? {
        return Ok(Vec::new());
    }
    let sql = format!(
        "WITH times AS (
            SELECT received_at AS t, lag(received_at) OVER (ORDER BY received_at) AS prev_t
            FROM (SELECT DISTINCT received_at FROM ranking_samples)
         ),
         pairs AS (
            SELECT times.t, cur.user_id, prev.rank AS old_rank, cur.rank AS new_rank,
                prev.score AS old_score, cur.score AS new_score,
                cur.nickname, cur.username
            FROM times
            JOIN ranking_samples cur ON cur.received_at = times.t
            LEFT JOIN ranking_samples prev
                ON prev.received_at = times.prev_t AND prev.user_id = cur.user_id
            WHERE times.prev_t IS NOT NULL
            UNION ALL
            -- In the list before, missing now: dropped out.
            SELECT times.t, prev.user_id, prev.rank, NULL, prev.score, NULL,
                prev.nickname, prev.username
            FROM times
            JOIN ranking_samples prev ON prev.received_at = times.prev_t
            WHERE NOT EXISTS (
                SELECT 1 FROM ranking_samples cur
                WHERE cur.received_at = times.t AND cur.user_id = prev.user_id
            )
         ),
         changed AS (
            SELECT * FROM pairs
            WHERE old_rank IS DISTINCT FROM new_rank OR old_score IS DISTINCT FROM new_score
            ORDER BY t DESC
            LIMIT {MAX_CONTRIBUTOR_CHANGES}
         )
         -- Within one moment: users in the list by their new rank, then those who dropped out.
         SELECT epoch_ms(t), cast(t AS VARCHAR), user_id, coalesce(nickname, ''),
            coalesce(username, ''), old_rank, new_rank, old_score, new_score
         FROM changed ORDER BY t, new_rank NULLS LAST, old_rank, user_id"
    );
    let mut stmt = db.prepare(&sql).map_err(|e| e.to_string())?;
    stmt.query_map([], |r| {
        Ok(ContributorChange {
            at_ms: r.get(0)?,
            timestamp: r.get(1)?,
            user_id: r.get(2)?,
            nickname: r.get(3)?,
            username: r.get(4)?,
            old_rank: r.get::<_, Option<i32>>(5)?.map(i64::from),
            new_rank: r.get::<_, Option<i32>>(6)?.map(i64::from),
            old_score: r.get(7)?,
            new_score: r.get(8)?,
        })
    })
    .map_err(|e| e.to_string())?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| e.to_string())
}

fn database_size_bytes(path: &std::path::Path) -> StoreResult<u64> {
    let mut wal_name = path.as_os_str().to_owned();
    wal_name.push(".wal");
    let wal = std::path::PathBuf::from(wal_name);
    let mut total = 0_u64;
    for file in [path, wal.as_path()] {
        match std::fs::metadata(file) {
            Ok(metadata) => total = total.saturating_add(metadata.len()),
            // A WAL can disappear during a checkpoint between metadata reads.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "Cannot read database size for {}: {error}",
                    file.display()
                ));
            }
        }
    }
    Ok(total)
}

pub fn live_metrics(db: &Connection) -> StoreResult<SessionMetrics> {
    metrics(db)
}

/// Chart bucket width for a whole session: round up to a readable step so it fits in
/// `MAX_CHART_POINTS` buckets (10 s for short sessions, up to 1 h for very long ones).
fn bucket_seconds(span_ms: i64) -> i64 {
    bucket_seconds_from(span_ms, 10)
}

/// The same for a zoomed range, where steps go down to 1 s so zooming in shows more detail.
fn zoomed_bucket_seconds(span_ms: i64) -> i64 {
    bucket_seconds_from(span_ms, 1)
}

fn bucket_seconds_from(span_ms: i64, smallest: i64) -> i64 {
    const STEPS: [i64; 11] = [1, 5, 10, 30, 60, 120, 300, 600, 900, 1800, 3600];
    let needed = (span_ms.max(0) / 1000) / MAX_CHART_POINTS + 1;
    STEPS
        .into_iter()
        .find(|step| *step >= needed.max(smallest))
        .unwrap_or(3600)
}

/// Whole-session activity series for the statistics chart. Event counts come from the
/// event tables; viewers and likes from `audience_samples` (the last reading per bucket).
/// Gift coins use completed, deduplicated gifts, matching the totals.
fn chart(
    db: &Connection,
    range: Option<(i64, i64)>,
) -> StoreResult<(Vec<ChartPoint>, u32, Option<(i64, i64)>)> {
    let span: (Option<i64>, Option<i64>) = db
        .query_row(
            &format!(
                "{GIFT_CTE}, times AS (
                    SELECT received_at FROM joins UNION ALL SELECT received_at FROM chats
                    UNION ALL SELECT received_at FROM follows UNION ALL SELECT received_at FROM final_gifts
                    UNION ALL SELECT received_at FROM audience_samples
                    UNION ALL SELECT received_at FROM likes
                ) SELECT epoch_ms(min(received_at)), epoch_ms(max(received_at)) FROM times"
            ),
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    let (Some(session_first), Some(session_last)) = span else {
        return Ok((Vec::new(), 0, None));
    };
    // A zoomed range is kept inside the session; one that misses it entirely means no zoom.
    let zoom = range
        .filter(|&(from, to)| from <= to && to >= session_first && from <= session_last)
        .map(|(from, to)| (from.max(session_first), to.min(session_last)));
    let (first, last) = zoom.unwrap_or((session_first, session_last));
    let bucket_ms = if zoom.is_some() {
        zoomed_bucket_seconds(last - first)
    } else {
        bucket_seconds(last - first)
    } * 1000;
    let start = first - first.rem_euclid(bucket_ms);
    let sql = format!(
        "{GIFT_CTE},
        buckets AS (SELECT * FROM range(?::BIGINT, ?::BIGINT + 1, ?::BIGINT) t(b)),
        events AS (
            SELECT epoch_ms(received_at) AS ms, 'join' AS kind, 0::BIGINT AS coins, 0::BIGINT AS taps FROM joins
            UNION ALL SELECT epoch_ms(received_at), 'chat', 0, 0 FROM chats
            UNION ALL SELECT epoch_ms(received_at), 'follow', 0, 0 FROM follows
            UNION ALL SELECT epoch_ms(received_at), 'gift', coalesce(diamond_total, 0), 0 FROM final_gifts
            UNION ALL SELECT epoch_ms(received_at), 'like', 0, greatest(like_count, 1) FROM likes
        ),
        counted AS (
            SELECT ?::BIGINT + ((ms - ?::BIGINT) // ?::BIGINT) * ?::BIGINT AS b,
                count(*) FILTER (WHERE kind = 'join') AS joins,
                count(*) FILTER (WHERE kind = 'chat') AS chats,
                count(*) FILTER (WHERE kind = 'gift') AS gifts,
                count(*) FILTER (WHERE kind = 'follow') AS follows,
                sum(coins) AS coins,
                sum(taps) AS taps
            FROM events GROUP BY 1
        ),
        sampled AS (
            SELECT ?::BIGINT + ((epoch_ms(received_at) - ?::BIGINT) // ?::BIGINT) * ?::BIGINT AS b,
                arg_max(viewers, received_at) AS viewers, arg_max(likes, received_at) AS likes
            FROM audience_samples GROUP BY 1
        )
        SELECT buckets.b, sampled.viewers, sampled.likes,
            coalesce(counted.joins, 0), coalesce(counted.chats, 0), coalesce(counted.gifts, 0),
            coalesce(counted.follows, 0), coalesce(counted.coins, 0)::BIGINT,
            coalesce(counted.taps, 0)::BIGINT
        FROM buckets LEFT JOIN counted USING (b) LEFT JOIN sampled USING (b)
        ORDER BY buckets.b"
    );
    let mut stmt = db.prepare(&sql).map_err(|e| e.to_string())?;
    let points = stmt
        .query_map(
            params![
                start, last, bucket_ms, start, start, bucket_ms, bucket_ms, start, start,
                bucket_ms, bucket_ms
            ],
            |row| {
                Ok(ChartPoint {
                    bucket_start_ms: row.get(0)?,
                    viewers: row.get(1)?,
                    likes: row.get(2)?,
                    joins: row.get::<_, i64>(3)?.max(0) as u64,
                    chats: row.get::<_, i64>(4)?.max(0) as u64,
                    gifts: row.get::<_, i64>(5)?.max(0) as u64,
                    follows: row.get::<_, i64>(6)?.max(0) as u64,
                    coins: row.get(7)?,
                    like_taps: row.get::<_, i64>(8)?.max(0) as u64,
                })
            },
        )
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok((
        points,
        (bucket_ms / 1000) as u32,
        Some((session_first, session_last)),
    ))
}

/// One page of overlay items older than the `(before_ms, before_key)` cursor,
/// returned oldest → newest so the caller can prepend it directly.
/// Gifts use completed, deduplicated states, matching the analytics totals.
pub fn overlay_history(
    db: &Connection,
    request: &crate::recorder::HistoryRequest,
) -> StoreResult<Vec<crate::recorder::LiveEvent>> {
    // Every branch names and types its columns: a UNION takes its column names from
    // whichever branch comes first, and any subset of these can be first.
    let mut sources = Vec::new();
    if request.include_chat {
        sources.push("SELECT event_key, received_at, user_id, 'chat' AS kind, comment, NULL::INTEGER AS gift_id, NULL::VARCHAR AS gift_name, NULL::INTEGER AS repeat_count, NULL::BOOLEAN AS is_final, NULL::BIGINT AS diamond_total, emotes FROM chats");
    }
    if request.include_gifts {
        sources.push("SELECT event_key, received_at, user_id, 'gift' AS kind, NULL::VARCHAR AS comment, gift_id, gift_name, repeat_count, is_final, diamond_total, NULL::VARCHAR AS emotes FROM final_gifts");
    }
    if request.include_follows {
        sources.push("SELECT event_key, received_at, user_id, 'follow' AS kind, NULL::VARCHAR AS comment, NULL::INTEGER AS gift_id, NULL::VARCHAR AS gift_name, NULL::INTEGER AS repeat_count, NULL::BOOLEAN AS is_final, NULL::BIGINT AS diamond_total, NULL::VARCHAR AS emotes FROM follows");
    }
    if request.include_joins {
        sources.push("SELECT event_key, received_at, user_id, 'join' AS kind, NULL::VARCHAR AS comment, NULL::INTEGER AS gift_id, NULL::VARCHAR AS gift_name, NULL::INTEGER AS repeat_count, NULL::BOOLEAN AS is_final, NULL::BIGINT AS diamond_total, NULL::VARCHAR AS emotes FROM joins");
    }
    if request.include_likes {
        // The tap count travels in repeat_count and is moved to like_count below.
        sources.push("SELECT event_key, received_at, user_id, 'like' AS kind, NULL::VARCHAR AS comment, NULL::INTEGER AS gift_id, NULL::VARCHAR AS gift_name, like_count AS repeat_count, NULL::BOOLEAN AS is_final, NULL::BIGINT AS diamond_total, NULL::VARCHAR AS emotes FROM likes");
    }
    if sources.is_empty() || request.limit == 0 {
        return Ok(Vec::new());
    }
    let limit = request.limit.min(200);
    // Avatars are only in older files; history rows from newer ones show the placeholder.
    let avatar = avatar_sql(db, "users", "u")?;
    // Row-value comparison keeps paging stable when several events share a millisecond.
    let sql = format!(
        "{GIFT_CTE}, page AS ({}),
         newest_first AS (
             SELECT p.*, u.username, u.nickname, {avatar} AS avatar_url, epoch_ms(p.received_at) AS ms
             FROM page p LEFT JOIN users u USING (user_id)
             WHERE (epoch_ms(p.received_at), p.event_key) < (?::BIGINT, ?)
             ORDER BY ms DESC, p.event_key DESC
             LIMIT {limit}
         )
         SELECT event_key, ms, user_id, kind, comment, gift_id, gift_name, repeat_count, is_final,
                diamond_total, username, nickname, avatar_url, emotes
         FROM newest_first ORDER BY ms ASC, event_key ASC",
        sources.join(" UNION ALL ")
    );
    let mut stmt = db.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![request.before_ms, request.before_key], |row| {
            let kind: String = row.get(3)?;
            let event_type: &'static str = match kind.as_str() {
                "chat" => "chat",
                "gift" => "gift",
                "follow" => "follow",
                "like" => "like",
                _ => "join",
            };
            let count: Option<i32> = row.get(7)?;
            let like = event_type == "like";
            Ok(crate::storage::EventRecord {
                event_key: row.get(0)?,
                event_type,
                received_at_ms: row.get(1)?,
                source_create_time: None,
                message_id: None,
                user_id: row.get(2)?,
                comment: row.get(4)?,
                gift_id: row.get(5)?,
                gift_name: row.get(6)?,
                repeat_count: if like { None } else { count },
                is_final: row.get(8)?,
                diamond_total: row.get(9)?,
                username: row.get(10)?,
                nickname: row.get(11)?,
                avatar_url: row.get(12)?,
                emotes: row.get(13)?,
                accounting_key: None,
                like_count: if like { count } else { None },
                payload_type: "history",
                payload: Vec::new(),
            })
        })
        .map_err(|e| e.to_string())?;
    let mut events = Vec::new();
    for row in rows {
        events.push(crate::recorder::live_event(
            &row.map_err(|e| e.to_string())?,
        ));
    }
    Ok(events)
}

fn metrics(db: &Connection) -> StoreResult<SessionMetrics> {
    db.query_row(
        &format!(
            "{GIFT_CTE} SELECT
        (SELECT count(*) FROM joins),
        (SELECT count(DISTINCT user_id) FROM joins),
        (SELECT count(user_id) - count(DISTINCT user_id) FROM joins),
        (SELECT count(*) FROM joins WHERE user_id IS NULL),
        (SELECT count(*) FROM chats), (SELECT count(*) FROM follows),
        (SELECT count(*) FROM final_gifts),
        (SELECT coalesce(sum(diamond_total), 0)::BIGINT FROM final_gifts),
        (SELECT count(*) FROM final_gifts WHERE diamond_total IS NULL),
        (SELECT coalesce(sum(greatest(like_count, 1)), 0)::BIGINT FROM likes),
        (SELECT count(DISTINCT user_id) FROM likes)"
        ),
        [],
        |row| {
            Ok(SessionMetrics {
                total_joins: row.get::<_, i64>(0)? as u64,
                unique_joiners: row.get::<_, i64>(1)? as u64,
                repeat_joins: row.get::<_, i64>(2)? as u64,
                unknown_joins: row.get::<_, i64>(3)? as u64,
                chats: row.get::<_, i64>(4)? as u64,
                follows: row.get::<_, i64>(5)? as u64,
                gifts: row.get::<_, i64>(6)? as u64,
                coins: row.get(7)?,
                unknown_gift_values: row.get::<_, i64>(8)? as u64,
                like_taps: row.get::<_, i64>(9)? as u64,
                likers: row.get::<_, i64>(10)? as u64,
            })
        },
    )
    .map_err(|e| e.to_string())
}

fn detail_rows(db: &Connection, request: &DashboardRequest) -> StoreResult<(Vec<DetailRow>, u64)> {
    if let Some(kind) = &request.event_type {
        if !["join", "chat", "gift", "follow", "like"].contains(&kind.as_str()) {
            return Err("Unknown event-type filter".into());
        }
    }
    let start = parse_time(db, &request.start_time)?;
    let end = parse_time(db, &request.end_time)?;
    if let (Some(start), Some(end)) = (start, end) {
        if start > end {
            return Err("Start time must be before end time.".into());
        }
    }
    let global = request.search.trim().to_lowercase();
    let user = request.user_search.trim().to_lowercase();
    let gift = request.gift_search.trim().to_lowercase();
    let event_type = request.event_type.clone().unwrap_or_default();
    let repeat = request.repeat_only;
    let offset = i64::try_from(request.offset).map_err(|_| "Page offset is too large")?;
    let union = "SELECT event_key, received_at, source_create_time, message_id, user_id, 'join' AS event_type,
        NULL::VARCHAR AS comment, NULL::INTEGER AS gift_id, NULL::VARCHAR AS gift_name,
        NULL::INTEGER AS repeat_count, NULL::BOOLEAN AS is_final, NULL::BIGINT AS diamond_total,
        NULL::VARCHAR AS emotes FROM joins
        UNION ALL SELECT event_key, received_at, source_create_time, message_id, user_id, 'chat', comment,
        NULL, NULL, NULL, NULL, NULL, emotes FROM chats
        UNION ALL SELECT event_key, received_at, source_create_time, message_id, user_id, 'follow',
        NULL, NULL, NULL, NULL, NULL, NULL, NULL FROM follows
        UNION ALL SELECT event_key, received_at, source_create_time, message_id, user_id, 'gift',
        NULL, gift_id, gift_name, repeat_count, is_final, diamond_total, NULL FROM final_gifts
        -- Likes carry their tap count in repeat_count (shown as ×N like a gift quantity).
        UNION ALL SELECT event_key, received_at, source_create_time, message_id, user_id, 'like',
        NULL, NULL, NULL, like_count, NULL, NULL, NULL FROM likes";
    let cte = format!("{GIFT_CTE}, all_events AS ({union}), filtered AS (
        SELECT e.*, coalesce(u.username, '') AS username, coalesce(u.nickname, '') AS nickname
        FROM all_events e LEFT JOIN users u USING (user_id)
        WHERE (? = '' OR e.event_type = ?)
          AND (?::BIGINT IS NULL OR epoch_ms(e.received_at) >= ?::BIGINT)
          AND (?::BIGINT IS NULL OR epoch_ms(e.received_at) <= ?::BIGINT)
          AND (? = '' OR contains(lower(concat_ws(' ', u.username, u.nickname, cast(e.user_id AS VARCHAR),
               e.comment, e.gift_name, cast(e.gift_id AS VARCHAR))), ?))
          AND (? = '' OR contains(lower(concat_ws(' ', u.username, u.nickname, cast(e.user_id AS VARCHAR))), ?))
          AND (? = '' OR (e.event_type = 'gift' AND contains(lower(concat_ws(' ', e.gift_name, cast(e.gift_id AS VARCHAR))), ?)))
          AND (NOT ? OR e.user_id IN (SELECT user_id FROM joins WHERE user_id IS NOT NULL GROUP BY user_id HAVING count(*) > 1))
    )");
    let params = params![
        event_type, event_type, start, start, end, end, global, global, user, user, gift, gift,
        repeat
    ];
    // Timeline cursor paging. Every page is returned oldest → newest, so the UI can
    // prepend history (`before`) or append live rows (`after`) without reordering.
    // `(epoch_ms, event_key)` is a total order, so equal timestamps never skip rows.
    let limit = match request.limit {
        0 => 100,
        n => n.min(500),
    };
    let columns = "cast(received_at AS VARCHAR), event_type, user_id, username, nickname,
                coalesce(comment, ''), gift_id, coalesce(gift_name, ''),
                coalesce(greatest(repeat_count, 1), 1)::BIGINT, coalesce(diamond_total, 0)::BIGINT,
                event_key, epoch_ms(received_at), emotes";
    // The cursor time and key are bound as two extra trailing parameters.
    let cursor_sql = |newer: bool| {
        let (op, order) = if newer { (">", "ASC") } else { ("<", "DESC") };
        format!(
            "{cte}, page AS (
                SELECT {columns}, epoch_ms(received_at) AS ms, event_key AS k FROM filtered
                WHERE (epoch_ms(received_at), event_key) {op} (?::BIGINT, ?)
                ORDER BY ms {order}, k {order} LIMIT {limit}
            ) SELECT * EXCLUDE (ms, k) FROM page ORDER BY ms ASC, k ASC"
        )
    };
    let (count_sql, rows_sql, cursor) = match request.tab {
        DetailTab::Timeline => {
            let count = format!("{cte} SELECT count(*) FROM filtered");
            if let Some(after) = &request.after {
                (count, cursor_sql(true), Some(after))
            } else if let Some(before) = &request.before {
                (count, cursor_sql(false), Some(before))
            } else if request.offset == 0 {
                // Initial load: the newest page, oldest → newest (newest at the bottom).
                (
                    count,
                    format!(
                        "{cte}, page AS (
                            SELECT {columns}, epoch_ms(received_at) AS ms, event_key AS k FROM filtered
                            ORDER BY ms DESC, k DESC LIMIT {limit}
                        ) SELECT * EXCLUDE (ms, k) FROM page ORDER BY ms ASC, k ASC"
                    ),
                    None,
                )
            } else {
                // Legacy offset paging (newest first), kept for compatibility.
                (
                    count,
                    format!(
                        "{cte} SELECT {columns} FROM filtered
                        ORDER BY received_at DESC, event_type, event_key LIMIT 100 OFFSET {offset}"
                    ),
                    None,
                )
            }
        }
        DetailTab::Users => {
            // One row per known user over the filtered range. Sort column and direction
            // come from enums (never user text); user_id breaks ties for stable paging.
            let users = format!(
                "{cte}, per_user AS (
                    SELECT user_id, max(username) AS username, max(nickname) AS nickname,
                        count(*) FILTER (WHERE event_type = 'join') AS joins,
                        count(*) FILTER (WHERE event_type = 'chat') AS chats,
                        count(*) FILTER (WHERE event_type = 'follow') AS follows,
                        coalesce(sum(greatest(repeat_count, 1)) FILTER (WHERE event_type = 'like'), 0)::BIGINT AS likes,
                        coalesce(sum(diamond_total) FILTER (WHERE event_type = 'gift'), 0)::BIGINT AS coins,
                        epoch_ms(min(received_at)) AS first_ms, epoch_ms(max(received_at)) AS last_ms,
                        cast(min(received_at) AS VARCHAR) AS first_seen,
                        cast(max(received_at) AS VARCHAR) AS last_seen
                    FROM filtered WHERE user_id IS NOT NULL GROUP BY user_id
                ) "
            );
            let min_chats = request.min_chats;
            let direction = if request.sort_descending {
                "DESC"
            } else {
                "ASC"
            };
            let sort = request.user_sort.sql();
            (
                format!("{users} SELECT count(*) FROM per_user WHERE chats >= {min_chats}"),
                format!(
                    "{users} SELECT last_seen, 'user', user_id, username, nickname,
                    concat(chats, ' chats / ', follows, ' follows'), NULL::INTEGER, '',
                    joins, coins, chats, follows, first_seen, first_ms, last_ms, likes
                    FROM per_user WHERE chats >= {min_chats}
                    ORDER BY {sort} {direction}, user_id LIMIT 100 OFFSET {offset}"
                ),
                None,
            )
        }
        // One row per gift sent, newest first: who, when, which gift, how many, coins.
        // `filtered` already holds completed, deduplicated gifts, so a combo is one row
        // with its final count and is never counted twice.
        DetailTab::Gifts => (
            format!("{cte} SELECT count(*) FROM filtered WHERE event_type = 'gift'"),
            format!(
                "{cte} SELECT cast(received_at AS VARCHAR), 'gift', user_id, username, nickname,
                '', gift_id, coalesce(gift_name, ''),
                coalesce(greatest(repeat_count, 1), 1)::BIGINT, coalesce(diamond_total, 0)::BIGINT,
                event_key, epoch_ms(received_at)
                FROM filtered WHERE event_type = 'gift'
                ORDER BY received_at DESC, event_key DESC LIMIT 100 OFFSET {offset}"
            ),
            None,
        ),
    };
    let total = db
        .query_row(&count_sql, params, |row| row.get::<_, i64>(0))
        .map_err(|e| e.to_string())? as u64;
    // Timeline and Gifts rows are individual events with a key and time.
    let timeline = matches!(request.tab, DetailTab::Timeline | DetailTab::Gifts);
    let users_tab = request.tab == DetailTab::Users;
    let (cursor_ms, cursor_key) = cursor
        .map(|c| (c.received_at_ms, c.event_key.clone()))
        .unwrap_or_default();
    let cursor_params = params![
        event_type, event_type, start, start, end, end, global, global, user, user, gift, gift,
        repeat, cursor_ms, cursor_key
    ];
    let mut stmt = db.prepare(&rows_sql).map_err(|e| e.to_string())?;
    let bound = if cursor.is_some() {
        cursor_params
    } else {
        params
    };
    let rows = stmt
        .query_map(bound, |row| {
            Ok(DetailRow {
                event_key: if timeline {
                    row.get(10)?
                } else {
                    String::new()
                },
                received_at_ms: if timeline {
                    row.get(11)?
                } else if users_tab {
                    row.get(14)?
                } else {
                    0
                },
                timestamp: row.get(0)?,
                event_type: row.get(1)?,
                user_id: row.get(2)?,
                username: row.get(3)?,
                nickname: row.get(4)?,
                text: row.get(5)?,
                gift_id: row.get(6)?,
                gift_name: row.get(7)?,
                count: row.get::<_, i64>(8)?.max(0) as u64,
                coins: row.get(9)?,
                chats: if users_tab {
                    row.get::<_, i64>(10)?.max(0) as u64
                } else {
                    0
                },
                follows: if users_tab {
                    row.get::<_, i64>(11)?.max(0) as u64
                } else {
                    0
                },
                first_seen: if users_tab {
                    row.get(12)?
                } else {
                    String::new()
                },
                first_seen_ms: if users_tab { row.get(13)? } else { 0 },
                likes: if users_tab {
                    row.get::<_, i64>(15)?.max(0) as u64
                } else {
                    0
                },
                emotes: if request.tab == DetailTab::Timeline {
                    crate::emoji::from_json(row.get::<_, Option<String>>(12)?.as_deref())
                } else {
                    Vec::new()
                },
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok((rows, total))
}

/// A start/end filter typed in the computer's time zone (as every time is shown) → Unix ms.
/// Test builds read it as UTC, so their fixed times don't depend on the machine's zone.
fn parse_time(db: &Connection, text: &str) -> StoreResult<Option<i64>> {
    #[cfg(not(test))]
    let to_utc = crate::localtime::wall_ms_to_utc;
    #[cfg(test)]
    let to_utc = |ms| ms;
    parse_time_with(db, text, to_utc)
}

/// `parse_time` with the wall-clock → UTC conversion supplied (tests pin a zone).
fn parse_time_with(
    db: &Connection,
    text: &str,
    to_utc: impl Fn(i64) -> i64,
) -> StoreResult<Option<i64>> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let value: Option<i64> = db
        .query_row(
            "SELECT epoch_ms(try_cast(? AS TIMESTAMP))",
            params![text.trim()],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    value
        .map(|wall| Some(to_utc(wall)))
        .ok_or_else(|| "Use a valid time: YYYY-MM-DD HH:MM:SS".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{EventRecord, Settings};
    use uuid::Uuid;

    fn row(key: &str, kind: &'static str, user: Option<i64>, time: i64) -> EventRecord {
        EventRecord {
            event_key: key.into(),
            event_type: kind,
            received_at_ms: time,
            source_create_time: None,
            message_id: None,
            user_id: user,
            username: user.map(|id| format!("viewer{id}")),
            nickname: Some("Viewer".into()),
            comment: Some("hello ' analytics".into()),
            gift_id: Some(7),
            gift_name: Some("Rose".into()),
            repeat_count: Some(3),
            is_final: Some(true),
            diamond_total: Some(3),
            accounting_key: None,
            like_count: None,
            avatar_url: None,
            emotes: None,
            payload_type: "test",
            payload: vec![],
        }
    }

    fn ranked(at: i64, list: &[(i64, i64, i64)]) -> Vec<crate::storage::RankingSample> {
        list.iter()
            .map(|&(rank, user_id, score)| crate::storage::RankingSample {
                received_at_ms: at,
                rank,
                user_id,
                score,
                nickname: Some(format!("N{user_id}")),
                username: Some(format!("u{user_id}")),
            })
            .collect()
    }

    #[test]
    fn contributors_show_movement_and_every_change() {
        let root = std::env::temp_dir().join(format!("contrib-test-{}", Uuid::new_v4()));
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room").unwrap();
            // Old file behaviour first: nothing recorded yet → empty, not an error.
            assert!(contributor_standings(db.connection()).unwrap().is_empty());
            let t = 1_700_000_000_000;
            // 1: A leads B.  2: B overtakes A, C enters.  3: A drops out, C gains points only.
            db.append_rankings(&ranked(t, &[(1, 1, 100), (2, 2, 50)]))
                .unwrap();
            db.append_rankings(&ranked(t + 1000, &[(1, 2, 150), (2, 1, 100), (3, 3, 10)]))
                .unwrap();
            db.append_rankings(&ranked(t + 2000, &[(1, 2, 150), (2, 3, 40)]))
                .unwrap();

            let standings = contributor_standings(db.connection()).unwrap();
            let view: Vec<_> = standings
                .iter()
                .map(|s| {
                    (
                        s.rank,
                        s.user_id,
                        s.previous_rank,
                        s.score_change,
                        s.best_rank,
                    )
                })
                .collect();
            assert_eq!(view, vec![(1, 2, Some(1), 0, 1), (2, 3, Some(3), 30, 2)]);
            assert_eq!(standings[1].first_ranked_ms, t + 1000);
            assert_eq!(standings[0].nickname, "N2");

            // Back in time: the list at t+1.5 s is the second one (B leads, A 2nd, C new),
            // with movement against the first, and best ranks only up to then.
            let then = contributor_standings_at(db.connection(), Some(t + 1500)).unwrap();
            let view: Vec<_> = then
                .iter()
                .map(|s| (s.rank, s.user_id, s.previous_rank, s.score, s.best_rank))
                .collect();
            assert_eq!(
                view,
                vec![
                    (1, 2, Some(2), 150, 1),
                    (2, 1, Some(1), 100, 1),
                    (3, 3, None, 10, 3),
                ]
            );
            // Exactly at a recorded moment includes that list; before the first, nothing.
            assert_eq!(
                contributor_standings_at(db.connection(), Some(t))
                    .unwrap()
                    .len(),
                2
            );
            assert!(
                contributor_standings_at(db.connection(), Some(t - 1))
                    .unwrap()
                    .is_empty()
            );

            let changes = contributor_changes(db.connection()).unwrap();
            let view: Vec<_> = changes
                .iter()
                .map(|c| {
                    (
                        c.at_ms - t,
                        c.user_id,
                        c.old_rank,
                        c.new_rank,
                        c.old_score,
                        c.new_score,
                    )
                })
                .collect();
            assert_eq!(
                view,
                vec![
                    // B up to 1st, A down to 2nd, C new at 3rd.
                    (1000, 2, Some(2), Some(1), Some(50), Some(150)),
                    (1000, 1, Some(1), Some(2), Some(100), Some(100)),
                    (1000, 3, None, Some(3), None, Some(10)),
                    // B unchanged (not listed); C up to 2nd with more points; A dropped out.
                    (2000, 3, Some(3), Some(2), Some(10), Some(40)),
                    (2000, 1, Some(2), None, Some(100), None),
                ]
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn likes_are_stored_per_viewer_and_counted_everywhere() {
        use crate::recorder::HistoryRequest;
        let root = std::env::temp_dir().join(format!("likes-test-{}", Uuid::new_v4()));
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room").unwrap();
            let base = 1_700_000_000_000;
            let like = |key: &str, user: i64, taps: i32, at: i64| EventRecord {
                like_count: Some(taps),
                ..row(key, "like", Some(user), at)
            };
            db.append(&[
                like("like:1", 1, 5, base),
                like("like:2", 1, 10, base + 1_000),
                like("like:3", 2, 1, base + 2_000),
                row("chat:1", "chat", Some(2), base + 3_000),
            ])
            .unwrap();
            let request = |tab, event_type: Option<&str>| DashboardRequest {
                tab,
                event_type: event_type.map(str::to_string),
                ..Default::default()
            };
            let data = query(
                settings.connection(),
                &root,
                Some(&db),
                request(DetailTab::Timeline, Some("like")),
            )
            .unwrap();
            assert_eq!((data.metrics.like_taps, data.metrics.likers), (16, 2));
            assert_eq!(data.rows.len(), 3, "the Like filter shows only likes");
            assert!(data.rows.iter().all(|r| r.event_type == "like"));
            assert_eq!(data.rows[1].count, 10, "taps travel as the row's count");
            assert_eq!(data.chart.iter().map(|p| p.like_taps).sum::<u64>(), 16);
            let users = query(
                settings.connection(),
                &root,
                Some(&db),
                request(DetailTab::Users, None),
            )
            .unwrap();
            let likes: Vec<_> = users
                .rows
                .iter()
                .map(|r| (r.user_id.unwrap(), r.likes))
                .collect();
            assert!(
                likes.contains(&(1, 15)) && likes.contains(&(2, 1)),
                "{likes:?}"
            );
            // The overlay can page likes back in, with their tap count in the text.
            let page = overlay_history(
                db.connection(),
                &HistoryRequest {
                    before_ms: base + 10_000,
                    before_key: String::new(),
                    limit: 10,
                    include_likes: true,
                    ..Default::default()
                },
            )
            .unwrap();
            let texts: Vec<_> = page.iter().map(|e| e.event_text.as_str()).collect();
            assert_eq!(texts, ["liked ×5", "liked ×10", "liked"]);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn contributors_are_empty_for_files_without_the_table() {
        let db = Connection::open_in_memory().unwrap();
        assert!(contributor_standings(&db).unwrap().is_empty());
        assert!(contributor_changes(&db).unwrap().is_empty());
    }

    #[test]
    fn overlay_history_pages_older_items_with_avatars_and_filters() {
        use crate::recorder::HistoryRequest;
        let root = std::env::temp_dir().join(format!("history-test-{}", Uuid::new_v4()));
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room").unwrap();
            let base = 1_700_000_000_000;
            let mut first = row("chat:1", "chat", Some(42), base);
            first.avatar_url = Some("https://example.com/a.png".into());
            let mut later = row("chat:2", "chat", Some(42), base + 10);
            later.avatar_url = None; // missing avatar must not erase the stored one
            let mut gift = row("gift:1", "gift", Some(42), base + 20);
            gift.accounting_key = Some("combo".into());
            let mut gift_repeat = row("gift:2", "gift", Some(42), base + 21);
            gift_repeat.accounting_key = Some("combo".into());
            db.append(&[
                first,
                later,
                row("join:1", "join", Some(42), base + 30),
                row("follow:1", "follow", Some(42), base + 40),
                gift,
                gift_repeat,
            ])
            .unwrap();
            let all = HistoryRequest {
                before_ms: base + 1_000,
                before_key: String::new(),
                limit: 50,
                include_chat: true,
                include_gifts: true,
                include_follows: true,
                include_joins: false,
                include_likes: false,
            };
            let page = overlay_history(db.connection(), &all).unwrap();
            let keys: Vec<_> = page.iter().map(|e| e.event_key.as_str()).collect();
            // Oldest first, joins excluded, one deduplicated completed gift.
            assert_eq!(keys, ["chat:1", "chat:2", "gift:2", "follow:1"]);
            // Avatars aren't stored (the links expire): history rows show the placeholder.
            assert!(page.iter().all(|e| e.avatar_url.is_none()));
            assert_eq!(page[0].nickname, "Viewer");
            assert_eq!(page[0].event_text, "hello ' analytics");
            // Cursor is exclusive: paging before chat:2 returns only chat:1.
            let older = overlay_history(
                db.connection(),
                &HistoryRequest {
                    before_ms: base + 10,
                    before_key: "chat:2".into(),
                    ..all.clone()
                },
            )
            .unwrap();
            assert_eq!(
                older
                    .iter()
                    .map(|e| e.event_key.as_str())
                    .collect::<Vec<_>>(),
                ["chat:1"]
            );
            // Limit keeps the newest items of the older range.
            let limited = overlay_history(
                db.connection(),
                &HistoryRequest {
                    limit: 2,
                    ..all.clone()
                },
            )
            .unwrap();
            assert_eq!(
                limited
                    .iter()
                    .map(|e| e.event_key.as_str())
                    .collect::<Vec<_>>(),
                ["gift:2", "follow:1"]
            );
            // Joins only when explicitly requested; no sources means no rows.
            let joins = overlay_history(
                db.connection(),
                &HistoryRequest {
                    include_chat: false,
                    include_gifts: false,
                    include_follows: false,
                    include_joins: true,
                    ..all.clone()
                },
            )
            .unwrap();
            assert_eq!(joins.len(), 1);
            assert_eq!(joins[0].event_text, "joined");
            let none = overlay_history(
                db.connection(),
                &HistoryRequest {
                    include_chat: false,
                    include_gifts: false,
                    include_follows: false,
                    ..all
                },
            )
            .unwrap();
            assert!(none.is_empty());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn typed_filter_times_are_local_wall_clock() {
        let db = Connection::open_in_memory().unwrap();
        let plus7 = chrono::FixedOffset::east_opt(7 * 3600).unwrap();
        let to_utc = |ms| crate::localtime::wall_ms_to_utc_in(ms, &plus7);
        // "13:00" typed in UTC+7 filters from 06:00 UTC.
        let ms = parse_time_with(&db, "2026-11-23 13:00:00", to_utc)
            .unwrap()
            .unwrap();
        assert_eq!(ms, 1_795_413_600_000);
        assert_eq!(parse_time_with(&db, "  ", to_utc).unwrap(), None);
        assert!(parse_time_with(&db, "13 o'clock", to_utc).is_err());
    }

    #[test]
    fn database_size_includes_wal_and_handles_absent_wal() {
        let root = std::env::temp_dir().join(format!("database-size-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("session.duckdb");
        let wal = root.join("session.duckdb.wal");
        std::fs::write(&db, [0_u8; 100]).unwrap();
        assert_eq!(database_size_bytes(&db).unwrap(), 100);
        std::fs::write(&wal, [0_u8; 25]).unwrap();
        assert_eq!(database_size_bytes(&db).unwrap(), 125);
        std::fs::remove_file(&wal).unwrap();
        assert_eq!(database_size_bytes(&db).unwrap(), 100);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn timeline_cursor_paging_is_gapless_and_oldest_first() {
        let root = std::env::temp_dir().join(format!("timeline-cursor-test-{}", Uuid::new_v4()));
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room").unwrap();
            let base = 1_700_000_000_000;
            // Five rows, two sharing a millisecond, to prove the key tie-breaker.
            db.append(&[
                row("chat:a", "chat", Some(1), base),
                row("chat:b", "chat", Some(1), base + 5),
                row("chat:c", "chat", Some(1), base + 5),
                row("chat:d", "chat", Some(1), base + 9),
                row("chat:e", "chat", Some(1), base + 12),
            ])
            .unwrap();
            // A plain fn (not a closure) so `db` is only borrowed per call and can be
            // appended to between requests.
            fn request(
                settings: &Settings,
                root: &std::path::Path,
                db: &crate::storage::SessionStore,
                before: Option<TimelineCursor>,
                after: Option<TimelineCursor>,
            ) -> DashboardData {
                query(
                    settings.connection(),
                    root,
                    Some(db),
                    DashboardRequest {
                        limit: 2,
                        before,
                        after,
                        ..Default::default()
                    },
                )
                .unwrap()
            }
            let keys = |d: &DashboardData| {
                d.rows
                    .iter()
                    .map(|r| r.event_key.clone())
                    .collect::<Vec<_>>()
            };
            let cursor = |d: &DashboardData, first: bool| {
                let r = if first { d.rows.first() } else { d.rows.last() }.unwrap();
                TimelineCursor {
                    received_at_ms: r.received_at_ms,
                    event_key: r.event_key.clone(),
                }
            };
            // Initial page: the newest rows, oldest → newest (newest at the bottom).
            let newest = request(&settings, &root, &db, None, None);
            assert_eq!(keys(&newest), ["chat:d", "chat:e"]);
            assert_eq!(newest.total_rows, 5);
            assert!(
                !newest.chart.is_empty(),
                "first request also returns the chart"
            );
            // Scrolling up returns strictly older rows, never repeating or skipping.
            let older = request(&settings, &root, &db, Some(cursor(&newest, true)), None);
            assert_eq!(keys(&older), ["chat:b", "chat:c"]);
            assert!(older.chart.is_empty(), "cursor requests skip the chart");
            let oldest = request(&settings, &root, &db, Some(cursor(&older, true)), None);
            assert_eq!(keys(&oldest), ["chat:a"]);
            assert!(
                request(&settings, &root, &db, Some(cursor(&oldest, true)), None)
                    .rows
                    .is_empty()
            );
            // Live tail: rows newer than the bottom row.
            assert!(
                request(&settings, &root, &db, None, Some(cursor(&newest, false)))
                    .rows
                    .is_empty()
            );
            db.append(&[row("chat:f", "chat", Some(1), base + 20)])
                .unwrap();
            assert_eq!(
                keys(&request(
                    &settings,
                    &root,
                    &db,
                    None,
                    Some(cursor(&newest, false))
                )),
                ["chat:f"]
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chart_buckets_events_viewers_and_deduplicated_coins() {
        use crate::storage::AudienceSample;
        let root = std::env::temp_dir().join(format!("chart-test-{}", Uuid::new_v4()));
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room").unwrap();
            let base = 1_700_000_000_000 - 1_700_000_000_000 % 10_000;
            let mut gift = row("gift:1", "gift", Some(1), base + 2_000);
            gift.accounting_key = Some("combo".into());
            let mut repeat = row("gift:2", "gift", Some(1), base + 3_000);
            repeat.accounting_key = Some("combo".into());
            db.append(&[
                row("join:1", "join", Some(1), base),
                row("join:2", "join", Some(2), base + 1_000),
                row("chat:1", "chat", Some(1), base + 12_000),
                gift,
                repeat,
            ])
            .unwrap();
            let sample = |ms, viewers, likes| AudienceSample {
                received_at_ms: ms,
                viewers,
                likes,
                ..Default::default()
            };
            db.append_audience(&[sample(base + 500, 40, 10), sample(base + 9_000, 55, 30)])
                .unwrap();
            let (points, bucket, span) = chart(db.connection(), None).unwrap();
            assert_eq!(bucket, 10, "short sessions use 10-second buckets");
            assert_eq!(span, Some((base, base + 12_000)));
            assert_eq!(points.len(), 2);
            let first = &points[0];
            assert_eq!(first.bucket_start_ms, base);
            assert_eq!((first.joins, first.gifts, first.coins), (2, 1, 3));
            assert_eq!(
                (first.viewers, first.likes),
                (Some(55), Some(30)),
                "last reading wins"
            );
            let second = &points[1];
            assert_eq!((second.chats, second.joins), (1, 0));
            assert_eq!(second.viewers, None, "no reading in this bucket");
            let saved: i64 = db
                .connection()
                .query_row("SELECT count(*) FROM audience_samples", [], |r| r.get(0))
                .unwrap();
            assert_eq!(saved, 2);

            // Zoomed to the first 4 s: finer buckets, only that range, same session span.
            let (zoomed, bucket, span) =
                chart(db.connection(), Some((base, base + 4_000))).unwrap();
            assert_eq!(bucket, 1, "a short zoomed range gets 1-second buckets");
            assert_eq!(
                span,
                Some((base, base + 12_000)),
                "span is the whole session"
            );
            assert_eq!(zoomed.first().unwrap().bucket_start_ms, base);
            assert!(zoomed.last().unwrap().bucket_start_ms <= base + 4_000);
            assert_eq!(zoomed.iter().map(|p| p.joins).sum::<u64>(), 2);
            assert_eq!(
                zoomed.iter().map(|p| p.chats).sum::<u64>(),
                0,
                "chat is later"
            );
            // A range past the end is clamped to it.
            let (tail, _, _) =
                chart(db.connection(), Some((base + 10_000, base + 99_000))).unwrap();
            assert!(tail.last().unwrap().bucket_start_ms <= base + 12_000);
            assert_eq!(tail.iter().map(|p| p.chats).sum::<u64>(), 1);
            // One that misses the session entirely is the same as no zoom.
            let (all, bucket, _) =
                chart(db.connection(), Some((base + 50_000, base + 60_000))).unwrap();
            assert_eq!((all.len(), bucket), (points.len(), 10));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn users_tab_sorts_and_filters_by_chats_and_time() {
        let root = std::env::temp_dir().join(format!("users-sort-test-{}", Uuid::new_v4()));
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room").unwrap();
            let base = 1_700_000_000_000;
            // User 1: 3 chats late. User 2: 1 chat early. User 3: joins only.
            db.append(&[
                row("join:1", "join", Some(1), base),
                row("chat:1a", "chat", Some(1), base + 9_000),
                row("chat:1b", "chat", Some(1), base + 9_100),
                row("chat:1c", "chat", Some(1), base + 9_200),
                row("chat:2a", "chat", Some(2), base + 1_000),
                row("join:3a", "join", Some(3), base + 2_000),
                row("join:3b", "join", Some(3), base + 3_000),
                row("follow:3", "follow", Some(3), base + 4_000),
            ])
            .unwrap();
            let users = |sort: UserSort, descending: bool, min_chats: u32, start: &str| {
                query(
                    settings.connection(),
                    &root,
                    Some(&db),
                    DashboardRequest {
                        tab: DetailTab::Users,
                        user_sort: sort,
                        sort_descending: descending,
                        min_chats,
                        start_time: start.into(),
                        ..Default::default()
                    },
                )
                .unwrap()
            };
            let ids = |d: &DashboardData| {
                d.rows
                    .iter()
                    .map(|r| r.user_id.unwrap())
                    .collect::<Vec<_>>()
            };
            // Most chats first, with per-user chat/follow counts as separate columns.
            let by_chats = users(UserSort::Chats, true, 0, "");
            assert_eq!(ids(&by_chats), [1, 2, 3]);
            assert_eq!((by_chats.rows[0].chats, by_chats.rows[2].follows), (3, 1));
            assert_eq!(by_chats.rows[2].count, 2, "count is still the join count");
            // Only users who chatted.
            let chatted = users(UserSort::Chats, true, 1, "");
            assert_eq!(ids(&chatted), [1, 2]);
            assert_eq!(chatted.total_rows, 2);
            // Sort by first seen, oldest first, with the first-seen time filled in.
            let first = users(UserSort::FirstSeen, false, 0, "");
            assert_eq!(ids(&first), [1, 2, 3]);
            assert!(!first.rows[0].first_seen.is_empty());
            // Sort by last seen, newest first.
            assert_eq!(ids(&users(UserSort::LastSeen, true, 0, "")), [1, 3, 2]);
            // Time range limits what is counted: from +5 s only user 1's chats remain.
            let late = users(UserSort::Chats, true, 0, "2023-11-14 22:13:25");
            assert_eq!(ids(&late), [1]);
            assert_eq!(late.rows[0].chats, 3);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gifts_tab_lists_each_gift_separately_newest_first() {
        let root = std::env::temp_dir().join(format!("gifts-list-test-{}", Uuid::new_v4()));
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room").unwrap();
            let base = 1_700_000_000_000;
            // Three separate "Rose" gifts (different combos) from two senders.
            let gift = |key: &str, user: i64, at: i64, combo: &str| {
                let mut g = row(key, "gift", Some(user), at);
                g.accounting_key = Some(combo.into());
                g
            };
            db.append(&[
                gift("gift:a", 1, base, "c1"),
                gift("gift:b", 2, base + 10, "c2"),
                gift("gift:c", 1, base + 20, "c3"),
            ])
            .unwrap();
            let data = query(
                settings.connection(),
                &root,
                Some(&db),
                DashboardRequest {
                    tab: DetailTab::Gifts,
                    ..Default::default()
                },
            )
            .unwrap();
            // Not grouped by gift type: one row each, newest first, with sender and time.
            assert_eq!(data.total_rows, 3);
            let keys: Vec<_> = data.rows.iter().map(|r| r.event_key.as_str()).collect();
            assert_eq!(keys, ["gift:c", "gift:b", "gift:a"]);
            let senders: Vec<_> = data.rows.iter().map(|r| r.user_id.unwrap()).collect();
            assert_eq!(senders, [1, 2, 1]);
            assert!(
                data.rows
                    .iter()
                    .all(|r| r.gift_name == "Rose" && r.received_at_ms > 0)
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chart_buckets_scale_with_session_length() {
        // Smallest step that keeps the session within 240 buckets.
        assert_eq!(bucket_seconds(60_000), 10); // 1 min
        assert_eq!(bucket_seconds(3_600_000), 30); // 1 h: 3600/240 = 15 → 30 s
        assert_eq!(bucket_seconds(2 * 3_600_000), 60); // 2 h: 30 → 60 s
        assert_eq!(bucket_seconds(10 * 3_600_000), 300); // 10 h: 150 → 5 min
        assert_eq!(bucket_seconds(500 * 3_600_000), 3600); // capped at 1 h
        // Zoomed ranges may go down to 1 s.
        assert_eq!(zoomed_bucket_seconds(60_000), 1); // 1 min: 60 one-second points
        assert_eq!(zoomed_bucket_seconds(10 * 60_000), 5); // 10 min: 600/240 = 2.5 → 5 s
        assert_eq!(zoomed_bucket_seconds(3_600_000), 30); // same as unzoomed from here up
    }

    #[test]
    fn analytics_deduplicate_gift_streaks_and_repeat_joins_and_filter() {
        let root = std::env::temp_dir().join(format!("analytics-test-{}", Uuid::new_v4()));
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room1").unwrap();
            let base = 1_700_000_000_000;
            let mut gift = row("gift:1", "gift", Some(42), base + 5);
            gift.accounting_key = Some("same-combo".into());
            let mut replay = row("gift:2", "gift", Some(42), base + 6);
            replay.accounting_key = Some("same-combo".into());
            db.append(&[
                row("join:1", "join", Some(42), base),
                row("join:2", "join", Some(42), base + 1),
                row("join:3", "join", Some(42), base + 2),
                row("join:4", "join", None, base + 3),
                row("chat:1", "chat", Some(42), base + 4),
                gift,
                replay,
            ])
            .unwrap();
            let data = query(
                settings.connection(),
                &root,
                Some(&db),
                DashboardRequest::default(),
            )
            .unwrap();
            assert_eq!(
                (
                    data.metrics.total_joins,
                    data.metrics.unique_joiners,
                    data.metrics.repeat_joins,
                    data.metrics.unknown_joins
                ),
                (4, 1, 2, 1)
            );
            assert_eq!((data.metrics.gifts, data.metrics.coins), (1, 3));
            assert_eq!(data.total_rows, 6);
            assert!(data.selected.as_ref().unwrap().database_size_bytes > 0);
            assert_eq!(data.selected.as_ref().unwrap().status, "recording");
            let user = query(
                settings.connection(),
                &root,
                Some(&db),
                DashboardRequest {
                    tab: DetailTab::Users,
                    user_search: "viewer42".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(user.total_rows, 1);
            assert_eq!(user.rows[0].count, 3);
            assert_eq!(user.rows[0].coins, 3);
            let gifts = query(
                settings.connection(),
                &root,
                Some(&db),
                DashboardRequest {
                    tab: DetailTab::Gifts,
                    gift_search: "rose".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            // The two combo updates are one gift, so one row, with its sender filled in.
            assert_eq!(gifts.total_rows, 1);
            assert_eq!(gifts.rows[0].count, 3);
            assert_eq!(gifts.rows[0].coins, 3);
            assert_eq!(gifts.rows[0].user_id, Some(42));
            assert_eq!(gifts.rows[0].username, "viewer42");
            assert_eq!(gifts.rows[0].event_key, "gift:2");
            let repeats = query(
                settings.connection(),
                &root,
                Some(&db),
                DashboardRequest {
                    repeat_only: true,
                    event_type: Some("join".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(repeats.total_rows, 3);
            let literal = query(
                settings.connection(),
                &root,
                Some(&db),
                DashboardRequest {
                    search: "'".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(literal.total_rows, 1);
            assert!(
                query(
                    settings.connection(),
                    &root,
                    Some(&db),
                    DashboardRequest {
                        start_time: "bad date".into(),
                        ..Default::default()
                    }
                )
                .is_err()
            );
            let range = query(
                settings.connection(),
                &root,
                Some(&db),
                DashboardRequest {
                    start_time: "2023-11-14 22:13:20.004".into(),
                    end_time: "2023-11-14 22:13:20.006".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(range.total_rows, 2);
            let page = query(
                settings.connection(),
                &root,
                Some(&db),
                DashboardRequest {
                    offset: 100,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(page.rows.is_empty());
            assert_eq!(page.total_rows, 6);
            drop(db);
            let interrupted = query(
                settings.connection(),
                &root,
                None,
                DashboardRequest::default(),
            )
            .unwrap();
            assert_eq!(interrupted.selected.unwrap().status, "interrupted");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

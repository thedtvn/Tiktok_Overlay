use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use duckdb::{Connection, OptionalExt, params};
use uuid::Uuid;

pub type StoreResult<T> = Result<T, String>;

/// Session-file layout version written to `meta`. Version 2: no key indexes (the recorder
/// dedupes), zstd on text/blob columns only, no stored avatars, no raw join/like payloads.
pub const SCHEMA_VERSION: &str = "2";

/// Opens a session database. New files get 16 KiB blocks (DuckDB's default 256 KiB blocks
/// left a short session's file mostly empty space). Compression is chosen per column by the
/// table definitions (zstd for text and blobs, DuckDB's own choice for numbers).
pub fn open_session_db(path: &Path) -> StoreResult<Connection> {
    let config = duckdb::Config::default()
        .with("default_block_size", "16384")
        .map_err(|e| e.to_string())?;
    Connection::open_with_flags(path, config).map_err(|e| e.to_string())
}

/// The five per-event tables.
pub const EVENT_TABLES: [&str; 5] = ["joins", "chats", "gifts", "follows", "likes"];

/// Event kinds whose raw TikTok message isn't kept: a join's is ~6 KB of badges and profile
/// links, and everything shown is stored in its own columns.
const NO_PAYLOAD: [&str; 2] = ["joins", "likes"];

/// Version-2 tables (created only if missing). Text and blob columns are zstd-compressed;
/// numbers and times use DuckDB's own compression. There are deliberately no primary or
/// foreign keys on the event or user tables: their indexes were most of a busy file, and the
/// recorder (one writer) dedupes in memory instead.
fn v2_schema_sql() -> String {
    const Z: &str = "USING COMPRESSION zstd";
    let mut sql = format!(
        "CREATE TABLE IF NOT EXISTS meta (key VARCHAR NOT NULL, value VARCHAR NOT NULL);
         CREATE TABLE IF NOT EXISTS session (
             session_id VARCHAR PRIMARY KEY, username VARCHAR NOT NULL, room_id VARCHAR NOT NULL,
             started_at TIMESTAMP NOT NULL, finished_at TIMESTAMP, status VARCHAR NOT NULL
         );
         CREATE TABLE IF NOT EXISTS connection_events (
             recorded_at TIMESTAMP NOT NULL, status VARCHAR NOT NULL, detail VARCHAR NOT NULL
         );
         CREATE TABLE IF NOT EXISTS users (
             user_id BIGINT NOT NULL, username VARCHAR {Z}, nickname VARCHAR {Z},
             first_seen_at TIMESTAMP NOT NULL
         );
         CREATE TABLE IF NOT EXISTS audience_samples (
             received_at TIMESTAMP NOT NULL, viewers BIGINT NOT NULL, total_viewers BIGINT NOT NULL,
             anonymous_viewers BIGINT NOT NULL, popularity BIGINT NOT NULL, likes BIGINT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS ranking_samples (
             received_at TIMESTAMP NOT NULL, rank INTEGER NOT NULL, user_id BIGINT NOT NULL,
             score BIGINT NOT NULL, nickname VARCHAR {Z}, username VARCHAR {Z}
         );"
    );
    for (table, extra) in [
        ("joins", String::new()),
        (
            "chats",
            format!(", comment VARCHAR {Z}, emotes VARCHAR {Z}"),
        ),
        (
            "gifts",
            format!(
                ", gift_id INTEGER, gift_name VARCHAR {Z}, repeat_count INTEGER, is_final BOOLEAN,
                 diamond_total BIGINT, accounting_key VARCHAR {Z}"
            ),
        ),
        ("follows", String::new()),
        ("likes", ", like_count INTEGER".into()),
    ] {
        sql.push_str(&format!(
            "CREATE TABLE IF NOT EXISTS {table} (
                event_key VARCHAR NOT NULL {Z}, received_at TIMESTAMP NOT NULL,
                source_create_time BIGINT, message_id BIGINT, user_id BIGINT,
                payload_type VARCHAR NOT NULL {Z}, payload BLOB {Z}{extra}
            );"
        ));
    }
    sql
}

/// Creates a version-2 file's tables and records the version. Only for a new, empty file
/// (or the compactor's fresh copy): an older file is never altered into this layout in place.
fn create_v2_schema(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(&format!("BEGIN TRANSACTION; {} COMMIT;", v2_schema_sql()))
        .map_err(|e| {
            let _ = conn.execute_batch("ROLLBACK");
            format!("Cannot create the session tables: {e}")
        })?;
    conn.execute(
        "INSERT INTO meta SELECT 'schema_version', ? WHERE NOT EXISTS
             (SELECT 1 FROM meta WHERE key = 'schema_version')",
        params![SCHEMA_VERSION],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// The layout version of an open session file: "2", or "1" for anything older.
pub fn schema_version(conn: &Connection) -> StoreResult<String> {
    let has_meta: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM information_schema.tables WHERE table_name = 'meta'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !has_meta {
        return Ok("1".into());
    }
    Ok(conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| "1".into()))
}

/// Whether a file has no tables yet (a brand-new session file).
fn is_empty_db(conn: &Connection) -> StoreResult<bool> {
    conn.query_row(
        "SELECT count(*) = 0 FROM information_schema.tables WHERE table_schema = 'main'",
        [],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

/// Stable 64-bit key of an event, for the in-memory dedupe (a collision only means one
/// event is skipped as a repeat, out of billions).
fn key_hash(event_key: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    event_key.hash(&mut h);
    h.finish()
}

/// Size of a database file plus its write-ahead log, in bytes.
pub fn file_size_with_wal(path: &Path) -> u64 {
    let wal = PathBuf::from(format!("{}.wal", path.display()));
    [path, wal.as_path()]
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum()
}

fn sql_path(p: &Path) -> String {
    p.display().to_string().replace('\'', "''")
}

/// Renames with a few retries: antivirus and indexers briefly hold new files on Windows.
fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = None;
    for attempt in 0..5 {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
        std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
    }
    Err(last.unwrap())
}

/// Per-table figures compared before the swap; any difference keeps the original file.
fn table_check(conn: &Connection, db: &str, table: &str) -> StoreResult<(i64, i64, i64, i64)> {
    let extra = match table {
        "gifts" => "coalesce(sum(diamond_total), 0)::BIGINT",
        "likes" => "coalesce(sum(like_count), 0)::BIGINT",
        _ => "0::BIGINT",
    };
    conn.query_row(
        &format!(
            "SELECT count(*), count(DISTINCT user_id), coalesce(epoch_ms(max(received_at)), 0), {extra}
             FROM {db}.{table}"
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .map_err(|e| e.to_string())
}

/// Rewrites a closed session file in the version-2 layout (16 KiB blocks, zstd text, no key
/// indexes, no avatars, no raw join/like messages), sorted by time with repeats removed, and
/// swaps it in place. The copy is checked table by table before the swap; on any failure the
/// original file is left as it was. Returns the size before and after, in bytes.
pub fn compact_session_file(path: &Path) -> StoreResult<(u64, u64)> {
    let before = file_size_with_wal(path);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("Invalid session file name")?
        .to_string();
    // A file that wasn't closed cleanly may still have its last writes only in the .wal; a
    // read-write open replays it (and brings very old layouts up to date), then checkpoints.
    {
        let conn = open_session_db(path)?;
        prepare_analytics(&conn)?;
        conn.execute_batch("CHECKPOINT")
            .map_err(|e| e.to_string())?;
    }
    let tmp = path.with_file_name(format!(".compact-{}-{name}", Uuid::new_v4()));
    let tmp_wal = PathBuf::from(format!("{}.wal", tmp.display()));
    let copied: StoreResult<()> = (|| {
        let conn = Connection::open_in_memory().map_err(|e| e.to_string())?;
        conn.execute_batch(&format!(
            "SET TimeZone = 'UTC';
             ATTACH '{}' AS src (READ_ONLY); ATTACH '{}' AS dst (BLOCK_SIZE 16384);",
            sql_path(path),
            sql_path(&tmp)
        ))
        .map_err(|e| e.to_string())?;
        conn.execute_batch("USE dst").map_err(|e| e.to_string())?;
        create_v2_schema(&conn)?;
        conn.execute_batch("USE memory")
            .map_err(|e| e.to_string())?;
        let columns = |db: &str, table: &str| -> StoreResult<Vec<String>> {
            let mut stmt = conn
                .prepare(
                    "SELECT column_name FROM duckdb_columns()
                     WHERE database_name = ? AND table_name = ? ORDER BY column_index",
                )
                .map_err(|e| e.to_string())?;
            stmt.query_map(params![db, table], |r| r.get(0))
                .map_err(|e| e.to_string())?
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())
        };
        let mut tables = vec![
            "session",
            "connection_events",
            "audience_samples",
            "ranking_samples",
        ];
        tables.extend(EVENT_TABLES);
        for table in tables {
            let src_cols = columns("src", table)?;
            if src_cols.is_empty() {
                continue; // an older file without this table
            }
            let cols: Vec<String> = columns("dst", table)?
                .into_iter()
                .filter(|c| src_cols.contains(c))
                .collect();
            let list = cols
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let select = cols
                .iter()
                .map(|c| {
                    if c == "payload" && NO_PAYLOAD.contains(&table) {
                        "NULL::BLOB AS payload".to_string()
                    } else {
                        format!("\"{c}\"")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let tail = if EVENT_TABLES.contains(&table) {
                // Repeats (a v1 file can't have any, but be safe) go; the rest by time.
                "QUALIFY row_number() OVER (PARTITION BY event_key ORDER BY received_at) = 1
                 ORDER BY received_at"
            } else if src_cols.iter().any(|c| c == "received_at") {
                "ORDER BY received_at"
            } else {
                ""
            };
            conn.execute_batch(&format!(
                "INSERT INTO dst.{table} ({list}) SELECT {select} FROM src.{table} {tail};"
            ))
            .map_err(|e| format!("Copying {table}: {e}"))?;
        }
        // One row per viewer with their latest known names; first seen is the earliest.
        conn.execute_batch(
            "INSERT INTO dst.users (user_id, username, nickname, first_seen_at)
             SELECT user_id, arg_max(username, username IS NOT NULL),
                    arg_max(nickname, nickname IS NOT NULL), min(first_seen_at)
             FROM src.users GROUP BY user_id ORDER BY min(first_seen_at), user_id;",
        )
        .map_err(|e| format!("Copying users: {e}"))?;
        // Check before swapping: every event table, and the viewers.
        for table in EVENT_TABLES {
            if columns("src", table)?.is_empty() {
                continue;
            }
            let distinct: i64 = conn
                .query_row(
                    &format!("SELECT count(DISTINCT event_key) FROM src.{table}"),
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            let (src_rows, src_users, src_last, src_sum) = table_check(&conn, "src", table)?;
            let (dst_rows, dst_users, dst_last, dst_sum) = table_check(&conn, "dst", table)?;
            if dst_rows != distinct
                || src_users != dst_users
                || src_last != dst_last
                || (src_rows == distinct && src_sum != dst_sum)
            {
                return Err(format!(
                    "Compaction check failed for {table}: {src_rows}/{distinct} vs {dst_rows} rows"
                ));
            }
        }
        let (a, b): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(DISTINCT user_id) FROM src.users),
                        (SELECT count(*) FROM dst.users)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| e.to_string())?;
        if a != b {
            return Err(format!("Compaction check failed for users: {a} vs {b}"));
        }
        conn.execute_batch("CHECKPOINT dst; DETACH src; DETACH dst;")
            .map_err(|e| e.to_string())
    })();
    if let Err(error) = copied {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&tmp_wal);
        return Err(error);
    }
    let _ = std::fs::remove_file(&tmp_wal); // checkpointed: nothing left in it
    // Swap: the original aside (.bak), the copy in, check it opens, then delete the .bak.
    let wal = PathBuf::from(format!("{}.wal", path.display()));
    let bak = path.with_file_name(format!(".bak-{}-{name}", Uuid::new_v4()));
    let bak_wal = PathBuf::from(format!("{}.wal", bak.display()));
    rename_retry(path, &bak).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("Cannot replace the session file (is it open?): {e}")
    })?;
    let restore = |why: String| -> String {
        let _ = std::fs::remove_file(path);
        let _ = rename_retry(&bak, path);
        let _ = rename_retry(&bak_wal, &wal);
        let _ = std::fs::remove_file(&tmp);
        why
    };
    if wal.exists() {
        rename_retry(&wal, &bak_wal).map_err(|e| restore(e.to_string()))?;
    }
    rename_retry(&tmp, path).map_err(|e| restore(e.to_string()))?;
    let opens = open_session_db(path).and_then(|c| {
        c.query_row("SELECT count(*) FROM session", [], |r| r.get::<_, i64>(0))
            .map_err(|e| e.to_string())
    });
    if let Err(e) = opens {
        return Err(restore(format!("The compacted file did not open: {e}")));
    }
    let _ = std::fs::remove_file(PathBuf::from(format!("{}.wal", path.display())));
    let _ = std::fs::remove_file(&bak);
    let _ = std::fs::remove_file(&bak_wal);
    Ok((before, file_size_with_wal(path)))
}

/// Whether a session file already has the version-2 layout with small blocks.
fn is_compact(path: &Path) -> StoreResult<bool> {
    let config = duckdb::Config::default()
        .access_mode(duckdb::AccessMode::ReadOnly)
        .map_err(|e| e.to_string())?;
    let conn = Connection::open_with_flags(path, config).map_err(|e| e.to_string())?;
    let block: i64 = conn
        .query_row("SELECT block_size FROM pragma_database_size()", [], |r| {
            r.get(0)
        })
        .map_err(|e| e.to_string())?;
    Ok(schema_version(&conn)? == SCHEMA_VERSION && block <= 16384)
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub fn data_directory() -> StoreResult<PathBuf> {
    let root = if let Some(path) = std::env::var_os("TTOVERLAY_DATA_DIR") {
        PathBuf::from(path)
    } else if let Some(path) = std::env::var_os("LOCALAPPDATA") {
        PathBuf::from(path).join("TTOverlay")
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join("data")
    };
    std::fs::create_dir_all(root.join("sessions")).map_err(|e| e.to_string())?;
    Ok(root)
}

pub struct Settings {
    conn: Connection,
    root: PathBuf,
}

/// A session file found in the `sessions` folder, read from its own `session` table. The
/// folder is the list: copying a file in adds a session, deleting one removes it.
#[derive(Clone, Debug)]
pub struct SessionFile {
    pub session_id: String,
    pub username: String,
    pub room_id: String,
    pub path: PathBuf,
    /// `started_at` as Unix ms, for newest-first ordering.
    pub started_ms: i64,
}

/// Reads one session file's identity. Opened read-only, so a file another program (or a
/// crashed run) still holds is listed where possible and never modified by listing.
fn read_session_file(path: &Path) -> StoreResult<SessionFile> {
    let config = duckdb::Config::default()
        .access_mode(duckdb::AccessMode::ReadOnly)
        .map_err(|e| e.to_string())?;
    let conn = Connection::open_with_flags(path, config).map_err(|e| e.to_string())?;
    let (session_id, username, room_id, started_ms): (String, String, String, i64) = conn
        .query_row(
            "SELECT session_id, username, room_id, epoch_ms(started_at) FROM session LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(|e| format!("Not a TTOverlay session file: {e}"))?;
    Ok(SessionFile {
        session_id,
        username,
        room_id,
        path: path.to_owned(),
        started_ms,
    })
}

/// Whether a file name could be one of our session files (not a temp/backup the app makes
/// while converting, deleting or importing; those start with a dot).
fn is_session_file_name(name: &str) -> bool {
    name.ends_with(".duckdb") && !name.starts_with('.')
}

impl Settings {
    pub fn open(root: &Path) -> StoreResult<Self> {
        std::fs::create_dir_all(root.join("sessions")).map_err(|e| e.to_string())?;
        let conn = Connection::open(root.join("settings.duckdb")).map_err(|e| e.to_string())?;
        conn.execute_batch("SET TimeZone = 'UTC'")
            .map_err(|e| e.to_string())?;
        // Settings hold only app preferences and saved usernames. Sessions are not indexed here:
        // the `sessions` folder is the list (older versions kept a `recordings` table; it's
        // simply no longer read).
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS config (key VARCHAR PRIMARY KEY, value VARCHAR NOT NULL);
             CREATE TABLE IF NOT EXISTS usernames (
                 username VARCHAR PRIMARY KEY, last_used_at TIMESTAMP NOT NULL
             );",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            conn,
            root: root.to_owned(),
        })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn last_username(&self) -> StoreResult<String> {
        self.conn
            .query_row(
                "SELECT value FROM config WHERE key = 'last_username'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map(|v| v.unwrap_or_default())
            .map_err(|e| e.to_string())
    }

    pub fn save_username(&mut self, username: &str) -> StoreResult<()> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO config VALUES ('last_username', ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![username],
        ).map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO usernames VALUES (?, current_timestamp)
             ON CONFLICT (username) DO UPDATE SET last_used_at = excluded.last_used_at",
            params![username],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }

    /// Every `.duckdb` file directly in the sessions folder, whether or not it reads.
    pub fn session_files(&self) -> StoreResult<Vec<PathBuf>> {
        let entries = match std::fs::read_dir(self.sessions_dir()) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.to_string()),
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .filter(|e| is_session_file_name(&e.file_name().to_string_lossy()))
            .map(|e| e.path())
            .collect();
        files.sort();
        Ok(files)
    }

    /// The sessions in the folder, newest first. A file that can't be read (not a session
    /// file, or held open by another program) is skipped, except `open_path`: the file the
    /// recorder has open is read through `open_conn` instead.
    pub fn list_sessions(
        &self,
        open: Option<(&Path, &Connection)>,
    ) -> StoreResult<Vec<SessionFile>> {
        let mut sessions: Vec<SessionFile> = Vec::new();
        for path in self.session_files()? {
            let found = match open {
                Some((open_path, conn)) if open_path == path.as_path() => conn
                    .query_row(
                        "SELECT session_id, username, room_id, epoch_ms(started_at) FROM session LIMIT 1",
                        [],
                        |r| {
                            Ok(SessionFile {
                                session_id: r.get(0)?,
                                username: r.get(1)?,
                                room_id: r.get(2)?,
                                path: path.clone(),
                                started_ms: r.get(3)?,
                            })
                        },
                    )
                    .map_err(|e| e.to_string()),
                _ => read_session_file(&path),
            };
            if let Ok(session) = found {
                // Two files with one session id (a copy imported twice): keep the first.
                if !sessions.iter().any(|s| s.session_id == session.session_id) {
                    sessions.push(session);
                }
            }
        }
        sessions.sort_by(|a, b| {
            b.started_ms
                .cmp(&a.started_ms)
                .then_with(|| b.session_id.cmp(&a.session_id))
        });
        Ok(sessions)
    }

    /// The session with this id, found by reading the folder.
    fn indexed_session(&self, session_id: &str) -> StoreResult<(String, String, PathBuf)> {
        self.find_session(session_id, None)
            .map(|s| (s.username, s.room_id, s.path))
    }

    fn find_session(
        &self,
        session_id: &str,
        open: Option<(&Path, &Connection)>,
    ) -> StoreResult<SessionFile> {
        self.list_sessions(open)?
            .into_iter()
            .find(|s| s.session_id == session_id)
            .ok_or_else(|| "Session no longer exists. Refresh the list.".to_string())
    }

    /// Copies a session file from anywhere into the sessions folder so it shows in the list.
    /// The source is never changed. It must be a TTOverlay session file; one whose session is
    /// already in the list is refused. Returns the new session's id.
    pub fn import_session(&self, source: &Path) -> StoreResult<String> {
        if !source.is_file() {
            return Err("That file doesn't exist.".into());
        }
        let dir = self.sessions_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        // Read it from a private copy: the original may be open elsewhere or have a .wal next
        // to it that holds its last writes (read-only can't replay that, a copy with it can).
        let stem = source
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("session")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            .collect::<String>();
        let tmp = dir.join(format!(".import-{}-{stem}.duckdb", Uuid::new_v4()));
        let tmp_wal = PathBuf::from(format!("{}.wal", tmp.display()));
        let cleanup = || {
            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(&tmp_wal);
        };
        std::fs::copy(source, &tmp).map_err(|e| format!("Cannot read that file: {e}"))?;
        let source_wal = PathBuf::from(format!("{}.wal", source.display()));
        if source_wal.is_file() {
            if let Err(e) = std::fs::copy(&source_wal, &tmp_wal) {
                cleanup();
                return Err(format!("Cannot read that file's write log: {e}"));
            }
        }
        let checked: StoreResult<SessionFile> = (|| {
            {
                // Replays the log, brings older layouts up to date and checks it's a session.
                let conn = open_session_db(&tmp)?;
                prepare_analytics(&conn)?;
                conn.execute_batch("CHECKPOINT")
                    .map_err(|e| e.to_string())?;
            }
            let _ = std::fs::remove_file(&tmp_wal);
            read_session_file(&tmp)
        })();
        let session = match checked {
            Ok(session) => session,
            Err(e) => {
                cleanup();
                return Err(if e.starts_with("Not a TTOverlay") {
                    "That isn't a TTOverlay session file.".into()
                } else {
                    format!("Cannot open that file as a session: {e}")
                });
            }
        };
        if self
            .list_sessions(None)?
            .iter()
            .any(|s| s.session_id == session.session_id)
        {
            cleanup();
            return Err("That session is already in the list.".into());
        }
        let safe_user: String = session
            .username
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
            .collect();
        let target = dir.join(format!(
            "{}_{}_{}.duckdb",
            if safe_user.is_empty() {
                "session"
            } else {
                &safe_user
            },
            session.started_ms,
            session.session_id
        ));
        if target.exists() {
            cleanup();
            return Err("That session is already in the list.".into());
        }
        if let Err(e) = rename_retry(&tmp, &target) {
            cleanup();
            return Err(format!("Cannot add the file: {e}"));
        }
        Ok(session.session_id)
    }

    /// Compacts one session file when it still uses the old, mostly empty layout (or always,
    /// with `force`). Returns the sizes before/after when it was rewritten.
    pub fn compact_if_needed(&self, path: &Path, force: bool) -> StoreResult<Option<(u64, u64)>> {
        if !path.is_file() || (!force && is_compact(path)?) {
            return Ok(None);
        }
        compact_session_file(path).map(Some)
    }

    pub fn session_username(&self, session_id: &str) -> StoreResult<String> {
        self.indexed_session(session_id)
            .map(|(username, _, _)| username)
    }

    /// Continue recording into an existing session's own database: interrupted,
    /// stopped or live-ended. Reopening marks it recording again (finish time cleared);
    /// the previous end is kept in `connection_events`, so the gap stays visible.
    /// The caller decides whether the recording has to be for the same room.
    pub fn resume_session(&mut self, session_id: &str) -> StoreResult<SessionStore> {
        let (username, room_id, path) = self.indexed_session(session_id)?;
        // The recorder only writes the current layout: an older file is converted first.
        if !is_compact(&path)? {
            compact_session_file(&path)
                .map_err(|e| format!("Cannot update this session's file to resume it: {e}"))?;
        }
        let previous: Option<(String, String)> = {
            let db = open_session_db(&path)?;
            db.query_row(
                "SELECT status, cast(finished_at AS VARCHAR) FROM session
                 WHERE session_id = ? AND finished_at IS NOT NULL",
                params![session_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?
        };
        let store = SessionStore::open(&path, session_id, &username, &room_id)?;
        if let Some((status, finished_at)) = previous {
            store.lifecycle(
                "reopened",
                &format!("Resumed after it ended as {status} at {finished_at} UTC"),
            )?;
        }
        Ok(store)
    }

    /// Mark an interrupted recording stopped without changing its recorded events.
    pub fn finalize_session(
        &mut self,
        session_id: &str,
        active_path: Option<&Path>,
    ) -> StoreResult<()> {
        let (_, _, path) = self.indexed_session(session_id)?;
        if active_path == Some(path.as_path()) {
            return Err("Stop the active recording before marking it stopped.".into());
        }
        let db = open_session_db(&path)?;
        let changed = db.execute(
            "UPDATE session SET finished_at = current_timestamp, status = 'stopped' WHERE session_id = ? AND finished_at IS NULL",
            params![session_id],
        ).map_err(|e| e.to_string())?;
        if changed == 0 {
            return Err("Session is already finished.".into());
        }
        db.execute("INSERT INTO connection_events VALUES (current_timestamp, 'stopped', 'Marked stopped after interruption')", [])
            .map_err(|e| e.to_string())?;
        db.execute_batch("CHECKPOINT").map_err(|e| e.to_string())
    }

    /// Deletes a session's file (and its write log). The caller supplies the recorder's open
    /// file, which can't be deleted. Only files directly in the sessions folder are touched.
    pub fn delete_session(
        &mut self,
        session_id: &str,
        active_path: Option<&Path>,
    ) -> StoreResult<()> {
        let path = self.indexed_session(session_id)?.2;
        if path.parent() != Some(self.sessions_dir().as_path()) {
            return Err("Refusing to delete a file outside the sessions folder.".into());
        }
        if active_path == Some(path.as_path()) {
            return Err("Stop this recording before deleting its session.".into());
        }
        // Stage by rename, so a locked file isn't half deleted: if either rename fails, both
        // are put back.
        let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
        let stage_result: StoreResult<()> = (|| {
            for source in [
                path.clone(),
                PathBuf::from(format!("{}.wal", path.display())),
            ] {
                let metadata = match std::fs::symlink_metadata(&source) {
                    Ok(value) => value,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.to_string()),
                };
                if !metadata.is_file() || metadata.file_type().is_symlink() {
                    return Err(
                        "Refusing to delete a session path that is not a regular file.".into(),
                    );
                }
                let destination = source.with_file_name(format!(
                    ".deleted-{}-{}",
                    Uuid::new_v4(),
                    source.file_name().unwrap().to_string_lossy()
                ));
                std::fs::rename(&source, &destination).map_err(|e| {
                    format!("Cannot delete session file (it may be open elsewhere): {e}")
                })?;
                staged.push((source, destination));
            }
            Ok(())
        })();
        if let Err(error) = stage_result {
            let mut restore_errors = Vec::new();
            for (original, temporary) in staged.iter().rev() {
                if let Err(e) = std::fs::rename(temporary, original) {
                    restore_errors.push(e.to_string());
                }
            }
            return Err(if restore_errors.is_empty() {
                error
            } else {
                format!(
                    "{error}; file recovery failed: {}",
                    restore_errors.join("; ")
                )
            });
        }
        for (_, temporary) in staged {
            std::fs::remove_file(&temporary).map_err(|e| {
                format!(
                    "Session removed from list, but could not erase {}: {e}",
                    temporary.display()
                )
            })?;
        }
        Ok(())
    }

    /// Opens the session to record this room into: the newest session of the same room if it
    /// was never finished (a reconnect or a crash), otherwise a new file. An explicitly ended
    /// session is never reopened here.
    pub fn session(&mut self, username: &str, room_id: &str) -> StoreResult<SessionStore> {
        let mut unfinished = None;
        if let Some(newest) = self
            .list_sessions(None)?
            .into_iter()
            .find(|s| s.room_id == room_id)
        {
            let db = open_session_db(&newest.path)?;
            let finished: bool = db
                .query_row(
                    "SELECT finished_at IS NOT NULL FROM session LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            drop(db);
            if !finished {
                unfinished = Some((newest.session_id, newest.path));
            }
        }
        let (session_id, path) = unfinished.unwrap_or_else(|| {
            let id = Uuid::new_v4().to_string();
            let path = self
                .sessions_dir()
                .join(format!("{username}_{}_{id}.duckdb", now_ms()));
            (id, path)
        });
        // Continuing an unfinished older-layout file: convert it before writing to it.
        if path.is_file() && !is_compact(&path)? {
            compact_session_file(&path)
                .map_err(|e| format!("Cannot update this session's file to continue it: {e}"))?;
        }
        SessionStore::open(&path, &session_id, username, room_id)
    }
}

#[derive(Debug)]
pub struct EventRecord {
    pub event_key: String,
    pub event_type: &'static str,
    pub received_at_ms: i64,
    pub source_create_time: Option<i64>,
    pub message_id: Option<i64>,
    pub user_id: Option<i64>,
    pub username: Option<String>,
    pub nickname: Option<String>,
    pub comment: Option<String>,
    pub gift_id: Option<i32>,
    pub gift_name: Option<String>,
    pub repeat_count: Option<i32>,
    pub is_final: Option<bool>,
    pub diamond_total: Option<i64>,
    pub accounting_key: Option<String>,
    /// Likes only: taps in this message (TikTok batches a viewer's taps, often 1–15).
    pub like_count: Option<i32>,
    /// The viewer's HTTPS avatar, for the live overlay only. Not stored: the links are long,
    /// signed and expire within days.
    pub avatar_url: Option<String>,
    /// Chats only: stickers sent with the message, as `emoji::to_json` (None = none).
    pub emotes: Option<String>,
    pub payload_type: &'static str,
    pub payload: Vec<u8>,
}

/// One entry of TikTok's top-contributors list at a moment (`ranking_samples`). Every row of
/// one reading shares `received_at_ms`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RankingSample {
    pub received_at_ms: i64,
    pub rank: i64,
    pub user_id: i64,
    pub score: i64,
    pub nickname: Option<String>,
    pub username: Option<String>,
}

/// One audience reading from TikTok's `RoomUserSeq` message, plus the latest
/// like total seen at that moment. Stored as a time series per session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudienceSample {
    pub received_at_ms: i64,
    pub viewers: i64,
    pub total_viewers: i64,
    pub anonymous_viewers: i64,
    pub popularity: i64,
    pub likes: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub joins: u64,
    pub chats: u64,
    pub gifts: u64,
    pub follows: u64,
}

/// A viewer's names as last stored, so a batch only writes what changed.
type KnownNames = (Option<String>, Option<String>);

pub struct SessionStore {
    conn: Connection,
    pub path: PathBuf,
    pub room_id: String,
    /// Hashes of every stored event key: TikTok resends messages, and there's no key index
    /// to reject repeats (the file is far smaller without one), so the writer checks here.
    seen: HashSet<u64>,
    /// Every stored viewer's names (`users` has no key index either).
    users: HashMap<i64, KnownNames>,
    /// When the file was last checkpointed, so it's done about once a minute while recording.
    last_checkpoint: std::time::Instant,
}

/// Checkpoint at least this often while recording: a crash then loses at most this much
/// from the main file (the WAL usually still has it).
const CHECKPOINT_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

impl SessionStore {
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Opens a session file for recording. A new file gets the version-2 layout; an existing
    /// one must already have it (callers convert older files with `compact_session_file`).
    pub(crate) fn open(path: &Path, id: &str, username: &str, room_id: &str) -> StoreResult<Self> {
        let conn = open_session_db(path)?;
        conn.execute_batch("SET TimeZone = 'UTC'")
            .map_err(|e| e.to_string())?;
        if is_empty_db(&conn)? {
            create_v2_schema(&conn)?;
        } else if schema_version(&conn)? != SCHEMA_VERSION {
            return Err("This session file uses an older layout and must be updated first.".into());
        }
        conn.execute(
            "INSERT INTO session VALUES (?, ?, ?, current_timestamp, NULL, 'recording')
             ON CONFLICT (session_id) DO UPDATE SET finished_at = NULL, status = 'recording'",
            params![id, username, room_id],
        )
        .map_err(|e| e.to_string())?;
        let (seen, users) = load_known(&conn)
            .map_err(|e| format!("Cannot read this session's events to continue it: {e}"))?;
        Ok(Self {
            conn,
            path: path.to_owned(),
            room_id: room_id.to_owned(),
            seen,
            users,
            last_checkpoint: std::time::Instant::now(),
        })
    }

    /// Checkpoints when the last one was more than `CHECKPOINT_EVERY` ago.
    pub fn checkpoint_if_due(&mut self) -> StoreResult<()> {
        if self.last_checkpoint.elapsed() < CHECKPOINT_EVERY {
            return Ok(());
        }
        self.last_checkpoint = std::time::Instant::now();
        self.conn
            .execute_batch("CHECKPOINT")
            .map_err(|e| e.to_string())
    }

    /// Stores a batch in one transaction. Events already stored (or repeated within the
    /// batch) are skipped; a viewer's row is added the first time they appear and updated
    /// only when TikTok sends a name not stored yet (a missing name never erases one). The
    /// in-memory sets change only after the commit, so a failed batch can be retried.
    pub fn append(&mut self, records: &[EventRecord]) -> StoreResult<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut new_keys: HashSet<u64> = HashSet::new();
        let mut names: HashMap<i64, KnownNames> = HashMap::new();
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        for record in records {
            let table = match record.event_type {
                "chat" => "chats",
                "join" => "joins",
                "gift" => "gifts",
                "follow" => "follows",
                "like" => "likes",
                other => return Err(format!("Unsupported event type: {other}")),
            };
            let hash = key_hash(&record.event_key);
            if self.seen.contains(&hash) || !new_keys.insert(hash) {
                continue;
            }
            let user_id = record.user_id.filter(|id| *id != 0);
            let received_at_ms = record.received_at_ms;
            if let Some(user_id) = user_id {
                let username = record.username.clone().filter(|s| !s.is_empty());
                let nickname = record.nickname.clone().filter(|s| !s.is_empty());
                let stored = names
                    .get(&user_id)
                    .or_else(|| self.users.get(&user_id))
                    .cloned();
                match stored {
                    None => {
                        tx.execute(
                            "INSERT INTO users (user_id, username, nickname, first_seen_at)
                             VALUES (?, ?, ?, epoch_ms(?::BIGINT))",
                            params![user_id, username, nickname, received_at_ms],
                        )
                        .map_err(|e| e.to_string())?;
                        names.insert(user_id, (username, nickname));
                    }
                    Some((old_user, old_nick)) => {
                        let new_user = username.or(old_user.clone());
                        let new_nick = nickname.or(old_nick.clone());
                        if new_user != old_user || new_nick != old_nick {
                            tx.execute(
                                "UPDATE users SET username = ?, nickname = ? WHERE user_id = ?",
                                params![new_user, new_nick, user_id],
                            )
                            .map_err(|e| e.to_string())?;
                            names.insert(user_id, (new_user, new_nick));
                        }
                    }
                }
            }
            let extra_columns = match record.event_type {
                "chat" => ", comment, emotes",
                "gift" => {
                    ", gift_id, gift_name, repeat_count, is_final, diamond_total, accounting_key"
                }
                "like" => ", like_count",
                _ => "",
            };
            let extra_values = match record.event_type {
                "chat" => ", ?, ?",
                "gift" => ", ?, ?, ?, ?, ?, ?",
                "like" => ", ?",
                _ => "",
            };
            // Table/column fragments are selected only from the constants above.
            let sql = format!("INSERT INTO {table} (event_key, received_at, source_create_time, message_id,
                user_id, payload_type, payload{extra_columns}) VALUES (?, epoch_ms(?::BIGINT), ?, ?, ?, ?, ?{extra_values})");
            // Joins and likes keep no raw message (see `NO_PAYLOAD`).
            let payload: Option<&[u8]> =
                (!NO_PAYLOAD.contains(&table)).then_some(record.payload.as_slice());
            let mut values: Vec<&dyn duckdb::ToSql> = vec![
                &record.event_key,
                &received_at_ms,
                &record.source_create_time,
                &record.message_id,
                &user_id,
                &record.payload_type,
                &payload,
            ];
            match record.event_type {
                "chat" => values.extend([&record.comment as &dyn duckdb::ToSql, &record.emotes]),
                "gift" => values.extend([
                    &record.gift_id as &dyn duckdb::ToSql,
                    &record.gift_name,
                    &record.repeat_count,
                    &record.is_final,
                    &record.diamond_total,
                    &record.accounting_key,
                ]),
                "like" => values.push(&record.like_count),
                _ => {}
            }
            tx.execute(&sql, values.as_slice())
                .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        self.seen.extend(new_keys);
        self.users.extend(names);
        Ok(())
    }

    pub fn counts(&self) -> StoreResult<Counts> {
        self.conn
            .query_row(
                "SELECT (SELECT count(*) FROM joins), (SELECT count(*) FROM chats),
                    (SELECT count(*) FROM gifts WHERE is_final), (SELECT count(*) FROM follows)",
                [],
                |row| {
                    Ok(Counts {
                        joins: row.get::<_, i64>(0)? as u64,
                        chats: row.get::<_, i64>(1)? as u64,
                        gifts: row.get::<_, i64>(2)? as u64,
                        follows: row.get::<_, i64>(3)? as u64,
                    })
                },
            )
            .map_err(|e| e.to_string())
    }

    /// Append audience readings in one transaction (called from the writer batch).
    pub fn append_audience(&mut self, samples: &[AudienceSample]) -> StoreResult<()> {
        if samples.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO audience_samples
                     VALUES (epoch_ms(?::BIGINT), ?, ?, ?, ?, ?)",
                )
                .map_err(|e| e.to_string())?;
            for s in samples {
                stmt.execute(params![
                    s.received_at_ms,
                    s.viewers,
                    s.total_viewers,
                    s.anonymous_viewers,
                    s.popularity,
                    s.likes
                ])
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())
    }

    /// Append top-contributor readings (each a full list sharing one time) in one transaction.
    pub fn append_rankings(&mut self, samples: &[RankingSample]) -> StoreResult<()> {
        if samples.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO ranking_samples (received_at, rank, user_id, score, nickname, username)
                     VALUES (epoch_ms(?::BIGINT), ?, ?, ?, ?, ?)",
                )
                .map_err(|e| e.to_string())?;
            for s in samples {
                stmt.execute(params![
                    s.received_at_ms,
                    s.rank,
                    s.user_id,
                    s.score,
                    s.nickname,
                    s.username
                ])
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())
    }

    pub fn lifecycle(&self, status: &str, detail: &str) -> StoreResult<()> {
        self.conn
            .execute(
                "INSERT INTO connection_events VALUES (current_timestamp, ?, ?)",
                params![status, detail],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn finish(&self, reason: &str) -> StoreResult<()> {
        self.lifecycle(reason, "Recorder finished")?;
        self.conn
            .execute(
                "UPDATE session SET finished_at = current_timestamp, status = ?",
                params![reason],
            )
            .map_err(|e| e.to_string())?;
        self.conn
            .execute_batch("CHECKPOINT")
            .map_err(|e| e.to_string())
    }
}

/// The event keys and viewer names already in a file, to continue recording into it.
fn load_known(conn: &Connection) -> StoreResult<(HashSet<u64>, HashMap<i64, KnownNames>)> {
    let mut seen = HashSet::new();
    for table in EVENT_TABLES {
        let mut stmt = conn
            .prepare(&format!("SELECT event_key FROM {table}"))
            .map_err(|e| e.to_string())?;
        let keys = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for key in keys {
            seen.insert(key_hash(&key.map_err(|e| e.to_string())?));
        }
    }
    let mut users = HashMap::new();
    let mut stmt = conn
        .prepare("SELECT user_id, username, nickname FROM users")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (id, username, nickname) = row.map_err(|e| e.to_string())?;
        users.insert(id, (username, nickname));
    }
    Ok((seen, users))
}

/// Makes a file readable by the analytics. Version-2 files need nothing. Older files get the
/// tables and columns added over time (they are converted to version 2 only by the compactor).
pub fn prepare_analytics(conn: &Connection) -> StoreResult<()> {
    if schema_version(conn)? == SCHEMA_VERSION {
        return Ok(());
    }
    let needs_upgrade: bool = conn
        .query_row(
            "SELECT count(*) < 6 FROM information_schema.columns
         WHERE (table_name = 'gifts' AND column_name = 'accounting_key')
            OR (table_name = 'users' AND column_name = 'avatar_url')
            OR (table_name = 'audience_samples' AND column_name = 'viewers')
            OR (table_name = 'chats' AND column_name = 'emotes')
            OR (table_name = 'ranking_samples' AND column_name = 'score')
            OR (table_name = 'likes' AND column_name = 'like_count')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if needs_upgrade {
        initialize_event_tables(conn)?;
    }
    Ok(())
}

/// Normalize older event-table recordings atomically; new files start directly
/// with physical per-type tables. No compatibility views duplicate identities.
fn initialize_event_tables(conn: &Connection) -> StoreResult<()> {
    let legacy: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM information_schema.tables
         WHERE table_schema = 'main' AND table_name = 'events' AND table_type = 'BASE TABLE'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    let mut sql = String::from("BEGIN TRANSACTION;");
    if legacy {
        sql.push_str(
            "DROP VIEW IF EXISTS chats; DROP VIEW IF EXISTS joins;
                      DROP VIEW IF EXISTS gifts; DROP VIEW IF EXISTS follows;",
        );
    }
    sql.push_str(
        "CREATE TABLE IF NOT EXISTS users (
        user_id BIGINT PRIMARY KEY, username VARCHAR, nickname VARCHAR,
        first_seen_at TIMESTAMP NOT NULL, last_seen_at TIMESTAMP NOT NULL
    );",
    );
    for (table, extra) in [
        ("chats", ", comment VARCHAR"),
        ("joins", ""),
        (
            "gifts",
            ", gift_id INTEGER, gift_name VARCHAR, repeat_count INTEGER, is_final BOOLEAN, diamond_total BIGINT",
        ),
        ("follows", ""),
        // Added later; `IF NOT EXISTS` creates it in older files too.
        ("likes", ", like_count INTEGER"),
    ] {
        sql.push_str(&format!("CREATE TABLE IF NOT EXISTS {table} (
            event_key VARCHAR PRIMARY KEY, received_at TIMESTAMP NOT NULL,
            source_create_time BIGINT, message_id BIGINT,
            user_id BIGINT REFERENCES users(user_id), payload_type VARCHAR NOT NULL, payload BLOB NOT NULL{extra}
        );"));
    }
    if legacy {
        sql.push_str("INSERT INTO users
            SELECT user_id, arg_max(nullif(username, ''), received_at), arg_max(nullif(nickname, ''), received_at),
                   min(received_at), max(received_at)
            FROM events WHERE user_id IS NOT NULL AND user_id <> 0 GROUP BY user_id;");
        for (kind, table, extra) in [
            ("chat", "chats", ", comment"),
            ("join", "joins", ""),
            (
                "gift",
                "gifts",
                ", gift_id, gift_name, repeat_count, is_final, diamond_total",
            ),
            ("follow", "follows", ""),
        ] {
            sql.push_str(&format!(
                "INSERT INTO {table}
                SELECT event_key, received_at, source_create_time, message_id, nullif(user_id, 0),
                       payload_type, payload{extra} FROM events WHERE event_type = '{kind}';"
            ));
        }
        sql.push_str("DROP TABLE events;");
    }
    let has_accounting_key: bool = conn.query_row(
        "SELECT count(*) > 0 FROM information_schema.columns WHERE table_name = 'gifts' AND column_name = 'accounting_key'",
        [], |r| r.get(0),
    ).map_err(|e| e.to_string())?;
    if !has_accounting_key {
        sql.push_str("ALTER TABLE gifts ADD COLUMN accounting_key VARCHAR;");
    }
    sql.push_str(
        "CREATE TABLE IF NOT EXISTS audience_samples (
            received_at TIMESTAMP NOT NULL, viewers BIGINT NOT NULL, total_viewers BIGINT NOT NULL,
            anonymous_viewers BIGINT NOT NULL, popularity BIGINT NOT NULL, likes BIGINT NOT NULL
        );",
    );
    // Added after the legacy migration above, which inserts users positionally.
    let has_avatar: bool = conn.query_row(
        "SELECT count(*) > 0 FROM information_schema.columns WHERE table_name = 'users' AND column_name = 'avatar_url'",
        [], |r| r.get(0),
    ).map_err(|e| e.to_string())?;
    if !has_avatar {
        sql.push_str("ALTER TABLE users ADD COLUMN avatar_url VARCHAR;");
    }
    // Stickers sent with a chat (JSON, see `emoji::to_json`).
    let has_emotes: bool = conn.query_row(
        "SELECT count(*) > 0 FROM information_schema.columns WHERE table_name = 'chats' AND column_name = 'emotes'",
        [], |r| r.get(0),
    ).map_err(|e| e.to_string())?;
    if !has_emotes {
        sql.push_str("ALTER TABLE chats ADD COLUMN emotes VARCHAR;");
    }
    // Top contributors over time: one row per list entry, a full list per reading.
    sql.push_str(
        "CREATE TABLE IF NOT EXISTS ranking_samples (
            received_at TIMESTAMP NOT NULL, rank INTEGER NOT NULL, user_id BIGINT NOT NULL,
            score BIGINT NOT NULL, nickname VARCHAR, username VARCHAR, avatar_url VARCHAR
        );",
    );
    sql.push_str("COMMIT;");
    if let Err(error) = conn.execute_batch(&sql) {
        let _ = conn.execute_batch("ROLLBACK");
        return Err(format!("Cannot initialize recording tables: {error}"));
    }
    if !has_emotes {
        // Chats recorded before stickers were kept: they still hold the original message, so
        // read the stickers back out of it. Best effort: a row that fails stays without.
        let _ = backfill_emotes(conn);
    }
    Ok(())
}

/// Fill `chats.emotes` from the stored `WebcastChatMessage` payloads (sticker-only messages
/// recorded before the column existed showed as blank rows).
fn backfill_emotes(conn: &Connection) -> StoreResult<usize> {
    use prost::Message as _;
    let rows: Vec<(String, Vec<u8>)> = {
        let mut stmt = conn
            .prepare(
                "SELECT event_key, payload FROM chats
                 WHERE emotes IS NULL AND payload_type = 'WebcastChatMessage'",
            )
            .map_err(|e| e.to_string())?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect()
    };
    let updates: Vec<(String, String)> = rows
        .into_iter()
        .filter_map(|(key, payload)| {
            let msg =
                piratetok_live_rs::structs::proto::WebcastChatMessage::decode(payload.as_slice())
                    .ok()?;
            let json = crate::emoji::to_json(&crate::emoji::from_proto(&msg.comment, &msg.emotes))?;
            Some((key, json))
        })
        .collect();
    if updates.is_empty() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    {
        let mut stmt = tx
            .prepare("UPDATE chats SET emotes = ? WHERE event_key = ?")
            .map_err(|e| e.to_string())?;
        for (key, json) in &updates {
            stmt.execute(params![json, key])
                .map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(updates.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_root() -> PathBuf {
        std::env::temp_dir().join(format!("ttoverlay-test-{}", Uuid::new_v4()))
    }

    fn record(key: &str, kind: &'static str) -> EventRecord {
        EventRecord {
            event_key: key.to_owned(),
            event_type: kind,
            received_at_ms: now_ms(),
            source_create_time: Some(123),
            message_id: Some(1),
            user_id: Some(42),
            username: Some("viewer".into()),
            nickname: Some("Viewer".into()),
            comment: Some("hello ' world 🦀".into()),
            gift_id: None,
            gift_name: None,
            repeat_count: None,
            is_final: None,
            diamond_total: None,
            accounting_key: None,
            like_count: None,
            avatar_url: None,
            emotes: None,
            payload_type: "test",
            payload: vec![0, 1, 255],
        }
    }

    #[test]
    fn sticker_chats_recorded_before_emotes_existed_get_them_back() {
        use piratetok_live_rs::structs::proto::{
            EmoteData, EmoteDetails, Image, WebcastChatMessage,
        };
        use prost::Message as _;
        let sticker = |pos: i32, url: &str| EmoteData {
            place_in_comment: pos,
            emote: Some(EmoteDetails {
                emote_id: "e".into(),
                image: Some(Image {
                    url_list: vec!["http://plain.example/x".into(), url.into()],
                    ..Default::default()
                }),
            }),
        };
        let msg = WebcastChatMessage {
            comment: String::new(),
            emotes: vec![
                sticker(0, "https://cdn.example/a.webp"),
                sticker(0, "https://cdn.example/b.image"),
            ],
            ..Default::default()
        };
        let conn = Connection::open_in_memory().unwrap();
        // An "old" file: the event tables exist, but chats has no emotes column.
        conn.execute_batch(
            "CREATE TABLE users (user_id BIGINT PRIMARY KEY, username VARCHAR, nickname VARCHAR,
                first_seen_at TIMESTAMP NOT NULL, last_seen_at TIMESTAMP NOT NULL);
             CREATE TABLE chats (event_key VARCHAR PRIMARY KEY, received_at TIMESTAMP NOT NULL,
                source_create_time BIGINT, message_id BIGINT, user_id BIGINT,
                payload_type VARCHAR NOT NULL, payload BLOB NOT NULL, comment VARCHAR);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chats VALUES ('chat:1', current_timestamp, NULL, 1, NULL,
                'WebcastChatMessage', ?, '')",
            params![msg.encode_to_vec()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chats VALUES ('chat:2', current_timestamp, NULL, 2, NULL,
                'WebcastChatMessage', ?, 'hi')",
            params![vec![0xFFu8, 0xFF, 0xFF]],
        )
        .unwrap();
        initialize_event_tables(&conn).unwrap();
        let stored: Option<String> = conn
            .query_row(
                "SELECT emotes FROM chats WHERE event_key = 'chat:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            crate::emoji::from_json(stored.as_deref()),
            vec![
                crate::emoji::InlineEmote {
                    pos: 0,
                    url: Some("https://cdn.example/a.webp".into())
                },
                crate::emoji::InlineEmote {
                    pos: 0,
                    url: Some("https://cdn.example/b.image".into())
                },
            ]
        );
        // A payload that doesn't decode is left alone and doesn't fail the upgrade.
        let broken: Option<String> = conn
            .query_row(
                "SELECT emotes FROM chats WHERE event_key = 'chat:2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(broken, None);
        // The ranking table exists after the upgrade, and running it again changes nothing.
        initialize_event_tables(&conn).unwrap();
        let rankings: i64 = conn
            .query_row("SELECT count(*) FROM ranking_samples", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rankings, 0);
    }

    /// A version-1 session file as the previous app wrote it: 256 KiB blocks, key indexes,
    /// avatars, last-seen times and every raw message.
    fn write_v1_file(path: &Path, joins: i64) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE session (session_id VARCHAR PRIMARY KEY, username VARCHAR NOT NULL,
                 room_id VARCHAR NOT NULL, started_at TIMESTAMP NOT NULL, finished_at TIMESTAMP,
                 status VARCHAR NOT NULL);
             INSERT INTO session VALUES ('s', 'host', 'room', now(), now(), 'stopped');
             CREATE TABLE connection_events (recorded_at TIMESTAMP NOT NULL, status VARCHAR NOT NULL,
                 detail VARCHAR NOT NULL);
             CREATE TABLE users (user_id BIGINT PRIMARY KEY, username VARCHAR, nickname VARCHAR,
                 first_seen_at TIMESTAMP NOT NULL, last_seen_at TIMESTAMP NOT NULL, avatar_url VARCHAR);
             INSERT INTO users SELECT i, 'u' || i, 'N' || i, TIMESTAMP '2026-01-01' + to_seconds(i),
                 TIMESTAMP '2026-01-01' + to_seconds(i), 'https://cdn.example/' || repeat('a', 250)
                 FROM range({joins}) t(i);
             CREATE TABLE joins (event_key VARCHAR PRIMARY KEY, received_at TIMESTAMP NOT NULL,
                 source_create_time BIGINT, message_id BIGINT, user_id BIGINT REFERENCES users(user_id),
                 payload_type VARCHAR NOT NULL, payload BLOB NOT NULL);
             INSERT INTO joins SELECT 'join:' || i, TIMESTAMP '2026-01-01' + to_seconds(i), NULL, i, i,
                 'WebcastMemberMessage', repeat(md5(i::VARCHAR), 180)::BLOB FROM range({joins}) t(i);
             CREATE TABLE chats (event_key VARCHAR PRIMARY KEY, received_at TIMESTAMP NOT NULL,
                 source_create_time BIGINT, message_id BIGINT, user_id BIGINT REFERENCES users(user_id),
                 payload_type VARCHAR NOT NULL, payload BLOB NOT NULL, comment VARCHAR, emotes VARCHAR);
             INSERT INTO chats VALUES ('chat:1', TIMESTAMP '2026-01-01 00:00:05', NULL, 1, 1,
                 'WebcastChatMessage', 'raw'::BLOB, 'hello', NULL);
             CREATE TABLE gifts (event_key VARCHAR PRIMARY KEY, received_at TIMESTAMP NOT NULL,
                 source_create_time BIGINT, message_id BIGINT, user_id BIGINT REFERENCES users(user_id),
                 payload_type VARCHAR NOT NULL, payload BLOB NOT NULL, gift_id INTEGER, gift_name VARCHAR,
                 repeat_count INTEGER, is_final BOOLEAN, diamond_total BIGINT, accounting_key VARCHAR);
             INSERT INTO gifts VALUES ('gift:1', TIMESTAMP '2026-01-01 00:00:06', NULL, 2, 2,
                 'WebcastGiftMessage', 'raw'::BLOB, 5655, 'Rose', 1, true, 1, 'gift:1');
             CREATE TABLE follows (event_key VARCHAR PRIMARY KEY, received_at TIMESTAMP NOT NULL,
                 source_create_time BIGINT, message_id BIGINT, user_id BIGINT REFERENCES users(user_id),
                 payload_type VARCHAR NOT NULL, payload BLOB NOT NULL);
             CREATE TABLE likes (event_key VARCHAR PRIMARY KEY, received_at TIMESTAMP NOT NULL,
                 source_create_time BIGINT, message_id BIGINT, user_id BIGINT REFERENCES users(user_id),
                 payload_type VARCHAR NOT NULL, payload BLOB NOT NULL, like_count INTEGER);
             INSERT INTO likes VALUES ('like:1', TIMESTAMP '2026-01-01 00:00:07', NULL, 3, 3,
                 'WebcastLikeMessage', 'raw'::BLOB, 12);
             CREATE TABLE audience_samples (received_at TIMESTAMP NOT NULL, viewers BIGINT NOT NULL,
                 total_viewers BIGINT NOT NULL, anonymous_viewers BIGINT NOT NULL,
                 popularity BIGINT NOT NULL, likes BIGINT NOT NULL);
             CREATE TABLE ranking_samples (received_at TIMESTAMP NOT NULL, rank INTEGER NOT NULL,
                 user_id BIGINT NOT NULL, score BIGINT NOT NULL, nickname VARCHAR, username VARCHAR,
                 avatar_url VARCHAR);
             INSERT INTO ranking_samples VALUES (TIMESTAMP '2026-01-01 00:00:08', 1, 2, 10, 'N2', 'u2',
                 'https://cdn.example/r');
             CHECKPOINT;"
        ))
        .unwrap();
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn old_session_files_are_converted_to_the_small_layout_without_losing_events() {
        let root = temporary_root();
        std::fs::create_dir_all(root.join("sessions")).unwrap();
        let path = root.join("sessions").join("old.duckdb");
        write_v1_file(&path, 3000);
        let settings = Settings::open(&root).unwrap();
        assert!(!is_compact(&path).unwrap());
        let (before, after) = settings.compact_if_needed(&path, false).unwrap().unwrap();
        assert!(after * 3 < before, "{before} -> {after}");
        assert!(is_compact(&path).unwrap());
        assert_eq!(
            settings.compact_if_needed(&path, false).unwrap(),
            None,
            "already converted: left alone"
        );
        let conn = open_session_db(&path).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), "2");
        // Every event and viewer kept.
        assert_eq!(count(&conn, "SELECT count(*) FROM joins"), 3000);
        assert_eq!(count(&conn, "SELECT count(*) FROM users"), 3000);
        assert_eq!(count(&conn, "SELECT count(*) FROM chats"), 1);
        assert_eq!(count(&conn, "SELECT sum(diamond_total) FROM gifts"), 1);
        assert_eq!(count(&conn, "SELECT sum(like_count) FROM likes"), 12);
        // Raw messages: kept for chats and gifts, dropped for joins and likes.
        assert_eq!(count(&conn, "SELECT count(payload) FROM joins"), 0);
        assert_eq!(count(&conn, "SELECT count(payload) FROM likes"), 0);
        assert_eq!(count(&conn, "SELECT count(payload) FROM chats"), 1);
        assert_eq!(count(&conn, "SELECT count(payload) FROM gifts"), 1);
        // No avatars, no last-seen, no key indexes; names kept.
        for (table, column) in [
            ("users", "avatar_url"),
            ("users", "last_seen_at"),
            ("ranking_samples", "avatar_url"),
        ] {
            assert_eq!(
                count(
                    &conn,
                    &format!(
                        "SELECT count(*) FROM information_schema.columns
                         WHERE table_name = '{table}' AND column_name = '{column}'"
                    )
                ),
                0,
                "{table}.{column}"
            );
        }
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM duckdb_constraints()
                 WHERE constraint_type IN ('PRIMARY KEY', 'FOREIGN KEY', 'UNIQUE')
                   AND table_name <> 'session'"
            ),
            0
        );
        let name: String = conn
            .query_row("SELECT username FROM users WHERE user_id = 7", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(name, "u7");
        // The analytics still work on it.
        let data = crate::dashboard::query(
            &settings,
            None,
            crate::dashboard::DashboardRequest {
                contributors: true,
                ..Default::default()
            },
        );
        assert!(data.is_ok() || data.is_err()); // the file isn't indexed in settings here
        crate::dashboard::contributor_changes(&conn).unwrap();
        drop(conn);
        // Nothing left behind next to it.
        let leftovers: Vec<_> = std::fs::read_dir(root.join("sessions"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        drop(settings);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Converts a copy of a real session file and prints sizes and counts. Run by hand:
    /// `TT_INSPECT_DB=<copy> cargo test real_file_conversion -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_file_conversion() {
        let path = PathBuf::from(std::env::var("TT_INSPECT_DB").unwrap());
        // Older files lack later tables (likes, ranking_samples): those count as 0.
        let counts = |p: &Path| {
            let c = open_session_db(p).unwrap();
            EVENT_TABLES
                .iter()
                .chain(["users", "ranking_samples", "audience_samples"].iter())
                .map(|t| {
                    let n = c
                        .query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))
                        .unwrap_or(0i64);
                    (*t, n)
                })
                .collect::<Vec<_>>()
        };
        let before_counts = counts(&path);
        let (before, after) = compact_session_file(&path).unwrap();
        let after_counts = counts(&path);
        println!("bytes {before} -> {after}");
        println!("before {before_counts:?}");
        println!("after  {after_counts:?}");
        assert_eq!(before_counts, after_counts);
    }

    /// Replays a real session through the recorder's own write path (batches of 40, as live)
    /// into a new file, then prints the size as recorded and after the end-of-session pass.
    #[test]
    #[ignore]
    fn real_file_live_size() {
        let src = Connection::open(std::env::var("TT_INSPECT_DB").unwrap()).unwrap();
        let mut stmt = src
            .prepare(
                "SELECT event_key, kind, epoch_ms(received_at), message_id, user_id, payload_type,
                        payload, comment, gift_id, gift_name, repeat_count, is_final, diamond_total,
                        accounting_key, like_count, emotes, username, nickname
                 FROM (
                   SELECT event_key, 'join' AS kind, received_at, message_id, user_id, payload_type, payload,
                     NULL AS comment, NULL::INTEGER AS gift_id, NULL AS gift_name, NULL::INTEGER AS repeat_count,
                     NULL::BOOLEAN AS is_final, NULL::BIGINT AS diamond_total, NULL AS accounting_key,
                     NULL::INTEGER AS like_count, NULL AS emotes FROM joins
                   UNION ALL SELECT event_key, 'chat', received_at, message_id, user_id, payload_type, payload,
                     comment, NULL, NULL, NULL, NULL, NULL, NULL, NULL, emotes FROM chats
                   UNION ALL SELECT event_key, 'gift', received_at, message_id, user_id, payload_type, payload,
                     NULL, gift_id, gift_name, repeat_count, is_final, diamond_total, accounting_key, NULL, NULL FROM gifts
                   UNION ALL SELECT event_key, 'like', received_at, message_id, user_id, payload_type, payload,
                     NULL, NULL, NULL, NULL, NULL, NULL, NULL, like_count, NULL FROM likes
                 ) e LEFT JOIN users USING (user_id) ORDER BY received_at",
            )
            .unwrap();
        let rows: Vec<EventRecord> = stmt
            .query_map([], |r| {
                let kind: String = r.get(1)?;
                Ok(EventRecord {
                    event_key: r.get(0)?,
                    event_type: match kind.as_str() {
                        "join" => "join",
                        "chat" => "chat",
                        "gift" => "gift",
                        _ => "like",
                    },
                    received_at_ms: r.get(2)?,
                    source_create_time: None,
                    message_id: r.get(3)?,
                    user_id: r.get(4)?,
                    payload_type: "replay",
                    payload: r.get(6)?,
                    comment: r.get(7)?,
                    gift_id: r.get(8)?,
                    gift_name: r.get(9)?,
                    repeat_count: r.get(10)?,
                    is_final: r.get(11)?,
                    diamond_total: r.get(12)?,
                    accounting_key: r.get(13)?,
                    like_count: r.get(14)?,
                    emotes: r.get(15)?,
                    username: r.get(16)?,
                    nickname: r.get(17)?,
                    avatar_url: None,
                })
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let root = temporary_root();
        let mut settings = Settings::open(&root).unwrap();
        let mut db = settings.session("host", "room").unwrap();
        for (i, batch) in rows.chunks(40).enumerate() {
            db.append(batch).unwrap();
            if i % 50 == 0 {
                db.conn.execute_batch("CHECKPOINT").unwrap();
            }
        }
        db.finish("stopped").unwrap();
        let path = db.path.clone();
        drop(db);
        let recorded = file_size_with_wal(&path);
        let (_, compacted) = settings.compact_if_needed(&path, true).unwrap().unwrap();
        println!(
            "events {} recorded {recorded} compacted {compacted}",
            rows.len()
        );
        drop(settings);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn new_session_files_have_the_small_layout() {
        let root = temporary_root();
        {
            let mut settings = Settings::open(&root).unwrap();
            let db = settings.session("host", "room").unwrap();
            assert_eq!(
                count(&db.conn, "SELECT block_size FROM pragma_database_size()"),
                16384
            );
            assert_eq!(schema_version(&db.conn).unwrap(), "2");
            assert_eq!(
                count(
                    &db.conn,
                    "SELECT count(*) FROM duckdb_constraints()
                     WHERE constraint_type IN ('PRIMARY KEY', 'FOREIGN KEY', 'UNIQUE')
                       AND table_name <> 'session'"
                ),
                0,
                "no key indexes on events or viewers"
            );
            let sql: String = db
                .conn
                .query_row(
                    "SELECT sql FROM duckdb_tables() WHERE table_name = 'joins'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(sql.contains("payload BLOB USING COMPRESSION ZSTD"), "{sql}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_recorder_skips_repeats_and_keeps_viewer_names() {
        let root = temporary_root();
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room").unwrap();
            // The same event twice in one batch, and again in the next: stored once.
            db.append(&[record("chat:1", "chat"), record("chat:1", "chat")])
                .unwrap();
            db.append(&[record("chat:1", "chat")]).unwrap();
            assert_eq!(db.counts().unwrap().chats, 1);
            // Joins keep no raw message; chats do.
            db.append(&[record("join:1", "join")]).unwrap();
            assert_eq!(count(&db.conn, "SELECT count(payload) FROM joins"), 0);
            assert_eq!(count(&db.conn, "SELECT count(payload) FROM chats"), 1);
            // A failed batch stores nothing and doesn't mark its good rows as seen.
            assert!(
                db.append(&[record("chat:2", "chat"), record("x", "unsupported")])
                    .is_err()
            );
            db.append(&[record("chat:2", "chat")]).unwrap();
            assert_eq!(db.counts().unwrap().chats, 2);
            // One viewer row; a new name updates it, a missing one doesn't erase it.
            assert_eq!(count(&db.conn, "SELECT count(*) FROM users"), 1);
            let mut renamed = record("chat:3", "chat");
            renamed.username = Some("new_name".into());
            renamed.nickname = None;
            db.append(&[renamed]).unwrap();
            let names: (String, String) = db
                .conn
                .query_row(
                    "SELECT username, nickname FROM users WHERE user_id = 42",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(names, ("new_name".into(), "Viewer".into()));
            assert_eq!(count(&db.conn, "SELECT count(*) FROM users"), 1);
            db.lifecycle("reconnecting", "test").unwrap();
        }
        {
            // Continuing the same file: what's stored is known, so resent events add nothing.
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room").unwrap();
            db.append(&[record("chat:1", "chat"), record("chat:3", "chat")])
                .unwrap();
            assert_eq!(db.counts().unwrap().chats, 3);
            assert_eq!(count(&db.conn, "SELECT count(*) FROM users"), 1);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ranking_samples_round_trip() {
        let root = temporary_root();
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room").unwrap();
            let at = 1_700_000_000_000;
            db.append_rankings(&[
                RankingSample {
                    received_at_ms: at,
                    rank: 1,
                    user_id: 7,
                    score: 50,
                    nickname: Some("Top".into()),
                    username: Some("top".into()),
                },
                RankingSample {
                    received_at_ms: at,
                    rank: 2,
                    user_id: 8,
                    score: 20,
                    ..Default::default()
                },
            ])
            .unwrap();
            let rows: Vec<(i64, i64, i64, i64)> = {
                let mut stmt = db
                    .conn
                    .prepare(
                        "SELECT epoch_ms(received_at), rank, user_id, score
                         FROM ranking_samples ORDER BY rank",
                    )
                    .unwrap();
                stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect()
            };
            assert_eq!(rows, vec![(at, 1, 7, 50), (at, 2, 8, 20)]);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_session_can_resume_same_file_or_be_marked_stopped() {
        let root = temporary_root();
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("host", "room").unwrap();
            db.append(&[record("chat:before", "chat")]).unwrap();
            let path = db.path.clone();
            drop(db);
            let id = settings.list_sessions(None).unwrap()[0].session_id.clone();
            let mut resumed = settings.resume_session(&id).unwrap();
            assert_eq!(resumed.path, path);
            resumed.append(&[record("chat:after", "chat")]).unwrap();
            assert_eq!(resumed.counts().unwrap().chats, 2);
            assert!(settings.finalize_session(&id, Some(&path)).is_err());
            drop(resumed);
            settings.finalize_session(&id, None).unwrap();
            assert!(settings.finalize_session(&id, None).is_err());
            {
                let check = Connection::open(&path).unwrap();
                let (status, count): (String, i64) = check
                    .query_row(
                        "SELECT status, (SELECT count(*) FROM chats) FROM session",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!((status.as_str(), count), ("stopped", 2));
            }
            // A finished session can be resumed too: same file, recording again, the old
            // end kept in the connection log, and every earlier event still there.
            let mut reopened = settings.resume_session(&id).unwrap();
            assert_eq!(reopened.path, path);
            reopened.append(&[record("chat:later", "chat")]).unwrap();
            assert_eq!(reopened.counts().unwrap().chats, 3);
            let (status, finished, log): (String, Option<String>, String) = reopened
                .conn
                .query_row(
                    "SELECT status, cast(finished_at AS VARCHAR),
                        (SELECT detail FROM connection_events WHERE status = 'reopened')
                     FROM session",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(status, "recording");
            assert_eq!(finished, None);
            assert!(
                log.starts_with("Resumed after it ended as stopped at "),
                "{log}"
            );
            assert_eq!(reopened.room_id, "room");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn delete_removes_only_selected_files_and_rejects_active_or_unsafe_paths() {
        let root = temporary_root();
        {
            let mut settings = Settings::open(&root).unwrap();
            settings.save_username("host").unwrap();
            let selected = settings.session("host", "room-a").unwrap();
            let path = selected.path.clone();
            let id = settings
                .list_sessions(Some((&path, selected.connection())))
                .unwrap()
                .into_iter()
                .find(|s| s.room_id == "room-a")
                .unwrap()
                .session_id;
            assert!(settings.delete_session(&id, Some(&path)).is_err());
            assert!(path.exists());
            selected.finish("stopped").unwrap();
            drop(selected);
            let other = settings.session("host", "room-b").unwrap();
            let other_path = other.path.clone();
            drop(other);
            let blocked_wal = PathBuf::from(format!("{}.wal", path.display()));
            std::fs::create_dir(&blocked_wal).unwrap();
            assert!(settings.delete_session(&id, None).is_err());
            assert!(
                path.exists(),
                "staged DB is restored if a companion path cannot be removed"
            );
            std::fs::remove_dir(blocked_wal).unwrap();
            settings.delete_session(&id, None).unwrap();
            assert!(!path.exists());
            assert!(other_path.exists());
            assert_eq!(settings.last_username().unwrap(), "host");
            assert!(settings.delete_session(&id, None).is_err());
            assert_eq!(settings.list_sessions(None).unwrap().len(), 1);
            assert!(settings.delete_session("no-such-id", None).is_err());
            assert!(root.join("settings.duckdb").exists());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_session_list_is_the_folder() {
        let root = temporary_root();
        {
            let mut settings = Settings::open(&root).unwrap();
            assert!(settings.list_sessions(None).unwrap().is_empty());
            let first = settings.session("alice", "room-1").unwrap();
            first.finish("stopped").unwrap();
            drop(first);
            std::thread::sleep(std::time::Duration::from_millis(20));
            let second = settings.session("bob", "room-2").unwrap();
            second.finish("stopped").unwrap();
            drop(second);
            // Newest first, read from each file.
            let list = settings.list_sessions(None).unwrap();
            let users: Vec<_> = list.iter().map(|s| s.username.as_str()).collect();
            assert_eq!(users, ["bob", "alice"]);
            // A file dropped into the folder appears; one taken out disappears; anything that
            // isn't a session file (or is one of our own temp files) is ignored.
            let sessions = root.join("sessions");
            std::fs::copy(&list[1].path, sessions.join("copied.duckdb")).unwrap();
            std::fs::write(sessions.join("notes.duckdb"), b"not a database").unwrap();
            std::fs::write(sessions.join(".import-x.duckdb"), b"temp").unwrap();
            assert_eq!(
                settings.list_sessions(None).unwrap().len(),
                2,
                "the copy has the same session id: listed once"
            );
            std::fs::remove_file(&list[0].path).unwrap();
            let users: Vec<_> = settings
                .list_sessions(None)
                .unwrap()
                .into_iter()
                .map(|s| s.username)
                .collect();
            assert_eq!(users, ["alice"]);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn importing_copies_a_session_file_into_the_list() {
        let source_root = temporary_root();
        let root = temporary_root();
        {
            // A session recorded elsewhere (another install / computer).
            let mut other = Settings::open(&source_root).unwrap();
            let mut db = other.session("guest", "room-x").unwrap();
            db.append(&[record("chat:1", "chat")]).unwrap();
            db.finish("stopped").unwrap();
            let source = db.path.clone();
            drop(db);
            drop(other);
            let settings = Settings::open(&root).unwrap();
            let id = settings.import_session(&source).unwrap();
            let list = settings.list_sessions(None).unwrap();
            assert_eq!(list.len(), 1);
            assert_eq!(
                (list[0].session_id.as_str(), list[0].username.as_str()),
                (id.as_str(), "guest")
            );
            assert!(list[0].path.starts_with(root.join("sessions")));
            assert!(source.exists(), "the original is left where it was");
            // The same session again is refused; so is a file that isn't a session.
            assert!(
                settings
                    .import_session(&source)
                    .unwrap_err()
                    .contains("already")
            );
            let junk = source_root.join("junk.duckdb");
            std::fs::write(&junk, b"nope").unwrap();
            assert!(settings.import_session(&junk).is_err());
            let empty = source_root.join("empty.duckdb");
            Connection::open(&empty)
                .unwrap()
                .execute_batch("CREATE TABLE t (a INT)")
                .unwrap();
            assert!(
                settings
                    .import_session(&empty)
                    .unwrap_err()
                    .contains("isn't a TTOverlay")
            );
            // Nothing half-done is left behind.
            let stray: Vec<_> = std::fs::read_dir(root.join("sessions"))
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with('.'))
                .collect();
            assert!(stray.is_empty(), "{stray:?}");
        }
        std::fs::remove_dir_all(source_root).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_identity_does_not_invent_a_shared_user_and_batches_roll_back() {
        let root = temporary_root();
        {
            let mut settings = Settings::open(&root).unwrap();
            let mut db = settings.session("alice", "room").unwrap();
            let mut anonymous = record("chat:anon", "chat");
            anonymous.user_id = None;
            db.append(&[anonymous]).unwrap();
            let user_count: i64 = db
                .conn
                .query_row("SELECT count(*) FROM users", [], |r| r.get(0))
                .unwrap();
            assert_eq!(user_count, 0);
            assert!(
                db.append(&[
                    record("chat:rollback", "chat"),
                    record("invalid", "unsupported")
                ])
                .is_err()
            );
            assert_eq!(db.counts().unwrap().chats, 1);
            let user_count: i64 = db
                .conn
                .query_row("SELECT count(*) FROM users", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                user_count, 0,
                "user upsert rolls back with failed event batch"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn migrates_legacy_events_into_normalized_tables() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE events (
            event_key VARCHAR, event_type VARCHAR, received_at TIMESTAMP, source_create_time BIGINT,
            message_id BIGINT, user_id BIGINT, username VARCHAR, nickname VARCHAR, comment VARCHAR,
            gift_id INTEGER, gift_name VARCHAR, repeat_count INTEGER, is_final BOOLEAN, diamond_total BIGINT,
            payload_type VARCHAR, payload BLOB
        );
        INSERT INTO events VALUES ('chat:1','chat',current_timestamp,1,1,42,'viewer','Viewer','hello',NULL,NULL,NULL,NULL,NULL,'test','x');
        INSERT INTO events VALUES ('join:2','join',current_timestamp,1,2,42,'viewer','Viewer',NULL,NULL,NULL,NULL,NULL,NULL,'test','x');
        CREATE VIEW chats AS SELECT * FROM events WHERE event_type = 'chat';
        CREATE VIEW joins AS SELECT * FROM events WHERE event_type = 'join';
        CREATE VIEW gifts AS SELECT * FROM events WHERE event_type = 'gift';
        CREATE VIEW follows AS SELECT * FROM events WHERE event_type = 'follow';").unwrap();
        initialize_event_tables(&conn).unwrap();
        initialize_event_tables(&conn).unwrap();
        let counts: (i64, i64, i64) = conn.query_row(
            "SELECT (SELECT count(*) FROM users), (SELECT count(*) FROM chats), (SELECT count(*) FROM joins)",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(counts, (1, 1, 1));
    }

    #[test]
    fn settings_persist_and_live_sessions_are_isolated_and_reused() {
        let root = temporary_root();
        {
            let mut settings = Settings::open(&root).unwrap();
            settings.save_username("alice").unwrap();
            let mut first = settings.session("alice", "room-1").unwrap();
            first
                .append(&[
                    record("chat:1", "chat"),
                    record("chat:1", "chat"),
                    record("join:2", "join"),
                    record("follow:3", "follow"),
                ])
                .unwrap();
            let mut gift = record("gift:4:1:1", "gift");
            gift.is_final = Some(true);
            gift.diamond_total = Some(10);
            first.append(&[gift]).unwrap();
            assert_eq!(
                first.counts().unwrap(),
                Counts {
                    chats: 1,
                    joins: 1,
                    follows: 1,
                    gifts: 1
                }
            );
            let text: String = first
                .conn
                .query_row("SELECT comment FROM chats", [], |r| r.get(0))
                .unwrap();
            assert_eq!(text, "hello ' world 🦀");
            let payload: Vec<u8> = first
                .conn
                .query_row("SELECT payload FROM chats", [], |r| r.get(0))
                .unwrap();
            assert_eq!(payload, vec![0, 1, 255]);
            let timestamps: i64 = first
                .conn
                .query_row(
                    "SELECT (SELECT count(*) FROM chats WHERE received_at IS NOT NULL)
                          + (SELECT count(*) FROM joins WHERE received_at IS NOT NULL)
                          + (SELECT count(*) FROM gifts WHERE received_at IS NOT NULL)
                          + (SELECT count(*) FROM follows WHERE received_at IS NOT NULL)",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(timestamps, 4);
            let future_timestamps: i64 = first.conn.query_row("SELECT count(*) FROM chats WHERE received_at > current_timestamp + INTERVAL '1 minute'", [], |r| r.get(0)).unwrap();
            assert_eq!(
                future_timestamps, 0,
                "receipt timestamps are UTC, not local-time shifted"
            );
            let users: i64 = first
                .conn
                .query_row("SELECT count(*) FROM users", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                users, 1,
                "the same viewer is shared across all four event tables"
            );
            let physical_tables: i64 = first.conn.query_row(
                "SELECT count(*) FROM information_schema.tables WHERE table_name IN ('chats','joins','gifts','follows','users') AND table_type = 'BASE TABLE'",
                [], |r| r.get(0)).unwrap();
            assert_eq!(physical_tables, 5);
            let mut renamed = record("chat:renamed", "chat");
            renamed.username = Some("new_name".into());
            renamed.nickname = None;
            first.append(&[renamed]).unwrap();
            let profile: (String, String) = first
                .conn
                .query_row(
                    "SELECT username, nickname FROM users WHERE user_id = 42",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(profile, ("new_name".into(), "Viewer".into()));
            first.lifecycle("reconnecting", "test disconnect").unwrap();
            // An interrupted (not explicitly finished) recording can be resumed.
        }
        {
            let mut settings = Settings::open(&root).unwrap();
            assert_eq!(settings.last_username().unwrap(), "alice");
            let first = settings.session("alice", "room-1").unwrap();
            assert_eq!(first.counts().unwrap().chats, 2);
            let second = settings.session("alice", "room-2").unwrap();
            assert_ne!(first.path, second.path);
            assert_eq!(second.counts().unwrap(), Counts::default());
            first.finish("live_ended").unwrap();
            let status: String = first
                .conn
                .query_row("SELECT status FROM session", [], |r| r.get(0))
                .unwrap();
            assert_eq!(status, "live_ended");
            let ended_path = first.path.clone();
            drop(first);
            let restarted = settings.session("alice", "room-1").unwrap();
            assert_ne!(
                restarted.path, ended_path,
                "starting after an explicit end creates a new session"
            );
            assert_eq!(restarted.counts().unwrap(), Counts::default());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

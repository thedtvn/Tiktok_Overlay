use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::dashboard::{self, DashboardData, DashboardRequest};
use crate::recorder::Snapshot;
use crate::storage::{AudienceSample, EventRecord, RankingSample, SessionStore, Settings};

/// Audience readings arrive every few seconds; this bounds what one failed write can hold.
const MAX_PENDING_AUDIENCE: usize = 512;
/// Rows (not readings) of top-contributor lists waiting to be written.
const MAX_PENDING_RANKINGS: usize = 2048;

type Reply<T> = mpsc::SyncSender<Result<T, String>>;

enum Work {
    Username(String, Reply<()>),
    OverlaySettings(String, Reply<()>),
    Theme(String, Reply<()>),
    /// Generic `config` key/value upsert (key, JSON value).
    Config(&'static str, String, Reply<()>),
    Session(String, String, Reply<()>),
    Event(EventRecord),
    Audience(AudienceSample),
    /// One top-contributors reading (every entry of the list, same time).
    Rankings(Vec<RankingSample>),
    Lifecycle(String, String),
    Finish(String, Reply<()>),
    Dashboard(DashboardRequest, Reply<DashboardData>),
    History(
        crate::recorder::HistoryRequest,
        Reply<Vec<crate::recorder::LiveEvent>>,
    ),
    Delete(String, Reply<()>),
    /// Copy a session file from anywhere into the sessions folder; replies with its id.
    Import(PathBuf, Reply<String>),
    SessionUsername(String, Reply<String>),
    ResumeSession(String, Reply<()>),
    FinalizeSession(String, Reply<()>),
    Shutdown,
}

#[derive(Clone)]
pub struct Writer {
    sender: mpsc::SyncSender<Work>,
    error: Arc<Mutex<Option<String>>>,
}

impl Writer {
    pub fn start(
        root: PathBuf,
        snapshot: Arc<Mutex<Snapshot>>,
    ) -> Result<(Self, std::thread::JoinHandle<()>), String> {
        let (sender, receiver) = mpsc::sync_channel(2048);
        let error = Arc::new(Mutex::new(None));
        let writer = Self {
            sender,
            error: error.clone(),
        };
        let (ready, initialized) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new().name("duckdb-writer".into()).spawn(move || {
            let mut settings = match Settings::open(&root) {
                Ok(settings) => { let _ = ready.send(Ok(())); settings }
                Err(e) => { let _ = ready.send(Err(e)); return; }
            };
            let mut store: Option<SessionStore> = None;
            // A resumed session continues only while TikTok reports the same room (live). If the
            // streamer has since started a new live, events go to a new session instead.
            let mut resumed_room: Option<String> = None;
            let mut pending = Pending::default();
            let mut last_flush = Instant::now();
            // Session files to shrink while nothing is recording: older files (large, mostly
            // empty blocks) once, and each session right after it ends (`true` = always).
            let mut compact_queue: std::collections::VecDeque<(PathBuf, bool)> = settings
                .session_files()
                .unwrap_or_default()
                .into_iter()
                .map(|p| (p, false))
                .collect();
            loop {
                let work = match receiver.recv_timeout(Duration::from_millis(100)) {
                    Ok(work) => Some(work),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(_) => break,
                };
                let mut flush_result = Ok(());
                match work {
                    Some(Work::Username(username, reply)) => {
                        *error.lock().unwrap() = None;
                        let _ = reply.send(settings.save_username(&username));
                    }
                    Some(Work::OverlaySettings(json, reply)) => {
                        let result = settings.connection().execute("INSERT INTO config VALUES ('overlay', ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value", duckdb::params![json])
                            .map(|_| ()).map_err(|e| e.to_string());
                        let _ = reply.send(result);
                    }
                    Some(Work::Config(key, value, reply)) => {
                        let result = settings.connection().execute("INSERT INTO config VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value", duckdb::params![key, value])
                            .map(|_| ()).map_err(|e| e.to_string());
                        let _ = reply.send(result);
                    }
                    Some(Work::Theme(preference, reply)) => {
                        let result = settings.connection().execute("INSERT INTO config VALUES ('appearance', ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value", duckdb::params![preference])
                            .map(|_| ()).map_err(|e| e.to_string());
                        let _ = reply.send(result);
                    }
                    Some(Work::SessionUsername(session_id, reply)) => {
                        let _ = reply.send(settings.session_username(&session_id));
                    }
                    Some(Work::ResumeSession(session_id, reply)) => {
                        let result = if store.is_some() {
                            Err("Another recording session is already open.".into())
                        } else {
                            settings.resume_session(&session_id).and_then(|db| {
                                snapshot.lock().unwrap().database_path = Some(db.path.display().to_string());
                                db.lifecycle("resumed", "Continued by user")?;
                                refresh_counts(&db, &snapshot)?;
                                resumed_room = Some(db.room_id.clone());
                                store = Some(db);
                                Ok(())
                            })
                        };
                        if result.is_ok() { *error.lock().unwrap() = None; }
                        let _ = reply.send(result);
                    }
                    Some(Work::FinalizeSession(session_id, reply)) => {
                        let result = settings.finalize_session(&session_id, store.as_ref().map(|db| db.path.as_path()));
                        let _ = reply.send(result);
                    }
                    Some(Work::Session(username, room, reply)) => {
                        let result = (|| {
                            if let Some(expected) = resumed_room.take() {
                                if expected != room {
                                    // A different live: close the resumed session untouched
                                    // (back to stopped) rather than mixing two lives in one file.
                                    if let Some(db) = store.as_mut() {
                                        db.lifecycle("room_changed", &format!("Streamer is in a new live ({room}); recording it as a new session"))?;
                                        flush(db, &mut pending, &snapshot)?;
                                        db.finish("stopped")?;
                                    }
                                    store = None;
                                }
                            }
                            if store.as_ref().is_none_or(|s| s.room_id != room) {
                                if let Some(db) = store.as_mut() { flush(db, &mut pending, &snapshot)?; db.finish("room_changed")?; }
                                store = None;
                                let db = settings.session(&username, &room)?;
                                snapshot.lock().unwrap().database_path = Some(db.path.display().to_string());
                                store = Some(db);
                            }
                            let db = store.as_ref().unwrap();
                            db.lifecycle("room_resolved", &room)?;
                            refresh_counts(db, &snapshot)
                        })();
                        let _ = reply.send(result);
                    }
                    Some(Work::Event(event)) => {
                        if pending.events.len() < 2048 {
                            pending.events.push(event);
                        } else {
                            flush_result = Err("Database writes are failing; pending recording buffer exhausted. Recording stopped.".into());
                        }
                    }
                    Some(Work::Audience(sample)) => {
                        // Readings outside a session have nowhere to go; drop them quietly.
                        if store.is_some() && pending.audience.len() < MAX_PENDING_AUDIENCE {
                            pending.audience.push(sample);
                        }
                    }
                    Some(Work::Rankings(list)) => {
                        if store.is_some() && pending.rankings.len() + list.len() <= MAX_PENDING_RANKINGS {
                            pending.rankings.extend(list);
                        }
                    }
                    Some(Work::Lifecycle(status, detail)) => {
                        if let Some(db) = &store { flush_result = db.lifecycle(&status, &detail); }
                    }
                    Some(Work::Dashboard(request, reply)) => {
                        // Clone the active connection within this writer, avoiding a second
                        // DuckDB instance with conflicting writer locks.
                        let result = if let Some(db) = store.as_mut() {
                            flush(db, &mut pending, &snapshot)
                        } else { Ok(()) }.and_then(|_| dashboard::query(&settings, store.as_ref(), request));
                        let _ = reply.send(result);
                    }
                    Some(Work::History(request, reply)) => {
                        // Flush first so history meets the live tail without a gap.
                        let result = match store.as_mut() {
                            Some(db) => flush(db, &mut pending, &snapshot)
                                .and_then(|_| dashboard::overlay_history(db.connection(), &request)),
                            None => Ok(Vec::new()),
                        };
                        let _ = reply.send(result);
                    }
                    Some(Work::Delete(session_id, reply)) => {
                        let result = settings.delete_session(&session_id, store.as_ref().map(|db| db.path.as_path()));
                        let _ = reply.send(result);
                    }
                    Some(Work::Import(source, reply)) => {
                        let _ = reply.send(settings.import_session(&source));
                    }
                    Some(Work::Finish(reason, reply)) => {
                        let finished_path = store.as_ref().map(|db| db.path.clone());
                        let result = if let Some(db) = store.as_mut() {
                            flush(db, &mut pending, &snapshot).and_then(|_| db.finish(&reason))
                        } else { Ok(()) };
                        if let (Ok(()), Some(path)) = (&result, finished_path) {
                            compact_queue.push_front((path, true));
                        }
                        resumed_room = None;
                        if result.is_ok() { store = None; }
                        else {
                            // Do not mix failed-session rows into a later session.
                            pending.clear();
                            store = None;
                        }
                        let sticky = error.lock().unwrap().clone();
                        let _ = reply.send(result.and_then(|_| sticky.map_or(Ok(()), Err)));
                    }
                    Some(Work::Shutdown) => {
                        if let Some(db) = store.as_mut() { let _ = flush(db, &mut pending, &snapshot); let _ = db.finish("stopped"); }
                        break;
                    }
                    None => {
                        // Idle and not recording: shrink one file. Failures leave it as it was.
                        if store.is_none() {
                            if let Some((path, force)) = compact_queue.pop_front() {
                                let _ = settings.compact_if_needed(&path, force);
                            }
                        }
                    }
                }
                if pending.events.len() >= 128 || last_flush.elapsed() >= Duration::from_millis(250) {
                    if let Some(db) = store.as_mut() {
                        // About once a minute the file is checkpointed too, so a crash loses little.
                        flush_result = flush(db, &mut pending, &snapshot).and_then(|_| db.checkpoint_if_due());
                    }
                    last_flush = Instant::now();
                }
                if let Err(e) = flush_result {
                    *error.lock().unwrap() = Some(e.clone());
                    let mut state = snapshot.lock().unwrap();
                    state.error = Some(e);
                    state.error_revision = state.error_revision.wrapping_add(1);
                }
            }
        }).map_err(|e| e.to_string())?;
        initialized.recv().map_err(|e| e.to_string())??;
        Ok((writer, thread))
    }

    fn request<T>(&self, make: impl FnOnce(Reply<T>) -> Work) -> Result<T, String> {
        let (reply, response) = mpsc::sync_channel(1);
        self.sender
            .send(make(reply))
            .map_err(|_| "Database writer stopped".to_string())?;
        response
            .recv()
            .map_err(|_| "Database writer stopped".to_string())?
    }

    pub fn save_config(&self, key: &'static str, value: String) -> Result<(), String> {
        self.request(|reply| Work::Config(key, value, reply))
    }

    pub fn save_theme(&self, preference: String) -> Result<(), String> {
        self.request(|reply| Work::Theme(preference, reply))
    }

    pub fn save_overlay(&self, json: String) -> Result<(), String> {
        self.request(|reply| Work::OverlaySettings(json, reply))
    }

    pub fn username(&self, username: &str) -> Result<(), String> {
        self.request(|reply| Work::Username(username.to_owned(), reply))
    }
    pub fn session(&self, username: &str, room: &str) -> Result<(), String> {
        self.request(|reply| Work::Session(username.to_owned(), room.to_owned(), reply))
    }
    pub fn event(&self, event: EventRecord) -> Result<(), String> {
        self.check()?;
        self.sender.try_send(Work::Event(event)).map_err(|e| {
            let message = format!(
                "Recording queue unavailable/full; recording stopped to avoid silent data loss: {e}"
            );
            *self.error.lock().unwrap() = Some(message.clone());
            message
        })
    }
    /// Best effort: an audience reading is a periodic snapshot, so a full queue drops
    /// it rather than stopping the recording.
    pub fn audience(&self, sample: AudienceSample) {
        let _ = self.sender.try_send(Work::Audience(sample));
    }
    /// Best effort, like `audience`: a changed top-contributors list.
    pub fn rankings(&self, list: Vec<RankingSample>) {
        if !list.is_empty() {
            let _ = self.sender.try_send(Work::Rankings(list));
        }
    }
    pub fn lifecycle(&self, status: &str, detail: &str) -> Result<(), String> {
        self.sender
            .try_send(Work::Lifecycle(status.to_owned(), detail.to_owned()))
            .map_err(|e| e.to_string())
    }
    pub fn finish(&self, reason: &str) -> Result<(), String> {
        self.request(|reply| Work::Finish(reason.to_owned(), reply))
    }
    pub fn session_username(&self, session_id: &str) -> Result<String, String> {
        self.request(|reply| Work::SessionUsername(session_id.to_owned(), reply))
    }

    pub fn resume_session(&self, session_id: &str) -> Result<(), String> {
        self.request(|reply| Work::ResumeSession(session_id.to_owned(), reply))
    }

    pub fn finalize_session(&self, session_id: String) -> Result<(), String> {
        self.request(|reply| Work::FinalizeSession(session_id, reply))
    }

    pub fn delete_session(&self, session_id: String) -> Result<(), String> {
        self.request(|reply| Work::Delete(session_id, reply))
    }

    pub fn import_session(&self, source: PathBuf) -> Result<String, String> {
        self.request(|reply| Work::Import(source, reply))
    }

    pub fn history(
        &self,
        request: crate::recorder::HistoryRequest,
    ) -> Result<Vec<crate::recorder::LiveEvent>, String> {
        self.request(|reply| Work::History(request, reply))
    }

    pub fn dashboard(&self, request: DashboardRequest) -> Result<DashboardData, String> {
        self.request(|reply| Work::Dashboard(request, reply))
    }
    pub fn check(&self) -> Result<(), String> {
        self.error.lock().unwrap().clone().map_or(Ok(()), Err)
    }
    pub fn shutdown(&self) {
        let _ = self.sender.send(Work::Shutdown);
    }
}

/// Rows waiting for the next batch commit.
#[derive(Default)]
struct Pending {
    events: Vec<EventRecord>,
    audience: Vec<AudienceSample>,
    rankings: Vec<RankingSample>,
}

impl Pending {
    fn clear(&mut self) {
        self.events.clear();
        self.audience.clear();
        self.rankings.clear();
    }
}

fn flush(
    db: &mut SessionStore,
    pending: &mut Pending,
    state: &Arc<Mutex<Snapshot>>,
) -> Result<(), String> {
    if !pending.audience.is_empty() {
        db.append_audience(&pending.audience)?;
        pending.audience.clear();
    }
    if !pending.rankings.is_empty() {
        db.append_rankings(&pending.rankings)?;
        pending.rankings.clear();
    }
    if pending.events.is_empty() {
        return Ok(());
    }
    db.append(&pending.events)?;
    pending.events.clear();
    refresh_counts(db, state)
}

fn refresh_counts(db: &SessionStore, state: &Arc<Mutex<Snapshot>>) -> Result<(), String> {
    let counts = db.counts()?;
    let metrics = dashboard::live_metrics(db.connection())?;
    let mut state = state.lock().unwrap();
    state.joins = counts.joins;
    state.chats = counts.chats;
    state.gifts = counts.gifts;
    state.follows = counts.follows;
    state.unique_viewers = metrics.unique_joiners;
    state.repeat_joins = metrics.repeat_joins;
    state.coins = metrics.coins;
    Ok(())
}

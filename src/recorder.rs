use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use piratetok_live_rs::TikTokLive;
use piratetok_live_rs::structs::TikTokLiveEvent;
use piratetok_live_rs::structs::proto::{CommonMessageData, UserIdentity};
use prost::Message;
use tokio::sync::{broadcast, mpsc, watch};
use uuid::Uuid;

use crate::dashboard::{DashboardData, DashboardRequest};
use crate::storage::{self, EventRecord, Settings};
use crate::writer::Writer;

/// Where the overlay window was and how it was left, restored on the next launch.
/// Bounds are in logical pixels (GPUI units). Missing fields fall back to defaults,
/// and the native on-screen guard pulls a restored window back into view if needed.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct OverlayWindowState {
    /// `[x, y, width, height]`; `None` = never placed, so center it.
    pub bounds: Option<[f32; 4]>,
    /// Reopen the overlay at startup.
    pub open: bool,
    /// Restore locked (click-through) or unlocked (edit) mode.
    pub locked: bool,
}

impl OverlayWindowState {
    /// Smallest size the overlay supports; also guards against zero/garbage saves.
    pub const MIN_SIZE: (f32, f32) = (240.0, 180.0);

    /// Drop bounds that cannot describe a usable window (non-finite or tiny).
    pub fn sanitized(mut self) -> Self {
        self.bounds = self.bounds.filter(|[x, y, w, h]| {
            [x, y, w, h].iter().all(|v| v.is_finite())
                && *w >= Self::MIN_SIZE.0
                && *h >= Self::MIN_SIZE.1
        });
        self
    }
}

/// Saved statistics-table column widths, per table ("timeline", "chat", "users", "gifts",
/// "contributors"), in logical pixels in column order. A table with no entry uses its defaults.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct TableLayout {
    pub widths: std::collections::BTreeMap<String, Vec<f32>>,
}

impl TableLayout {
    /// Narrowest a column may be saved at; wider than this is the UI's choice.
    pub const MIN_WIDTH: f32 = 40.0;
    const MAX_WIDTH: f32 = 4000.0;
    const MAX_COLUMNS: usize = 32;

    /// Drop unknown or damaged entries instead of restoring an unusable layout.
    pub fn sanitized(mut self) -> Self {
        self.widths.retain(|table, widths| {
            ["timeline", "chat", "users", "gifts", "contributors"].contains(&table.as_str())
                && !widths.is_empty()
                && widths.len() <= Self::MAX_COLUMNS
                && widths.iter().all(|w| w.is_finite())
        });
        for widths in self.widths.values_mut() {
            for w in widths.iter_mut() {
                *w = w.clamp(Self::MIN_WIDTH, Self::MAX_WIDTH);
            }
        }
        self
    }
}

/// Immediate normalized events for a future overlay; independent of DB commits.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct LiveEvent {
    /// Stored event key; dedupes live items against loaded history.
    pub event_key: String,
    pub kind: String,
    pub received_at_ms: i64,
    pub user_id: Option<i64>,
    pub text: String,
    pub nickname: String,
    pub username: String,
    pub avatar_url: Option<String>,
    pub event_text: String,
    /// Gifts only: identifies one combo across all its streak updates (sender,
    /// recipient, gift ID and TikTok's combo group). A newer update with the same key
    /// replaces the earlier row instead of adding another one. `None` otherwise.
    pub combo_key: Option<String>,
    /// Gifts: quantity so far (repeat count, at least 1). Likes: taps in this row (the overlay
    /// sums a viewer's like combo into one row). 0 for other kinds.
    pub gift_count: u32,
    /// Like rows on the overlay: when the first like merged into this row arrived (0 otherwise).
    pub combo_start_ms: i64,
    /// Gifts only: the streak has ended (single gifts are always final).
    pub gift_final: bool,
    /// Chats only: stickers sent with the message, placed by character index in `text`.
    pub emotes: Vec<crate::emoji::InlineEmote>,
}

/// Page of older overlay items, strictly before the `(before_ms, before_key)` cursor.
#[derive(Clone, Debug, Default)]
pub struct HistoryRequest {
    pub before_ms: i64,
    pub before_key: String,
    pub limit: u32,
    pub include_chat: bool,
    pub include_gifts: bool,
    pub include_follows: bool,
    pub include_joins: bool,
    pub include_likes: bool,
}

#[allow(dead_code)]
#[derive(Clone, Default)]
pub struct RankedViewer {
    pub rank: i64,
    pub score: i64,
    pub user_id: i64,
    pub nickname: String,
    pub username: String,
    pub avatar_url: Option<String>,
    /// Rank in the previous *different* list; `None` = new to the list.
    pub previous_rank: Option<i64>,
    /// Points gained (or lost) since that list.
    pub score_change: i64,
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub username: String,
    pub status: String,
    pub active: bool,
    pub database_path: Option<String>,
    pub joins: u64,
    pub chats: u64,
    pub gifts: u64,
    pub follows: u64,
    pub likes: u64,
    pub viewers: u64,
    pub room_total_viewers: u64,
    pub anonymous_viewers: u64,
    pub popularity: i64,
    pub rankings: Vec<RankedViewer>,
    pub unique_viewers: u64,
    pub repeat_joins: u64,
    pub coins: i64,
    pub error: Option<String>,
    pub error_revision: u64,
}

#[derive(Clone)]
pub struct Recorder {
    inner: Arc<Inner>,
}

struct Inner {
    snapshot: Arc<Mutex<Snapshot>>,
    commands: mpsc::UnboundedSender<Command>,
    cancel: watch::Sender<u64>,
    thread: Mutex<Option<JoinHandle<()>>>,
    writer: Writer,
    writer_thread: Mutex<Option<JoinHandle<()>>>,
    live: broadcast::Sender<LiveEvent>,
    overlay_settings: Mutex<crate::overlay::OverlaySettings>,
    overlay_window: Mutex<OverlayWindowState>,
    table_layout: Mutex<TableLayout>,
    theme_preference: Mutex<String>,
    /// Folder holding `settings.duckdb` and `sessions/`.
    data_dir: std::path::PathBuf,
}

enum Command {
    Start {
        username: String,
        resume: Option<String>,
        cancel: watch::Receiver<u64>,
    },
    Shutdown,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        self.cancel
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        if let Some(thread) = self
            .thread
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = thread.join();
        }
        self.writer.shutdown();
        if let Some(thread) = self
            .writer_thread
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = thread.join();
        }
    }
}

impl Recorder {
    pub fn new() -> Result<Self, String> {
        Self::at_directory(storage::data_directory()?)
    }

    fn at_directory(root: std::path::PathBuf) -> Result<Self, String> {
        let settings = Settings::open(&root)?;
        let username = settings.last_username()?;
        let json: String = settings
            .connection()
            .query_row(
                "SELECT coalesce((SELECT value FROM config WHERE key = 'overlay'), '{}')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        // Clamp on load too, so hand-edited or older saved values stay in range.
        let overlay_settings = serde_json::from_str::<crate::overlay::OverlaySettings>(&json)
            .unwrap_or_default()
            .clamped();
        let window_json: String = settings
            .connection()
            .query_row(
                "SELECT coalesce((SELECT value FROM config WHERE key = 'overlay_window'), '{}')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        // A damaged value just means "start like a first launch", never a startup error.
        let overlay_window = serde_json::from_str::<OverlayWindowState>(&window_json)
            .unwrap_or_default()
            .sanitized();
        let layout_json: String = settings
            .connection()
            .query_row(
                "SELECT coalesce((SELECT value FROM config WHERE key = 'table_layout'), '{}')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let table_layout = serde_json::from_str::<TableLayout>(&layout_json)
            .unwrap_or_default()
            .sanitized();
        let theme_preference: String = settings
            .connection()
            .query_row(
                "SELECT coalesce((SELECT value FROM config WHERE key = 'appearance'), 'system')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let theme_preference = if ["system", "light", "dark"].contains(&theme_preference.as_str()) {
            theme_preference
        } else {
            "system".into()
        };
        drop(settings);
        let snapshot = Arc::new(Mutex::new(Snapshot {
            username,
            status: "Ready".into(),
            ..Snapshot::default()
        }));
        let (commands, receiver) = mpsc::unbounded_channel();
        let (cancel, _) = watch::channel(0);
        let state = snapshot.clone();
        let data_dir = root.clone();
        let (writer, writer_thread) = Writer::start(root, snapshot.clone())?;
        let worker_writer = writer.clone();
        let (live, _) = broadcast::channel(1024);
        let worker_live = live.clone();
        // Keep network/DB work away from GPUI's main thread. The library uses
        // large protobuf values, so give its dedicated executor stack headroom.
        let thread = std::thread::Builder::new()
            .name("live-recorder".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())
                    .and_then(|runtime| {
                        runtime.block_on(worker(
                            worker_writer,
                            worker_live,
                            receiver,
                            state.clone(),
                        ))
                    });
                if let Err(error) = result {
                    update(&state, |s| {
                        s.active = false;
                        s.status = "Recording failed".into();
                        s.error = Some(error);
                        s.error_revision = s.error_revision.wrapping_add(1);
                    });
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            inner: Arc::new(Inner {
                snapshot,
                commands,
                cancel,
                thread: Mutex::new(Some(thread)),
                writer,
                writer_thread: Mutex::new(Some(writer_thread)),
                live,
                overlay_settings: Mutex::new(overlay_settings),
                overlay_window: Mutex::new(overlay_window),
                table_layout: Mutex::new(table_layout),
                theme_preference: Mutex::new(theme_preference),
                data_dir,
            }),
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        self.inner
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn overlay_settings(&self) -> crate::overlay::OverlaySettings {
        self.inner.overlay_settings.lock().unwrap().clone()
    }

    /// Folder with `settings.duckdb` and every session database (honours `TTOVERLAY_DATA_DIR`).
    pub fn data_dir(&self) -> &std::path::Path {
        &self.inner.data_dir
    }

    /// Open the data folder in the system file manager (Explorer on Windows).
    /// Returns as soon as the file manager is launched; it does not wait for it.
    pub fn open_data_dir(&self) -> Result<(), String> {
        let dir = &self.inner.data_dir;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        #[cfg(target_os = "windows")]
        let mut command = std::process::Command::new("explorer.exe");
        #[cfg(target_os = "macos")]
        let mut command = std::process::Command::new("open");
        #[cfg(all(unix, not(target_os = "macos")))]
        let mut command = std::process::Command::new("xdg-open");
        command
            .arg(dir)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Could not open {}: {e}", dir.display()))
    }

    /// Saved statistics-table column widths (cached; no DB access).
    pub fn table_layout(&self) -> TableLayout {
        self.inner.table_layout.lock().unwrap().clone()
    }

    /// Persist column widths. Blocks on the DB writer: call from a background task,
    /// debounced while dragging. Identical layouts are not rewritten.
    pub fn save_table_layout(&self, layout: TableLayout) -> Result<(), String> {
        let layout = layout.sanitized();
        if *self.inner.table_layout.lock().unwrap() == layout {
            return Ok(());
        }
        let json = serde_json::to_string(&layout).map_err(|e| e.to_string())?;
        self.inner.writer.save_config("table_layout", json)?;
        *self.inner.table_layout.lock().unwrap() = layout;
        Ok(())
    }

    /// Last saved overlay position/size and open/locked state (cached; no DB access).
    pub fn overlay_window_state(&self) -> OverlayWindowState {
        self.inner.overlay_window.lock().unwrap().clone()
    }

    /// Persist the overlay position/size and open/locked state. Blocks on the DB
    /// writer: call from a background task. Identical states are not rewritten.
    pub fn save_overlay_window_state(&self, state: OverlayWindowState) -> Result<(), String> {
        let state = state.sanitized();
        if *self.inner.overlay_window.lock().unwrap() == state {
            return Ok(());
        }
        let json = serde_json::to_string(&state).map_err(|e| e.to_string())?;
        self.inner.writer.save_config("overlay_window", json)?;
        *self.inner.overlay_window.lock().unwrap() = state;
        Ok(())
    }

    // Call from a background task: persistence waits for the ordered writer.
    pub fn save_overlay_settings(
        &self,
        settings: crate::overlay::OverlaySettings,
    ) -> Result<(), String> {
        // One source of truth for every range (join time/lines, scale, background).
        let settings = settings.clamped();
        self.inner
            .writer
            .save_overlay(serde_json::to_string(&settings).map_err(|e| e.to_string())?)?;
        *self.inner.overlay_settings.lock().unwrap() = settings;
        Ok(())
    }

    pub fn theme_preference(&self) -> String {
        self.inner.theme_preference.lock().unwrap().clone()
    }

    pub fn save_theme_preference(&self, preference: String) -> Result<(), String> {
        if !["system", "light", "dark"].contains(&preference.as_str()) {
            return Err("Choose System, Light, or Dark appearance.".into());
        }
        self.inner.writer.save_theme(preference.clone())?;
        *self.inner.theme_preference.lock().unwrap() = preference;
        Ok(())
    }

    pub fn delete_session(&self, session_id: String) -> Result<(), String> {
        self.inner.writer.delete_session(session_id)
    }

    /// Copies a session `.duckdb` file into the sessions folder so it shows in the list; the
    /// original is left as it is. Returns the imported session's id. Blocks on the DB writer:
    /// call from a background task.
    pub fn import_session(&self, source: std::path::PathBuf) -> Result<String, String> {
        self.inner.writer.import_session(source)
    }

    /// Older overlay items from the active session. Blocks on the DB writer:
    /// call from a background task, never the UI thread.
    pub fn overlay_history(&self, request: HistoryRequest) -> Result<Vec<LiveEvent>, String> {
        self.inner.writer.history(request)
    }

    pub fn dashboard(&self, request: DashboardRequest) -> Result<DashboardData, String> {
        self.inner.writer.dashboard(request)
    }

    #[allow(dead_code)]
    pub fn subscribe_live(&self) -> broadcast::Receiver<LiveEvent> {
        self.inner.live.subscribe()
    }

    pub fn start(&self, username: String) -> Result<(), String> {
        self.begin(username, None)
    }

    pub fn continue_session(&self, session_id: String) -> Result<(), String> {
        let username = self.inner.writer.session_username(&session_id)?;
        self.begin(username, Some(session_id))
    }

    pub fn finalize_session(&self, session_id: String) -> Result<(), String> {
        if self.snapshot().active {
            return Err("Stop the active recording before changing another session.".into());
        }
        self.inner.writer.finalize_session(session_id)
    }

    fn begin(&self, username: String, resume: Option<String>) -> Result<(), String> {
        let username = normalize_username(&username)?;
        let mut state = self
            .inner
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.active {
            return Err("A recording is already active. Stop it before connecting again.".into());
        }
        let error_revision = state.error_revision;
        *state = Snapshot {
            username: username.clone(),
            status: "Connecting…".into(),
            active: true,
            error_revision,
            ..Snapshot::default()
        };
        let cancel = self.inner.cancel.subscribe();
        if self
            .inner
            .commands
            .send(Command::Start {
                username,
                resume,
                cancel,
            })
            .is_err()
        {
            state.active = false;
            state.status = "Recorder unavailable".into();
            return Err("The recorder thread is not running. Restart the app.".into());
        }
        Ok(())
    }

    pub fn stop(&self) -> Result<(), String> {
        if self.snapshot().active {
            update(&self.inner.snapshot, |s| {
                s.status = "Stopping and saving…".into()
            });
            self.inner
                .cancel
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        let _ = self.inner.commands.send(Command::Shutdown);
        let _ = self.stop();
        if let Some(thread) = self
            .inner
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = thread.join();
        }
        self.inner.writer.shutdown();
        if let Some(thread) = self
            .inner
            .writer_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = thread.join();
        }
    }
}

fn normalize_username(value: &str) -> Result<String, String> {
    let username = value.trim().trim_start_matches('@').to_ascii_lowercase();
    if username.is_empty()
        || username.len() > 24
        || !username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        return Err(
            "Enter a TikTok username (up to 24 letters, numbers, underscores, or dots), not a URL."
                .into(),
        );
    }
    Ok(username)
}

fn update(state: &Arc<Mutex<Snapshot>>, change: impl FnOnce(&mut Snapshot)) {
    change(&mut state.lock().unwrap_or_else(|e| e.into_inner()));
}

async fn worker(
    writer: Writer,
    live: broadcast::Sender<LiveEvent>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    state: Arc<Mutex<Snapshot>>,
) -> Result<(), String> {
    while let Some(command) = commands.recv().await {
        match command {
            Command::Shutdown => break,
            Command::Start {
                username,
                resume,
                mut cancel,
            } => {
                let prepared = match &resume {
                    Some(id) => writer.resume_session(id),
                    None => writer.username(&username),
                };
                let result = match prepared {
                    Ok(()) => {
                        let result =
                            capture_loop(&username, &writer, &live, &mut cancel, &state).await;
                        let reason = match &result {
                            Ok("Live ended") => "live_ended",
                            Ok(_) => "stopped",
                            Err(_) => "error",
                        };
                        match writer.finish(reason) {
                            Ok(()) => result,
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(e),
                };
                update(&state, |s| {
                    s.active = false;
                    match result {
                        Ok(reason) => {
                            s.status = reason.into();
                            s.error = None;
                        }
                        Err(error) => {
                            s.status = "Recording failed".into();
                            s.error = Some(error);
                            s.error_revision = s.error_revision.wrapping_add(1);
                        }
                    }
                });
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventAction {
    Continue,
    Reconnect,
    End,
}

fn action(event: &TikTokLiveEvent) -> EventAction {
    match event {
        TikTokLiveEvent::LiveEnded(_) => EventAction::End,
        TikTokLiveEvent::Disconnected => EventAction::Reconnect,
        _ => EventAction::Continue,
    }
}

async fn capture_loop(
    username: &str,
    writer: &Writer,
    live: &broadcast::Sender<LiveEvent>,
    cancel: &mut watch::Receiver<u64>,
    state: &Arc<Mutex<Snapshot>>,
) -> Result<&'static str, String> {
    let mut failures: u32 = 0;
    loop {
        update(state, |s| s.status = "Connecting…".into());
        // Own the retry policy here: the library performs one socket attempt.
        // This also covers initial room-lookup errors, which its internal retry loop does not.
        let connection = tokio::select! {
            biased;
            _ = cancel.changed() => return Ok("Stopped"),
            result = TikTokLive::builder(username).max_retries(0).connect() => result,
        };
        let retry_detail = match connection {
            Err(error) => error.to_string(),
            Ok(mut stream) => {
                update(state, |s| {
                    s.status = "Waiting for live data…".into();
                    s.error = None;
                });
                let mut timer = tokio::time::interval(Duration::from_millis(250));
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.changed() => return Ok("Stopped"),
                        _ = timer.tick() => {
                            writer.check()?;
                        }
                        result = stream.next_event() => {
                            let event = match result {
                                Ok(event) => event,
                                Err(error) => break error.to_string(),
                            };
                            if let TikTokLiveEvent::Connected { room_id } = &event {
                                writer.session(username, room_id)?;
                                continue;
                            }
                            match action(&event) {
                                EventAction::End => return Ok("Live ended"),
                                EventAction::Reconnect => break "Live connection closed; retrying until stopped or a confirmed live end".into(),
                                EventAction::Continue => {}
                            }
                            failures = 0;
                            let mut sample = None;
                            let mut ranking = None;
                            update(state, |s| {
                                s.status = "Recording".into(); s.error = None;
                                if let TikTokLiveEvent::Like(msg) = &event { s.likes = msg.total_like_count.max(0) as u64; }
                                if let TikTokLiveEvent::RoomUserSeq(msg) = &event {
                                    ranking = apply_room_audience(s, msg);
                                    sample = Some(audience_sample(s));
                                }
                            });
                            // Viewer counts as a time series, written in the same batches as events.
                            if let Some(sample) = sample { writer.audience(sample); }
                            // Top contributors, only when the list changed.
                            if let Some(list) = ranking { writer.rankings(list); }
                            if let Some(record) = event_record(&event) {
                                publish_record(live, writer, record)?;
                            }
                        }
                    }
                }
            }
        };
        writer.lifecycle("reconnecting", &retry_detail)?;
        failures = failures.saturating_add(1);
        let delay = retry_delay(failures);
        update(state, |s| {
            s.status = format!("Reconnecting in {}s…", delay.as_secs());
            s.error = Some(retry_detail);
            s.error_revision = s.error_revision.wrapping_add(1);
        });
        tokio::select! {
            biased;
            _ = cancel.changed() => return Ok("Stopped"),
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs((2_u64 << failures.saturating_sub(1).min(4)).min(30))
}

fn base_record(
    kind: &'static str,
    payload_type: &'static str,
    common: Option<&CommonMessageData>,
    user: Option<&UserIdentity>,
    payload: Vec<u8>,
) -> EventRecord {
    let message_id = common.map(|c| c.msg_id).filter(|id| *id != 0);
    let key = message_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    EventRecord {
        event_key: format!("{kind}:{key}"),
        event_type: kind,
        received_at_ms: storage::now_ms(),
        source_create_time: common.map(|c| c.create_time).filter(|t| *t != 0),
        message_id,
        user_id: user.map(|u| u.user_id).filter(|id| *id != 0),
        username: user.map(|u| u.unique_id.clone()).filter(|s| !s.is_empty()),
        nickname: user.map(|u| u.nickname.clone()).filter(|s| !s.is_empty()),
        comment: None,
        gift_id: None,
        gift_name: None,
        repeat_count: None,
        is_final: None,
        diamond_total: None,
        accounting_key: None,
        like_count: None,
        avatar_url: user.and_then(user_avatar_url),
        emotes: None,
        payload_type,
        payload,
    }
}

fn event_record(event: &TikTokLiveEvent) -> Option<EventRecord> {
    // Only convenience variants are stored; raw Member/Social copies would double-count.
    let record = match event {
        TikTokLiveEvent::Join(msg) => {
            let mut record = base_record(
                "join",
                "WebcastMemberMessage",
                msg.common.as_ref(),
                msg.user.as_ref(),
                msg.encode_to_vec(),
            );
            if record.user_id.is_none() && msg.user_id != 0 {
                record.user_id = Some(msg.user_id);
            }
            record
        }
        TikTokLiveEvent::Follow(msg) => base_record(
            "follow",
            "WebcastSocialMessage",
            msg.common.as_ref(),
            msg.user.as_ref(),
            msg.encode_to_vec(),
        ),
        TikTokLiveEvent::Chat(msg) => {
            let mut record = base_record(
                "chat",
                "WebcastChatMessage",
                msg.common.as_ref(),
                msg.user.as_ref(),
                msg.encode_to_vec(),
            );
            record.comment = Some(msg.comment.clone());
            record.emotes =
                crate::emoji::to_json(&crate::emoji::from_proto(&msg.comment, &msg.emotes));
            record
        }
        // A viewer's taps, batched by TikTok. Messages with no viewer are room-total updates
        // only (the like counter still takes their total); they aren't a row of their own.
        TikTokLiveEvent::Like(msg) if msg.user.as_ref().is_some_and(|u| u.user_id != 0) => {
            let mut record = base_record(
                "like",
                "WebcastLikeMessage",
                msg.common.as_ref(),
                msg.user.as_ref(),
                msg.encode_to_vec(),
            );
            record.like_count = Some(msg.like_count.max(1));
            record
        }
        // A sticker-only message. Same `chat:{msg_id}` key scheme as a ChatMessage, so if TikTok
        // also sends the same message as a ChatMessage only one row is stored.
        TikTokLiveEvent::EmoteChat(msg) => {
            let mut record = base_record(
                "chat",
                "WebcastEmoteChatMessage",
                msg.common.as_ref(),
                msg.user.as_ref(),
                msg.encode_to_vec(),
            );
            record.comment = Some(String::new());
            record.emotes = crate::emoji::to_json(&crate::emoji::from_proto("", &msg.emote_list));
            record
        }
        TikTokLiveEvent::Gift(msg) => {
            let mut record = base_record(
                "gift",
                "WebcastGiftMessage",
                msg.common.as_ref(),
                msg.user.as_ref(),
                msg.encode_to_vec(),
            );
            // Some streak updates share a message ID: preserve each count/end state,
            // while duplicate delivery of that same update remains idempotent.
            record.event_key = format!(
                "{}:{}:{}:{}",
                record.event_key, msg.group_id, msg.repeat_count, msg.repeat_end
            );
            record.accounting_key = Some(if msg.group_id != 0 {
                format!(
                    "combo:{}:{}:{}:{}",
                    record.user_id.unwrap_or(0),
                    msg.to_user.as_ref().map_or(0, |u| u.user_id),
                    msg.gift_id,
                    msg.group_id
                )
            } else {
                record
                    .message_id
                    .map(|id| format!("gift:{id}"))
                    .unwrap_or_else(|| record.event_key.clone())
            });
            record.gift_id = Some(msg.gift_id);
            record.gift_name = msg.gift_details.as_ref().map(|g| g.gift_name.clone());
            record.repeat_count = Some(msg.repeat_count);
            record.is_final = Some(msg.is_streak_over());
            record.diamond_total = msg.gift_details.as_ref().map(|_| msg.diamond_total());
            record
        }
        _ => return None,
    };
    Some(record)
}

fn publish_record(
    live: &broadcast::Sender<LiveEvent>,
    writer: &Writer,
    record: EventRecord,
) -> Result<(), String> {
    // Publish first: the live rendering path never waits for a DB commit.
    let _ = live.send(live_event(&record));
    writer.event(record)
}

/// The overlay's view of a record; history rows are rebuilt through the same path.
pub(crate) fn live_event(record: &EventRecord) -> LiveEvent {
    LiveEvent {
        event_key: record.event_key.clone(),
        kind: record.event_type.into(),
        received_at_ms: record.received_at_ms,
        user_id: record.user_id,
        text: describe(record),
        nickname: record
            .nickname
            .clone()
            .unwrap_or_else(|| "Unknown viewer".into()),
        username: record.username.clone().unwrap_or_default(),
        avatar_url: record.avatar_url.clone(),
        event_text: event_text(record),
        combo_key: (record.event_type == "gift")
            .then(|| record.accounting_key.clone())
            .flatten(),
        gift_count: match record.event_type {
            "gift" => record.repeat_count.unwrap_or(1).max(1) as u32,
            "like" => record.like_count.unwrap_or(1).max(1) as u32,
            _ => 0,
        },
        combo_start_ms: 0,
        gift_final: record.event_type == "gift" && record.is_final != Some(false),
        emotes: crate::emoji::from_json(record.emotes.as_deref()),
    }
}

/// The audience reading just applied to the snapshot, with the latest like total.
fn audience_sample(state: &Snapshot) -> storage::AudienceSample {
    storage::AudienceSample {
        received_at_ms: storage::now_ms(),
        viewers: state.viewers as i64,
        total_viewers: state.room_total_viewers as i64,
        anonymous_viewers: state.anonymous_viewers as i64,
        popularity: state.popularity,
        likes: state.likes as i64,
    }
}

/// Applies a `RoomUserSeq` reading. Returns the new top-contributors list when it differs from
/// the one held (rank, user or points changed), so the caller can record it; `None` when TikTok
/// resent the same list.
fn apply_room_audience(
    state: &mut Snapshot,
    msg: &piratetok_live_rs::structs::proto::WebcastRoomUserSeqMessage,
) -> Option<Vec<storage::RankingSample>> {
    state.viewers = msg.viewer_count.max(0) as u64;
    state.room_total_viewers = msg.total_user.max(0) as u64;
    state.anonymous_viewers = msg.anonymous.max(0) as u64;
    state.popularity = msg.popularity;
    let fresh: Vec<RankedViewer> = msg
        .top_viewers()
        .into_iter()
        .take(10)
        .filter_map(|entry| {
            let user = entry.user.as_ref()?;
            Some(RankedViewer {
                rank: entry.rank,
                score: entry.score,
                user_id: user.user_id,
                nickname: user.nickname.clone(),
                username: user.unique_id.clone(),
                avatar_url: user_avatar_url(user),
                previous_rank: None,
                score_change: 0,
            })
        })
        .collect();
    let standing = |list: &[RankedViewer]| {
        list.iter()
            .map(|r| (r.rank, r.user_id, r.score))
            .collect::<Vec<_>>()
    };
    if standing(&fresh) == standing(&state.rankings) {
        // Same list again: keep the movement it showed (and newer names/avatars).
        for (held, new) in state.rankings.iter_mut().zip(fresh) {
            held.nickname = new.nickname;
            held.username = new.username;
            held.avatar_url = new.avatar_url;
        }
        return None;
    }
    let mut fresh = fresh;
    for viewer in &mut fresh {
        if let Some(before) = state
            .rankings
            .iter()
            .find(|old| old.user_id == viewer.user_id)
        {
            viewer.previous_rank = Some(before.rank);
            viewer.score_change = viewer.score - before.score;
        } else {
            viewer.score_change = viewer.score;
        }
    }
    let at = storage::now_ms();
    let samples = fresh
        .iter()
        .map(|r| storage::RankingSample {
            received_at_ms: at,
            rank: r.rank,
            user_id: r.user_id,
            score: r.score,
            nickname: Some(r.nickname.clone()).filter(|s| !s.is_empty()),
            username: Some(r.username.clone()).filter(|s| !s.is_empty()),
        })
        .collect();
    state.rankings = fresh;
    Some(samples)
}

fn user_avatar_url(user: &UserIdentity) -> Option<String> {
    user.avatar_thumb
        .as_ref()
        .or(user.avatar_medium.as_ref())?
        .url_list
        .iter()
        .find(|url| url.starts_with("https://") && url.len() <= 4096)
        .cloned()
}

fn event_text(record: &EventRecord) -> String {
    match record.event_type {
        "chat" => record.comment.clone().unwrap_or_default(),
        "join" => "joined".into(),
        "follow" => "followed".into(),
        "gift" => format!("sent {}", gift_label(record)),
        "like" => like_label(record.like_count),
        _ => record.event_type.into(),
    }
}

/// "liked" for one tap, "liked ×12" for a batch.
pub(crate) fn like_label(count: Option<i32>) -> String {
    match count.unwrap_or(1) {
        n if n > 1 => format!("liked ×{n}"),
        _ => "liked".into(),
    }
}

/// "Rose" for one, "Rose ×5" for several. A running combo is shown as a growing count
/// on a single row, so no "(streak)" marker is needed.
fn gift_label(record: &EventRecord) -> String {
    let name = record
        .gift_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            record
                .gift_id
                .map_or_else(|| "gift".into(), |id| format!("Gift #{id}"))
        });
    match record.repeat_count.unwrap_or(1) {
        count if count > 1 => format!("{name} ×{count}"),
        _ => name,
    }
}

fn describe(record: &EventRecord) -> String {
    let name = record
        .nickname
        .as_deref()
        .or(record.username.as_deref())
        .unwrap_or("Unknown viewer");
    match record.event_type {
        "chat" => format!("{name}: {}", record.comment.as_deref().unwrap_or_default()),
        "join" => format!("{name} joined"),
        "follow" => format!("{name} followed"),
        "gift" => format!("{name} sent {}", gift_label(record)),
        "like" => format!("{name} {}", like_label(record.like_count)),
        _ => record.event_type.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use piratetok_live_rs::structs::proto::{
        WebcastChatMessage, WebcastControlMessage, WebcastGiftMessage, WebcastSocialMessage,
    };

    #[test]
    fn normalizes_usernames_and_rejects_paths_and_urls() {
        assert_eq!(normalize_username(" @Some.User ").unwrap(), "some.user");
        for value in [
            "",
            "../bad/path",
            "https://tiktok.com/@user",
            "name with space",
        ] {
            assert!(normalize_username(value).is_err());
        }
    }

    #[test]
    fn only_explicit_end_stops_and_retries_are_capped() {
        assert_eq!(
            action(&TikTokLiveEvent::LiveEnded(WebcastControlMessage::default())),
            EventAction::End
        );
        assert_eq!(
            action(&TikTokLiveEvent::Disconnected),
            EventAction::Reconnect
        );
        assert_eq!(
            action(&TikTokLiveEvent::Chat(WebcastChatMessage::default())),
            EventAction::Continue
        );
        assert_eq!(retry_delay(1).as_secs(), 2);
        assert_eq!(retry_delay(u32::MAX).as_secs(), 30);
    }

    #[test]
    fn extracts_identity_and_payload_without_raw_social_duplicates() {
        let common = CommonMessageData {
            msg_id: 123,
            create_time: 456,
            ..Default::default()
        };
        let user = UserIdentity {
            user_id: 42,
            unique_id: "viewer".into(),
            nickname: "Viewer".into(),
            ..Default::default()
        };
        let msg = WebcastChatMessage {
            common: Some(common),
            user: Some(user),
            comment: "hello".into(),
            ..Default::default()
        };
        let event = TikTokLiveEvent::Chat(msg);
        let row = event_record(&event).unwrap();
        assert_eq!(row.event_key, "chat:123");
        assert_eq!(row.user_id, Some(42));
        assert_eq!(row.username.as_deref(), Some("viewer"));
        assert_eq!(row.source_create_time, Some(456));
        assert_eq!(
            WebcastChatMessage::decode(row.payload.as_slice())
                .unwrap()
                .comment,
            "hello"
        );
        assert!(event_record(&TikTokLiveEvent::Social(WebcastSocialMessage::default())).is_none());
        assert!(event_record(&TikTokLiveEvent::Follow(WebcastSocialMessage::default())).is_some());
    }

    #[test]
    fn overlay_window_state_persists_and_rejects_bad_bounds() {
        let root = std::env::temp_dir().join(format!("ttoverlay-window-test-{}", Uuid::new_v4()));
        {
            let recorder = Recorder::at_directory(root.clone()).unwrap();
            assert_eq!(
                recorder.overlay_window_state(),
                OverlayWindowState::default()
            );
            let saved = OverlayWindowState {
                bounds: Some([1500.0, 120.0, 360.0, 520.0]),
                open: true,
                locked: false,
            };
            recorder.save_overlay_window_state(saved.clone()).unwrap();
            assert_eq!(recorder.overlay_window_state(), saved);
            recorder.shutdown();
        }
        {
            let recorder = Recorder::at_directory(root.clone()).unwrap();
            assert_eq!(
                recorder.overlay_window_state().bounds,
                Some([1500.0, 120.0, 360.0, 520.0]),
                "position and size survive a restart"
            );
            assert!(recorder.overlay_window_state().open);
            // Tiny or non-finite sizes are dropped instead of restoring an unusable window.
            recorder
                .save_overlay_window_state(OverlayWindowState {
                    bounds: Some([10.0, 10.0, 5.0, 5.0]),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(recorder.overlay_window_state().bounds, None);
            recorder.shutdown();
        }
        {
            // A damaged saved value means a fresh start, not a startup failure.
            let settings = Settings::open(&root).unwrap();
            settings
                .connection()
                .execute(
                    "UPDATE config SET value = 'not json' WHERE key = 'overlay_window'",
                    [],
                )
                .unwrap();
        }
        {
            let recorder = Recorder::at_directory(root.clone()).unwrap();
            assert_eq!(
                recorder.overlay_window_state(),
                OverlayWindowState::default()
            );
            recorder.shutdown();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn data_dir_is_the_folder_the_recorder_uses() {
        let root = std::env::temp_dir().join(format!("ttoverlay-datadir-test-{}", Uuid::new_v4()));
        {
            let recorder = Recorder::at_directory(root.clone()).unwrap();
            assert_eq!(recorder.data_dir(), root.as_path());
            assert!(recorder.data_dir().join("settings.duckdb").is_file());
            recorder.shutdown();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn table_layout_persists_and_drops_bad_entries() {
        let root = std::env::temp_dir().join(format!("ttoverlay-layout-test-{}", Uuid::new_v4()));
        {
            let recorder = Recorder::at_directory(root.clone()).unwrap();
            assert!(recorder.table_layout().widths.is_empty());
            let mut layout = TableLayout::default();
            layout
                .widths
                .insert("timeline".into(), vec![160.0, 80.0, 260.0, 600.0, 90.0]);
            layout.widths.insert("users".into(), vec![10.0, f32::MAX]);
            layout.widths.insert("unknown".into(), vec![100.0]);
            layout.widths.insert("gifts".into(), vec![f32::NAN]);
            recorder.save_table_layout(layout).unwrap();
            let saved = recorder.table_layout();
            assert_eq!(
                saved.widths.get("timeline"),
                Some(&vec![160.0, 80.0, 260.0, 600.0, 90.0])
            );
            // Too-narrow/huge widths are clamped; unknown tables and NaN are dropped.
            assert_eq!(saved.widths.get("users"), Some(&vec![40.0, 4000.0]));
            assert!(!saved.widths.contains_key("unknown"));
            assert!(!saved.widths.contains_key("gifts"));
            recorder.shutdown();
        }
        {
            let recorder = Recorder::at_directory(root.clone()).unwrap();
            assert_eq!(
                recorder.table_layout().widths.get("timeline").map(Vec::len),
                Some(5),
                "widths survive a restart"
            );
            recorder.shutdown();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn theme_preference_defaults_to_system_and_persists_valid_choices() {
        let root = std::env::temp_dir().join(format!("ttoverlay-theme-test-{}", Uuid::new_v4()));
        {
            let recorder = Recorder::at_directory(root.clone()).unwrap();
            assert_eq!(recorder.theme_preference(), "system");
            assert!(recorder.save_theme_preference("invalid".into()).is_err());
            assert_eq!(recorder.theme_preference(), "system");
            recorder.save_theme_preference("dark".into()).unwrap();
            assert_eq!(recorder.theme_preference(), "dark");
            recorder.shutdown();
        }
        {
            let recorder = Recorder::at_directory(root.clone()).unwrap();
            assert_eq!(recorder.theme_preference(), "dark");
            recorder.save_theme_preference("light".into()).unwrap();
            recorder.save_theme_preference("system".into()).unwrap();
            recorder.shutdown();
        }
        {
            let recorder = Recorder::at_directory(root.clone()).unwrap();
            assert_eq!(recorder.theme_preference(), "system");
            recorder.shutdown();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn worker_shutdown_saves_username_without_a_live_connection() {
        let root = std::env::temp_dir().join(format!("ttoverlay-worker-test-{}", Uuid::new_v4()));
        let recorder = Recorder::at_directory(root.clone()).unwrap();
        recorder.start("@Offline_Test".into()).unwrap();
        recorder.stop().unwrap();
        recorder.shutdown();
        assert!(!recorder.snapshot().active);
        assert_eq!(recorder.snapshot().status, "Stopped");
        {
            let settings = Settings::open(&root).unwrap();
            assert_eq!(settings.last_username().unwrap(), "offline_test");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resuming_a_finished_session_continues_it_only_for_the_same_live() {
        let root = std::env::temp_dir().join(format!("ttoverlay-resume-test-{}", Uuid::new_v4()));
        let state = Arc::new(Mutex::new(Snapshot::default()));
        let (writer, thread) = Writer::start(root.clone(), state.clone()).unwrap();
        let chat = |text: &str| {
            event_record(&TikTokLiveEvent::Chat(WebcastChatMessage {
                comment: text.into(),
                ..Default::default()
            }))
            .unwrap()
        };
        // A recording that was stopped normally.
        writer.session("host", "live-1").unwrap();
        writer.event(chat("first")).unwrap();
        writer.finish("stopped").unwrap();
        let id = writer
            .dashboard(DashboardRequest::default())
            .unwrap()
            .sessions[0]
            .session_id
            .clone();

        // Resume it while the streamer is still in the same live: same session, recording again.
        writer.resume_session(&id).unwrap();
        writer.session("host", "live-1").unwrap();
        writer.event(chat("second")).unwrap();
        let data = writer.dashboard(DashboardRequest::default()).unwrap();
        assert_eq!(data.sessions.len(), 1, "no new session for the same live");
        assert_eq!(data.metrics.chats, 2);
        assert_eq!(data.sessions[0].status, "recording");
        writer.finish("stopped").unwrap();

        // Resume again, but the streamer has started a new live: that goes to a new session,
        // and the resumed one goes back to stopped without the new live's events.
        writer.resume_session(&id).unwrap();
        writer.session("host", "live-2").unwrap();
        writer.event(chat("other live")).unwrap();
        let data = writer.dashboard(DashboardRequest::default()).unwrap();
        assert_eq!(data.sessions.len(), 2);
        let old = data.sessions.iter().find(|s| s.session_id == id).unwrap();
        assert_eq!(old.status, "stopped");
        let old_chats = writer
            .dashboard(DashboardRequest {
                session_id: Some(id.clone()),
                ..Default::default()
            })
            .unwrap()
            .metrics
            .chats;
        assert_eq!(
            old_chats, 2,
            "the new live's chat is not in the resumed session"
        );
        writer.finish("stopped").unwrap();
        writer.shutdown();
        thread.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn stop_cancels_before_network_and_flushes_pending_rows() {
        let root = std::env::temp_dir().join(format!("ttoverlay-cancel-test-{}", Uuid::new_v4()));
        let state = Arc::new(Mutex::new(Snapshot::default()));
        let (writer, thread) = Writer::start(root.clone(), state.clone()).unwrap();
        let (live, _) = broadcast::channel(16);
        let (stop, mut cancelled) = watch::channel(0);
        stop.send_modify(|value| *value += 1);
        assert_eq!(
            capture_loop("offline-test", &writer, &live, &mut cancelled, &state)
                .await
                .unwrap(),
            "Stopped"
        );
        writer.session("offline-test", "test-room").unwrap();
        let event = TikTokLiveEvent::Chat(WebcastChatMessage {
            comment: "buffered before stop".into(),
            ..Default::default()
        });
        let mut display = live.subscribe();
        publish_record(&live, &writer, event_record(&event).unwrap()).unwrap();
        let live_event = display.try_recv().unwrap();
        assert_eq!(live_event.kind, "chat");
        assert!(live_event.text.contains("buffered before stop"));
        let analytics = writer.dashboard(DashboardRequest::default()).unwrap();
        assert!(analytics.selected.is_some());
        assert_eq!(analytics.metrics.chats, 1);
        let active_session = analytics.selected.unwrap().session_id;
        assert!(writer.delete_session(active_session.clone()).is_err());
        writer.finish("stopped").unwrap();
        assert_eq!(state.lock().unwrap().chats, 1);
        let finished = writer.dashboard(DashboardRequest::default()).unwrap();
        assert_eq!(finished.selected.unwrap().status, "stopped");
        writer.session("offline-test", "test-room").unwrap();
        let restarted = writer.dashboard(DashboardRequest::default()).unwrap();
        assert_eq!(restarted.sessions.len(), 2);
        writer.finish("live_ended").unwrap();
        writer.delete_session(active_session).unwrap();
        assert_eq!(
            writer
                .dashboard(DashboardRequest::default())
                .unwrap()
                .sessions
                .len(),
            1
        );
        writer.shutdown();
        thread.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Opt-in smoke check; never contacts TikTok during the normal test suite.
    #[test]
    #[ignore = "requires TTOVERLAY_SMOKE_USERNAME and a live TikTok stream"]
    fn live_recording_smoke() {
        let username =
            std::env::var("TTOVERLAY_SMOKE_USERNAME").expect("set TTOVERLAY_SMOKE_USERNAME");
        let root = std::env::temp_dir().join(format!("ttoverlay-live-smoke-{}", Uuid::new_v4()));
        let recorder = Recorder::at_directory(root.clone()).unwrap();
        let mut live = recorder.subscribe_live();
        recorder.start(username).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(35);
        while std::time::Instant::now() < deadline {
            let state = recorder.snapshot();
            if state.joins + state.chats + state.gifts + state.follows > 0 || !state.active {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let before_stop = recorder.snapshot();
        eprintln!(
            "Live connection before stop: status={}, error={:?}",
            before_stop.status, before_stop.error
        );
        let analytics = recorder.dashboard(DashboardRequest::default()).unwrap();
        let live_received = live.try_recv().is_ok();
        recorder.stop().unwrap();
        recorder.shutdown();
        let state = recorder.snapshot();
        eprintln!(
            "live smoke: status={}, joins={}, chats={}, gifts={}, follows={}, db={:?}, error={:?}",
            state.status,
            state.joins,
            state.chats,
            state.gifts,
            state.follows,
            state.database_path,
            state.error
        );
        assert!(!state.active);
        assert!(
            analytics.selected.is_some(),
            "No live session resolved before timeout: {:?}",
            state.error
        );
        assert!(
            live_received,
            "No live display events received before timeout"
        );
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(
            state.joins + state.chats + state.gifts + state.follows > 0,
            "No live data received"
        );
        let path = state.database_path.expect("session database");
        {
            let db = duckdb::Connection::open(&path).unwrap();
            let count: i64 = db.query_row("SELECT (SELECT count(*) FROM joins) + (SELECT count(*) FROM chats) + (SELECT count(*) FROM gifts) + (SELECT count(*) FROM follows)", [], |r| r.get(0)).unwrap();
            assert!(count > 0);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gift_streak_updates_have_distinct_keys() {
        let msg = WebcastGiftMessage {
            common: Some(CommonMessageData {
                msg_id: 7,
                ..Default::default()
            }),
            group_id: 9,
            repeat_count: 2,
            repeat_end: 0,
            ..Default::default()
        };
        let mut final_msg = msg.clone();
        final_msg.repeat_end = 1;
        let first = event_record(&TikTokLiveEvent::Gift(msg)).unwrap();
        let final_row = event_record(&TikTokLiveEvent::Gift(final_msg)).unwrap();
        assert_ne!(first.event_key, final_row.event_key);
        assert_eq!(final_row.diamond_total, None);
    }

    #[test]
    fn room_user_seq_updates_server_counts_and_sorted_rankings() {
        use piratetok_live_rs::structs::proto::{Contributor, Image, WebcastRoomUserSeqMessage};
        let user = UserIdentity {
            user_id: 42,
            nickname: "Viewer".into(),
            unique_id: "viewer".into(),
            avatar_thumb: Some(Image {
                url_list: vec![
                    "http://unsafe.example/avatar".into(),
                    "https://example.com/avatar.png".into(),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        let msg = WebcastRoomUserSeqMessage {
            viewer_count: 17,
            total_user: 200,
            anonymous: 3,
            popularity: 900,
            ranks_list: vec![
                Contributor {
                    rank: 2,
                    score: 20,
                    user: Some(user.clone()),
                    ..Default::default()
                },
                Contributor {
                    rank: 1,
                    score: 50,
                    user: Some(user),
                    ..Default::default()
                },
                Contributor {
                    rank: 3,
                    user: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut state = Snapshot {
            unique_viewers: 946,
            ..Default::default()
        };
        apply_room_audience(&mut state, &msg);
        assert_eq!(state.viewers, 17);
        assert_eq!(
            state.unique_viewers, 946,
            "server viewers do not overwrite unique join history"
        );
        assert_eq!(
            (
                state.room_total_viewers,
                state.anonymous_viewers,
                state.popularity
            ),
            (200, 3, 900)
        );
        assert_eq!(state.rankings.len(), 2);
        assert_eq!((state.rankings[0].rank, state.rankings[0].score), (1, 50));
        assert_eq!(
            state.rankings[0].avatar_url.as_deref(),
            Some("https://example.com/avatar.png")
        );
    }

    #[test]
    fn ranking_movement_is_kept_on_resend_and_only_changes_are_recorded() {
        use piratetok_live_rs::structs::proto::{Contributor, WebcastRoomUserSeqMessage};
        let entry = |rank: i64, id: i64, score: i64| Contributor {
            rank,
            score,
            user: Some(UserIdentity {
                user_id: id,
                nickname: format!("N{id}"),
                unique_id: format!("u{id}"),
                ..Default::default()
            }),
            ..Default::default()
        };
        let list = |entries: Vec<Contributor>| WebcastRoomUserSeqMessage {
            ranks_list: entries,
            ..Default::default()
        };
        let mut state = Snapshot::default();
        let first = apply_room_audience(&mut state, &list(vec![entry(1, 7, 100), entry(2, 8, 50)]));
        assert_eq!(first.map(|s| s.len()), Some(2), "first list is recorded");
        assert_eq!(state.rankings[0].previous_rank, None, "everyone is new");
        // 8 overtakes 7.
        let second =
            apply_room_audience(&mut state, &list(vec![entry(1, 8, 160), entry(2, 7, 100)]));
        assert!(second.is_some());
        assert_eq!(
            (
                state.rankings[0].user_id,
                state.rankings[0].previous_rank,
                state.rankings[0].score_change
            ),
            (8, Some(2), 110)
        );
        assert_eq!(state.rankings[1].previous_rank, Some(1));
        // The same list again: nothing recorded, the movement stays visible.
        let resent =
            apply_room_audience(&mut state, &list(vec![entry(1, 8, 160), entry(2, 7, 100)]));
        assert!(resent.is_none());
        assert_eq!(state.rankings[0].previous_rank, Some(2));
        assert_eq!(state.rankings[0].score_change, 110);
    }

    #[test]
    fn viewer_likes_are_recorded_and_room_totals_are_not() {
        use piratetok_live_rs::structs::proto::WebcastLikeMessage;
        let viewer = UserIdentity {
            user_id: 42,
            nickname: "Fan".into(),
            ..Default::default()
        };
        let batch = event_record(&TikTokLiveEvent::Like(WebcastLikeMessage {
            like_count: 12,
            total_like_count: 5000,
            user: Some(viewer.clone()),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(
            (batch.event_type, batch.like_count, batch.user_id),
            ("like", Some(12), Some(42))
        );
        assert_eq!(live_event(&batch).event_text, "liked ×12");
        let single = event_record(&TikTokLiveEvent::Like(WebcastLikeMessage {
            like_count: 0,
            user: Some(viewer),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(live_event(&single).event_text, "liked");
        // A total-only update (no viewer) isn't a row; the counter still uses its total.
        assert!(
            event_record(&TikTokLiveEvent::Like(WebcastLikeMessage {
                total_like_count: 5001,
                ..Default::default()
            }))
            .is_none()
        );
    }

    #[test]
    fn sticker_chats_keep_their_emotes() {
        use piratetok_live_rs::structs::proto::{
            EmoteData, EmoteDetails, Image, WebcastEmoteChatMessage,
        };
        let sticker = |pos: i32| EmoteData {
            place_in_comment: pos,
            emote: Some(EmoteDetails {
                emote_id: "1".into(),
                image: Some(Image {
                    url_list: vec!["https://cdn.example/sticker.webp".into()],
                    ..Default::default()
                }),
            }),
        };
        // A chat with text and a sticker after "hi".
        let chat = event_record(&TikTokLiveEvent::Chat(WebcastChatMessage {
            comment: "hi".into(),
            emotes: vec![sticker(2), sticker(99)],
            ..Default::default()
        }))
        .unwrap();
        let live = live_event(&chat);
        assert_eq!(live.emotes.len(), 2);
        assert_eq!(live.emotes[0].pos, 2);
        assert_eq!(
            live.emotes[1].pos, 2,
            "out-of-range positions go to the end"
        );
        assert_eq!(
            live.emotes[0].url.as_deref(),
            Some("https://cdn.example/sticker.webp")
        );
        // A sticker-only message is a chat now, not dropped.
        let only = event_record(&TikTokLiveEvent::EmoteChat(WebcastEmoteChatMessage {
            emote_list: vec![sticker(0)],
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(only.event_type, "chat");
        assert_eq!(only.comment.as_deref(), Some(""));
        assert_eq!(live_event(&only).emotes.len(), 1);
        // A plain chat stores no emotes at all.
        let plain = event_record(&TikTokLiveEvent::Chat(WebcastChatMessage {
            comment: "hello".into(),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(plain.emotes, None);
    }

    #[test]
    fn gift_names_are_kept_for_storage_and_live_alerts() {
        let gift = WebcastGiftMessage {
            gift_id: 5655,
            repeat_count: 2,
            gift_details: Some(piratetok_live_rs::structs::proto::GiftDetails {
                gift_name: "Rose".into(),
                diamond_count: 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        let record = event_record(&TikTokLiveEvent::Gift(gift)).unwrap();
        assert_eq!(record.gift_name.as_deref(), Some("Rose"));
        assert!(describe(&record).contains("Rose ×2"));
        assert_eq!(record.diamond_total, Some(2));
    }

    #[test]
    fn combo_updates_share_a_key_and_single_gifts_drop_times_one() {
        let rose = |repeat_count, repeat_end, group_id, msg_id| WebcastGiftMessage {
            common: Some(CommonMessageData {
                msg_id,
                ..Default::default()
            }),
            user: Some(UserIdentity {
                user_id: 42,
                ..Default::default()
            }),
            gift_id: 5655,
            group_id,
            repeat_count,
            repeat_end,
            gift_details: Some(piratetok_live_rs::structs::proto::GiftDetails {
                gift_name: "Rose".into(),
                gift_type: 1,
                diamond_count: 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        let live = |msg| live_event(&event_record(&TikTokLiveEvent::Gift(msg)).unwrap());
        // Three updates of one combo: same key, growing count, final only at the end.
        let first = live(rose(1, 0, 77, 1));
        let middle = live(rose(3, 0, 77, 2));
        let last = live(rose(5, 1, 77, 3));
        assert!(first.combo_key.is_some());
        assert_eq!(first.combo_key, middle.combo_key);
        assert_eq!(middle.combo_key, last.combo_key);
        assert_ne!(
            first.event_key, last.event_key,
            "every update is still stored"
        );
        assert_eq!((first.gift_count, last.gift_count), (1, 5));
        assert!(!first.gift_final && last.gift_final);
        // No "×1" and no "(streak)" in the text.
        assert_eq!(first.event_text, "sent Rose");
        assert_eq!(middle.event_text, "sent Rose ×3");
        assert_eq!(last.event_text, "sent Rose ×5");
        // A different combo of the same gift keeps its own row.
        assert_ne!(live(rose(1, 0, 78, 4)).combo_key, first.combo_key);
        // Chats carry no combo data.
        let chat = live_event(
            &event_record(&TikTokLiveEvent::Chat(WebcastChatMessage::default())).unwrap(),
        );
        assert_eq!(
            (chat.combo_key, chat.gift_count, chat.gift_final),
            (None, 0, false)
        );
    }
}

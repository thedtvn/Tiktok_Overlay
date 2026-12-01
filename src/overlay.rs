use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, IconName, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, AnyView, AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity,
    FollowMode, FontWeight, Hsla, InteractiveElement as _, IntoElement, ListAlignment,
    ListSizingBehavior, ListState, MouseButton, ObjectFit, ParentElement as _, Pixels, Render,
    ResizeEdge, StatefulInteractiveElement as _, StyleRefinement, Styled, StyledImage as _,
    Subscription, Task, Window, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions, div, hsla, img, list, point, prelude::FluentBuilder as _, px, size,
    transparent_black,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::recorder::{HistoryRequest, LiveEvent, Recorder, Snapshot};

/// A drag or resize fires bounds changes every frame; the position is written to the database
/// only once it has stayed put this long.
const BOUNDS_DEBOUNCE: Duration = Duration::from_millis(500);

/// `[x, y, width, height]` in logical pixels, the form the recorder stores.
pub fn bounds_array(b: Bounds<Pixels>) -> [f32; 4] {
    [
        f32::from(b.origin.x),
        f32::from(b.origin.y),
        f32::from(b.size.width),
        f32::from(b.size.height),
    ]
}

/// Window bounds to open the overlay with: the remembered ones, or `None` to center it.
pub fn saved_window_bounds(state: &crate::recorder::OverlayWindowState) -> Option<Bounds<Pixels>> {
    let [x, y, w, h] = state.clone().sanitized().bounds?;
    Some(Bounds {
        origin: point(px(x), px(y)),
        size: size(px(w), px(h)),
    })
}

/// Has the position been still long enough to save?
fn bounds_settled(changed_at: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(changed_at) >= BOUNDS_DEBOUNCE
}

pub const MAX_OVERLAY_EVENTS: usize = 100;
const TOP_RANKINGS_SHOWN: usize = 5;

/// How join messages behave in the overlay feed. Every join is still saved by the recorder and
/// still counts in the metrics; this only decides what the feed shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinMode {
    /// Joins stay in the feed like chat, gift and follow rows. No timer, no line limit.
    AlwaysShow,
    /// Each join shows for `join_duration_secs`, then disappears.
    #[default]
    TimeBased,
    /// At most `join_max_lines` joins are visible; a new join pushes out the oldest one.
    LineBased,
    /// Joins are not shown (follows are governed by `show_joins`, not by this).
    Disabled,
}

impl JoinMode {
    /// Dropdown order.
    pub const ALL: [JoinMode; 4] = [
        JoinMode::AlwaysShow,
        JoinMode::TimeBased,
        JoinMode::LineBased,
        JoinMode::Disabled,
    ];

    /// Dropdown label; `secs` / `lines` fill in the current slider values.
    pub fn label(self, secs: u32, lines: u32) -> String {
        match self {
            JoinMode::AlwaysShow => "Always show".to_string(),
            JoinMode::TimeBased => format!("Time based — show for {secs} seconds"),
            JoinMode::LineBased => format!("Line based — keep the last {lines} joins"),
            JoinMode::Disabled => "Disabled".to_string(),
        }
    }
}

/// Old settings files only had `join_auto_hide`. When `join_mode` is missing, `true` becomes
/// time based and `false` becomes always show (that was its exact behaviour: joins stayed in
/// the feed). Missing both leaves the default (time based).
fn migrate_legacy_join_mode(value: &mut serde_json::Value) {
    let Some(map) = value.as_object_mut() else {
        return;
    };
    if map.contains_key("join_mode") {
        return;
    }
    if let Some(auto_hide) = map.get("join_auto_hide").and_then(|v| v.as_bool()) {
        let mode = if auto_hide {
            JoinMode::TimeBased
        } else {
            JoinMode::AlwaysShow
        };
        if let Ok(v) = serde_json::to_value(mode) {
            map.insert("join_mode".into(), v);
        }
    }
}

// `remote = "Self"` makes serde generate inherent `serialize`/`deserialize` functions, which the
// two impls below wrap. That lets loading read the legacy `join_auto_hide` key (migration) while
// saving never writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub struct OverlaySettings {
    pub show_chat: bool,
    pub show_joins: bool,
    /// Gift rows in the feed.
    pub show_gifts: bool,
    /// The coin total (star icon) in the metrics bar. Independent of the gift rows, so gift
    /// notifications can stay on with the counter hidden.
    pub show_gift_counter: bool,
    /// The like total (heart icon) in the metrics bar.
    pub show_likes: bool,
    /// "Name liked ×12" rows in the feed. Off by default: likes arrive far more often than
    /// anything else and would push chat out of view.
    pub show_like_rows: bool,
    pub show_viewers: bool,
    pub click_through: bool,
    pub resizable: bool,
    pub always_on_top: bool,
    /// How long a join row stays visible on the overlay (seconds, 1..=60).
    pub join_duration_secs: u32,
    /// How join messages behave in the feed (see [`JoinMode`]).
    pub join_mode: JoinMode,
    /// Line based mode: most join rows visible at once (1..=20).
    pub join_max_lines: u32,
    /// Typography / avatar / spacing scale in percent (50..=200).
    pub scale_percent: u32,
    /// Neutral dark-gray background lightness, 0 = black .. 100 = lightest allowed (0..=100).
    pub background_brightness: u32,
    /// How opaque the background tint is, 0 = see-through .. 100 = solid (0..=100).
    pub background_opacity: u32,
    /// Blur the desktop behind the overlay (native Blurred window); the tint sits on top.
    pub background_blur: bool,
    /// Show "N unique joiners (M repeat)" next to the viewer count.
    pub show_unique_joiners: bool,
    /// Show the top contributors panel.
    pub show_rankings: bool,
}

impl Default for OverlaySettings {
    fn default() -> Self {
        Self {
            show_chat: true,
            show_joins: true,
            show_gifts: true,
            show_gift_counter: false,
            show_likes: true,
            show_like_rows: false,
            show_viewers: true,
            click_through: true,
            resizable: true,
            always_on_top: true,
            join_duration_secs: 5,
            join_mode: JoinMode::TimeBased,
            join_max_lines: 3,
            scale_percent: 100,
            background_brightness: 15,
            background_opacity: 55,
            background_blur: false,
            show_unique_joiners: false,
            show_rankings: false,
        }
    }
}

impl Serialize for OverlaySettings {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        OverlaySettings::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for OverlaySettings {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = serde_json::Value::deserialize(deserializer)?;
        migrate_legacy_join_mode(&mut value);
        OverlaySettings::deserialize(value).map_err(serde::de::Error::custom)
    }
}

impl OverlaySettings {
    pub const JOIN_SECS: std::ops::RangeInclusive<u32> = 1..=60;
    pub const JOIN_LINES: std::ops::RangeInclusive<u32> = 1..=20;
    pub const SCALE: std::ops::RangeInclusive<u32> = 50..=200;
    pub const BRIGHTNESS: std::ops::RangeInclusive<u32> = 0..=100;
    pub const OPACITY: std::ops::RangeInclusive<u32> = 0..=100;

    /// Keep every numeric value inside its supported range.
    pub fn clamped(mut self) -> Self {
        self.join_duration_secs = self
            .join_duration_secs
            .clamp(*Self::JOIN_SECS.start(), *Self::JOIN_SECS.end());
        self.join_max_lines = self
            .join_max_lines
            .clamp(*Self::JOIN_LINES.start(), *Self::JOIN_LINES.end());
        self.scale_percent = self
            .scale_percent
            .clamp(*Self::SCALE.start(), *Self::SCALE.end());
        self.background_brightness = self
            .background_brightness
            .clamp(*Self::BRIGHTNESS.start(), *Self::BRIGHTNESS.end());
        self.background_opacity = self
            .background_opacity
            .clamp(*Self::OPACITY.start(), *Self::OPACITY.end());
        self
    }

    /// Milliseconds a join stays visible: only in time based mode.
    pub fn join_ttl_ms(&self) -> Option<i64> {
        (self.join_mode == JoinMode::TimeBased).then(|| i64::from(self.join_duration_secs) * 1000)
    }

    /// Join limit for line based mode, `None` otherwise.
    pub fn join_line_limit(&self) -> Option<usize> {
        (self.join_mode == JoinMode::LineBased).then(|| self.join_max_lines as usize)
    }

    /// Older joins are loaded from history only when they are shown and don't expire by time.
    /// (An alert that times out must not reappear from history; disabled joins never show.)
    pub fn history_includes_joins(&self) -> bool {
        self.show_joins && matches!(self.join_mode, JoinMode::AlwaysShow | JoinMode::LineBased)
    }

    /// The metrics island (viewers, likes, coins) exists only when at least one of its
    /// counters is on. "Unique joiners" lives inside the viewer counter, so it can't keep
    /// the island alive alone; gift and like *rows* in the feed are separate switches.
    pub fn shows_metrics(&self) -> bool {
        self.show_viewers || self.show_likes || self.show_gift_counter
    }

    pub fn scale(&self) -> f32 {
        self.scale_percent
            .clamp(*Self::SCALE.start(), *Self::SCALE.end()) as f32
            / 100.0
    }

    /// Tint painted behind each panel: neutral gray whose lightness comes from
    /// *brightness* and whose alpha comes from *opacity* — independent of blur, which is the
    /// native window material behind it. Lightness is capped at 45% so white text keeps
    /// contrast even at maximum brightness.
    pub fn background_color(&self) -> Hsla {
        let b = self.background_brightness.min(100) as f32 / 100.0;
        let a = self.background_opacity.min(100) as f32 / 100.0;
        hsla(0.0, 0.0, b * 0.45, a)
    }
}

/// One floating "island": rounded with its own glass tint and no outline. Islands are separated
/// by transparent gaps, so the desktop/game shows between them. `overflow_hidden` clips whatever
/// is inside (e.g. feed rows) to the rounded rectangle, so all four corners stay rounded.
fn island(fill: Hsla, scale: f32) -> gpui_kit::Div {
    v_flex()
        .rounded(px(11.0 * scale))
        .bg(fill)
        .p(px(8.0 * scale))
        .overflow_hidden()
}

/// The overlay is always white-on-dark, independent of the application theme.
fn white(alpha: f32) -> Hsla {
    hsla(0.0, 0.0, 1.0, alpha)
}

/// The type icon for a row, already coloured. Chat uses the Lucide "message circle" from the full
/// bundled catalogue (`gpui_kit::assets::IconName`); the rest use the component icon set.
/// `Icon::new` accepts either, so both are returned as a ready-made `Icon`.
fn event_icon(kind: &str) -> Icon {
    match kind {
        "chat" => {
            Icon::new(LucideIcon::MessageCircle).text_color(hsla(152.0 / 360.0, 0.80, 0.62, 1.0))
        }
        "join" => Icon::new(IconName::User).text_color(hsla(205.0 / 360.0, 0.85, 0.68, 1.0)),
        "gift" => Icon::new(IconName::Star).text_color(hsla(42.0 / 360.0, 0.95, 0.62, 1.0)),
        "follow" => Icon::new(IconName::Heart).text_color(hsla(340.0 / 360.0, 0.85, 0.70, 1.0)),
        "like" => Icon::new(LucideIcon::ThumbsUp).text_color(hsla(350.0 / 360.0, 0.90, 0.66, 1.0)),
        _ => Icon::new(IconName::Info).text_color(white(0.7)),
    }
}

/// Circular avatar. Loads the URL through GPUI's asset/HTTP pipeline (async, cached);
/// shows a silhouette while loading, on failure, or when there is no URL.
fn avatar(url: Option<&str>, diameter: f32) -> AnyElement {
    let silhouette = move || -> AnyElement {
        div()
            .size(px(diameter))
            .flex_shrink_0()
            .rounded_full()
            .bg(white(0.16))
            .flex()
            .items_center()
            .justify_center()
            .child(
                Icon::new(IconName::User)
                    .size(px(diameter * 0.6))
                    .text_color(white(0.8)),
            )
            .into_any_element()
    };
    match url {
        Some(u) if u.starts_with("https://") => img(u.to_string())
            .size(px(diameter))
            .flex_shrink_0()
            .rounded_full()
            .object_fit(ObjectFit::Cover)
            .with_fallback(silhouette)
            .with_loading(silhouette)
            .into_any_element(),
        _ => silhouette(),
    }
}

fn display_name(nickname: &str, username: &str) -> String {
    if !nickname.is_empty() {
        nickname.to_string()
    } else if !username.is_empty() {
        username.to_string()
    } else {
        "Unknown viewer".to_string()
    }
}

/// One identity block: **[Name]** ([@username]) — shared by feed rows and rankings.
fn identity(
    id: (&'static str, usize),
    nickname: &str,
    username: &str,
    scale: f32,
) -> impl IntoElement {
    let name = display_name(nickname, username);
    let show_user = !username.is_empty() && !nickname.is_empty();
    // Single line. When space runs out the username gives way first (its shrink weight is
    // far higher, so it collapses to nothing) and only then does the name get an ellipsis.
    // The hover tooltip on the whole block always has the full name and username.
    h_flex()
        .id(id)
        .gap(px(4.0 * scale))
        .items_center()
        .min_w_0()
        .max_w_full()
        .tooltip(identity_tooltip(nickname, username))
        .child(
            div()
                .min_w_0()
                .flex_shrink(1.0)
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(12.0 * scale))
                .font_weight(FontWeight::BOLD)
                .text_color(white(1.0))
                .child(name),
        )
        .when(show_user, |this| {
            this.child(
                div()
                    .min_w_0()
                    .flex_shrink(1000.0)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(11.0 * scale))
                    .text_color(white(0.7))
                    .child(format!("({username})")),
            )
        })
}

/// Text shown when hovering an identity: the full display name plus `@username`.
fn tooltip_text(nickname: &str, username: &str) -> String {
    let name = display_name(nickname, username);
    let handle = username.trim().trim_start_matches('@');
    if handle.is_empty() || name == handle {
        name
    } else {
        format!("{name} (@{handle})")
    }
}

/// Builder for GPUI Kit's tooltip, used on both the avatar and the identity so hovering
/// either one shows the same text.
fn identity_tooltip(
    nickname: &str,
    username: &str,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = tooltip_text(nickname, username);
    move |window, cx| Tooltip::new(text.clone()).build(window, cx)
}

/// Avatar with the same hover tooltip as the identity next to it.
fn avatar_with_tooltip(
    id: (&'static str, usize),
    url: Option<&str>,
    diameter: f32,
    nickname: &str,
    username: &str,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .tooltip(identity_tooltip(nickname, username))
        .child(avatar(url, diameter))
}

/// How a contributor moved since the list before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Movement {
    /// Moved up this many places (a smaller rank number is better).
    Up(i64),
    /// Moved down this many places.
    Down(i64),
    /// Not in the list before.
    New,
    /// Same place.
    Same,
}

/// Compare the rank now with the rank in the list before (`None` = was not in it).
pub fn movement(rank: i64, previous: Option<i64>) -> Movement {
    match previous {
        None => Movement::New,
        Some(p) if p > rank => Movement::Up(p - rank),
        Some(p) if p < rank => Movement::Down(rank - p),
        Some(_) => Movement::Same,
    }
}

impl Movement {
    /// The marker beside a rank: `▲3`, `▼2`, `NEW`, or nothing when unchanged.
    pub fn marker(self) -> String {
        match self {
            Movement::Up(n) => format!("▲{n}"),
            Movement::Down(n) => format!("▼{n}"),
            Movement::New => "NEW".to_string(),
            Movement::Same => String::new(),
        }
    }
}

/// `+150` for points gained since the list before; nothing for no change or a loss (a score does
/// not normally drop, and "-" noise next to every name is not useful).
pub fn points_gained(score_change: i64) -> String {
    if score_change > 0 {
        format!("+{score_change}")
    } else {
        String::new()
    }
}

/// Marker colours: green up, red down, blue for new. Readable on the overlay's dark glass.
fn movement_color(m: Movement) -> Hsla {
    match m {
        Movement::Up(_) => hsla(142.0 / 360.0, 0.70, 0.60, 1.0),
        Movement::Down(_) => hsla(0.0, 0.80, 0.66, 1.0),
        Movement::New => hsla(205.0 / 360.0, 0.85, 0.68, 1.0),
        Movement::Same => white(0.0),
    }
}

/// One thing in a chat message line: a word, or an image. Splitting text into words (rather
/// than one big text block) lets images sit between them in a wrapping row.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Inline {
    /// A run of text without spaces (the space is added by the row's gap).
    Word(String),
    /// A TikTok emoji picture, by its code (`laughcry`): small, at text height.
    Emoji(&'static str),
    /// A sticker sent with the message: bigger.
    Sticker(String),
    /// A sticker TikTok sent no image for.
    Missing,
}

/// Turn a chat message into the items its row shows, in order. Words are split on whitespace;
/// `[code]` shortcodes become emoji images where an embedded picture exists (and Unicode text
/// where it does not); stickers keep their place. An empty result means there is nothing to show.
fn inline_items(text: &str, emotes: &[crate::emoji::InlineEmote]) -> Vec<Inline> {
    use crate::emoji::Piece;
    let mut out = Vec::new();
    for piece in crate::emoji::pieces(text, emotes) {
        match piece {
            Piece::Text(t) => out.extend(t.split_whitespace().map(|w| Inline::Word(w.to_string()))),
            Piece::Svg(code) => out.push(Inline::Emoji(code)),
            Piece::Remote(url) => out.push(Inline::Sticker(url)),
            Piece::Missing => out.push(Inline::Missing),
        }
    }
    out
}

/// A chat message with nothing in it (no words, no pictures) has no message line at all: the row
/// shows only the name, never an empty gap under it. `text` / `emotes` are the raw message, so
/// the backend's own notion of "blank" decides; the parsed items must agree with it.
fn has_message(text: &str, emotes: &[crate::emoji::InlineEmote], items: &[Inline]) -> bool {
    !crate::emoji::is_blank(text, emotes) && !items.is_empty()
}

/// The message line of a chat row: words and pictures in one wrapping row. Pictures are about
/// the text's line height, stickers 1.5× that. A word longer than the row still breaks (each
/// word is its own wrapping text block).
fn message_line(items: Vec<Inline>, scale: f32) -> gpui_kit::AnyElement {
    let text_px = 12.0 * scale;
    let line = 16.0 * scale;
    h_flex()
        .w_full()
        .min_w_0()
        .flex_wrap()
        .items_center()
        .gap_x(px(3.0 * scale))
        .gap_y(px(1.0 * scale))
        .text_size(px(text_px))
        .text_color(white(0.92))
        .children(items.into_iter().map(|item| {
            match item {
                Inline::Word(w) => div()
                    .min_w_0()
                    .max_w_full()
                    .whitespace_normal()
                    .child(w)
                    .into_any_element(),
                Inline::Emoji(code) => match crate::emoji::svg_image(code) {
                    Some(image) => img(image)
                        .size(px(line))
                        .flex_shrink_0()
                        .object_fit(ObjectFit::Contain)
                        .into_any_element(),
                    None => placeholder_glyph(line),
                },
                Inline::Sticker(url) => {
                    let size = line * 1.5;
                    if url.starts_with("https://") {
                        img(url)
                            .size(px(size))
                            .flex_shrink_0()
                            .object_fit(ObjectFit::Contain)
                            .with_fallback(move || placeholder_glyph(size))
                            .into_any_element()
                    } else {
                        placeholder_glyph(size)
                    }
                }
                Inline::Missing => placeholder_glyph(line),
            }
        }))
        .into_any_element()
}

/// A small box with a question mark, for a picture that cannot be shown.
fn placeholder_glyph(size: f32) -> gpui_kit::AnyElement {
    div()
        .flex_shrink_0()
        .w(px(size))
        .h(px(size))
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .bg(white(0.12))
        .text_size(px(size * 0.7))
        .text_color(white(0.6))
        .child("?")
        .into_any_element()
}

/// Row layout for the text beside the avatar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowLayout {
    /// Name and event on one line (joins, follows, gifts: short, fixed text).
    Inline,
    /// Name on its own line, the message below it, wrapping as many lines as it needs.
    Stacked,
}

/// Chat messages are free text of any length, so they always go under the name: putting
/// them beside it left a sliver of width and the end of the message was cut off.
fn row_layout(kind: &str) -> RowLayout {
    if kind == "chat" {
        RowLayout::Stacked
    } else {
        RowLayout::Inline
    }
}

/// `[Type icon] [Avatar] **Name** (username) Event`, or for chat
/// `[Type icon] [Avatar] **Name** (username)` with the message wrapped underneath.
///
/// Icon and avatar keep their own fixed column; the identity and event text flow in the
/// column beside them, so a long message wraps *indented* after the avatar rather than
/// dropping back under the icon.
fn event_row(ev: &LiveEvent, scale: f32, ix: usize) -> impl IntoElement {
    let icon = event_icon(&ev.kind);
    let detail = if ev.event_text.is_empty() {
        ev.text.clone()
    } else {
        ev.event_text.clone()
    };
    let line = 22.0 * scale;
    // Chat only: the message as words + pictures. Computed once per row.
    let items = if ev.kind == "chat" {
        inline_items(&detail, &ev.emotes)
    } else {
        Vec::new()
    };
    h_flex()
        .id(("overlay-ev", ix))
        // The list lays each row out on its own with the feed's width as *available* space;
        // without `w_full` the row sizes to its content (one long line), so the text column
        // never gets a width to wrap at and a long message ran off the right edge.
        .w_full()
        .flex_shrink_0()
        .py(px(2.0 * scale))
        .gap(px(6.0 * scale))
        .items_start()
        .child(
            div()
                .flex_shrink_0()
                .h(px(line))
                .flex()
                .items_center()
                .child(icon.size(px(14.0 * scale))),
        )
        .child(avatar_with_tooltip(
            ("overlay-ev-avatar", ix),
            ev.avatar_url.as_deref(),
            line,
            &ev.nickname,
            &ev.username,
        ))
        .child(match row_layout(&ev.kind) {
            // Stacked: the message gets the column's full width and wraps line by line.
            // `w_full` + `min_w_0` give the text a definite width to wrap at; GPUI's wrapper
            // also splits a single word longer than that width, so links and emoji runs break
            // instead of running past the edge.
            RowLayout::Stacked => v_flex()
                .flex_1()
                .min_w_0()
                .min_h(px(line))
                .justify_center()
                .gap(px(1.0 * scale))
                .child(identity(
                    ("overlay-ev-name", ix),
                    &ev.nickname,
                    &ev.username,
                    scale,
                ))
                // Words and pictures in one wrapping line. A sticker-only message shows just its
                // stickers; a message with nothing in it shows no line at all.
                .when(has_message(&detail, &ev.emotes, &items), |v| {
                    v.child(message_line(items, scale))
                })
                .into_any_element(),
            RowLayout::Inline => h_flex()
                .flex_1()
                .min_w_0()
                .min_h(px(line))
                .flex_wrap()
                .items_center()
                .gap_x(px(6.0 * scale))
                .gap_y(px(1.0 * scale))
                .child(identity(
                    ("overlay-ev-name", ix),
                    &ev.nickname,
                    &ev.username,
                    scale,
                ))
                .child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .whitespace_normal()
                        .text_size(px(12.0 * scale))
                        .text_color(white(0.92))
                        .child(detail),
                )
                .into_any_element(),
        })
}

/// Rows kept when the user is following the live tail.
const LIVE_TAIL_ROWS: usize = MAX_OVERLAY_EVENTS;
/// Hard cap on rows held in memory, live + history.
const HARD_CAP_ROWS: usize = 1000;
/// Rows requested per history page.
const HISTORY_PAGE: u32 = 50;
/// Load older rows when the first visible row is within this many rows of the top.
const LOAD_THRESHOLD: usize = 5;
/// Keep at most this many rows above the viewport once the user scrolls down.
const ROWS_ABOVE_VIEWPORT: usize = 100;

/// A viewer's likes less than this far apart are one combo: one row whose count grows and
/// moves to the bottom ("liked ×5" → "liked ×12"), instead of a row per batch.
const LIKE_COMBO_MS: i64 = 30_000;

/// The like row of the same viewer that `ev` continues, if any (newest first).
fn like_combo_target(rows: &[LiveEvent], ev: &LiveEvent) -> Option<usize> {
    if ev.kind != "like" {
        return None;
    }
    let user = ev.user_id?;
    rows.iter().rposition(|r| {
        r.kind == "like"
            && r.user_id == Some(user)
            && (ev.received_at_ms - r.received_at_ms).abs() <= LIKE_COMBO_MS
    })
}

/// Folds the earlier row of a like combo into `ev`: counts add up and the combo keeps its
/// start time; the text shows the new total.
fn merge_like(ev: &mut LiveEvent, earlier: &LiveEvent) {
    ev.gift_count = earlier.gift_count.saturating_add(ev.gift_count.max(1));
    ev.combo_start_ms = if earlier.combo_start_ms > 0 {
        earlier.combo_start_ms
    } else {
        earlier.received_at_ms
    };
    let label = crate::recorder::like_label(Some(ev.gift_count.min(i32::MAX as u32) as i32));
    ev.text = format!("{} {label}", ev.nickname);
    ev.event_text = label;
}

/// The same combo rule over a history page (oldest → newest): each viewer's like combo
/// becomes one row at the position of its newest like.
fn collapse_like_combos(page: Vec<LiveEvent>) -> Vec<LiveEvent> {
    let mut out: Vec<LiveEvent> = Vec::with_capacity(page.len());
    for mut ev in page {
        if let Some(ix) = like_combo_target(&out, &ev) {
            let earlier = out.remove(ix);
            merge_like(&mut ev, &earlier);
        } else if ev.kind == "like" {
            ev.combo_start_ms = ev.received_at_ms;
        }
        out.push(ev);
    }
    out
}

/// Whether a live/history row of this kind is shown under the current settings.
fn kind_allowed(kind: &str, s: &OverlaySettings) -> bool {
    match kind {
        "chat" => s.show_chat,
        // Disabled hides joins only; follows stay governed by `show_joins`.
        "join" => s.show_joins && s.join_mode != JoinMode::Disabled,
        "follow" => s.show_joins,
        "gift" => s.show_gifts,
        "like" => s.show_like_rows,
        _ => true,
    }
}

/// The rows the feed holds, oldest first: `history_len` older rows loaded from the database,
/// then the live rows. It knows nothing about the window, so every rule (dedupe, caps, what to
/// unload, when to page) is a plain function of this struct and is tested directly.
///
/// `rows` is shared (`Rc<RefCell>`) because the list's row closure is `'static` and cannot read
/// the view while the view is being rendered.
#[derive(Default)]
struct Feed {
    rows: Rc<RefCell<Vec<LiveEvent>>>,
    history_len: usize,
    /// Bumped on every reset; a history page requested for an older view is dropped.
    generation: u64,
    loading: bool,
    /// The last page came back empty (or failed): don't ask again until something changes.
    exhausted: bool,
    /// Oldest row of the last history page as it came from the database, before any filtering.
    /// The next request pages from here, so rows the join limit dropped aren't fetched again.
    floor: Option<(i64, String)>,
}

/// What `Feed::push_live` did, so the list can mirror it.
#[derive(Debug, PartialEq, Eq)]
enum PushOutcome {
    /// Already held (same stored key): nothing changed.
    Duplicate,
    /// Appended at the bottom.
    Added,
    /// A combo update: the older row at this index was removed and the new one appended.
    Moved(usize),
}

/// The thin edit outline around the whole overlay exists only while it is unlocked. Locked mode
/// draws no border, outline or ring anywhere (islands never have one).
fn shows_edit_outline(locked: bool) -> bool {
    !locked
}

/// Whether a row survives time expiry: only join rows expire, and only when `ttl_ms` is set.
fn survives_expiry(ev: &LiveEvent, now_ms: i64, ttl_ms: Option<i64>) -> bool {
    match ttl_ms {
        Some(keep) if ev.kind == "join" => now_ms - ev.received_at_ms < keep,
        _ => true,
    }
}

/// Indices of the oldest join rows that exceed `max` visible joins, highest index first.
/// Only join rows count; chat, gift and follow rows are never selected.
fn joins_over_limit(rows: &[LiveEvent], max: usize) -> Vec<usize> {
    let joins: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.kind == "join")
        .map(|(i, _)| i)
        .collect();
    let excess = joins.len().saturating_sub(max);
    let mut gone: Vec<usize> = joins.into_iter().take(excess).collect();
    gone.reverse();
    gone
}

impl Feed {
    fn len(&self) -> usize {
        self.rows.borrow().len()
    }

    /// A live row arrived. A row already held (same stored key) is ignored, so something that is
    /// in both the live tail and a loaded history page shows once.
    ///
    /// Gift combos: an update whose `combo_key` matches a row already held replaces it. The old
    /// row is removed and the new one goes to the bottom, so one combo is one row whose count
    /// grows and moves down while the combo continues. Different combos (even of the same
    /// gift) have different keys and stay separate rows. This also applies to a combo whose
    /// earlier row came from loaded history.
    fn push_live(&mut self, mut ev: LiveEvent) -> PushOutcome {
        let mut rows = self.rows.borrow_mut();
        if !ev.event_key.is_empty() && rows.iter().any(|r| r.event_key == ev.event_key) {
            return PushOutcome::Duplicate;
        }
        let mut removed = None;
        if let Some(combo) = ev.combo_key.as_deref() {
            if let Some(ix) = rows
                .iter()
                .position(|r| r.combo_key.as_deref() == Some(combo))
            {
                rows.remove(ix);
                if ix < self.history_len {
                    self.history_len -= 1;
                }
                removed = Some(ix);
            }
        } else if let Some(ix) = like_combo_target(&rows, &ev) {
            // A like combo: the viewer's earlier like row goes, its count carries over.
            let earlier = rows.remove(ix);
            if ix < self.history_len {
                self.history_len -= 1;
            }
            merge_like(&mut ev, &earlier);
            removed = Some(ix);
        } else if ev.kind == "like" {
            ev.combo_start_ms = ev.received_at_ms;
        }
        rows.push(ev);
        match removed {
            Some(ix) => PushOutcome::Moved(ix),
            None => PushOutcome::Added,
        }
    }

    /// Cursor for the next history request: the oldest held row that has a stored key.
    fn cursor(&self) -> Option<(i64, String)> {
        if let Some(floor) = &self.floor {
            return Some(floor.clone());
        }
        self.rows
            .borrow()
            .iter()
            .find(|r| !r.event_key.is_empty())
            .map(|r| (r.received_at_ms, r.event_key.clone()))
    }

    /// Prepend a history page (oldest ? newest), skipping rows already held. Returns how many
    /// rows were added; an empty result marks the history as exhausted.
    fn prepend(&mut self, page: Vec<LiveEvent>) -> usize {
        let previous = self.cursor();
        let floor = page
            .iter()
            .find(|p| !p.event_key.is_empty())
            .map(|p| (p.received_at_ms, p.event_key.clone()));
        // An empty page, or one that doesn't move the cursor, means there is nothing older.
        if floor.is_none() || floor == previous {
            self.exhausted = true;
        } else {
            self.floor = floor;
        }
        let mut rows = self.rows.borrow_mut();
        let mut page = collapse_like_combos(page);
        page.retain(|p| {
            let held_key =
                !p.event_key.is_empty() && rows.iter().any(|r| r.event_key == p.event_key);
            // A held live row of the same combo is newer than this history row: skip the stale one.
            let held_combo =
                p.combo_key.is_some() && rows.iter().any(|r| r.combo_key == p.combo_key);
            // Likes that belong to a like combo row already held (the same viewer, inside or
            // just before its span) are part of that row, not rows of their own.
            let held_like_combo = p.kind == "like"
                && rows.iter().any(|r| {
                    r.kind == "like"
                        && r.user_id == p.user_id
                        && p.received_at_ms <= r.received_at_ms
                        && p.received_at_ms + LIKE_COMBO_MS >= r.combo_start_ms
                });
            !held_key && !held_combo && !held_like_combo
        });
        let added = page.len();
        if added == 0 {
            return 0;
        }
        page.append(&mut rows);
        *rows = page;
        self.history_len += added;
        added
    }

    /// Drop every loaded history row, keeping only live rows. Returns how many were removed.
    fn drop_history(&mut self) -> usize {
        let n = self.history_len;
        self.rows.borrow_mut().drain(0..n);
        self.history_len = 0;
        self.generation = self.generation.wrapping_add(1);
        self.loading = false;
        self.exhausted = false;
        self.floor = None;
        n
    }

    /// Keep only the newest `LIVE_TAIL_ROWS` live rows (history must already be dropped).
    /// Returns how many were removed from the front.
    fn trim_live(&mut self) -> usize {
        let mut rows = self.rows.borrow_mut();
        let excess = rows.len().saturating_sub(LIVE_TAIL_ROWS);
        rows.drain(0..excess);
        self.history_len = self.history_len.saturating_sub(excess);
        self.floor = None;
        excess
    }

    /// Enforce the hard memory cap by dropping the oldest rows. Returns how many were removed.
    fn enforce_cap(&mut self) -> usize {
        let mut rows = self.rows.borrow_mut();
        let excess = rows.len().saturating_sub(HARD_CAP_ROWS);
        rows.drain(0..excess);
        self.history_len = self.history_len.saturating_sub(excess);
        if excess > 0 {
            self.floor = None;
        }
        excess
    }

    /// While the user is scrolled down, rows far above the viewport are dropped; they reload if
    /// the user scrolls back up. `first_visible` is the index of the first visible row.
    /// Returns how many rows were removed from the front.
    fn unload_above(&mut self, first_visible: usize) -> usize {
        let n = first_visible.saturating_sub(ROWS_ABOVE_VIEWPORT);
        if n == 0 {
            return 0;
        }
        self.rows.borrow_mut().drain(0..n);
        self.history_len = self.history_len.saturating_sub(n);
        self.exhausted = false; // there is older history above again
        self.floor = None; // page from the new oldest row
        n
    }

    /// Remove the oldest join rows beyond `max`. Returns removed indices, highest first.
    fn limit_joins(&mut self, max: usize) -> Vec<usize> {
        let gone = joins_over_limit(&self.rows.borrow(), max);
        let mut rows = self.rows.borrow_mut();
        for &i in &gone {
            rows.remove(i);
            if i < self.history_len {
                self.history_len -= 1;
            }
        }
        gone
    }

    /// Remove rows for which `keep` is false. Returns the removed indices, highest first, so the
    /// caller can mirror each removal in the list.
    fn remove_where(&mut self, keep: impl Fn(&LiveEvent) -> bool) -> Vec<usize> {
        let mut rows = self.rows.borrow_mut();
        let mut gone: Vec<usize> = (0..rows.len()).filter(|&i| !keep(&rows[i])).collect();
        gone.reverse();
        for &i in &gone {
            rows.remove(i);
            if i < self.history_len {
                self.history_len -= 1;
            }
        }
        gone
    }

    /// Should a history page be requested now?
    fn wants_older(&self, first_visible: usize) -> bool {
        !self.loading
            && !self.exhausted
            && first_visible <= LOAD_THRESHOLD
            && self.cursor().is_some()
    }
}

pub struct OverlayView {
    recorder: Recorder,
    settings: OverlaySettings,
    locked: bool,
    snapshot: Snapshot,
    feed: Feed,
    list_state: ListState,
    /// Live rows that arrived while the user was scrolled up.
    unseen_while_scrolled: usize,
    history_error: Option<String>,
    lagged: bool,
    /// Latest window bounds seen, and when they last changed (for the debounced save).
    last_bounds: Option<[f32; 4]>,
    bounds_changed_at: Option<std::time::Instant>,
    _bounds_sub: Option<Subscription>,
    _quit_sub: Option<Subscription>,
    _poll_task: Task<()>,
}

impl OverlayView {
    pub fn new(recorder: Recorder, locked: bool, cx: &mut Context<Self>) -> Self {
        let settings = recorder.overlay_settings().clamped();
        let snapshot = recorder.snapshot();
        let mut rx = recorder.subscribe_live();

        // Bottom-aligned list that follows the newest row until the user scrolls up.
        let list_state = ListState::new(0, ListAlignment::Bottom, px(400.));
        list_state.set_follow_mode(FollowMode::Tail);
        let weak = cx.weak_entity();
        list_state.set_scroll_handler(move |event, _window, app| {
            let first_visible = event.visible_range.start;
            let following = event.is_following_tail;
            let weak = weak.clone();
            // The list calls this while its own state is mutably borrowed, and `on_scroll`
            // splices that same state. Defer to the end of the current effect cycle so the
            // borrow is released first (otherwise the first scroll would panic).
            app.defer(move |app| {
                let _ = weak.update(app, |view, cx| view.on_scroll(first_visible, following, cx));
            });
        });

        // ~16ms drains live events; every ~100ms refreshes counters and expires joins.
        let poll_task = cx.spawn(async move |this, cx| {
            let mut tick_counter: u32 = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                tick_counter = tick_counter.wrapping_add(1);

                // Receive up to 200 items per tick to prevent blocking the frame
                let mut new_events = Vec::new();
                let mut is_lagged = false;
                for _ in 0..200 {
                    match rx.try_recv() {
                        Ok(event) => new_events.push(event),
                        Err(broadcast::error::TryRecvError::Empty) => break,
                        Err(broadcast::error::TryRecvError::Lagged(_)) => {
                            is_lagged = true;
                            break;
                        }
                        Err(broadcast::error::TryRecvError::Closed) => break,
                    }
                }

                let refresh_counters = tick_counter % 6 == 0; // ~100ms
                if !new_events.is_empty() || is_lagged || refresh_counters {
                    let result = this.update(cx, |view, cx| {
                        if is_lagged {
                            view.lagged = true;
                        }
                        view.ingest(new_events);
                        if refresh_counters {
                            view.snapshot = view.recorder.snapshot();
                            view.expire_joins();
                            view.flush_bounds_if_settled(cx);
                        }
                        cx.notify();
                    });
                    if result.is_err() {
                        break;
                    }
                }
            }
        });

        Self {
            recorder,
            settings,
            locked,
            snapshot,
            feed: Feed::default(),
            list_state,
            unseen_while_scrolled: 0,
            history_error: None,
            lagged: false,
            last_bounds: None,
            bounds_changed_at: None,
            _bounds_sub: None,
            _quit_sub: None,
            _poll_task: poll_task,
        }
    }

    /// Start remembering where the overlay is. Called once, right after the window exists.
    fn start_bounds_tracking(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.last_bounds = Some(bounds_array(window.bounds()));
        // GPUI calls this on every move/resize, so no polling is needed to notice a change.
        self._bounds_sub = Some(cx.observe_window_bounds(window, |this, window, _cx| {
            this.last_bounds = Some(bounds_array(window.bounds()));
            this.bounds_changed_at = Some(std::time::Instant::now());
        }));
        // Best effort on quit: the position is saved even if the last move was just now.
        self._quit_sub = Some(cx.on_app_quit(|this, cx| {
            let task = this.save_bounds_task(cx);
            async move {
                if let Some(task) = task {
                    task.await;
                }
            }
        }));
    }

    /// Where the overlay last was, for the final save when the toolbar closes it.
    pub fn last_bounds(&self) -> Option<[f32; 4]> {
        self.last_bounds
    }

    /// Write the current bounds (with open/locked) on the background executor.
    fn save_bounds_task(&self, cx: &mut Context<Self>) -> Option<Task<()>> {
        let bounds = self.last_bounds?;
        let mut state = self.recorder.overlay_window_state();
        state.bounds = Some(bounds);
        state.open = true;
        state.locked = self.locked;
        let recorder = self.recorder.clone();
        // save_overlay_window_state waits for the database writer: never on the UI thread.
        Some(cx.background_executor().spawn(async move {
            let _ = recorder.save_overlay_window_state(state);
        }))
    }

    /// Save the position once it has stopped changing for `BOUNDS_DEBOUNCE`.
    fn flush_bounds_if_settled(&mut self, cx: &mut Context<Self>) {
        let Some(changed_at) = self.bounds_changed_at else {
            return;
        };
        if !bounds_settled(changed_at, std::time::Instant::now()) {
            return;
        }
        self.bounds_changed_at = None;
        if let Some(task) = self.save_bounds_task(cx) {
            task.detach();
        }
    }

    /// Add live rows, mirroring each change in the list so its scroll anchor stays correct.
    fn ingest(&mut self, events: Vec<LiveEvent>) {
        let following = self.list_state.is_following_tail();
        let mut added = 0;
        let mut changed = false;
        for ev in events {
            if !kind_allowed(&ev.kind, &self.settings) {
                continue;
            }
            match self.feed.push_live(ev) {
                PushOutcome::Duplicate => {}
                PushOutcome::Added => {
                    let at = self.feed.len() - 1;
                    self.list_state.splice(at..at, 1);
                    added += 1;
                    changed = true;
                }
                PushOutcome::Moved(old_ix) => {
                    // Drop the old combo row, then append the updated one at the bottom. This is
                    // an update of something already seen, so it isn't counted as a new message.
                    self.list_state.splice(old_ix..old_ix + 1, 0);
                    let at = self.feed.len() - 1;
                    self.list_state.splice(at..at, 1);
                    changed = true;
                }
            }
        }
        if !changed {
            return;
        }
        // Line based: a new join pushes out the oldest visible one.
        self.apply_join_limit();
        if following {
            // At the bottom: history is gone and only the newest live rows are kept.
            let dropped = self.feed.drop_history();
            if dropped > 0 {
                self.list_state.splice(0..dropped, 0);
            }
            let trimmed = self.feed.trim_live();
            if trimmed > 0 {
                self.list_state.splice(0..trimmed, 0);
            }
            self.unseen_while_scrolled = 0;
        } else {
            self.unseen_while_scrolled += added;
            let cut = self.feed.enforce_cap();
            if cut > 0 {
                self.list_state.splice(0..cut, 0);
            }
        }
    }

    /// Time based mode: drop joins older than the configured duration (the DB keeps every join).
    /// In every other mode joins are not removed by time.
    fn expire_joins(&mut self) {
        let Some(keep_ms) = self.settings.join_ttl_ms() else {
            return;
        };
        let now = crate::storage::now_ms();
        let gone = self
            .feed
            .remove_where(|ev| survives_expiry(ev, now, Some(keep_ms)));
        for ix in gone {
            self.list_state.splice(ix..ix + 1, 0);
        }
    }

    /// Line based mode: keep only the newest `join_max_lines` join rows.
    fn apply_join_limit(&mut self) {
        let Some(max) = self.settings.join_line_limit() else {
            return;
        };
        for ix in self.feed.limit_joins(max) {
            self.list_state.splice(ix..ix + 1, 0);
        }
    }

    /// Called by the list when the user scrolls: pages history in at the top, unloads rows far
    /// above the viewport, and re-engages following when the user is back at the bottom.
    fn on_scroll(&mut self, first_visible: usize, following: bool, cx: &mut Context<Self>) {
        if following {
            self.unseen_while_scrolled = 0;
            let dropped = self.feed.drop_history();
            if dropped > 0 {
                self.list_state.splice(0..dropped, 0);
            }
        } else {
            let unloaded = self.feed.unload_above(first_visible);
            if unloaded > 0 {
                self.list_state.splice(0..unloaded, 0);
            }
            // `unload_above` shifted indices; the page decision uses the shifted position.
            let first_visible = first_visible.saturating_sub(unloaded);
            if self.feed.wants_older(first_visible) {
                self.load_older(cx);
            }
        }
        cx.notify();
    }

    /// Request one page of older rows from the database (background executor only).
    fn load_older(&mut self, cx: &mut Context<Self>) {
        let Some((before_ms, before_key)) = self.feed.cursor() else {
            return;
        };
        self.feed.loading = true;
        self.history_error = None;
        let generation = self.feed.generation;
        let request = HistoryRequest {
            before_ms,
            before_key,
            limit: HISTORY_PAGE,
            include_chat: self.settings.show_chat,
            include_gifts: self.settings.show_gifts,
            include_follows: self.settings.show_joins,
            include_joins: self.settings.history_includes_joins(),
            include_likes: self.settings.show_like_rows,
        };
        let recorder = self.recorder.clone();
        cx.spawn(async move |this, cx| {
            // overlay_history blocks on the DB writer: never call it on the UI thread.
            let result = cx
                .background_executor()
                .spawn(async move { recorder.overlay_history(request) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.finish_load(generation, result, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn finish_load(
        &mut self,
        generation: u64,
        result: Result<Vec<LiveEvent>, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.feed.generation {
            return; // the view was reset while this was in flight: drop the stale page
        }
        self.feed.loading = false;
        match result {
            Ok(page) => {
                let page: Vec<LiveEvent> = page
                    .into_iter()
                    .filter(|e| kind_allowed(&e.kind, &self.settings))
                    .collect();
                let added = self.feed.prepend(page);
                if added > 0 {
                    // Rows were added above the viewport; the list keeps the anchor in place.
                    self.list_state.splice(0..0, added);
                    // History joins obey the same line limit as live ones.
                    self.apply_join_limit();
                }
            }
            Err(err) => {
                self.feed.exhausted = true;
                self.history_error = Some(err);
            }
        }
        cx.notify();
    }

    /// "Jump to latest": drop history, scroll to the end and follow new rows again.
    fn jump_to_latest(&mut self, cx: &mut Context<Self>) {
        let dropped = self.feed.drop_history();
        if dropped > 0 {
            self.list_state.splice(0..dropped, 0);
        }
        self.unseen_while_scrolled = 0;
        self.history_error = None;
        self.list_state.set_follow_mode(FollowMode::Tail);
        self.list_state.scroll_to_end();
        cx.notify();
    }

    pub fn set_locked(&mut self, locked: bool) {
        self.locked = locked;
    }

    pub fn update_settings(&mut self, settings: OverlaySettings) {
        let settings = settings.clamped();
        let filters_changed = settings.show_chat != self.settings.show_chat
            || settings.show_joins != self.settings.show_joins
            || settings.show_gifts != self.settings.show_gifts
            || settings.show_like_rows != self.settings.show_like_rows
            || settings.join_mode != self.settings.join_mode;
        self.settings = settings;
        if filters_changed {
            // What counts as a row changed: forget the history, keep the live rows that still
            // qualify, and let scrolling up reload older rows under the new rules.
            self.feed.drop_history();
            let s = self.settings.clone();
            self.feed.remove_where(|ev| kind_allowed(&ev.kind, &s));
            self.list_state.reset(self.feed.len());
            self.history_error = None;
        }
        // A changed limit (slider) or duration takes effect right away.
        self.expire_joins();
        self.apply_join_limit();
    }

    #[allow(dead_code)]
    pub fn is_locked(&self) -> bool {
        self.locked
    }
}
/// Grip thickness for edge resize strips and the corner squares (logical px).
const EDGE_GRIP: f32 = 6.0;
const CORNER_GRIP: f32 = 16.0;

/// One invisible-but-hittable resize grip. GPUI's Windows backend has no
/// `start_window_resize`, so this goes through `native::start_overlay_resize`.
fn resize_grip(id: &'static str, edge: ResizeEdge) -> impl IntoElement {
    let base = div().id(id).absolute();
    let base = match edge {
        ResizeEdge::Top => base
            .top_0()
            .left(px(CORNER_GRIP))
            .right(px(CORNER_GRIP))
            .h(px(EDGE_GRIP))
            .cursor_ns_resize(),
        ResizeEdge::Bottom => base
            .bottom_0()
            .left(px(CORNER_GRIP))
            .right(px(CORNER_GRIP))
            .h(px(EDGE_GRIP))
            .cursor_ns_resize(),
        ResizeEdge::Left => base
            .left_0()
            .top(px(CORNER_GRIP))
            .bottom(px(CORNER_GRIP))
            .w(px(EDGE_GRIP))
            .cursor_ew_resize(),
        ResizeEdge::Right => base
            .right_0()
            .top(px(CORNER_GRIP))
            .bottom(px(CORNER_GRIP))
            .w(px(EDGE_GRIP))
            .cursor_ew_resize(),
        ResizeEdge::TopLeft => base
            .top_0()
            .left_0()
            .size(px(CORNER_GRIP))
            .cursor_nwse_resize(),
        ResizeEdge::BottomRight => base
            .bottom_0()
            .right_0()
            .size(px(CORNER_GRIP))
            .cursor_nwse_resize(),
        ResizeEdge::TopRight => base
            .top_0()
            .right_0()
            .size(px(CORNER_GRIP))
            .cursor_nesw_resize(),
        ResizeEdge::BottomLeft => base
            .bottom_0()
            .left_0()
            .size(px(CORNER_GRIP))
            .cursor_nesw_resize(),
    };
    base.on_mouse_down(MouseButton::Left, move |_, window, cx| {
        cx.stop_propagation();
        if let Err(err) = crate::native::start_overlay_resize(window, edge) {
            window.push_notification(Notification::error(err).title("Overlay resize"), cx);
        }
    })
}

impl Render for OverlayView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_locked = self.locked;
        let can_resize = !is_locked && self.settings.resizable;
        let s = self.settings.scale();
        let accent = hsla(205.0 / 360.0, 0.85, 0.62, 1.0);
        let panel_bg = self.settings.background_color();

        // The list reads rows from the shared buffer; it is bottom-aligned inside its island, so
        // the newest row sits at the bottom and older rows stack upward.
        let has_rows = self.feed.len() > 0;
        let rows = self.feed.rows.clone();
        let feed_list = list(self.list_state.clone(), move |ix, _window, _app| match rows
            .borrow()
            .get(ix)
        {
            Some(ev) => event_row(ev, s, ix).into_any_element(),
            None => div().into_any_element(),
        })
        .with_sizing_behavior(ListSizingBehavior::Infer)
        .flex_shrink(1.0)
        .max_h_full();

        // "Jump to latest" appears whenever the view is scrolled away from the newest row.
        let scrolled_up = has_rows && !self.list_state.is_following_tail();
        let unseen = self.unseen_while_scrolled;
        let loading_older = self.feed.loading;

        v_flex()
            .relative()
            .size_full()
            .text_color(white(1.0))
            .when(shows_edit_outline(is_locked), |this| {
                this.border_1().border_color(accent.opacity(0.8))
            })
            .overflow_hidden()
            // --- TOP DRAG BAR (edit mode only) ---
            .when(!is_locked, |this| {
                this.child(
                    h_flex()
                        .id("overlay-drag-header")
                        .flex_shrink_0()
                        .h(px(32.))
                        .px_3()
                        .bg(accent.opacity(0.45))
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .cursor_move()
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            cx.stop_propagation();
                            if let Err(err) = crate::native::start_overlay_move(window) {
                                window.push_notification(
                                    Notification::error(err).title("Overlay move"),
                                    cx,
                                );
                            }
                        })
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    Icon::new(IconName::Frame)
                                        .size(px(14.))
                                        .text_color(white(1.0)),
                                )
                                .child(
                                    div()
                                        .whitespace_nowrap()
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(white(1.0))
                                        .child("Drag to move"),
                                ),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(10.))
                                .text_color(white(0.85))
                                .child(if self.settings.resizable {
                                    "Edges resize"
                                } else {
                                    "Resize off"
                                }),
                        ),
                )
            })
            // --- CONTENT: dark neutral background (brightness setting), white text ---
            .child(
                // No background on this container: every island below carries its own glass
                // tint and the gaps between them are fully transparent.
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .m_1()
                    .gap(px(7.0 * s))
                    .overflow_hidden()
                    // Island 1: metrics. Not built at all when every counter is off, so there is
                    // no empty glass strip, padding or flex gap left behind.
                    .when(self.settings.shows_metrics(), |this| {
                        this.child(
                            island(panel_bg, s)
                                .flex_shrink_0()
                                .flex_row()
                                .flex_wrap()
                                .gap_x(px(12.0 * s))
                                .gap_y(px(4.0 * s))
                                .items_center()
                                .justify_between()
                                .child(
                                    h_flex()
                                        .flex_wrap()
                                        .min_w_0()
                                        .gap_x(px(12.0 * s))
                                        .gap_y(px(4.0 * s))
                                        .items_center()
                                        .when(self.settings.show_viewers, |this| {
                                            this.child(
                                                h_flex()
                                                    .gap(px(4.0 * s))
                                                    .items_center()
                                                    .child(
                                                        Icon::new(IconName::Eye)
                                                            .size(px(14.0 * s))
                                                            .text_color(hsla(
                                                                205.0 / 360.0,
                                                                0.85,
                                                                0.68,
                                                                1.0,
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(12.0 * s))
                                                            .font_weight(FontWeight::BOLD)
                                                            .child(format!(
                                                                "{} viewers",
                                                                self.snapshot.viewers
                                                            )),
                                                    )
                                                    .when(
                                                        self.settings.show_unique_joiners
                                                            && self.snapshot.unique_viewers > 0,
                                                        |this| {
                                                            this.child(
                                                                div()
                                                                    .text_size(px(11.0 * s))
                                                                    .text_color(white(0.7))
                                                                    .child(format!(
                                                                        "{} unique joiners",
                                                                        self.snapshot.unique_viewers
                                                                    )),
                                                            )
                                                        },
                                                    )
                                                    .when(
                                                        self.settings.show_unique_joiners
                                                            && self.snapshot.repeat_joins > 0,
                                                        |this| {
                                                            this.child(
                                                                div()
                                                                    .text_size(px(11.0 * s))
                                                                    .text_color(white(0.7))
                                                                    .child(format!(
                                                                        "({} repeat)",
                                                                        self.snapshot.repeat_joins
                                                                    )),
                                                            )
                                                        },
                                                    ),
                                            )
                                        })
                                        .when(self.settings.show_likes, |this| {
                                            this.child(
                                                h_flex()
                                                    .gap(px(4.0 * s))
                                                    .items_center()
                                                    .child(
                                                        Icon::new(IconName::Heart)
                                                            .size(px(14.0 * s))
                                                            .text_color(hsla(
                                                                340.0 / 360.0,
                                                                0.85,
                                                                0.70,
                                                                1.0,
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(12.0 * s))
                                                            .font_weight(FontWeight::BOLD)
                                                            .child(format!("{}", self.snapshot.likes)),
                                                    ),
                                            )
                                        })
                                        .when(self.settings.show_gift_counter, |this| {
                                            this.child(
                                                h_flex()
                                                    .gap(px(4.0 * s))
                                                    .items_center()
                                                    .child(
                                                        Icon::new(IconName::Star)
                                                            .size(px(14.0 * s))
                                                            .text_color(hsla(
                                                                42.0 / 360.0,
                                                                0.95,
                                                                0.62,
                                                                1.0,
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(12.0 * s))
                                                            .font_weight(FontWeight::BOLD)
                                                            .child(format!("{}", self.snapshot.coins)),
                                                    ),
                                            )
                                        }),
                                ),
                        )
                    })
                    // Top contributors (optional)
                    .when(
                        self.settings.show_rankings && !self.snapshot.rankings.is_empty(),
                        |this| {
                            // Island 2: top contributors
                            this.child(
                                island(panel_bg, s)
                                    .flex_shrink_0()
                                    .gap(px(3.0 * s))
                                    .child(
                                        div()
                                            .text_size(px(10.0 * s))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(white(0.65))
                                            .child("TOP CONTRIBUTORS"),
                                    )
                                    .children(
                                        self.snapshot
                                            .rankings
                                            .iter()
                                            .take(TOP_RANKINGS_SHOWN)
                                            .enumerate()
                                            .map(|(ix, r)| {
                                                // Rank, avatar and "Score N" are fixed and always readable;
                                                // only the identity between them shrinks (username first,
                                                // then the name with an ellipsis).
                                                h_flex()
                                                    .id(("overlay-rank", ix))
                                                    .gap(px(6.0 * s))
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .min_w(px(22.0 * s))
                                                            .h(px(20.0 * s))
                                                            .flex()
                                                            .items_center()
                                                            .text_size(px(11.0 * s))
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(white(0.8))
                                                            .child(format!("#{}", r.rank)),
                                                    )
                                                    .child(avatar_with_tooltip(
                                                        ("overlay-rank-avatar", ix),
                                                        r.avatar_url.as_deref(),
                                                        20.0 * s,
                                                        &r.nickname,
                                                        &r.username,
                                                    ))
                                                    // Identity takes whatever width is left and shrinks.
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .child(identity(
                                                                ("overlay-rank-name", ix),
                                                                &r.nickname,
                                                                &r.username,
                                                                s,
                                                            )),
                                                    )
                                                    // Movement since the list before: ▲N / ▼N / NEW, nothing
                                                    // when the place is unchanged. Fixed width, never shrinks.
                                                    .when(
                                                        movement(r.rank, r.previous_rank) != Movement::Same,
                                                        |row| {
                                                            let m = movement(r.rank, r.previous_rank);
                                                            row.child(
                                                                div()
                                                                    .flex_shrink_0()
                                                                    .whitespace_nowrap()
                                                                    .text_size(px(10.0 * s))
                                                                    .font_weight(FontWeight::BOLD)
                                                                    .text_color(movement_color(m))
                                                                    .child(m.marker()),
                                                            )
                                                        },
                                                    )
                                                    // Score (and the points just gained) is fixed, so it
                                                    // never overlaps the name.
                                                    .child(
                                                        h_flex()
                                                            .flex_shrink_0()
                                                            .gap(px(4.0 * s))
                                                            .items_center()
                                                            .whitespace_nowrap()
                                                            .text_size(px(11.0 * s))
                                                            .child(
                                                                div()
                                                                    .text_color(white(0.7))
                                                                    .child(format!("Score {}", r.score)),
                                                            )
                                                            .when(r.score_change > 0, |g| {
                                                                g.child(
                                                                    div()
                                                                        .text_size(px(10.0 * s))
                                                                        .text_color(movement_color(Movement::Up(1)))
                                                                        .child(points_gained(r.score_change)),
                                                                )
                                                            }),
                                                    )
                                            }),
                                    ),
                            )
                        },
                    )
                    // Lagged note
                    .when(self.lagged, |this| {
                        this.child(
                            div()
                                .flex_shrink_0()
                                .px_2()
                                .py_0p5()
                                .bg(hsla(40.0 / 360.0, 0.90, 0.60, 0.20))
                                .text_size(px(10.0 * s))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(hsla(40.0 / 360.0, 0.90, 0.70, 1.0))
                                .child("High event volume: some real-time alerts were skipped"),
                        )
                    })
                    // Live feed: sits directly under the islands above it and grows DOWNWARD as
                    // rows arrive, until it reaches the bottom of the window; after that it stops
                    // growing and scrolls inside. Inside the island the newest row is at the
                    // bottom (chat order). Space below it stays transparent until it fills. The
                    // OS window is never resized.
                    .child(
                        v_flex()
                            .id("overlay-feed")
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            // Island 3: the feed. Rows stay plain rows inside it (no per-message
                            // bubbles). The island is only as tall as its rows, up to the window.
                            .when(has_rows, |this| {
                                this.child(
                                    // `max_h_full` caps the island at its slot, so it can never grow
                                    // upward under the contributors island (which also clipped its
                                    // top corners). Taller content scrolls inside the list instead.
                                    island(panel_bg, s)
                                        .relative()
                                        .flex_shrink(1.0)
                                        .min_h_0()
                                        .max_h_full()
                                        .when(loading_older, |isl| {
                                            isl.child(
                                                div()
                                                    .flex_shrink_0()
                                                    .pb(px(2.0 * s))
                                                    .text_size(px(10.0 * s))
                                                    .text_color(white(0.6))
                                                    .child("Loading older…"),
                                            )
                                        })
                                        .child(feed_list)
                                        // The one scroll control. It is a row of its own below the
                                        // list (not floating over it), so it never covers a message.
                                        .when(scrolled_up, |isl| {
                                            isl.child(
                                                h_flex().flex_shrink_0().justify_end().pt(px(4.0 * s)).child(
                                                    h_flex()
                                                        .id("jump-to-latest")
                                                        .cursor_pointer()
                                                        .gap(px(4.0 * s))
                                                        .items_center()
                                                        .px(px(9.0 * s))
                                                        .py(px(4.0 * s))
                                                        .rounded_full()
                                                        .bg(hsla(0.0, 0.0, 0.08, 0.92))
                                                        .border_1()
                                                        .border_color(white(0.35))
                                                        .hover(|b| b.bg(hsla(0.0, 0.0, 0.18, 0.95)))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.jump_to_latest(cx);
                                                        }))
                                                        .child(
                                                            Icon::new(IconName::ArrowDown)
                                                                .size(px(12.0 * s))
                                                                .text_color(white(1.0)),
                                                        )
                                                        .child(
                                                            div()
                                                                .whitespace_nowrap()
                                                                .text_size(px(11.0 * s))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(white(1.0))
                                                                .child(if unseen > 0 {
                                                                    format!("Jump to latest · {unseen} new")
                                                                } else {
                                                                    "Jump to latest".to_string()
                                                                }),
                                                        ),
                                                ),
                                            )
                                        }),
                                )
                            })
                            .when(!has_rows && !is_locked, |this| {
                                this.child(
                                    div()
                                        .p(px(8.0 * s))
                                        .text_size(px(11.0 * s))
                                        .text_color(white(0.55))
                                        .child("Waiting for stream events…"),
                                )
                            }),
                    ),
            )
            // --- RESIZE GRIPS (edit mode + "Resizable" setting) ---
            .when(can_resize, |this| {
                this.child(resize_grip("grip-top", ResizeEdge::Top))
                    .child(resize_grip("grip-bottom", ResizeEdge::Bottom))
                    .child(resize_grip("grip-left", ResizeEdge::Left))
                    .child(resize_grip("grip-right", ResizeEdge::Right))
                    .child(resize_grip("grip-tl", ResizeEdge::TopLeft))
                    .child(resize_grip("grip-tr", ResizeEdge::TopRight))
                    .child(resize_grip("grip-bl", ResizeEdge::BottomLeft))
                    .child(resize_grip("grip-br", ResizeEdge::BottomRight))
            })
    }
}

pub fn open_overlay(
    recorder: Recorder,
    locked: bool,
    cx: &mut App,
) -> Result<(AnyWindowHandle, Entity<OverlayView>), String> {
    let settings = recorder.overlay_settings().clamped();
    // Reopen where the user left it; the native on-screen guard pulls it back into view if that
    // spot no longer exists (e.g. a monitor was unplugged).
    let target = saved_window_bounds(&recorder.overlay_window_state())
        .unwrap_or_else(|| Bounds::centered(None, size(px(360.), px(500.)), cx));
    let bounds = WindowBounds::Windowed(target);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        titlebar: None,
        kind: WindowKind::PopUp,
        // Always plain transparency at creation. When blur is on, native code applies the blur
        // itself after the window exists (asking GPUI for `Blurred` up front turned it black).
        window_background: WindowBackgroundAppearance::Transparent,
        focus: !locked,
        is_resizable: settings.resizable,
        window_min_size: Some(size(px(240.), px(180.))),
        ..Default::default()
    };

    let recorder_clone = recorder.clone();
    let (window_handle, view_entity) = gpui_kit::open_window(options, cx, |_window, cx| {
        cx.new(|cx| OverlayView::new(recorder_clone, locked, cx))
    })
    .map_err(|e| e.to_string())?;

    // gpui-component's root plugin always paints `theme.background` on the outer Root
    // surface, then applies Root's own style last. Override it so the whole window is
    // genuinely transparent instead of just our inner view.
    let apply_res = window_handle.update(cx, |_, window, cx| {
        gpui_kit::base::Root::update(window, cx, |root, _, cx| {
            let style: &mut StyleRefinement = root.style();
            style.background = Some(transparent_black().into());
            cx.notify();
        });
        let applied = crate::native::apply_overlay(window, locked, &settings)
            // The frameless window must sit exactly where it was saved (see `place_overlay`).
            .and_then(|()| crate::native::place_overlay(window, target));
        // Track after the native guard has had its say, so the first remembered position is the
        // one the window really ended up at.
        view_entity.update(cx, |view, vcx| view.start_bounds_tracking(window, vcx));
        applied
    });

    match apply_res {
        Ok(Ok(())) => Ok((window_handle, view_entity)),
        Ok(Err(err)) => {
            let _ = window_handle.update(cx, |_, window, _| window.remove_window());
            Err(err)
        }
        Err(e) => {
            let _ = window_handle.update(cx, |_, window, _| window.remove_window());
            Err(e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_messages_go_under_the_name_and_other_events_stay_inline() {
        assert_eq!(row_layout("chat"), RowLayout::Stacked);
        for kind in ["join", "follow", "gift", "unknown"] {
            assert_eq!(row_layout(kind), RowLayout::Inline, "{kind}");
        }
    }

    #[test]
    fn defaults_match_the_agreed_values() {
        let s = OverlaySettings::default();
        assert_eq!(s.join_duration_secs, 5);
        assert_eq!(s.scale_percent, 100);
        assert_eq!(s.background_brightness, 15);
        assert!(!s.background_blur);
        assert!(!s.show_unique_joiners);
        assert!(!s.show_rankings);
        assert!(s.click_through && s.resizable && s.always_on_top);
        // Gift rows on, coin counter off: the two are separate switches.
        assert!(s.show_gifts && !s.show_gift_counter);
    }

    #[test]
    fn like_rows_have_their_own_switch_and_start_off() {
        let mut s = OverlaySettings::default();
        assert!(!s.show_like_rows && s.show_likes, "counter on, rows off");
        assert!(!kind_allowed("like", &s));
        s.show_like_rows = true;
        assert!(kind_allowed("like", &s));
        // Turning chat, joins or gifts off doesn't touch likes.
        s.show_chat = false;
        s.show_joins = false;
        s.show_gifts = false;
        assert!(kind_allowed("like", &s));
        let old: OverlaySettings = serde_json::from_str(r#"{"show_likes":true}"#).unwrap();
        assert!(!old.show_like_rows, "older saves keep like rows off");
    }

    #[test]
    fn gift_counter_is_its_own_setting_and_old_saves_hide_it() {
        let s: OverlaySettings = serde_json::from_str(r#"{"show_gifts":true}"#).unwrap();
        assert!(s.show_gifts && !s.show_gift_counter);
        let s: OverlaySettings =
            serde_json::from_str(r#"{"show_gifts":false,"show_gift_counter":true}"#).unwrap();
        assert!(!s.show_gifts && s.show_gift_counter);
    }

    #[test]
    fn metrics_island_needs_at_least_one_counter() {
        let mut s = OverlaySettings::default();
        s.show_viewers = false;
        s.show_likes = false;
        s.show_gift_counter = false;
        // Feed rows and unique joiners don't count: they aren't metric children.
        s.show_gifts = true;
        s.show_like_rows = true;
        s.show_unique_joiners = true;
        s.show_rankings = true;
        assert!(!s.shows_metrics());
        s.show_viewers = true;
        assert!(s.shows_metrics());
        s.show_viewers = false;
        s.show_likes = true;
        assert!(s.shows_metrics());
        s.show_likes = false;
        s.show_gift_counter = true;
        assert!(s.shows_metrics());
    }

    #[test]
    fn old_saved_json_gets_new_defaults() {
        let s: OverlaySettings =
            serde_json::from_str(r#"{"show_chat":false,"click_through":false}"#).unwrap();
        assert!(!s.show_chat && !s.click_through);
        assert_eq!(s.join_duration_secs, 5);
        assert_eq!(s.scale_percent, 100);
    }

    fn ev(key: &str, at: i64, kind: &str) -> LiveEvent {
        LiveEvent {
            event_key: key.to_string(),
            kind: kind.to_string(),
            received_at_ms: at,
            user_id: None,
            text: String::new(),
            nickname: String::new(),
            username: String::new(),
            avatar_url: None,
            event_text: String::new(),
            combo_key: None,
            gift_count: 0,
            combo_start_ms: 0,
            gift_final: false,
            emotes: Vec::new(),
        }
    }

    fn like(key: &str, at: i64, user: i64, taps: u32) -> LiveEvent {
        LiveEvent {
            user_id: Some(user),
            nickname: format!("N{user}"),
            gift_count: taps,
            event_text: "liked".into(),
            ..ev(key, at, "like")
        }
    }

    #[test]
    fn a_like_combo_is_one_row_that_counts_up_and_moves_down() {
        let mut f = Feed::default();
        assert_eq!(f.push_live(like("l1", 1_000, 7, 1)), PushOutcome::Added);
        f.push_live(ev("c1", 2_000, "chat"));
        // The same viewer again: x1 goes, one row with the total lands at the bottom.
        assert_eq!(f.push_live(like("l2", 3_000, 7, 5)), PushOutcome::Moved(0));
        assert_eq!(keys(&f), ["c1", "l2"]);
        {
            let rows = f.rows.borrow();
            let row = rows.last().unwrap();
            assert_eq!((row.gift_count, row.event_text.as_str()), (6, "liked ×6"));
            assert_eq!(row.combo_start_ms, 1_000);
        }
        // Another viewer is a separate row; a pause past the combo window starts a new one.
        assert_eq!(f.push_live(like("l3", 4_000, 8, 1)), PushOutcome::Added);
        assert_eq!(
            f.push_live(like("l4", 3_000 + LIKE_COMBO_MS + 1, 7, 2)),
            PushOutcome::Added
        );
        assert_eq!(keys(&f), ["c1", "l2", "l3", "l4"]);
    }

    #[test]
    fn history_likes_collapse_into_combos_and_skip_the_live_one() {
        let mut f = Feed::default();
        // Live: the tail of viewer 7's combo is already on screen.
        f.push_live(like("l9", 50_000, 7, 3));
        let page = vec![
            like("l1", 1_000, 7, 1),
            like("l2", 2_000, 7, 4),
            ev("c1", 3_000, "chat"),
            like("l3", 4_000, 8, 2),
            // Viewer 7, inside the window before the live row: part of it, not shown.
            like("l5", 45_000, 7, 1),
        ];
        assert_eq!(f.prepend(page), 3);
        assert_eq!(keys(&f), ["l2", "c1", "l3", "l9"]);
        assert_eq!(f.rows.borrow()[0].gift_count, 5, "1 + 4 merged");
        assert_eq!(f.rows.borrow()[0].event_text, "liked ×5");
    }

    fn keys(feed: &Feed) -> Vec<String> {
        feed.rows
            .borrow()
            .iter()
            .map(|r| r.event_key.clone())
            .collect()
    }

    #[test]
    fn live_rows_are_deduplicated_by_stored_key() {
        let mut f = Feed::default();
        assert_eq!(f.push_live(ev("a", 1, "chat")), PushOutcome::Added);
        assert_eq!(f.push_live(ev("a", 1, "chat")), PushOutcome::Duplicate);
        // No key: can't dedupe, always added.
        assert_eq!(f.push_live(ev("", 2, "chat")), PushOutcome::Added);
        assert_eq!(f.push_live(ev("", 3, "chat")), PushOutcome::Added);
        assert_eq!(f.len(), 3);
    }

    fn gift(key: &str, at: i64, combo: Option<&str>, count: u32) -> LiveEvent {
        LiveEvent {
            combo_key: combo.map(str::to_string),
            gift_count: count,
            ..ev(key, at, "gift")
        }
    }

    #[test]
    fn a_combo_update_replaces_its_old_row_and_moves_to_the_bottom() {
        let mut f = Feed::default();
        f.push_live(gift("g1", 1, Some("rose-a"), 1));
        f.push_live(ev("c1", 2, "chat"));
        f.push_live(ev("c2", 3, "chat"));
        // The combo grows: the old row goes, the new one lands at the very bottom.
        assert_eq!(
            f.push_live(gift("g2", 4, Some("rose-a"), 5)),
            PushOutcome::Moved(0)
        );
        assert_eq!(keys(&f), ["c1", "c2", "g2"]);
        assert_eq!(f.rows.borrow().last().unwrap().gift_count, 5);
        // And again: still one row for the combo, not several.
        assert_eq!(
            f.push_live(gift("g3", 5, Some("rose-a"), 9)),
            PushOutcome::Moved(2)
        );
        assert_eq!(keys(&f), ["c1", "c2", "g3"]);
        assert_eq!(f.len(), 3);
    }

    #[test]
    fn different_combos_and_comboless_gifts_stay_separate_rows() {
        let mut f = Feed::default();
        f.push_live(gift("g1", 1, Some("rose-a"), 3));
        // Same gift, other combo (e.g. another sender or a new streak): its own row.
        assert_eq!(
            f.push_live(gift("g2", 2, Some("rose-b"), 1)),
            PushOutcome::Added
        );
        // No combo key: just appended, twice if it arrives twice with different keys.
        assert_eq!(f.push_live(gift("g3", 3, None, 1)), PushOutcome::Added);
        assert_eq!(f.push_live(gift("g4", 4, None, 1)), PushOutcome::Added);
        assert_eq!(keys(&f), ["g1", "g2", "g3", "g4"]);
    }

    #[test]
    fn a_live_update_replaces_a_combo_row_that_came_from_history() {
        let mut f = Feed::default();
        f.push_live(ev("c9", 90, "chat"));
        f.prepend(vec![
            gift("h1", 10, Some("rose-a"), 4),
            ev("c1", 20, "chat"),
        ]);
        assert_eq!(f.history_len, 2);
        assert_eq!(
            f.push_live(gift("g2", 100, Some("rose-a"), 8)),
            PushOutcome::Moved(0)
        );
        assert_eq!(keys(&f), ["c1", "c9", "g2"]);
        // The history row is gone, so the history length shrinks with it.
        assert_eq!(f.history_len, 1);
    }

    #[test]
    fn history_does_not_bring_back_a_combo_the_live_tail_already_holds() {
        let mut f = Feed::default();
        f.push_live(gift("g2", 100, Some("rose-a"), 8));
        let added = f.prepend(vec![
            gift("h1", 10, Some("rose-a"), 4),
            ev("c1", 20, "chat"),
        ]);
        assert_eq!(added, 1);
        assert_eq!(keys(&f), ["c1", "g2"]);
    }

    #[test]
    fn remembered_bounds_round_trip_and_bad_ones_fall_back_to_centered() {
        use crate::recorder::OverlayWindowState;
        let saved = OverlayWindowState {
            bounds: Some([120.0, 80.0, 360.0, 500.0]),
            open: true,
            locked: false,
        };
        let b = saved_window_bounds(&saved).expect("valid bounds are used");
        assert_eq!(bounds_array(b), [120.0, 80.0, 360.0, 500.0]);
        // Never placed, tiny or non-finite: center instead.
        assert!(saved_window_bounds(&OverlayWindowState::default()).is_none());
        let tiny = OverlayWindowState {
            bounds: Some([0.0, 0.0, 10.0, 10.0]),
            ..Default::default()
        };
        assert!(saved_window_bounds(&tiny).is_none());
        let nan = OverlayWindowState {
            bounds: Some([f32::NAN, 0.0, 400.0, 400.0]),
            ..Default::default()
        };
        assert!(saved_window_bounds(&nan).is_none());
    }

    #[test]
    fn bounds_are_saved_only_after_they_stop_changing() {
        let t0 = std::time::Instant::now();
        assert!(!bounds_settled(t0, t0)); // just moved
        assert!(!bounds_settled(t0, t0 + Duration::from_millis(499)));
        assert!(bounds_settled(t0, t0 + Duration::from_millis(500)));
        // A clock that appears to go backwards must not panic or save early.
        assert!(!bounds_settled(t0 + Duration::from_secs(1), t0));
    }

    #[test]
    fn movement_compares_rank_with_the_list_before() {
        // A smaller rank number is a better place, so 3 → 1 is up by two.
        assert_eq!(movement(1, Some(3)), Movement::Up(2));
        assert_eq!(movement(3, Some(1)), Movement::Down(2));
        assert_eq!(movement(2, Some(2)), Movement::Same);
        assert_eq!(movement(4, None), Movement::New);
        assert_eq!(movement(1, Some(2)).marker(), "▲1");
        assert_eq!(movement(5, Some(2)).marker(), "▼3");
        assert_eq!(movement(5, None).marker(), "NEW");
        // Unchanged: no marker at all.
        assert_eq!(movement(2, Some(2)).marker(), "");
    }

    #[test]
    fn points_show_only_when_gained() {
        assert_eq!(points_gained(150), "+150");
        assert_eq!(points_gained(1), "+1");
        assert_eq!(points_gained(0), "");
        assert_eq!(points_gained(-40), "");
    }

    #[test]
    fn inline_items_put_words_and_pictures_in_order() {
        use crate::emoji::InlineEmote;
        assert_eq!(
            inline_items("hello  world", &[]),
            [Inline::Word("hello".into()), Inline::Word("world".into())]
        );
        // A sticker keeps its place by character index.
        let at_end = [InlineEmote {
            pos: 5,
            url: Some("https://x/s.png".into()),
        }];
        assert_eq!(
            inline_items("hello", &at_end),
            [
                Inline::Word("hello".into()),
                Inline::Sticker("https://x/s.png".into())
            ]
        );
        // A sticker with no image URL is a placeholder, still in place.
        let none = [InlineEmote { pos: 0, url: None }];
        assert_eq!(
            inline_items("hi", &none),
            [Inline::Missing, Inline::Word("hi".into())]
        );
    }

    #[test]
    fn a_sticker_only_message_shows_its_stickers_and_an_empty_one_shows_nothing() {
        use crate::emoji::InlineEmote;
        let stickers = [
            InlineEmote {
                pos: 0,
                url: Some("https://x/a.png".into()),
            },
            InlineEmote {
                pos: 0,
                url: Some("https://x/b.png".into()),
            },
            InlineEmote {
                pos: 0,
                url: Some("https://x/c.png".into()),
            },
        ];
        // The message text is empty but there are three stickers: three items, so a line shows.
        let items = inline_items("", &stickers);
        assert_eq!(items.len(), 3);
        assert!(has_message("", &stickers, &items));
        // Nothing at all (or only spaces): no line, never an empty gap under the name.
        assert!(!has_message("", &[], &inline_items("", &[])));
        assert!(!has_message("   \n ", &[], &inline_items("   \n ", &[])));
    }

    #[test]
    fn known_shortcodes_become_pictures_and_unknown_ones_stay_text() {
        let items = inline_items("[laughwithtears] ok", &[]);
        assert_eq!(items.first(), Some(&Inline::Emoji("laughwithtears")));
        assert_eq!(items.last(), Some(&Inline::Word("ok".into())));
        assert!(has_message(
            "[laughwithtears]",
            &[],
            &inline_items("[laughwithtears]", &[])
        ));
    }

    #[test]
    fn the_edit_outline_exists_only_while_unlocked() {
        assert!(shows_edit_outline(false));
        assert!(!shows_edit_outline(true));
    }

    #[test]
    fn history_prepends_oldest_first_and_skips_rows_already_held() {
        let mut f = Feed::default();
        f.push_live(ev("c", 30, "chat"));
        f.push_live(ev("d", 40, "chat"));
        // The page overlaps the live tail at the boundary ("c").
        let added = f.prepend(vec![
            ev("a", 10, "chat"),
            ev("b", 20, "chat"),
            ev("c", 30, "chat"),
        ]);
        assert_eq!(added, 2);
        assert_eq!(keys(&f), ["a", "b", "c", "d"]);
        assert_eq!(f.history_len, 2);
        assert_eq!(f.cursor(), Some((10, "a".to_string())));
    }

    #[test]
    fn an_empty_page_marks_history_exhausted_and_stops_requests() {
        let mut f = Feed::default();
        f.push_live(ev("a", 1, "chat"));
        assert!(f.wants_older(0));
        assert_eq!(f.prepend(Vec::new()), 0);
        assert!(f.exhausted);
        assert!(!f.wants_older(0));
    }

    #[test]
    fn only_one_page_is_requested_at_a_time_and_only_near_the_top() {
        let mut f = Feed::default();
        f.push_live(ev("a", 1, "chat"));
        assert!(!f.wants_older(LOAD_THRESHOLD + 1)); // far from the top
        assert!(f.wants_older(LOAD_THRESHOLD)); // close enough
        f.loading = true;
        assert!(!f.wants_older(0)); // one request in flight
    }

    #[test]
    fn dropping_history_bumps_the_generation_so_stale_pages_are_ignored() {
        let mut f = Feed::default();
        f.push_live(ev("c", 30, "chat"));
        f.prepend(vec![ev("a", 10, "chat"), ev("b", 20, "chat")]);
        let before = f.generation;
        assert_eq!(f.drop_history(), 2);
        assert_ne!(f.generation, before);
        assert_eq!(keys(&f), ["c"]);
        assert_eq!(f.history_len, 0);
    }

    #[test]
    fn unloading_keeps_at_most_100_rows_above_the_viewport() {
        let mut f = Feed::default();
        for i in 0..300 {
            f.push_live(ev(&format!("k{i}"), i, "chat"));
        }
        assert_eq!(f.unload_above(50), 0); // within the allowance: nothing to drop
        assert_eq!(f.unload_above(250), 150); // 250 above the viewport → keep 100
        assert_eq!(f.len(), 150);
        assert_eq!(keys(&f)[0], "k150");
    }

    #[test]
    fn the_hard_cap_and_live_tail_limits_hold() {
        let mut f = Feed::default();
        for i in 0..(HARD_CAP_ROWS + 25) {
            f.push_live(ev(&format!("k{i}"), i as i64, "chat"));
        }
        assert_eq!(f.enforce_cap(), 25);
        assert_eq!(f.len(), HARD_CAP_ROWS);
        let trimmed = f.trim_live();
        assert_eq!(trimmed, HARD_CAP_ROWS - LIVE_TAIL_ROWS);
        assert_eq!(f.len(), LIVE_TAIL_ROWS);
        assert_eq!(
            keys(&f).last().unwrap(),
            &format!("k{}", HARD_CAP_ROWS + 24)
        );
    }

    #[test]
    fn removing_rows_reports_indices_highest_first_and_tracks_history_length() {
        let mut f = Feed::default();
        f.push_live(ev("c", 30, "join"));
        f.prepend(vec![ev("a", 10, "join"), ev("b", 20, "chat")]);
        let gone = f.remove_where(|e| e.kind != "join");
        assert_eq!(gone, [2, 0]);
        assert_eq!(keys(&f), ["b"]);
        assert_eq!(f.history_len, 1);
    }

    #[test]
    fn kinds_follow_the_overlay_settings() {
        let mut s = OverlaySettings::default();
        assert!(kind_allowed("chat", &s) && kind_allowed("join", &s) && kind_allowed("follow", &s));
        s.show_joins = false;
        assert!(!kind_allowed("join", &s) && !kind_allowed("follow", &s));
        s.show_chat = false;
        s.show_gifts = false;
        assert!(!kind_allowed("chat", &s) && !kind_allowed("gift", &s));
        assert!(kind_allowed("anything-else", &s));
    }

    fn load(json: &str) -> OverlaySettings {
        serde_json::from_str::<OverlaySettings>(json)
            .unwrap()
            .clamped()
    }

    #[test]
    fn missing_join_mode_defaults_to_time_based() {
        assert_eq!(OverlaySettings::default().join_mode, JoinMode::TimeBased);
        let s = load(r#"{"join_duration_secs":9}"#);
        assert_eq!(s.join_mode, JoinMode::TimeBased);
        assert_eq!(s.join_duration_secs, 9);
        assert_eq!(s.join_max_lines, 3);
    }

    #[test]
    fn old_auto_hide_maps_onto_a_join_mode() {
        assert_eq!(
            load(r#"{"join_auto_hide":true}"#).join_mode,
            JoinMode::TimeBased
        );
        // `false` meant "joins stay in the feed", which is exactly Always show.
        assert_eq!(
            load(r#"{"join_auto_hide":false}"#).join_mode,
            JoinMode::AlwaysShow
        );
    }

    #[test]
    fn an_explicit_join_mode_wins_over_the_old_key() {
        let s = load(r#"{"join_mode":"line_based","join_auto_hide":false}"#);
        assert_eq!(s.join_mode, JoinMode::LineBased);
        assert_eq!(
            load(r#"{"join_mode":"disabled"}"#).join_mode,
            JoinMode::Disabled
        );
        assert_eq!(
            load(r#"{"join_mode":"always_show"}"#).join_mode,
            JoinMode::AlwaysShow
        );
    }

    #[test]
    fn saving_writes_join_mode_and_never_the_old_key() {
        let json = serde_json::to_string(&OverlaySettings::default()).unwrap();
        assert!(json.contains(r#""join_mode":"time_based""#), "{json}");
        assert!(!json.contains("join_auto_hide"), "{json}");
        let back = load(&json);
        assert_eq!(back, OverlaySettings::default());
    }

    #[test]
    fn join_max_lines_is_clamped_to_1_through_20() {
        assert_eq!(load(r#"{"join_max_lines":0}"#).join_max_lines, 1);
        assert_eq!(load(r#"{"join_max_lines":99}"#).join_max_lines, 20);
        assert_eq!(load(r#"{"join_max_lines":7}"#).join_max_lines, 7);
    }

    #[test]
    fn join_ttl_and_line_limit_apply_only_in_their_own_mode() {
        let base = OverlaySettings {
            join_duration_secs: 7,
            join_max_lines: 4,
            ..Default::default()
        };
        assert_eq!(base.join_ttl_ms(), Some(7_000));
        assert_eq!(base.join_line_limit(), None);
        let lines = OverlaySettings {
            join_mode: JoinMode::LineBased,
            ..base.clone()
        };
        assert_eq!(lines.join_ttl_ms(), None);
        assert_eq!(lines.join_line_limit(), Some(4));
        for mode in [JoinMode::AlwaysShow, JoinMode::Disabled] {
            let s = OverlaySettings {
                join_mode: mode,
                ..base.clone()
            };
            assert_eq!((s.join_ttl_ms(), s.join_line_limit()), (None, None));
        }
    }

    #[test]
    fn history_loads_joins_only_for_always_show_and_line_based() {
        let mut s = OverlaySettings::default();
        assert!(!s.history_includes_joins()); // time based
        s.join_mode = JoinMode::AlwaysShow;
        assert!(s.history_includes_joins());
        s.join_mode = JoinMode::LineBased;
        assert!(s.history_includes_joins());
        s.join_mode = JoinMode::Disabled;
        assert!(!s.history_includes_joins());
        s.join_mode = JoinMode::AlwaysShow;
        s.show_joins = false;
        assert!(!s.history_includes_joins()); // joins hidden entirely
    }

    #[test]
    fn disabled_hides_joins_but_not_follows_chat_or_gifts() {
        let s = OverlaySettings {
            join_mode: JoinMode::Disabled,
            ..Default::default()
        };
        assert!(!kind_allowed("join", &s));
        assert!(kind_allowed("follow", &s));
        assert!(kind_allowed("chat", &s) && kind_allowed("gift", &s));
        // The other modes show joins.
        for mode in [
            JoinMode::AlwaysShow,
            JoinMode::TimeBased,
            JoinMode::LineBased,
        ] {
            let s = OverlaySettings {
                join_mode: mode,
                ..Default::default()
            };
            assert!(kind_allowed("join", &s));
        }
    }

    #[test]
    fn time_expiry_removes_only_old_joins() {
        let ttl = Some(5_000);
        assert!(survives_expiry(&ev("a", 96_000, "join"), 100_000, ttl)); // 4 s old
        assert!(!survives_expiry(&ev("b", 95_000, "join"), 100_000, ttl)); // 5 s old
        assert!(survives_expiry(&ev("c", 0, "chat"), 100_000, ttl)); // chat never expires
        assert!(survives_expiry(&ev("d", 0, "gift"), 100_000, ttl));
        assert!(survives_expiry(&ev("e", 0, "follow"), 100_000, ttl));
        assert!(survives_expiry(&ev("f", 0, "join"), 100_000, None)); // no ttl: never
    }

    #[test]
    fn line_limit_removes_the_oldest_joins_and_only_joins() {
        let mut f = Feed::default();
        for (i, kind) in ["join", "chat", "join", "gift", "join", "follow", "join"]
            .iter()
            .enumerate()
        {
            f.push_live(ev(&format!("k{i}"), i as i64, kind));
        }
        // 4 joins (k0 k2 k4 k6), limit 2 → the two oldest go; highest index first.
        assert_eq!(f.limit_joins(2), [2, 0]);
        assert_eq!(keys(&f), ["k1", "k3", "k4", "k5", "k6"]);
        // Already within the limit: nothing changes.
        assert!(f.limit_joins(2).is_empty());
        assert_eq!(f.len(), 5);
    }

    #[test]
    fn a_new_join_pushes_out_the_oldest_one_at_the_limit() {
        let mut f = Feed::default();
        for i in 0..3 {
            f.push_live(ev(&format!("j{i}"), i, "join"));
        }
        f.push_live(ev("c", 10, "chat"));
        f.push_live(ev("j3", 11, "join"));
        assert_eq!(f.limit_joins(3), [0]);
        assert_eq!(keys(&f), ["j1", "j2", "c", "j3"]);
    }

    #[test]
    fn history_joins_obey_the_line_limit_and_adjust_history_length() {
        let mut f = Feed::default();
        f.push_live(ev("j9", 90, "join"));
        f.prepend(vec![
            ev("j1", 10, "join"),
            ev("c1", 20, "chat"),
            ev("j2", 30, "join"),
        ]);
        assert_eq!(f.history_len, 3);
        assert_eq!(f.limit_joins(1), [2, 0]); // j1 and j2 go, j9 (newest) stays
        assert_eq!(keys(&f), ["c1", "j9"]);
        assert_eq!(f.history_len, 1);
    }

    #[test]
    fn always_show_keeps_every_join_regardless_of_age_and_count() {
        let s = OverlaySettings {
            join_mode: JoinMode::AlwaysShow,
            ..Default::default()
        };
        assert_eq!((s.join_ttl_ms(), s.join_line_limit()), (None, None));
        let mut f = Feed::default();
        for i in 0..200 {
            let ev = ev(&format!("j{i}"), i, "join");
            assert!(kind_allowed(&ev.kind, &s));
            f.push_live(ev);
        }
        // Neither rule removes anything: a year-old join survives expiry and the limit.
        let now = 365 * 24 * 3_600_000;
        assert!(
            f.rows
                .borrow()
                .iter()
                .all(|r| survives_expiry(r, now, s.join_ttl_ms()))
        );
        assert!(
            joins_over_limit(&f.rows.borrow(), s.join_line_limit().unwrap_or(usize::MAX))
                .is_empty()
        );
        assert_eq!(f.len(), 200);
    }

    #[test]
    fn history_paging_moves_past_rows_the_join_limit_dropped() {
        let mut f = Feed::default();
        f.push_live(ev("z", 100, "chat"));
        // A page of only joins, all later removed by the limit, must still advance the cursor.
        f.prepend(vec![ev("a", 10, "join"), ev("b", 20, "join")]);
        assert_eq!(f.cursor(), Some((10, "a".to_string())));
        f.limit_joins(0);
        assert_eq!(f.cursor(), Some((10, "a".to_string()))); // not reset to "z"
        // The same page again (nothing older) ends the paging.
        f.prepend(vec![ev("a", 10, "join")]);
        assert!(f.exhausted);
    }

    #[test]
    fn tooltip_text_has_full_name_and_handle() {
        assert_eq!(tooltip_text("Ann Lee", "ann_1"), "Ann Lee (@ann_1)");
        assert_eq!(tooltip_text("", "ann_1"), "ann_1");
        assert_eq!(tooltip_text("ann_1", "ann_1"), "ann_1");
        assert_eq!(tooltip_text("", ""), "Unknown viewer");
    }

    #[test]
    fn clamping_keeps_values_in_range() {
        let s = OverlaySettings {
            join_duration_secs: 0,
            scale_percent: 900,
            background_brightness: 400,
            ..OverlaySettings::default()
        }
        .clamped();
        assert_eq!(s.join_duration_secs, 1);
        assert_eq!(s.scale_percent, 200);
        assert_eq!(s.background_brightness, 100);
        let low = OverlaySettings {
            scale_percent: 1,
            ..Default::default()
        };
        assert_eq!(low.scale(), 0.5);
    }

    #[test]
    fn background_stays_dark_enough_for_white_text() {
        let max = OverlaySettings {
            background_brightness: 100,
            ..Default::default()
        };
        assert!(max.background_color().l <= 0.45);
        let min = OverlaySettings {
            background_brightness: 0,
            ..Default::default()
        };
        assert_eq!(min.background_color().l, 0.0);
    }

    #[test]
    fn display_name_falls_back_in_order() {
        assert_eq!(display_name("Ann", "ann_1"), "Ann");
        assert_eq!(display_name("", "ann_1"), "ann_1");
        assert_eq!(display_name("", ""), "Unknown viewer");
    }
}

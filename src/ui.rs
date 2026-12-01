use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::StyledImage as _;
use gpui_kit::base::Disableable as _;
use gpui_kit::base::{SelectableText, TextSelection};
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::searchable_list::SearchableListItem;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, IndexPath, Theme, ThemeMode, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::http_client::HttpClient;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, BorderStyle, Bounds, Context, DragMoveEvent,
    Entity, ExternalPaths, FollowMode, FontWeight, Global, InteractiveElement as _, IntoElement,
    ListAlignment, ListState, MouseButton, MouseDownEvent, ParentElement as _, PathBuilder,
    PathPromptOptions, Point, Render, ScrollHandle, StatefulInteractiveElement as _, Styled,
    Subscription, Task, TitlebarOptions, Window, WindowBounds, WindowOptions, canvas, div, fill,
    hsla, list, point, prelude::FluentBuilder as _, px, quad, size,
};

use crate::dashboard::{
    ChartPoint, DashboardData, DashboardRequest, DetailRow, DetailTab, SessionSummary,
    TimelineCursor, UserSort,
};
use crate::overlay::{JoinMode, OverlaySettings, OverlayView, open_overlay};
use crate::recorder::{Recorder, Snapshot, TableLayout};

/// Height of the activity chart's plot (not the title, legend or overview strip). Viewers, joins
/// and chats share this one chart, so it gets the room the three separate charts had.
const CHART_HEIGHT: f32 = 300.0;

// ---------------------------------------------------------------------------------------------
// Chart zoom and pan. The charts show `view`, a time range inside the session (`span`); the
// backend returns only the points inside it. Everything below is pure arithmetic on `(from, to)`
// Unix-millisecond pairs so it can be tested without a window.
// ---------------------------------------------------------------------------------------------

/// Narrowest range the charts may be zoomed to.
const MIN_VIEW_MS: i64 = 30_000;
/// One wheel notch zooms the visible width by this factor (in or out).
const ZOOM_STEP: f64 = 1.25;
/// Wait this long after the last zoom/pan movement before asking the database for new points.
const CHART_DEBOUNCE: Duration = Duration::from_millis(200);
/// Within this many milliseconds of the session's last activity the view counts as "at the end".
const FOLLOW_SLACK_MS: i64 = 2_000;

/// A time range, `from <= to`, in Unix milliseconds.
type Range = (i64, i64);

fn range_width(r: Range) -> i64 {
    r.1 - r.0
}

/// The smallest width a view may have: `MIN_VIEW_MS`, or the whole session when that is shorter.
fn min_view_width(span: Range) -> i64 {
    MIN_VIEW_MS.min(range_width(span).max(1))
}

/// Put `view` back inside `span` without changing its width (unless it is wider than the span,
/// then it becomes the whole span), and never narrower than the minimum.
fn clamp_view(view: Range, span: Range) -> Range {
    let span_w = range_width(span).max(1);
    let width = range_width(view).clamp(min_view_width(span), span_w);
    let from = view.0.clamp(span.0, span.1 - width);
    (from, from + width)
}

/// Zoom by `factor` (> 1 zooms in: the visible range gets `factor` times narrower) keeping the
/// moment under the pointer where it is. `anchor` is the pointer's position across the plot, 0.0
/// (left edge) to 1.0 (right edge).
fn zoom_view(view: Range, span: Range, factor: f64, anchor: f64) -> Range {
    let anchor = anchor.clamp(0.0, 1.0);
    let old_w = range_width(view) as f64;
    let new_w = (old_w / factor.max(0.01))
        .round()
        .clamp(min_view_width(span) as f64, range_width(span).max(1) as f64);
    // The time under the pointer stays under the pointer.
    let at = view.0 as f64 + old_w * anchor;
    let from = (at - new_w * anchor).round() as i64;
    clamp_view((from, from + new_w as i64), span)
}

/// Move the view by `delta_ms` (positive = later), stopping at the session's ends.
fn pan_view(view: Range, span: Range, delta_ms: i64) -> Range {
    clamp_view((view.0 + delta_ms, view.1 + delta_ms), span)
}

/// How many milliseconds `dx` pixels of dragging cover on a plot `plot_px` wide that shows `view`.
/// Dragging right moves the chart right, i.e. the view moves to *earlier* times, so the caller
/// negates it.
fn pixels_to_ms(view: Range, plot_px: f32, dx: f32) -> i64 {
    if plot_px <= 1.0 {
        return 0;
    }
    (range_width(view) as f64 * (dx / plot_px) as f64).round() as i64
}

/// Is the view sitting at the end of the session (so it should keep following new data)?
fn view_is_at_end(view: Range, span: Range) -> bool {
    view.1 >= span.1 - FOLLOW_SLACK_MS
}

/// The view after the session grew from `old_span` to `new_span`. A view that was following the
/// end keeps its width and slides along with the new end; any other view stays exactly where it is.
/// `None` means no zoom: the whole session is shown, as before there was any zooming.
fn view_after_growth(view: Range, old_span: Range, new_span: Range) -> Range {
    if view_is_at_end(view, old_span) {
        let width = range_width(view);
        clamp_view((new_span.1 - width, new_span.1), new_span)
    } else {
        clamp_view(view, new_span)
    }
}

/// Is the view the whole session (no real zoom)?
fn view_is_whole(view: Range, span: Range) -> bool {
    view.0 <= span.0 && view.1 >= span.1
}

/// How close to the window's edge (as a fraction of the strip) a press grabs the edge, not the middle.
const BRUSH_EDGE: f64 = 0.012;
/// Height of the overview strip.
const BRUSH_H: f32 = 22.0;
/// What the zoom buttons zoom by (twice as much as a wheel notch, so a click is a clear step).
const ZOOM_BUTTON: f64 = 2.0;

/// What a drag on the overview strip ("brush") is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BrushDrag {
    /// Moving the whole window.
    Move,
    /// Dragging the window's left edge.
    Left,
    /// Dragging the window's right edge.
    Right,
}

/// Which part of the window a press at `x` (0..1 across the strip) grabs, given the window as
/// fractions of the strip. Edges win over the middle within `edge` (a fraction of the strip). A
/// press outside the window grabs nothing.
fn brush_hit(window: (f64, f64), x: f64, edge: f64) -> Option<BrushDrag> {
    let (l, r) = window;
    if (x - l).abs() <= edge {
        Some(BrushDrag::Left)
    } else if (x - r).abs() <= edge {
        Some(BrushDrag::Right)
    } else if x > l && x < r {
        Some(BrushDrag::Move)
    } else {
        None
    }
}

/// The view after dragging the brush by `delta_ms` of session time.
fn brush_drag_view(start: Range, span: Range, mode: BrushDrag, delta_ms: i64) -> Range {
    let min = min_view_width(span);
    match mode {
        BrushDrag::Move => pan_view(start, span, delta_ms),
        BrushDrag::Left => {
            let from = (start.0 + delta_ms).clamp(span.0, start.1 - min);
            (from, start.1)
        }
        BrushDrag::Right => {
            let to = (start.1 + delta_ms).clamp(start.0 + min, span.1);
            (start.0, to)
        }
    }
}

/// `view` as fractions (0..1) of `span`, for drawing the brush window.
fn view_fractions(view: Range, span: Range) -> (f64, f64) {
    let w = range_width(span).max(1) as f64;
    (
        ((view.0 - span.0) as f64 / w).clamp(0.0, 1.0),
        ((view.1 - span.0) as f64 / w).clamp(0.0, 1.0),
    )
}

/// `13:05` or `13:05:09` (computer's time zone): seconds only when the points are closer than a
/// minute, since `HH:MM` would repeat on every label of a zoomed-in chart.
fn axis_label(epoch_ms: i64, seconds: bool) -> String {
    let hm = hhmm(epoch_ms);
    if seconds {
        format!("{hm}:{:02}", epoch_ms.div_euclid(1000).rem_euclid(60))
    } else {
        hm
    }
}

/// `13:05 – 13:42`, the visible range in the computer's time zone.
fn view_text(view: Range, seconds: bool) -> String {
    format!(
        "{} – {}",
        axis_label(view.0, seconds),
        axis_label(view.1, seconds)
    )
}

/// How much one wheel movement zooms: `delta_y` pixels of scrolling (positive = wheel up = zoom
/// in) give `ZOOM_STEP` per 40 px, so a notch is a modest step and a smooth trackpad scales.
fn wheel_zoom_factor(delta_y: f32) -> f64 {
    ZOOM_STEP.powf((delta_y / 40.0).clamp(-4.0, 4.0) as f64)
}

/// The pointer's position across the plot, 0.0 at its left edge and 1.0 at its right edge.
/// `left` is the plot's left edge in window pixels, `plot_px` its width.
fn plot_anchor(x: f32, left: f32, plot_px: f32) -> f64 {
    if plot_px <= 1.0 {
        return 0.5;
    }
    (((x - left) / plot_px) as f64).clamp(0.0, 1.0)
}

/// Centre the window of width `width` on the moment `at`, kept inside `span`.
fn centered_view(at: i64, width: i64, span: Range) -> Range {
    clamp_view((at - width / 2, at - width / 2 + width), span)
}

// ---- the one merged chart: layout, ticks, vertical zoom, cache, scene -----------------------------

/// Space around the plot, in pixels: value labels left (viewers) and right (joins / chats), titles
/// on top, time labels at the bottom. The plot is drawn here, so these are exact, not estimates, and
/// the pointer maps to a time with them.
const CHART_LEFT_GUTTER: f32 = 48.0;
const CHART_RIGHT_GUTTER: f32 = 44.0;
const CHART_TOP_PAD: f32 = 20.0;
const CHART_AXIS_H: f32 = 22.0;
/// Over-fetch: the database is asked for the visible range plus this fraction of it on each side, so
/// panning and small zooms are served from memory. (The backend draws at most 240 buckets over what
/// it is asked for, so more padding would make the visible part coarser.)
const CHART_PAD: f64 = 0.5;
/// Horizontal grid lines / value labels per axis.
const Y_TICKS: usize = 5;

/// The part of the value axis being shown, as fractions of its auto-fit height: `0.0..=1.0` is
/// everything (the default, "fit"). Zooming in narrows it; the bottom never goes below 0.
#[derive(Clone, Copy, Debug, PartialEq)]
struct YZoom {
    min: f64,
    max: f64,
}

impl Default for YZoom {
    fn default() -> Self {
        Self { min: 0.0, max: 1.0 }
    }
}

/// The thinnest slice of the value axis that can be zoomed to (5 % = 20x).
const MIN_Y_SPAN: f64 = 0.05;

/// Put a value window back inside `0..=1` without changing its height (never thinner than
/// `MIN_Y_SPAN`).
fn clamp_y_range(min: f64, max: f64) -> YZoom {
    let span = (max - min).clamp(MIN_Y_SPAN, 1.0);
    let min = min.clamp(0.0, 1.0 - span);
    YZoom {
        min,
        max: min + span,
    }
}

/// Is this window the whole axis (so the chart is simply auto-fitted)?
fn y_range_is_fitted(zoom: Option<YZoom>) -> bool {
    zoom.is_none_or(|z| z.min <= 0.001 && z.max >= 0.999)
}

/// Zoom the value window by `factor` (> 1 zooms in) keeping the value under the pointer where it is.
/// `anchor` is the pointer's height across the plot: 0.0 = bottom, 1.0 = top. Zooming all the way
/// out gives `None`: back to auto-fit.
fn zoom_y_range(current: Option<YZoom>, factor: f64, anchor: f64) -> Option<YZoom> {
    let cur = current.unwrap_or_default();
    let anchor = anchor.clamp(0.0, 1.0);
    let old_span = cur.max - cur.min;
    let new_span = (old_span / factor.max(0.01)).clamp(MIN_Y_SPAN, 1.0);
    let at = cur.min + old_span * anchor;
    let zoom = clamp_y_range(at - new_span * anchor, at - new_span * anchor + new_span);
    (!y_range_is_fitted(Some(zoom))).then_some(zoom)
}

/// Move the value window by `delta` (a fraction of the *full* axis; positive = towards higher
/// values), stopping at the bottom (0) and the top. Auto-fit has nothing to move.
fn pan_y_range(current: Option<YZoom>, delta: f64) -> Option<YZoom> {
    let cur = current?;
    let span = cur.max - cur.min;
    Some(clamp_y_range(cur.min + delta, cur.min + delta + span))
}

/// Round time steps for the time axis, in milliseconds.
const TIME_STEPS: [i64; 18] = [
    1_000, 2_000, 5_000, 10_000, 15_000, 30_000, 60_000, 120_000, 300_000, 600_000, 900_000,
    1_800_000, 3_600_000, 7_200_000, 14_400_000, 21_600_000, 43_200_000, 86_400_000,
];

/// A round step that gives about four to six labels across `span_ms`.
fn nice_time_step(span_ms: i64) -> i64 {
    let target = (span_ms / 6).max(1_000);
    TIME_STEPS
        .into_iter()
        .find(|&s| s >= target)
        .unwrap_or(86_400_000)
}

/// Offset of the computer's time zone from UTC at that moment, in milliseconds (tests run in UTC).
fn local_offset_ms(epoch_ms: i64) -> i64 {
    #[cfg(test)]
    {
        let _ = epoch_ms;
        0
    }
    #[cfg(not(test))]
    {
        use chrono::{Local, TimeZone};
        Local
            .timestamp_millis_opt(epoch_ms)
            .single()
            .map(|t| i64::from(t.offset().local_minus_utc()) * 1000)
            .unwrap_or(0)
    }
}

/// The time labels for `view`: `(step, times)`. Every time is a round multiple of `step` *on the
/// wall clock* (`offset_ms` is the zone's offset), the first is at or after the start and the last
/// at or before the end, so a label slides along with the data as the view moves and new ones enter
/// at the edge.
fn time_ticks(view: Range, offset_ms: i64) -> (i64, Vec<i64>) {
    let step = nice_time_step(range_width(view).max(1));
    let local_start = view.0 + offset_ms;
    let mut t = local_start.div_euclid(step) * step;
    if t < local_start {
        t += step;
    }
    let mut ticks = Vec::new();
    while t - offset_ms <= view.1 && ticks.len() < 64 {
        ticks.push(t - offset_ms);
        t += step;
    }
    (step, ticks)
}

/// A time label: `13:05:09` while the step is under a minute, else `13:05`.
fn tick_label(epoch_ms: i64, step_ms: i64) -> String {
    axis_label(epoch_ms, step_ms < 60_000)
}

/// Where `epoch_ms` sits across a plot `plot_px` wide showing `view`, in pixels from its left edge.
/// The same mapping places the data, the labels and the hover, so they always agree.
fn time_to_px(epoch_ms: i64, view: Range, plot_px: f32) -> f32 {
    let span = range_width(view).max(1) as f64;
    (((epoch_ms - view.0) as f64 / span) * f64::from(plot_px)) as f32
}

/// A round top for a value axis that holds `raw` with a little headroom and splits into four equal
/// steps: 4, 8, 12, 16, 20, then 24, 32, 40, 48, 60, 80, 100, 120...
fn nice_scale_max(raw: f32) -> f32 {
    let target = raw.max(1.0) * 1.05;
    if target <= 20.0 {
        return ((target / 4.0).ceil() * 4.0).max(4.0);
    }
    const M: [f32; 11] = [1.0, 1.2, 1.6, 2.0, 2.4, 3.2, 4.0, 4.8, 6.0, 8.0, 10.0];
    let p = 10f32.powf(target.log10().floor());
    M.iter()
        .map(|m| m * p)
        .find(|&v| v >= target)
        .unwrap_or(10.0 * p)
}

/// A value-axis label: whole numbers while the labels are a whole unit or more apart, a few
/// decimals when a deep zoom puts them closer, `1.2k` for thousands.
fn format_axis_value(v: f64, step: f64) -> String {
    if step >= 1_000.0 && v.abs() >= 1_000.0 {
        let k = v / 1_000.0;
        return if (k - k.round()).abs() < 0.05 {
            format!("{:.0}k", k)
        } else {
            format!("{k:.1}k")
        };
    }
    // Just enough decimals for the labels to tell apart: the fewest (up to 3) that show the step
    // exactly, so quarter steps read 0.25 / 0.5 / 0.75 and not 0.2 / 0.5 / 0.8.
    let decimals = (0..3usize)
        .find(|d| {
            let scaled = step * 10f64.powi(*d as i32);
            (scaled - scaled.round()).abs() < 1e-6
        })
        .unwrap_or(3);
    format!("{v:.decimals$}")
}

/// The bucket size (seconds) the backend picks for a zoomed range: at most 240 buckets, in round
/// steps, down to one second. Mirrors `dashboard::zoomed_bucket_seconds`.
fn zoomed_bucket_seconds_estimate(span_ms: i64) -> u32 {
    const STEPS: [i64; 11] = [1, 5, 10, 30, 60, 120, 300, 600, 900, 1800, 3600];
    let needed = (span_ms.max(0) / 1000) / 240 + 1;
    STEPS.into_iter().find(|s| *s >= needed).unwrap_or(3600) as u32
}

/// The range to ask the database for: the view plus `CHART_PAD` of it on each side, kept inside the
/// session.
fn padded_range(view: Range, span: Range) -> Range {
    let pad = (range_width(view) as f64 * CHART_PAD) as i64;
    ((view.0 - pad).max(span.0), (view.1 + pad).min(span.1))
}

/// What the last chart reply holds, shared (not copied) with every frame that draws it.
#[derive(Clone, Default)]
struct ChartCache {
    /// The points, oldest first, aligned to absolute time (a bucket keeps its time as you pan).
    points: Rc<[ChartPoint]>,
    bucket_ms: i64,
    /// The range the request carried (`None` = the whole session).
    asked: Option<Range>,
    /// The time the points cover: `asked` kept inside the session.
    covers: Option<Range>,
    /// Some bucket has a viewer reading (old sessions have none).
    has_viewers: bool,
}

impl ChartCache {
    fn new(
        chart: &[ChartPoint],
        bucket_secs: u32,
        asked: Option<Range>,
        span: Option<Range>,
    ) -> Self {
        let covers = match (asked, span) {
            (Some((a, b)), Some((s0, s1))) => Some((a.max(s0), b.min(s1))),
            (None, Some(s)) => Some(s),
            _ => None,
        };
        Self {
            points: Rc::from(chart),
            bucket_ms: i64::from(bucket_secs) * 1000,
            asked,
            covers,
            has_viewers: !has_no_viewer_data(chart),
        }
    }
}

/// Must the database be asked again for this view? Not while what is in memory still covers it with
/// points about the right size: panning and small zooms are then served locally. Yes when the view
/// gets within a quarter of its width of an edge of the loaded range (that is not the session's own
/// end), or when the bucket size should change by 2x or more.
fn chart_needs_fetch(view: Option<Range>, span: Option<Range>, cache: &ChartCache) -> bool {
    let Some(span) = span else { return false };
    let Some(covers) = cache.covers else {
        return true;
    };
    let Some(view) = view else {
        // Whole session wanted: fine if that is what is loaded.
        return cache.asked.is_some();
    };
    let want = i64::from(zoomed_bucket_seconds_estimate(range_width(padded_range(
        view, span,
    ))));
    let have = (cache.bucket_ms / 1000).max(1);
    if have >= want * 2 || want >= have * 2 {
        return true;
    }
    if cache.asked.is_none() {
        return false; // the whole session is loaded, so every view is inside it
    }
    let margin = range_width(view) / 4;
    let left_ok = covers.0 <= span.0 || view.0 - covers.0 >= margin;
    let right_ok = covers.1 >= span.1 - FOLLOW_SLACK_MS || covers.1 - view.1 >= margin;
    !(left_ok && right_ok)
}

/// One database query at a time. A request that arrives while one runs is remembered (only the
/// latest wish is kept) and runs once the first returns, so a burst of requests costs at most two
/// queries instead of one per request.
#[derive(Default)]
struct QueryGate {
    inflight: bool,
    queued: bool,
}

impl QueryGate {
    /// A query is wanted. `true`: start it now. `false`: one is running; it will be run again then.
    fn want(&mut self) -> bool {
        if self.inflight {
            self.queued = true;
            false
        } else {
            self.inflight = true;
            true
        }
    }

    /// The running query finished. `true`: another was wanted meanwhile, start it now.
    fn done(&mut self) -> bool {
        if self.queued {
            self.queued = false;
            true
        } else {
            self.inflight = false;
            false
        }
    }
}

/// Where the chart plot was last painted, in window pixels: left, top, width, height. Written at
/// paint time and read by the wheel / drag handlers, which run later, so the pointer maps to the
/// right time and value whatever the window size.
#[derive(Clone, Default)]
struct PlotGeometry(Rc<std::cell::Cell<(f32, f32, f32, f32)>>);

impl PlotGeometry {
    fn set(&self, left: f32, width: f32) {
        let (_, top, _, height) = self.0.get();
        self.0.set((left, top, width, height));
    }

    fn set_rect(&self, left: f32, top: f32, width: f32, height: f32) {
        self.0.set((left, top, width, height));
    }

    /// `(left, width)` of the plot.
    fn plot(&self) -> (f32, f32) {
        let (left, _, width, _) = self.0.get();
        (left, width)
    }

    fn rect(&self) -> (f32, f32, f32, f32) {
        self.0.get()
    }
}

/// The state of the chart's zoom: the time range being shown (`None` = the whole session), the
/// value window, and what is being dragged. Per selected session; cleared when the session changes.
#[derive(Default)]
struct ChartZoom {
    /// The visible range, or `None` for the whole session.
    view: Option<Range>,
    /// The session's first and last activity, from the last reply that had a chart.
    span: Option<Range>,
    /// The value window (`None` = auto-fit the visible data).
    y_zoom: Option<YZoom>,
    /// A pan drag on the chart: the view and value window when it began, and the pointer there.
    pan: Option<(Range, Option<YZoom>, f32, f32)>,
    /// A drag on the overview strip: what is dragged, the view when it began, the pointer's x.
    brush: Option<(BrushDrag, Range, f32)>,
    /// When the view last changed and the database has not been asked yet.
    dirty_since: Option<Instant>,
    /// A debounce timer is running (so only one is started at a time).
    timer_pending: bool,
    /// The bucket (start time) under the pointer, for the crosshair and tooltip.
    hover: Option<i64>,
}

impl ChartZoom {
    /// Is a gesture going on or not yet settled? The live refresh waits for it, so it cannot start
    /// a query in the middle of a drag.
    fn gesture_active(&self) -> bool {
        self.pan.is_some() || self.brush.is_some() || self.dirty_since.is_some()
    }

    /// The range being looked at (`None` = the whole session).
    fn request_range(&self) -> Option<Range> {
        match (self.view, self.span) {
            (Some(v), Some(s)) if !view_is_whole(v, s) => Some(v),
            _ => None,
        }
    }

    /// The range the next request should ask for: the view with padding on each side.
    fn padded_request_range(&self) -> Option<Range> {
        self.request_range()
            .zip(self.span)
            .map(|(v, s)| padded_range(v, s))
    }

    /// The range being shown right now: the zoomed one, else the whole session.
    fn shown(&self) -> Option<Range> {
        self.view.or(self.span)
    }

    /// Show `view` (kept inside the session). `true` if that changed anything.
    fn set_view(&mut self, view: Range) -> bool {
        let Some(span) = self.span else { return false };
        let view = clamp_view(view, span);
        // The whole session is the same as "not zoomed".
        let new = (!view_is_whole(view, span)).then_some(view);
        if new == self.view {
            return false;
        }
        self.view = new;
        self.dirty_since = Some(Instant::now());
        true
    }

    /// Back to the whole session, with the values auto-fitted.
    fn reset(&mut self) {
        self.y_zoom = None;
        if self.view.is_some() {
            self.view = None;
            self.dirty_since = Some(Instant::now());
        }
    }

    /// A new reply arrived with this whole-session span. A view that was following the end slides
    /// with it; any other stays put. Returns whether the view moved.
    fn span_changed(&mut self, new_span: Range) -> bool {
        let old = self.span.replace(new_span);
        let (Some(view), Some(old)) = (self.view, old) else {
            return false;
        };
        if old == new_span {
            return false;
        }
        let moved = view_after_growth(view, old, new_span);
        self.view = (!view_is_whole(moved, new_span)).then_some(moved);
        self.view != Some(view)
    }

    /// Is a debounced query due (the view stopped changing for `CHART_DEBOUNCE`)?
    fn query_due(&self, now: Instant) -> bool {
        self.dirty_since
            .is_some_and(|t| now.saturating_duration_since(t) >= CHART_DEBOUNCE)
    }
}

/// With this many buckets or fewer inside the view the lines get a dot per point; beyond it the dots
/// would merge into a thick line, so they are left out.
const DOT_LIMIT: usize = 40;

/// `HH:MM` in the computer's time zone (like every other time shown) for a bucket start. Test
/// builds use UTC so their expected labels don't depend on the machine.
fn hhmm(epoch_ms: i64) -> String {
    #[cfg(not(test))]
    return crate::localtime::hhmm(epoch_ms);
    #[cfg(test)]
    crate::localtime::hhmm_in(epoch_ms, &chrono::Utc)
}

/// No bucket has a viewer reading (sessions recorded before viewer history existed).
fn has_no_viewer_data(chart: &[ChartPoint]) -> bool {
    chart.iter().all(|p| p.viewers.is_none())
}

/// What one frame of the chart draws, in pixels inside the plot (x from its left edge, y from its
/// top). Built from the cached points alone, so a frame costs a handful of microseconds and never
/// waits for the database.
#[derive(Default, Debug)]
struct ChartScene {
    viewers: Vec<(f32, f32)>,
    joins: Vec<(f32, f32)>,
    chats: Vec<(f32, f32)>,
    /// Full-scale tops of the two value axes (before any vertical zoom).
    left_top: f32,
    right_top: f32,
    /// Value-axis labels: `(y, value)` on each side, and their spacing in value units.
    left_ticks: Vec<(f32, f64)>,
    right_ticks: Vec<(f32, f64)>,
    left_step: f64,
    right_step: f64,
    /// Time labels: `(x, time)`, and their spacing.
    x_ticks: Vec<(f32, i64)>,
    step_ms: i64,
    /// Few points in view: draw a dot on each.
    dots: bool,
    /// The point under the pointer: its x, its three y positions, and its index.
    hover: Option<HoverMark>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct HoverMark {
    x: f32,
    /// Viewers (none when it has no reading), joins, chats.
    ys: [Option<f32>; 3],
    index: usize,
}

/// Build one frame. Only the points in view plus one on each side are touched (found by binary
/// search); the two value axes fit what is in view unless `y` zooms them, and both use the same
/// window so the lines keep their relation.
#[allow(clippy::too_many_arguments)]
fn build_scene(
    points: &[ChartPoint],
    view: Range,
    y: Option<YZoom>,
    plot_w: f32,
    plot_h: f32,
    offset_ms: i64,
    hover_ms: Option<i64>,
    has_viewers: bool,
) -> ChartScene {
    let mut scene = ChartScene::default();
    let n = points.len();
    if n == 0 || plot_w <= 1.0 || plot_h <= 1.0 {
        return scene;
    }
    let first_in = points.partition_point(|p| p.bucket_start_ms < view.0);
    let end_in = points.partition_point(|p| p.bucket_start_ms <= view.1);
    let lo = first_in.saturating_sub(1);
    let hi = (end_in + 1).min(n);
    let inside = &points[first_in.min(end_in)..end_in];
    let measured = if inside.is_empty() {
        &points[lo..hi]
    } else {
        inside
    };

    let viewers_max = measured
        .iter()
        .filter_map(|p| p.viewers)
        .max()
        .unwrap_or(0)
        .max(0) as f32;
    let counts_max = measured
        .iter()
        .map(|p| p.joins.max(p.chats))
        .max()
        .unwrap_or(0) as f32;
    scene.left_top = nice_scale_max(viewers_max);
    scene.right_top = nice_scale_max(counts_max);

    let z = y.unwrap_or_default();
    let zspan = (z.max - z.min) as f32;
    let zmin = z.min as f32;
    let px_y = |value: f32, top: f32| plot_h * (1.0 - ((value / top) - zmin) / zspan);

    scene.viewers.reserve(hi - lo);
    scene.joins.reserve(hi - lo);
    scene.chats.reserve(hi - lo);
    for p in &points[lo..hi] {
        let x = time_to_px(p.bucket_start_ms, view, plot_w);
        if let Some(v) = p.viewers {
            scene.viewers.push((x, px_y(v as f32, scene.left_top)));
        }
        scene.joins.push((x, px_y(p.joins as f32, scene.right_top)));
        scene.chats.push((x, px_y(p.chats as f32, scene.right_top)));
    }
    if !has_viewers {
        scene.viewers.clear();
    }
    scene.dots = inside.len() <= DOT_LIMIT;

    // Value labels: `Y_TICKS` evenly spaced across the shown window of each axis.
    let intervals = (Y_TICKS - 1) as f64;
    scene.left_step = f64::from(scene.left_top) * (z.max - z.min) / intervals;
    scene.right_step = f64::from(scene.right_top) * (z.max - z.min) / intervals;
    for i in 0..Y_TICKS {
        let f = i as f64 / intervals;
        let yy = plot_h * (1.0 - f as f32);
        let frac = z.min + (z.max - z.min) * f;
        scene
            .left_ticks
            .push((yy, f64::from(scene.left_top) * frac));
        scene
            .right_ticks
            .push((yy, f64::from(scene.right_top) * frac));
    }

    // Time labels at round times, positioned by the same mapping as the data.
    let (step, ticks) = time_ticks(view, offset_ms);
    scene.step_ms = step;
    scene.x_ticks = ticks
        .into_iter()
        .map(|t| (time_to_px(t, view, plot_w), t))
        .collect();

    if let Some(ms) = hover_ms {
        if let Ok(i) = points.binary_search_by_key(&ms, |p| p.bucket_start_ms) {
            let p = &points[i];
            scene.hover = Some(HoverMark {
                x: time_to_px(p.bucket_start_ms, view, plot_w),
                ys: [
                    (has_viewers)
                        .then(|| p.viewers.map(|v| px_y(v as f32, scene.left_top)))
                        .flatten(),
                    Some(px_y(p.joins as f32, scene.right_top)),
                    Some(px_y(p.chats as f32, scene.right_top)),
                ],
                index: i,
            });
        }
    }
    scene
}

/// The bucket nearest the pointer, `frac` (0..1) of the way across the plot showing `view`. `None`
/// when no bucket is within one bucket of that moment (nothing to show there).
fn nearest_bucket(points: &[ChartPoint], bucket_ms: i64, view: Range, frac: f64) -> Option<i64> {
    if points.is_empty() {
        return None;
    }
    let t = view.0 as f64 + range_width(view) as f64 * frac.clamp(0.0, 1.0);
    let i = points.partition_point(|p| (p.bucket_start_ms as f64) < t);
    let best = [i.checked_sub(1), (i < points.len()).then_some(i)]
        .into_iter()
        .flatten()
        .min_by(|&a, &b| {
            let da = (points[a].bucket_start_ms as f64 - t).abs();
            let db = (points[b].bucket_start_ms as f64 - t).abs();
            da.total_cmp(&db)
        })?;
    let gap = (points[best].bucket_start_ms as f64 - t).abs();
    (gap <= bucket_ms.max(1) as f64).then_some(points[best].bucket_start_ms)
}

/// The tooltip's text: the time, then the three values. A viewers bucket with no reading says "–",
/// not 0.
fn tooltip_rows(p: &ChartPoint) -> (String, [String; 3]) {
    (
        axis_label(p.bucket_start_ms, true),
        [
            format!(
                "Viewers {}",
                p.viewers.map_or_else(|| "–".to_string(), |v| v.to_string())
            ),
            format!("Joins {}", p.joins),
            format!("Chats {}", p.chats),
        ],
    )
}

/// The colours the chart is drawn with.
#[derive(Clone, Copy)]
struct ChartColors {
    viewers: gpui_kit::Hsla,
    joins: gpui_kit::Hsla,
    chats: gpui_kit::Hsla,
    muted: gpui_kit::Hsla,
    grid: gpui_kit::Hsla,
    axis: gpui_kit::Hsla,
    tip_bg: gpui_kit::Hsla,
    tip_fg: gpui_kit::Hsla,
    surface: gpui_kit::Hsla,
}

/// Everything the paint step needs, owned, so it can move into the canvas closure.
struct ChartPaint {
    points: Rc<[ChartPoint]>,
    view: Range,
    y: Option<YZoom>,
    hover_ms: Option<i64>,
    has_viewers: bool,
    colors: ChartColors,
    geometry: PlotGeometry,
}

#[derive(Clone, Copy)]
enum LabelAlign {
    Left,
    Center,
    Right,
}

fn shape_label(
    window: &Window,
    text: String,
    size_px: f32,
    color: gpui_kit::Hsla,
    bold: bool,
) -> gpui_kit::ShapedLine {
    let text: gpui_kit::SharedString = text.into();
    let mut font = window.text_style().font();
    if bold {
        font.weight = FontWeight::BOLD;
    }
    let run = gpui_kit::TextRun {
        len: text.len(),
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(text, px(size_px), &[run], None)
}

fn paint_label(
    window: &mut Window,
    cx: &mut App,
    line: &gpui_kit::ShapedLine,
    at: Point<gpui_kit::Pixels>,
    align: LabelAlign,
    size_px: f32,
) {
    let w = line.width();
    let x = match align {
        LabelAlign::Left => at.x,
        LabelAlign::Center => at.x - w / 2.0,
        LabelAlign::Right => at.x - w,
    };
    let _ = line.paint(
        point(x, at.y),
        px(size_px + 4.0),
        gpui_kit::TextAlign::Left,
        None,
        window,
        cx,
    );
}

fn paint_polyline(
    window: &mut Window,
    origin: Point<gpui_kit::Pixels>,
    pts: &[(f32, f32)],
    color: gpui_kit::Hsla,
) {
    if pts.len() < 2 {
        return;
    }
    let mut b = PathBuilder::stroke(px(2.0));
    b.move_to(point(origin.x + px(pts[0].0), origin.y + px(pts[0].1)));
    for &(x, y) in &pts[1..] {
        b.line_to(point(origin.x + px(x), origin.y + px(y)));
    }
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
}

fn paint_dot(
    window: &mut Window,
    origin: Point<gpui_kit::Pixels>,
    (x, y): (f32, f32),
    r: f32,
    color: gpui_kit::Hsla,
    ring: gpui_kit::Hsla,
) {
    window.paint_quad(quad(
        Bounds::new(
            point(origin.x + px(x - r), origin.y + px(y - r)),
            size(px(2.0 * r), px(2.0 * r)),
        ),
        px(r),
        color,
        px(1.0),
        ring,
        BorderStyle::default(),
    ));
}

/// Draw one frame of the chart into `bounds`.
fn paint_chart(p: ChartPaint, bounds: Bounds<gpui_kit::Pixels>, window: &mut Window, cx: &mut App) {
    let plot_w = f32::from(bounds.size.width) - CHART_LEFT_GUTTER - CHART_RIGHT_GUTTER;
    let plot_h = f32::from(bounds.size.height) - CHART_TOP_PAD - CHART_AXIS_H;
    if plot_w < 40.0 || plot_h < 40.0 {
        return;
    }
    let origin = point(
        bounds.origin.x + px(CHART_LEFT_GUTTER),
        bounds.origin.y + px(CHART_TOP_PAD),
    );
    p.geometry
        .set_rect(f32::from(origin.x), f32::from(origin.y), plot_w, plot_h);
    let c = p.colors;
    let scene = build_scene(
        &p.points,
        p.view,
        p.y,
        plot_w,
        plot_h,
        local_offset_ms(p.view.0),
        p.hover_ms,
        p.has_viewers,
    );
    let at = |x: f32, y: f32| point(origin.x + px(x), origin.y + px(y));
    const SIZE: f32 = 10.0;

    // Grid: a faint line at every value label and every time label, a firmer baseline.
    for &(y, _) in &scene.left_ticks[..scene.left_ticks.len().saturating_sub(1)] {
        window.paint_quad(fill(
            Bounds::new(at(0.0, y), size(px(plot_w), px(1.0))),
            c.grid,
        ));
    }
    for &(x, _) in &scene.x_ticks {
        window.paint_quad(fill(
            Bounds::new(at(x, 0.0), size(px(1.0), px(plot_h))),
            c.grid,
        ));
    }
    window.paint_quad(fill(
        Bounds::new(at(0.0, plot_h), size(px(plot_w), px(1.0))),
        c.axis,
    ));

    // Axis titles and value labels. The left axis is viewers, the right one joins and chats.
    let left_title = if p.has_viewers {
        shape_label(window, "Viewers".into(), SIZE, c.viewers, true)
    } else {
        shape_label(window, "No viewer data".into(), SIZE, c.muted, false)
    };
    paint_label(
        window,
        cx,
        &left_title,
        point(bounds.origin.x, bounds.origin.y + px(2.0)),
        LabelAlign::Left,
        SIZE,
    );
    let right_title = shape_label(window, "per point".into(), SIZE, c.muted, true);
    paint_label(
        window,
        cx,
        &right_title,
        point(
            bounds.origin.x + bounds.size.width,
            bounds.origin.y + px(2.0),
        ),
        LabelAlign::Right,
        SIZE,
    );
    if p.has_viewers {
        for &(y, v) in &scene.left_ticks {
            let l = shape_label(
                window,
                format_axis_value(v, scene.left_step),
                SIZE,
                c.muted,
                false,
            );
            paint_label(
                window,
                cx,
                &l,
                at(-6.0, y - SIZE / 2.0 - 1.0),
                LabelAlign::Right,
                SIZE,
            );
        }
    }
    for &(y, v) in &scene.right_ticks {
        let l = shape_label(
            window,
            format_axis_value(v, scene.right_step),
            SIZE,
            c.muted,
            false,
        );
        paint_label(
            window,
            cx,
            &l,
            at(plot_w + 6.0, y - SIZE / 2.0 - 1.0),
            LabelAlign::Left,
            SIZE,
        );
    }
    for &(x, t) in &scene.x_ticks {
        let l = shape_label(window, tick_label(t, scene.step_ms), SIZE, c.muted, false);
        paint_label(
            window,
            cx,
            &l,
            at(x, plot_h + 5.0),
            LabelAlign::Center,
            SIZE,
        );
    }

    // The lines, clipped to the plot (a value outside a zoomed window stops at its edge).
    let mask = gpui_kit::ContentMask {
        bounds: Bounds::from_corners(at(-4.0, -4.0), at(plot_w + 4.0, plot_h + 4.0)),
    };
    window.with_content_mask(Some(mask), |window| {
        paint_polyline(window, origin, &scene.chats, c.chats);
        paint_polyline(window, origin, &scene.joins, c.joins);
        paint_polyline(window, origin, &scene.viewers, c.viewers);
        if scene.dots {
            for &pt in &scene.chats {
                paint_dot(window, origin, pt, 3.0, c.chats, c.surface);
            }
            for &pt in &scene.joins {
                paint_dot(window, origin, pt, 3.0, c.joins, c.surface);
            }
            for &pt in &scene.viewers {
                paint_dot(window, origin, pt, 3.0, c.viewers, c.surface);
            }
        }
        if let Some(h) = scene.hover {
            window.paint_quad(fill(
                Bounds::new(at(h.x, 0.0), size(px(1.0), px(plot_h))),
                c.muted.opacity(0.7),
            ));
            for (y, color) in h.ys.into_iter().zip([c.viewers, c.joins, c.chats]) {
                if let Some(y) = y {
                    paint_dot(window, origin, (h.x, y), 4.5, color, c.surface);
                }
            }
        }
    });

    // The tooltip: time, then the three values.
    if let Some(h) = scene.hover {
        let (title, rows) = tooltip_rows(&p.points[h.index]);
        let title = shape_label(window, title, SIZE + 1.0, c.tip_fg, true);
        let lines: Vec<_> = rows
            .into_iter()
            .map(|r| shape_label(window, r, SIZE + 1.0, c.tip_fg, false))
            .collect();
        let text_w = lines
            .iter()
            .map(|l| f32::from(l.width()) + 14.0)
            .fold(f32::from(title.width()), f32::max);
        let box_w = text_w + 16.0;
        let box_h = 12.0 + 16.0 * (lines.len() as f32 + 1.0);
        let mut bx = h.x + 14.0;
        if bx + box_w > plot_w {
            bx = h.x - 14.0 - box_w;
        }
        let bx = bx.max(0.0);
        window.paint_quad(quad(
            Bounds::new(at(bx, 6.0), size(px(box_w), px(box_h))),
            px(6.0),
            c.tip_bg,
            px(1.0),
            c.axis,
            BorderStyle::default(),
        ));
        paint_label(
            window,
            cx,
            &title,
            at(bx + 8.0, 12.0),
            LabelAlign::Left,
            SIZE + 1.0,
        );
        for (i, (line, color)) in lines.iter().zip([c.viewers, c.joins, c.chats]).enumerate() {
            let y = 12.0 + 16.0 * (i as f32 + 1.0);
            window.paint_quad(fill(
                Bounds::new(at(bx + 8.0, y + 3.0), size(px(8.0), px(8.0))),
                color,
            ));
            paint_label(
                window,
                cx,
                line,
                at(bx + 22.0, y),
                LabelAlign::Left,
                SIZE + 1.0,
            );
        }
    }
}

/// "10 s", "5 min" or "1 h": how much time one bar covers.
fn bucket_label(secs: u32) -> String {
    match secs {
        0 => String::new(),
        s if s < 60 => format!("{s} s"),
        s if s < 3600 && s % 60 == 0 => format!("{} min", s / 60),
        s if s % 3600 == 0 => format!("{} h", s / 3600),
        s => format!("{s} s"),
    }
}

/// Narrowest / widest a statistics column can be dragged to.
const COL_MIN: f32 = 60.0;
const COL_MAX: f32 = 1500.0;

/// The window the app opens at, and the smallest it can be resized to (logical px). The tests
/// check the default column widths against these; the real values are in `run`.
#[cfg(test)]
const DEFAULT_WINDOW_W: f32 = 1040.0;
#[cfg(test)]
const MIN_WINDOW_W: f32 = 880.0;
/// Horizontal space the page takes around the table: the root's `p_4` on both sides, and the
/// table frame's own 1 px border on both sides. What is left is what the columns can use.
#[cfg(test)]
const PAGE_PAD_X: f32 = 32.0;
#[cfg(test)]
const TABLE_BORDER_X: f32 = 2.0;
/// Rough width of one header letter (11 px bold capitals) and of the sort arrow with its space.
/// A column narrower than its label plus arrow would cut the header, so this sets each column's
/// minimum width.
const HEADER_CHAR_PX: f32 = 7.0;
const SORT_ARROW_PX: f32 = 14.0;
/// Font size of the monospace cells (times, IDs, numbers) and the width of one of its characters
/// as a fraction of that size (Cascadia Mono is 0.586; a hair more leaves a safety margin).
const TABLE_MONO_PX: f32 = 11.0;
const MONO_ADVANCE: f32 = 0.6;
/// Fixed height of the header row, so the list's vertical scrollbar can start right below it.
const HEADER_H: f32 = 34.0;

/// Width `chars` monospace characters take in the table's cells.
const fn mono_text_width(chars: usize) -> f32 {
    chars as f32 * TABLE_MONO_PX * MONO_ADVANCE
}

/// Width the table's columns have to share in a window `window_w` wide.
#[cfg(test)]
fn table_avail_width(window_w: f32) -> f32 {
    window_w - PAGE_PAD_X - TABLE_BORDER_X
}

/// Smallest width a column's header label (plus the sort arrow, when it can sort) needs.
fn header_min_width(spec: &ColSpec) -> f32 {
    let arrow = if spec.sort.is_some() {
        SORT_ARROW_PX
    } else {
        0.0
    };
    (spec.label.chars().count() as f32 * HEADER_CHAR_PX + arrow + COLUMN_GAP).ceil()
}
/// A saved layout is written this long after the last drag movement.
const LAYOUT_DEBOUNCE: Duration = Duration::from_millis(500);

/// One column of a statistics table: header text, default width, the least its cells need to show
/// their content (0 = no more than the header), and (Users tab) its sort key.
struct ColSpec {
    label: &'static str,
    width: f32,
    content_min: f32,
    sort: Option<UserSort>,
}

const fn col(label: &'static str, width: f32) -> ColSpec {
    ColSpec {
        label,
        width,
        content_min: 0.0,
        sort: None,
    }
}

const fn sort_col(label: &'static str, width: f32, sort: UserSort) -> ColSpec {
    ColSpec {
        label,
        width,
        content_min: 0.0,
        sort: Some(sort),
    }
}

impl ColSpec {
    /// A column of `chars`-character monospace text (a time, a user ID): it never goes narrower
    /// than that text plus the cell padding, so a date is never cut or wrapped.
    const fn mono(mut self, chars: usize) -> Self {
        self.content_min = mono_text_width(chars) + COLUMN_GAP;
        self
    }
}

// Default widths. Every width includes the cell's side padding (`COLUMN_GAP`), and the defaults of
// each table add up to no more than the default window can show (checked by a test), so nothing
// scrolls sideways at the default size. The flex column's width is its *floor*: it grows into
// whatever is left, but never goes below it (`flex_min`).

/// Width of a 19-character time or ID in the table's monospace cells, plus the cell padding:
/// 19 × 6.6 + 8 = 133.4, rounded up. Used for every time / user-ID column.
const TIME_COL: f32 = 134.0;

const TIMELINE_COLUMNS: [ColSpec; 5] = [
    // Times are shown in the user's own time zone (see `localtime`), so the label carries no zone.
    col("TIME", TIME_COL).mono(19),
    col("TYPE", 72.0),
    col("VIEWER", 260.0),
    // The flex column: this is its width when there is room. It never goes below it (the table
    // scrolls sideways instead), and it grows into any space left over.
    col("DETAIL / MESSAGE", 420.0),
    col("COINS", 76.0),
];

const USERS_COLUMNS: [ColSpec; 9] = [
    // TikTok user IDs are up to 19 digits.
    col("USER ID", TIME_COL).mono(19),
    // The flex column (see `FLEX_MIN`): names get all the width the other columns leave.
    col("VIEWER / NICKNAME", 180.0),
    // Numeric columns: just wide enough for their header and its sort arrow.
    sort_col("CHATS", 60.0, UserSort::Chats),
    sort_col("FOLLOWS", 78.0, UserSort::Follows),
    sort_col("LIKES", 60.0, UserSort::Likes),
    sort_col("JOINS", 60.0, UserSort::Joins),
    // 11 bold capitals + the sort arrow + padding is ~99 px.
    sort_col("COINS GIVEN", 100.0, UserSort::Coins),
    sort_col("FIRST SEEN", TIME_COL, UserSort::FirstSeen).mono(19),
    // The time plus its "(+10 min)" span on one line; a longer span ("(+1 h 5 min)") wraps onto a
    // second line instead of being cut off.
    sort_col("LAST SEEN", 200.0, UserSort::LastSeen).mono(19),
];

/// One row per gift sent (never grouped by gift type).
const GIFTS_COLUMNS: [ColSpec; 5] = [
    col("TIME", TIME_COL).mono(19),
    col("SENDER", 260.0),
    col("GIFT", 280.0),
    col("QUANTITY", 84.0),
    col("COINS", 90.0),
];

/// The Contributors "Changes" timeline: when, who, what happened, and the points before → after.
const CHANGE_COLUMNS: [ColSpec; 4] = [
    col("TIME", TIME_COL).mono(19),
    col("WHO", 300.0),
    col("WHAT HAPPENED", 190.0),
    col("POINTS", 200.0),
];

/// Chat is a reading view: the message gets most of the width, name and time stay narrow.
const CHAT_COLUMNS: [ColSpec; 3] = [
    col("TIME", TIME_COL).mono(19),
    col("VIEWER", 200.0),
    col("MESSAGE", 500.0),
];

/// The tabs of the statistics page. Events and Chat both read the backend Timeline (Chat adds
/// `event_type = "chat"`); Overview shows the metric cards and charts and has no table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatsTab {
    #[default]
    Overview,
    Events,
    Chat,
    Users,
    Gifts,
    /// Top-contributor standings and how they changed over the session.
    Contributors,
}

impl StatsTab {
    const ALL: [StatsTab; 6] = [
        StatsTab::Overview,
        StatsTab::Events,
        StatsTab::Chat,
        StatsTab::Users,
        StatsTab::Gifts,
        StatsTab::Contributors,
    ];

    fn label(self) -> &'static str {
        match self {
            StatsTab::Overview => "Overview",
            StatsTab::Events => "Events",
            StatsTab::Chat => "Chat",
            StatsTab::Users => "Users",
            StatsTab::Gifts => "Gifts",
            StatsTab::Contributors => "Contributors",
        }
    }

    /// The backend table this tab reads. Overview and Contributors read the Timeline too, but only
    /// because every reply carries the metrics and chart (they ask for one row).
    fn data_tab(self) -> DetailTab {
        match self {
            StatsTab::Overview | StatsTab::Events | StatsTab::Chat | StatsTab::Contributors => {
                DetailTab::Timeline
            }
            StatsTab::Users => DetailTab::Users,
            StatsTab::Gifts => DetailTab::Gifts,
        }
    }

    /// Whether the tab shows the shared endless row list (Overview and Contributors have their
    /// own layouts).
    fn has_table(self) -> bool {
        !matches!(self, StatsTab::Overview | StatsTab::Contributors)
    }
}

/// The columns of each tab, in order.
fn table_columns(tab: StatsTab) -> &'static [ColSpec] {
    match tab {
        StatsTab::Overview | StatsTab::Events => &TIMELINE_COLUMNS,
        StatsTab::Chat => &CHAT_COLUMNS,
        StatsTab::Users => &USERS_COLUMNS,
        StatsTab::Gifts => &GIFTS_COLUMNS,
        StatsTab::Contributors => &CHANGE_COLUMNS,
    }
}

/// The column that takes the leftover width (its width is a starting size, not a fixed one).
fn flex_column(tab: StatsTab) -> usize {
    match tab {
        StatsTab::Overview | StatsTab::Events => 3,
        StatsTab::Chat => 2,
        StatsTab::Users => 1,
        StatsTab::Gifts => 2,
        StatsTab::Contributors => 1,
    }
}

/// Key of a tab in the saved `TableLayout` (Events keeps the old "timeline" key). The saved
/// layout only allows the four table keys, so the Contributors changes table has none: its
/// widths can be dragged but start from the defaults next time.
fn layout_key(tab: StatsTab) -> &'static str {
    match tab {
        StatsTab::Overview | StatsTab::Events => "timeline",
        StatsTab::Chat => "chat",
        StatsTab::Users => "users",
        StatsTab::Gifts => "gifts",
        StatsTab::Contributors => "contributors",
    }
}

fn default_widths(tab: StatsTab) -> Vec<f32> {
    table_columns(tab).iter().map(|c| c.width).collect()
}

/// Narrowest the free-text column (names, messages) may ever be: wide enough to read a name or a
/// few words, never a sliver that wraps one letter per line.
const FLEX_MIN: f32 = 180.0;
/// The Chat message column is for reading: it never goes below this.
const CHAT_FLEX_MIN: f32 = 240.0;

/// The narrowest each column of `tab` may be, in order. Every column needs room for its header
/// (and sort arrow) and is never below `COL_MIN`; the flex column is held at `FLEX_MIN`, and for
/// the message-reading Chat tab higher still.
fn min_widths(tab: StatsTab) -> Vec<f32> {
    let flex = flex_column(tab);
    table_columns(tab)
        .iter()
        .enumerate()
        .map(|(i, spec)| {
            let floor = if i == flex {
                match tab {
                    StatsTab::Chat => CHAT_FLEX_MIN,
                    _ => FLEX_MIN,
                }
            } else {
                COL_MIN
            };
            // The largest of: the plain floor, what the header + sort arrow need, and what the
            // cell's own content (a 19-character time or ID) needs.
            floor
                .max(header_min_width(spec).min(spec.width))
                .max(spec.content_min)
        })
        .collect()
}

/// Saved widths if they still describe this table (same column count); otherwise the defaults.
/// A saved width below a column's minimum is raised to it, so an old layout (or one dragged very
/// narrow) can never crush the name column.
fn resolve_widths(tab: StatsTab, saved: Option<&Vec<f32>>) -> Vec<f32> {
    match saved {
        Some(s) if s.len() == table_columns(tab).len() && s.iter().all(|w| w.is_finite()) => s
            .iter()
            .zip(min_widths(tab))
            .map(|(w, min)| w.clamp(min, COL_MAX))
            .collect(),
        _ => default_widths(tab),
    }
}

/// Total width the columns take at their set widths, including the flex column at its set width.
fn table_content_width(widths: &[f32]) -> f32 {
    widths.iter().sum()
}

/// Widths of the four tables (Events, Chat, Users, Gifts), kept in the view and saved with the
/// other settings. Overview has no table, so it reads the Events widths.
#[derive(Clone, Default)]
struct TableWidths {
    timeline: Vec<f32>,
    chat: Vec<f32>,
    users: Vec<f32>,
    gifts: Vec<f32>,
    /// The Contributors changes table: kept for this run only (never saved).
    contributors: Vec<f32>,
}

impl TableWidths {
    fn from_layout(layout: &TableLayout) -> Self {
        let get = |tab| resolve_widths(tab, layout.widths.get(layout_key(tab)));
        Self {
            timeline: get(StatsTab::Events),
            chat: get(StatsTab::Chat),
            users: get(StatsTab::Users),
            gifts: get(StatsTab::Gifts),
            contributors: default_widths(StatsTab::Contributors),
        }
    }

    fn get(&self, tab: StatsTab) -> &Vec<f32> {
        match tab {
            StatsTab::Overview | StatsTab::Events => &self.timeline,
            StatsTab::Chat => &self.chat,
            StatsTab::Users => &self.users,
            StatsTab::Gifts => &self.gifts,
            StatsTab::Contributors => &self.contributors,
        }
    }

    fn set(&mut self, tab: StatsTab, widths: Vec<f32>) {
        match tab {
            StatsTab::Overview | StatsTab::Events => self.timeline = widths,
            StatsTab::Chat => self.chat = widths,
            StatsTab::Users => self.users = widths,
            StatsTab::Gifts => self.gifts = widths,
            StatsTab::Contributors => self.contributors = widths,
        }
    }

    /// Only tables that differ from their defaults are stored ("Reset columns" removes the entry).
    fn to_layout(&self) -> TableLayout {
        let mut layout = TableLayout::default();
        for tab in [
            StatsTab::Events,
            StatsTab::Chat,
            StatsTab::Users,
            StatsTab::Gifts,
        ] {
            let widths = self.get(tab);
            if *widths != default_widths(tab) {
                layout
                    .widths
                    .insert(layout_key(tab).to_string(), widths.clone());
            }
        }
        layout
    }
}

/// New column widths for dragging the border after column `handle` by `delta` pixels from the
/// widths at the start of the drag. The flex column absorbs the change, so the border follows
/// the pointer:
/// * left of the flex column: that column grows or shrinks;
/// * the border right after the flex column: the next column changes the other way;
/// * further right: the two neighbours trade width.
///
/// `mins` holds each column's own smallest width (`min_widths`), so a drag can never crush the
/// name column or cut a header.
fn resize_columns(start: &[f32], flex: usize, handle: usize, delta: f32, mins: &[f32]) -> Vec<f32> {
    let mut w = start.to_vec();
    if handle + 1 >= w.len() {
        return w;
    }
    let min = |i: usize| mins.get(i).copied().unwrap_or(COL_MIN);
    if handle < flex {
        w[handle] = (start[handle] + delta).clamp(min(handle), COL_MAX.max(min(handle)));
    } else if handle == flex {
        w[handle + 1] =
            (start[handle + 1] - delta).clamp(min(handle + 1), COL_MAX.max(min(handle + 1)));
    } else {
        let d = delta.clamp(
            -(start[handle] - min(handle)).max(0.0),
            (start[handle + 1] - min(handle + 1)).max(0.0),
        );
        w[handle] = start[handle] + d;
        w[handle + 1] = start[handle + 1] - d;
    }
    w
}

/// A grid cell of the right width: fixed, except the flex column which grows into free space.
/// Padding and the right-hand border are inside the width (border-box), so the column lines of the
/// header and of every row sit at exactly the same x. The last column has no right border (the
/// table's own frame closes it).
fn col_div(
    widths: &[f32],
    i: usize,
    flex: usize,
    last: usize,
    grid: gpui_kit::Hsla,
) -> gpui_kit::Div {
    let d = div()
        .w(px(widths.get(i).copied().unwrap_or(100.0)))
        .px(px(COLUMN_GAP / 2.0));
    let d = if i == flex {
        d.flex_auto().min_w(px(COL_MIN))
    } else {
        d.flex_shrink_0()
    };
    if i < last {
        d.border_r_1().border_color(grid)
    } else {
        d
    }
}

/// Colour of the table's grid lines, clearly visible in light and dark: the theme border pushed
/// toward the foreground side of the background (so it never vanishes into the card).
fn grid_color(border: gpui_kit::Hsla, background: gpui_kit::Hsla) -> gpui_kit::Hsla {
    // Away from the background's lightness: lighter on dark themes, darker on light ones.
    let toward = if background.l < 0.5 { 1.0 } else { 0.0 };
    let l = border.l + (toward - border.l) * 0.18;
    gpui_kit::Hsla {
        l,
        a: 0.85,
        ..border
    }
}

/// Reading-order value of a table cell, for `SelectableText::document_order`. A copy that spans
/// several cells joins them sorted by this, so it must grow left to right, then top to bottom.
/// (32 columns per row is more than any table here has.)
fn cell_order(row_ix: usize, col: usize) -> u64 {
    row_ix as u64 * 32 + (col as u64).min(31)
}

/// A length of time as `45 s`, `10 min`, `1 h 5 min` or `2 d 3 h`: the two largest units that
/// are not zero, and nothing finer than they need (seconds only under a minute, minutes only
/// under a day). Negative input counts as zero.
fn format_duration(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    let (days, hours, mins) = (secs / 86_400, (secs / 3600) % 24, (secs / 60) % 60);
    if days > 0 {
        if hours > 0 {
            format!("{days} d {hours} h")
        } else {
            format!("{days} d")
        }
    } else if secs >= 3600 {
        if mins > 0 {
            format!("{hours} h {mins} min")
        } else {
            format!("{hours} h")
        }
    } else if secs >= 60 {
        format!("{mins} min")
    } else {
        format!("{secs} s")
    }
}

/// The span after a user's first sighting, shown next to their last-seen time: `+45 s`,
/// `+10 min`, `+1 h 5 min`, `+2 d 3 h`. Empty when there is no span (same moment, or a clock
/// that ran backwards), so the cell shows just the time instead of "(+0 s)".
fn format_span(ms: i64) -> String {
    if ms < 1000 {
        String::new()
    } else {
        format!("+{}", format_duration(ms))
    }
}

/// How long ago a moment was: `just now` (under a second, or in the future by clock skew),
/// `45 s ago`, `10 min ago`, `1 h 5 min ago`, `2 d 3 h ago`. A whole number of days reads
/// `2 d ago`; days never show minutes (`format_duration` keeps the two largest units).
fn format_ago(ms: i64) -> String {
    if ms < 1000 {
        "just now".to_string()
    } else {
        format!("{} ago", format_duration(ms))
    }
}

/// The success toast message after importing one or several session files.
fn import_success_toast(count: usize, username: Option<&str>) -> String {
    match (count, username) {
        (1, Some(user)) if !user.is_empty() => format!("Imported @{user}'s session"),
        (1, _) => "Imported 1 session".to_string(),
        (n, _) => format!("Imported {n} sessions"),
    }
}

/// Filter a dropped or selected list of file paths to only those with a `.duckdb` extension.
fn filter_duckdb_paths(paths: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    paths
        .iter()
        .filter(|p| {
            p.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("duckdb"))
        })
        .cloned()
        .collect()
}

/// The last-seen cell: the time, plus the span since first seen when there is one. The time comes
/// first and is separated by a plain space, so a copy always starts with the time.
fn last_seen_text(last_display: &str, first_ms: i64, last_ms: i64) -> String {
    let span = if first_ms > 0 && last_ms > 0 {
        format_span(last_ms - first_ms)
    } else {
        String::new()
    };
    if span.is_empty() {
        last_display.to_string()
    } else {
        format!("{last_display} ({span})")
    }
}

/// Tooltip builder for a time cell: how long ago the moment was, worked out when the tooltip is
/// built (i.e. at hover time), so it is current however long the row has been on screen.
fn ago_tooltip(at_ms: i64) -> impl Fn(&mut Window, &mut App) -> gpui_kit::AnyView + 'static {
    move |window, cx| {
        let text = if at_ms > 0 {
            format_ago(crate::storage::now_ms() - at_ms)
        } else {
            "time unknown".to_string()
        };
        Tooltip::new(text).build(window, cx)
    }
}

/// What happened to a contributor between two lists, as one readable line: `▲ 3 → 1`,
/// `▼ 1 → 2`, `NEW at 3`, `dropped out (was 2)`, or `+150 points` when only the score moved.
fn change_text(
    old_rank: Option<i64>,
    new_rank: Option<i64>,
    old_score: Option<i64>,
    new_score: Option<i64>,
) -> String {
    match (old_rank, new_rank) {
        (None, Some(n)) => format!("NEW at {n}"),
        (Some(o), None) => format!("dropped out (was {o})"),
        (Some(o), Some(n)) if n < o => format!("▲ {o} → {n}"),
        (Some(o), Some(n)) if n > o => format!("▼ {o} → {n}"),
        // Same place: the only thing that can have changed is the score.
        (Some(_), Some(_)) => match (old_score, new_score) {
            (Some(a), Some(b)) if b != a => format!("{:+} points", b - a),
            _ => "no change".to_string(),
        },
        (None, None) => String::new(),
    }
}

/// `1,200 → 1,350` for a score that changed, just the score when it did not or one end is unknown.
fn score_text(old: Option<i64>, new: Option<i64>) -> String {
    match (old, new) {
        (Some(a), Some(b)) if a != b => format!("{} → {}", format_coins(a), format_coins(b)),
        (_, Some(b)) => format_coins(b),
        (Some(a), None) => format_coins(a),
        (None, None) => "-".to_string(),
    }
}

/// Colour class of a change, for the marker in the changes timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeKind {
    Up,
    Down,
    Entered,
    Dropped,
    Points,
}

fn change_kind(old_rank: Option<i64>, new_rank: Option<i64>) -> ChangeKind {
    match (old_rank, new_rank) {
        (None, _) => ChangeKind::Entered,
        (Some(_), None) => ChangeKind::Dropped,
        (Some(o), Some(n)) if n < o => ChangeKind::Up,
        (Some(o), Some(n)) if n > o => ChangeKind::Down,
        _ => ChangeKind::Points,
    }
}

fn change_color(kind: ChangeKind, theme: &gpui_kit::component::Theme) -> gpui_kit::Hsla {
    match kind {
        ChangeKind::Up => hsla(142.0 / 360.0, 0.70, 0.45, 1.0),
        ChangeKind::Down => hsla(0.0, 0.75, 0.55, 1.0),
        ChangeKind::Entered => hsla(205.0 / 360.0, 0.85, 0.55, 1.0),
        ChangeKind::Dropped => theme.muted_foreground,
        ChangeKind::Points => hsla(42.0 / 360.0, 0.90, 0.50, 1.0),
    }
}

/// `Name (@username)` for a contributor, falling back to whichever part exists.
fn contributor_name(nickname: &str, username: &str, user_id: i64) -> String {
    match (nickname.is_empty(), username.is_empty()) {
        (false, false) => format!("{nickname} (@{username})"),
        (false, true) => nickname.to_string(),
        (true, false) => format!("@{username}"),
        (true, true) => format!("ID: {user_id}"),
    }
}

/// A small round avatar for the standings list (a plain disc when there is no picture).
fn standing_avatar(url: Option<&str>) -> AnyElement {
    let size = px(22.);
    let disc = move || {
        div()
            .w(size)
            .h(size)
            .flex_shrink_0()
            .rounded_full()
            .bg(hsla(0.0, 0.0, 0.5, 0.25))
            .into_any_element()
    };
    match url {
        Some(u) if u.starts_with("https://") => gpui_kit::img(u.to_string())
            .size(size)
            .flex_shrink_0()
            .rounded_full()
            .object_fit(gpui_kit::ObjectFit::Cover)
            .with_fallback(disc)
            .with_loading(disc)
            .into_any_element(),
        _ => disc(),
    }
}

/// The hint shown when hovering a start/end time input: the format, and which clock it reads.
fn time_filter_hint(zone: &str) -> String {
    format!("YYYY-MM-DD HH:MM:SS, your local time ({zone})")
}

/// One start/end time filter input: a fixed width that fits its short placeholder, with the format
/// hint in a tooltip. `id` must be unique among the inputs on screen.
fn time_filter_input(
    id: &'static str,
    input: &Entity<InputState>,
    hint: String,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .w(px(TIME_FILTER_W))
        .flex_shrink_0()
        .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
        .child(Input::new(input).cleanable(true))
}

/// Width of a start/end time input: its placeholder, and a full `YYYY-MM-DD HH:MM:SS` once typed.
const TIME_FILTER_W: f32 = 176.0;

/// The moment of the Contributors standings the user picked by clicking a change row (Unix ms), and
/// the user whose change it was. `None` = the latest standings, kept live.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ContributorMoment {
    at_ms: Option<i64>,
    /// The `(user_id)` of the clicked change, to highlight them in the standings.
    user_id: Option<i64>,
}

impl ContributorMoment {
    /// Looking at a past moment (not the latest)?
    fn is_past(&self) -> bool {
        self.at_ms.is_some()
    }

    /// Click a change row: show the standings at that row's moment. Clicking the row that is
    /// already selected goes back to the latest, so a second click is a simple "undo".
    fn click(&mut self, at_ms: i64, user_id: i64) {
        if self.at_ms == Some(at_ms) && self.user_id == Some(user_id) {
            *self = Self::default();
        } else {
            *self = Self {
                at_ms: Some(at_ms),
                user_id: Some(user_id),
            };
        }
    }
}

/// Is change row `at` highlighted? The clicked row is, and so is every row at the same moment: they
/// all happened in that one list.
fn change_row_selected(row_at_ms: i64, selected_at_ms: Option<i64>) -> bool {
    selected_at_ms == Some(row_at_ms)
}

/// Is this change row the exact one that was clicked (not just another at the same moment)?
fn change_row_clicked(row_at_ms: i64, row_user_id: i64, m: &ContributorMoment) -> bool {
    m.at_ms == Some(row_at_ms) && m.user_id == Some(row_user_id)
}

/// Heading of the standings block: "Latest standings" for the live list, or the moment of the one
/// being viewed: "Standings at 13:05:42" (the computer's time zone).
fn standings_heading(at_ms: Option<i64>) -> String {
    match at_ms {
        None => "Latest standings".to_string(),
        Some(ms) => format!("Standings at {}", axis_label(ms, true)),
    }
}

/// The indices of the changes that happened at the same moment as `changes[ix]` (including it).
/// (The view tints rows by comparing each row's own moment, which this defines; kept as the
/// reference the tests check that rule against.)
#[cfg(test)]
fn rows_at_same_moment(changes: &[crate::dashboard::ContributorChange], ix: usize) -> Vec<usize> {
    let Some(at) = changes.get(ix).map(|c| c.at_ms) else {
        return Vec::new();
    };
    changes
        .iter()
        .enumerate()
        .filter(|(_, c)| c.at_ms == at)
        .map(|(i, _)| i)
        .collect()
}

/// The moment to step to from the one being viewed, one *distinct* moment at a time: `forward`
/// goes to the next later moment, otherwise the previous earlier one. A tie of several changes in
/// the same list counts as one moment. Stays put at either end; with nothing selected, going back
/// starts at the newest moment and going forward does nothing.
fn step_moment(
    changes: &[crate::dashboard::ContributorChange],
    current: Option<i64>,
    forward: bool,
) -> Option<i64> {
    // `changes` is oldest → newest; distinct moments in that order.
    let mut moments: Vec<i64> = changes.iter().map(|c| c.at_ms).collect();
    moments.dedup();
    let Some(cur) = current else {
        return if forward {
            None
        } else {
            moments.last().copied()
        };
    };
    if forward {
        moments.iter().copied().find(|&m| m > cur).or(Some(cur))
    } else {
        moments
            .iter()
            .rev()
            .copied()
            .find(|&m| m < cur)
            .or(Some(cur))
    }
}

/// One selectable text cell. Empty text renders nothing (nothing to select, and an empty run adds
/// nothing but a zero-width hitbox).
fn sel(row_ix: usize, col: usize, text: impl Into<gpui_kit::SharedString>) -> AnyElement {
    let text: gpui_kit::SharedString = text.into();
    if text.is_empty() {
        return div().into_any_element();
    }
    SelectableText::new(("cell", col), text)
        .document_order(cell_order(row_ix, col))
        .into_any_element()
}

/// Quantity text: `×N` only when more than one was sent (a single gift shows nothing, like the
/// overlay).
fn gift_quantity(count: u64) -> String {
    if count > 1 {
        format!("×{}", format_count(count))
    } else {
        String::new()
    }
}

/// Key a tab's stashed table is kept under.
fn tab_slot(tab: StatsTab) -> u8 {
    match tab {
        StatsTab::Overview => 0,
        StatsTab::Events => 1,
        StatsTab::Chat => 2,
        StatsTab::Users => 3,
        StatsTab::Gifts => 4,
        StatsTab::Contributors => 5,
    }
}

/// Has the layout been still long enough to save?
fn layout_settled(changed_at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(changed_at) >= LAYOUT_DEBOUNCE
}

/// What a column-border drag carries: which border (the drag is also tracked in the view).
#[allow(dead_code)]
struct ColResize(usize);

/// The (invisible) thing GPUI shows under the pointer while dragging a column border.
struct ColResizeGhost;

impl Render for ColResizeGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// Most rows the statistics table keeps in memory, whatever the tab.
const TABLE_ROW_CAP: usize = 1000;
/// Rows asked for per older-page request (and the fixed page of the Users / Gifts tabs).
const TABLE_PAGE: u32 = 100;
/// Rows asked for per live-append request.
const TABLE_LIVE_PAGE: u32 = 200;
/// Ask for more once the viewport is this many rows from an edge.
const TABLE_EDGE: usize = 5;
/// Rows this close to the viewport are never unloaded.
const TABLE_KEEP_AWAY: usize = 100;

/// How many rows to unload from the front and the back so at most `cap` stay loaded. The side
/// farther from the viewport goes first, and nothing within `TABLE_KEEP_AWAY` rows of the
/// viewport is touched (so the cap is "about").
fn cap_plan(len: usize, first_visible: usize, visible_end: usize, cap: usize) -> (usize, usize) {
    if len <= cap {
        return (0, 0);
    }
    let excess = len - cap;
    let from_bottom = len.saturating_sub(visible_end);
    if first_visible >= from_bottom {
        (excess.min(first_visible.saturating_sub(TABLE_KEEP_AWAY)), 0)
    } else {
        (0, excess.min(from_bottom.saturating_sub(TABLE_KEEP_AWAY)))
    }
}

/// The rows the statistics table holds plus its paging state. It knows nothing about the window,
/// so every rule (dedupe, which replies are stale, what to unload) is a plain function of this
/// struct and is tested directly.
///
/// * Timeline: oldest → newest. Older rows are prepended (by cursor), live rows appended.
/// * Users / Gifts: in the backend's sort order. `base` is the position of `rows[0]` in the full
///   result, so "the next page" is always `base + rows.len()`.
///
/// `rows` is shared (`Rc<RefCell>`) because the list's row closure cannot borrow the view.
#[derive(Default)]
struct TableFeed {
    rows: Rc<RefCell<Vec<DetailRow>>>,
    tab: DetailTab,
    /// The request the rows were loaded with; every later page reuses its filters.
    base_request: DashboardRequest,
    total: u64,
    base: u64,
    /// Bumped on every reset; a reply for an older view is dropped.
    generation: u64,
    /// One request in flight per direction (and one for live rows).
    loading_up: bool,
    loading_down: bool,
    loading_live: bool,
    exhausted_up: bool,
    exhausted_down: bool,
    /// Timeline: rows near the newest end were unloaded, so live append would leave a gap. Live
    /// rows stop until "Jump to latest" reloads the newest page.
    tail_detached: bool,
}

impl TableFeed {
    fn len(&self) -> usize {
        self.rows.borrow().len()
    }

    /// Start over with a fresh first page.
    fn reset(&mut self, request: &DashboardRequest, rows: Vec<DetailRow>, total: u64) {
        self.tab = request.tab;
        self.base_request = request.clone();
        self.total = total;
        self.base = 0;
        self.generation = self.generation.wrapping_add(1);
        self.loading_up = false;
        self.loading_down = false;
        self.loading_live = false;
        self.tail_detached = false;
        let loaded = rows.len() as u64;
        if request.tab == DetailTab::Timeline {
            self.exhausted_up = loaded >= total;
            self.exhausted_down = true; // the newest end is reached by live rows, not paging
        } else {
            self.exhausted_up = true; // base is 0
            self.exhausted_down = loaded >= total;
        }
        *self.rows.borrow_mut() = rows;
    }

    /// Timeline: is the viewport near the top, with older rows still to load?
    fn wants_older(&self, first_visible: usize) -> bool {
        self.tab == DetailTab::Timeline
            && !self.loading_up
            && !self.exhausted_up
            && first_visible <= TABLE_EDGE
            && self.cursor_top().is_some()
    }

    /// Users / Gifts: is the viewport near the bottom, with more rows to load?
    fn wants_more_below(&self, visible_end: usize) -> bool {
        let len = self.len();
        self.tab != DetailTab::Timeline
            && !self.loading_down
            && !self.exhausted_down
            && len > 0
            && visible_end + TABLE_EDGE >= len
    }

    /// Users / Gifts: is the viewport near the top of a window whose earlier rows were unloaded?
    fn wants_more_above(&self, first_visible: usize) -> bool {
        self.tab != DetailTab::Timeline
            && !self.loading_up
            && self.base > 0
            && first_visible <= TABLE_EDGE
    }

    fn cursor_of(row: &DetailRow) -> Option<TimelineCursor> {
        (!row.event_key.is_empty()).then(|| TimelineCursor {
            received_at_ms: row.received_at_ms,
            event_key: row.event_key.clone(),
        })
    }

    fn cursor_top(&self) -> Option<TimelineCursor> {
        self.rows.borrow().first().and_then(Self::cursor_of)
    }

    fn cursor_bottom(&self) -> Option<TimelineCursor> {
        self.rows.borrow().last().and_then(Self::cursor_of)
    }

    /// Timeline: older rows arrive (oldest → newest) and go in front. Rows already held are
    /// skipped. A page shorter than asked for, or one with nothing new, means there is no more.
    fn prepend_older(&mut self, mut page: Vec<DetailRow>, asked: usize) -> usize {
        let received = page.len();
        let mut rows = self.rows.borrow_mut();
        page.retain(|p| !rows.iter().any(|r| r.event_key == p.event_key));
        if received < asked || page.is_empty() {
            self.exhausted_up = true;
        }
        let added = page.len();
        if added > 0 {
            page.append(&mut rows);
            *rows = page;
        }
        added
    }

    /// Timeline: newer rows arrive (oldest → newest) and go at the bottom, minus any already held.
    fn append_live(&mut self, mut page: Vec<DetailRow>) -> usize {
        let mut rows = self.rows.borrow_mut();
        page.retain(|p| !rows.iter().any(|r| r.event_key == p.event_key));
        let added = page.len();
        rows.extend(page);
        added
    }

    /// Users / Gifts: the page that starts at `offset` goes at the bottom. `None` when the rows
    /// moved since the request was made (the reply is stale).
    fn append_more(&mut self, page: Vec<DetailRow>, offset: u64, total: u64) -> Option<usize> {
        let mut rows = self.rows.borrow_mut();
        if offset != self.base + rows.len() as u64 {
            return None;
        }
        self.total = total;
        let added = page.len();
        rows.extend(page);
        if added < TABLE_PAGE as usize || self.base + rows.len() as u64 >= total {
            self.exhausted_down = true;
        }
        Some(added)
    }

    /// Users / Gifts: rows that were unloaded above come back. The backend always returns a whole
    /// page, so only the rows between `new_base` and the current base are kept.
    fn prepend_above(
        &mut self,
        mut page: Vec<DetailRow>,
        expected_base: u64,
        new_base: u64,
    ) -> usize {
        if self.base != expected_base || new_base >= expected_base {
            return 0;
        }
        page.truncate((expected_base - new_base) as usize);
        let added = page.len();
        let mut rows = self.rows.borrow_mut();
        page.append(&mut rows);
        *rows = page;
        self.base = new_base;
        added
    }

    /// A background refresh of an unchanged Users / Gifts view: the first page is overwritten in
    /// place (the list reads rows each frame, so no scroll jump) and anything beyond what is
    /// loaded is appended. Returns how many rows were appended.
    fn refresh_first_page(&mut self, reply: Vec<DetailRow>, total: u64) -> usize {
        self.total = total;
        if self.tab == DetailTab::Timeline || self.base != 0 {
            return 0;
        }
        let mut rows = self.rows.borrow_mut();
        let overlap = reply.len().min(rows.len());
        for (slot, new) in rows.iter_mut().zip(reply.iter()).take(overlap) {
            *slot = new.clone();
        }
        let extra = reply.len() - overlap;
        rows.extend(reply.into_iter().skip(overlap));
        self.exhausted_down = rows.len() as u64 >= total;
        extra
    }

    /// Unload from the front until at most `cap` rows remain (used while following the newest
    /// row, where no scroll events arrive). Returns how many were removed.
    fn trim_front(&mut self, cap: usize) -> usize {
        let mut rows = self.rows.borrow_mut();
        let n = rows.len().saturating_sub(cap);
        if n > 0 {
            rows.drain(0..n);
            self.base += n as u64;
            self.exhausted_up = false;
        }
        n
    }

    /// Enforce the row cap for the given viewport. Returns `(front, back)` rows removed, so the
    /// caller can mirror it in the list.
    fn apply_cap(&mut self, first_visible: usize, visible_end: usize) -> (usize, usize) {
        let mut rows = self.rows.borrow_mut();
        let (front, back) = cap_plan(rows.len(), first_visible, visible_end, TABLE_ROW_CAP);
        if back > 0 {
            let keep = rows.len() - back;
            rows.truncate(keep);
            if self.tab == DetailTab::Timeline {
                self.tail_detached = true;
            } else {
                self.exhausted_down = false;
            }
        }
        if front > 0 {
            rows.drain(0..front);
            self.base += front as u64;
            self.exhausted_up = false;
        }
        (front, back)
    }
}

/// One row of the "Join alerts" dropdown.
#[derive(Clone)]
struct JoinModeItem {
    mode: JoinMode,
    title: gpui_kit::SharedString,
}

impl SearchableListItem for JoinModeItem {
    type Value = JoinMode;

    fn title(&self) -> gpui_kit::SharedString {
        self.title.clone()
    }

    fn value(&self) -> &JoinMode {
        &self.mode
    }
}

/// Dropdown rows in display order, with the current slider values filled into the labels.
fn join_mode_items(secs: u32, lines: u32) -> Vec<JoinModeItem> {
    JoinMode::ALL
        .iter()
        .map(|&mode| JoinModeItem {
            mode,
            title: mode.label(secs, lines).into(),
        })
        .collect()
}

fn join_mode_index(mode: JoinMode) -> IndexPath {
    let row = JoinMode::ALL.iter().position(|m| *m == mode).unwrap_or(0);
    IndexPath::default().row(row)
}

/// Space between table columns (header and body rows share it so they stay aligned).
const COLUMN_GAP: f32 = 8.0;

/// Settings popup: ~720 px wide, but never wider than the window minus a margin.
fn popup_width(window_width: f32) -> f32 {
    (window_width - 48.0).clamp(280.0, 720.0)
}

/// Settings popup: never taller than the window minus a margin (its body scrolls past that).
fn popup_max_height(window_height: f32) -> f32 {
    (window_height - 48.0).max(240.0)
}

/// Height of the popup header (title + Close) that the scrolling body must leave room for.
const POPUP_HEADER_HEIGHT: f32 = 64.0;

/// Settings popup body: the card's maximum height minus its header. A real pixel cap is what lets
/// the body overflow and scroll with the wheel.
fn popup_body_max_height(card_max_height: f32) -> f32 {
    (card_max_height - POPUP_HEADER_HEIGHT).max(160.0)
}

/// "Repeats Only" belongs to the tab it was set on; moving to a different tab clears it, and
/// clicking the tab you are already on does not.
fn tab_switch_clears_repeat_only(from: StatsTab, to: StatsTab) -> bool {
    from != to
}

/// Below this card width two columns no longer fit side by side, so the sections stack.
fn popup_stacks_columns(card_width: f32) -> bool {
    card_width < 600.0
}

/// Below this height the whole page scrolls instead of squeezing the table to nothing.
const PAGE_MIN_HEIGHT: f32 = 520.0;

/// Primary page view modes.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum CurrentPage {
    #[default]
    Sessions,
    Detail,
}

/// Formats count with thousands comma separators.
fn format_count(count: u64) -> String {
    let s = count.to_string();
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Human-readable binary size, e.g. `12.4 MiB`. Whole bytes below 1 KiB.
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    value /= 1024.0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Everything that decides *which rows* are shown. Equal signatures = same view, so a background
/// refresh must not reset the scroll position; a different one means the user navigated.
fn view_signature(r: &DashboardRequest) -> String {
    let tab = match r.tab {
        // Chat and Events both read the timeline; the chat-only type filter already tells them
        // apart, and Overview (limit 1) must not count as the same view as a full table.
        DetailTab::Timeline => "timeline",
        DetailTab::Users => "users",
        DetailTab::Gifts => "gifts",
    };
    let tab = if r.limit == 1 { "overview" } else { tab };
    format!(
        "{:?}|{tab}|{}|{}|{}|{:?}|{}|{}|{}|{}|{:?}|{}|{}|{}|{}",
        r.session_id,
        r.search,
        r.user_search,
        r.gift_search,
        r.event_type,
        r.start_time,
        r.end_time,
        r.repeat_only,
        r.offset,
        // Re-sorting or filtering the Users table is a different view: back to the top.
        r.user_sort,
        r.sort_descending,
        r.min_chats,
        // The Contributors tab asks for more than Overview does: a different view.
        r.contributors,
        // A past moment of the standings is a different view from the latest.
        r.contributors_at.map_or(-1, |at| at)
    )
}

/// What clicking a Users column header does: a different column sorts by it with the natural
/// direction (names and times: newest/most first; counts: biggest first), the same column flips.
fn next_user_sort(current: UserSort, descending: bool, clicked: UserSort) -> (UserSort, bool) {
    if current == clicked {
        (clicked, !descending)
    } else {
        (clicked, true)
    }
}

/// ▲ ascending / ▼ descending on the active column, nothing on the others.
fn sort_indicator(active: UserSort, descending: bool, column: UserSort) -> &'static str {
    match (active == column, descending) {
        (false, _) => "",
        (true, true) => " ▼",
        (true, false) => " ▲",
    }
}

/// A stored UTC time shown in the computer's time zone, to the second:
/// `2026-11-22 06:03:09.123456` → `2026-11-22 13:03:09` in UTC+7 (stored data untouched). Test
/// builds use UTC so their expected text doesn't depend on the machine.
fn short_time(ts: &str) -> String {
    #[cfg(not(test))]
    return crate::localtime::utc_text(ts);
    #[cfg(test)]
    crate::localtime::utc_text_in(ts, &chrono::Utc)
}

/// Concrete mode a stored preference means, given what the OS reports.
/// Unknown strings behave like the default, `system`.
fn resolve_theme_mode(preference: &str, system_is_dark: bool) -> ThemeMode {
    match preference {
        "dark" => ThemeMode::Dark,
        "light" => ThemeMode::Light,
        _ => {
            if system_is_dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            }
        }
    }
}

/// Apply a preference to every window. `Theme::change` refreshes all windows,
/// including the overlay (whose own colours are fixed white-on-dark).
fn apply_theme_preference(preference: &str, cx: &mut App) {
    let system_dark = ThemeMode::from(cx.window_appearance()).is_dark();
    Theme::change(resolve_theme_mode(preference, system_dark), None, cx);
}

/// Gift display name; `Gift #id` only when the name is missing.
fn gift_label(gift_id: Option<i32>, name: &str) -> String {
    let name = name.trim();
    if !name.is_empty() {
        name.to_string()
    } else if let Some(id) = gift_id {
        format!("Gift #{id}")
    } else {
        "Gift".to_string()
    }
}

/// Timeline "detail" cell: gifts show `Name ×count`, everything else its text. TikTok `[code]`
/// emoji in a chat are shown as the Unicode emoji they stand for, so the text stays selectable
/// and copies as real emoji.
fn timeline_detail(row: &DetailRow) -> String {
    match row.event_type.as_str() {
        "gift" => format!(
            "{} ×{}",
            gift_label(row.gift_id, &row.gift_name),
            row.count.max(1)
        ),
        // TikTok batches a viewer's taps; the batch size is the row's count.
        "like" if row.count > 1 => format!("liked ×{}", format_count(row.count)),
        "like" => "liked".into(),
        _ => crate::emoji::to_unicode(&row.text),
    }
}

/// Stickers sent with a chat message, as small pictures after its text. Images are not
/// selectable (fine); a sticker TikTok sent no image for shows a small placeholder.
fn sticker_strip(row: &DetailRow) -> Option<AnyElement> {
    if row.event_type != "chat" || row.emotes.is_empty() {
        return None;
    }
    let size = px(22.);
    Some(
        h_flex()
            .flex_wrap()
            .gap_1()
            .items_center()
            .children(row.emotes.iter().map(|e| {
                match e.url.as_deref() {
                    Some(url) if url.starts_with("https://") => gpui_kit::img(url.to_string())
                        .size(size)
                        .flex_shrink_0()
                        .object_fit(gpui_kit::ObjectFit::Contain)
                        .into_any_element(),
                    _ => div()
                        .w(size)
                        .h(size)
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_sm()
                        .bg(hsla(0.0, 0.0, 0.5, 0.2))
                        .text_size(px(12.))
                        .child("?")
                        .into_any_element(),
                }
            }))
            .into_any_element(),
    )
}

/// A chat message cell body: the selectable text and, when there are any, its stickers. A
/// sticker-only message (no text) is just the stickers, so it never looks blank.
fn message_cell(ix: usize, col: usize, row: &DetailRow) -> AnyElement {
    let text = timeline_detail(row);
    let stickers = sticker_strip(row);
    if stickers.is_none() {
        return sel(ix, col, text);
    }
    v_flex()
        .gap_1()
        .when(!text.trim().is_empty(), |v| v.child(sel(ix, col, text)))
        .children(stickers)
        .into_any_element()
}

/// Formats signed coin amounts with comma separators.
fn format_coins(coins: i64) -> String {
    if coins < 0 {
        format!("-{}", format_count(coins.unsigned_abs()))
    } else {
        format_count(coins as u64)
    }
}

pub struct RecorderView {
    recorder: Recorder,
    snapshot: Snapshot,
    local_error: Option<String>,
    pending_error_toast: Option<String>,
    pending_success_toast: Option<String>,
    pending_import_single_id: Option<String>,
    last_error_revision: u64,
    current_page: CurrentPage,

    // Overlay state
    overlay_handle: Option<AnyWindowHandle>,
    overlay_view: Option<Entity<OverlayView>>,
    overlay_locked: bool,
    overlay_settings: OverlaySettings,
    show_settings_modal: bool,

    // Inputs
    recorder_username_input: Entity<InputState>,
    timeline_search_input: Entity<InputState>,
    /// The Chat tab's own message search (separate from the Events search).
    chat_search_input: Entity<InputState>,
    user_search_input: Entity<InputState>,
    gift_search_input: Entity<InputState>,
    start_time_input: Entity<InputState>,
    end_time_input: Entity<InputState>,

    // Analytics Dashboard State
    /// Which tab of the statistics page is showing (Overview when a session is opened).
    stats_tab: StatsTab,
    selected_session_id: Option<String>,
    filter_event_type: Option<String>,
    filter_repeat_only: bool,
    /// Users tab: which column the table is sorted by and in which direction.
    user_sort: UserSort,
    user_sort_descending: bool,
    /// Users tab: "Only users who chatted" (sends `min_chats = 1`).
    only_chatters: bool,
    offset: u64,

    dashboard_data: DashboardData,
    dashboard_error: Option<String>,
    is_loading_query: bool,
    query_generation: u64,

    // Session deletion (confirmation lives in a modal dialog; this only guards the in-flight request)
    is_deleting: bool,
    is_importing: bool,
    // Continue / Mark Stopped on interrupted sessions: one request at a time
    session_action_pending: bool,

    // Appearance: "system" | "light" | "dark"; saves are serialized via `theme_saving`
    theme_preference: String,
    theme_saving: bool,

    // Overlay look sliders. Dragging previews live; the save is debounced and latest-only.
    join_secs_slider: Entity<SliderState>,
    join_lines_slider: Entity<SliderState>,
    scale_slider: Entity<SliderState>,
    opacity_slider: Entity<SliderState>,
    brightness_slider: Entity<SliderState>,
    /// "Join alerts" dropdown (Always show / Time based / Line based / Disabled).
    join_mode_select: Entity<SelectState<Vec<JoinModeItem>>>,
    /// A save is running; the newest settings are re-saved right after it finishes.
    settings_save_inflight: bool,
    settings_save_dirty: bool,

    // Layout scroll handles
    session_list_scroll_handle: ScrollHandle,
    /// The statistics table's rows and paging state, and the list that shows them.
    table_feed: TableFeed,
    table_list: ListState,
    /// Scroll position of the Contributors changes list.
    contributor_scroll: ScrollHandle,
    /// The past moment of the Contributors standings being viewed (or the live list).
    contributor_moment: ContributorMoment,
    /// Sideways scroll position of the statistics table (header and rows move together).
    table_hscroll: ScrollHandle,
    /// Zoom / pan state of the Overview charts (per selected session, not saved).
    chart_zoom: ChartZoom,
    /// Where the charts and the overview strip were painted (for mapping the pointer to a time).
    chart_plot: PlotGeometry,
    brush_plot: PlotGeometry,
    /// The session the zoom belongs to; a different session starts from the whole session.
    chart_zoom_session: Option<String>,
    /// The points of the last chart reply, shared with every frame that draws them.
    chart_cache: ChartCache,
    /// At most one dashboard query runs at a time; a newer wish waits and runs when it returns.
    dash_gate: QueryGate,
    /// The table of every tab that is not showing (rows, paging state and scroll position), so
    /// switching back is instant. Dropped when the session changes.
    stashed_tables: std::collections::HashMap<u8, (TableFeed, ListState)>,
    /// Column widths of every table, and the drag in progress: (tab, border, widths at the start,
    /// pointer x at the start).
    col_widths: TableWidths,
    col_drag: Option<(StatsTab, usize, Vec<f32>, f32)>,
    /// When the widths last changed, for the debounced save.
    col_changed_at: Option<Instant>,
    /// Rows `[first, end)` the list last reported as visible.
    table_view: (usize, usize),
    /// Live rows that arrived while the Timeline was scrolled up.
    table_unseen: usize,
    /// The one scroll area under the toolbar (sessions + statistics).
    page_scroll_handle: ScrollHandle,
    /// Scroll position of the Settings popup body.
    settings_scroll_handle: ScrollHandle,
    /// Focus target for the popup, so Escape reaches its key handler.
    settings_focus: gpui_kit::FocusHandle,
    /// Focus target for the statistics table. With nothing focused GPUI dispatches keys from the
    /// window root, where Ctrl+C would not reach the Root's Copy binding; focusing the table on a
    /// click keeps the key path inside the Root so selected text can be copied.
    table_focus: gpui_kit::FocusHandle,
    /// Signature of the last view whose data was shown (see `view_signature`).
    last_view_key: Option<String>,

    _subscriptions: Vec<Subscription>,
    _poll_task: Task<()>,
}

impl RecorderView {
    pub fn new(
        recorder: Recorder,
        inputs: (
            Entity<InputState>, // recorder username
            Entity<InputState>, // timeline search
            Entity<InputState>, // user search
            Entity<InputState>, // gift search
            Entity<InputState>, // start time
            Entity<InputState>, // end time
        ),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (
            recorder_username_input,
            timeline_search_input,
            user_search_input,
            gift_search_input,
            start_time_input,
            end_time_input,
        ) = inputs;

        let recorder_for_lock = recorder.clone();
        let snapshot = recorder.snapshot();
        let overlay_settings = recorder.overlay_settings().clamped();
        let theme_preference = recorder.theme_preference();
        let last_error_revision = snapshot.error_revision;

        let mut subscriptions = Vec::new();

        // Sliders: 1:1 integer steps over each setting's real range.
        let make_slider =
            |cx: &mut Context<Self>, range: &std::ops::RangeInclusive<u32>, v: u32| {
                cx.new(|_| {
                    SliderState::new()
                        .min(*range.start() as f32)
                        .max(*range.end() as f32)
                        .step(1.0)
                        .default_value(v as f32)
                })
            };
        let join_secs_slider = make_slider(
            cx,
            &OverlaySettings::JOIN_SECS,
            overlay_settings.join_duration_secs,
        );
        let join_lines_slider = make_slider(
            cx,
            &OverlaySettings::JOIN_LINES,
            overlay_settings.join_max_lines,
        );
        let scale_slider = make_slider(cx, &OverlaySettings::SCALE, overlay_settings.scale_percent);
        let opacity_slider = make_slider(
            cx,
            &OverlaySettings::OPACITY,
            overlay_settings.background_opacity,
        );
        let brightness_slider = make_slider(
            cx,
            &OverlaySettings::BRIGHTNESS,
            overlay_settings.background_brightness,
        );

        // Each slider: `Change` previews immediately (no DB), `Release` commits right away.
        // Keyboard/AT steps emit `Release` too, so every path ends in a save.
        let join_mode_select = cx.new(|cx| {
            SelectState::new(
                join_mode_items(
                    overlay_settings.join_duration_secs,
                    overlay_settings.join_max_lines,
                ),
                Some(join_mode_index(overlay_settings.join_mode)),
                window,
                cx,
            )
        });

        let setters: [(&Entity<SliderState>, fn(&mut OverlaySettings, u32)); 5] = [
            (&join_secs_slider, |s, v| s.join_duration_secs = v),
            (&join_lines_slider, |s, v| s.join_max_lines = v),
            (&scale_slider, |s, v| s.scale_percent = v),
            (&opacity_slider, |s, v| s.background_opacity = v),
            (&brightness_slider, |s, v| s.background_brightness = v),
        ];
        for (slider, set) in setters {
            subscriptions.push(cx.subscribe_in(
                slider,
                window,
                move |this: &mut Self, _s, event: &SliderEvent, window, cx| {
                    let (value, release) = match event {
                        SliderEvent::Change(v) => (v.end().round().max(0.0) as u32, false),
                        SliderEvent::Release(v) => (v.end().round().max(0.0) as u32, true),
                    };
                    set(&mut this.overlay_settings, value);
                    // The dropdown labels quote the slider values ("show for 5 seconds").
                    this.refresh_join_mode_labels(window, cx);
                    if release {
                        this.save_overlay_setting_change(cx);
                    } else {
                        this.preview_overlay_settings(cx);
                    }
                },
            ));
        }

        // Choosing a join mode applies live and saves through the normal background save.
        subscriptions.push(cx.subscribe_in(
            &join_mode_select,
            window,
            |this: &mut Self, _s, event: &SelectEvent<Vec<JoinModeItem>>, _window, cx| {
                let SelectEvent::Confirm(Some(mode)) = event else {
                    return;
                };
                if this.overlay_settings.join_mode != *mode {
                    this.overlay_settings.join_mode = *mode;
                    this.save_overlay_setting_change(cx);
                }
            },
        ));

        // Follow Windows light/dark changes while the preference is "system".
        // `observe_window_appearance` fires from the platform's own change event (no polling);
        // the subscription lives in `_subscriptions`, so it is not dropped.
        subscriptions.push(window.observe_window_appearance(|window, cx| {
            let _ = window;
            // Re-read the stored choice each time: manual Light/Dark must not be overridden.
            let preference = cx
                .try_global::<CurrentThemePreference>()
                .map(|p| p.0.clone())
                .unwrap_or_else(|| "system".to_string());
            if preference == "system" {
                apply_theme_preference("system", cx);
            }
        }));

        // Enter key on recorder username triggers connect
        subscriptions.push(cx.subscribe(
            &recorder_username_input,
            |this: &mut Self, _input, event: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.handle_connect(cx);
                }
            },
        ));

        // The Chat tab's own message search.
        let chat_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search chat messages or viewer names…")
        });

        // Enter key on filter inputs triggers query
        for input in [
            &chat_search_input,
            &timeline_search_input,
            &user_search_input,
            &gift_search_input,
            &start_time_input,
            &end_time_input,
        ] {
            subscriptions.push(cx.subscribe(
                input,
                |this: &mut Self, _input, event: &InputEvent, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.offset = 0;
                        this.trigger_dashboard_query(cx);
                    }
                },
            ));
        }

        // Periodic polling: 250ms for live snapshot, 2s for dashboard metrics during active recording
        let poll_task = cx.spawn(async move |this, cx| {
            let mut tick_counter: u32 = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                tick_counter = tick_counter.wrapping_add(1);
                let poll_dashboard = tick_counter % 8 == 0; // ~2 seconds

                let result = this.update(cx, |view, cx| {
                    view.poll(cx, poll_dashboard);
                });
                if result.is_err() {
                    break;
                }
            }
        });

        let mut view = Self {
            recorder,
            snapshot,
            local_error: None,
            pending_error_toast: None,
            pending_success_toast: None,
            pending_import_single_id: None,
            last_error_revision,
            current_page: CurrentPage::Sessions,

            overlay_handle: None,
            overlay_view: None,
            // Restore the lock mode the overlay was left in; a first run starts locked.
            overlay_locked: {
                let saved = recorder_for_lock.overlay_window_state();
                if saved.bounds.is_some() || saved.open {
                    saved.locked
                } else {
                    true
                }
            },
            overlay_settings,
            show_settings_modal: false,

            recorder_username_input,
            timeline_search_input,
            chat_search_input,
            user_search_input,
            gift_search_input,
            start_time_input,
            end_time_input,

            stats_tab: StatsTab::Overview,
            selected_session_id: None,
            filter_event_type: None,
            filter_repeat_only: false,
            // Default: most joins first.
            user_sort: UserSort::Joins,
            user_sort_descending: true,
            only_chatters: false,
            offset: 0,

            dashboard_data: DashboardData::default(),
            dashboard_error: None,
            is_loading_query: false,
            query_generation: 0,

            is_deleting: false,
            is_importing: false,
            session_action_pending: false,

            theme_preference,
            theme_saving: false,

            join_secs_slider,
            join_lines_slider,
            scale_slider,
            opacity_slider,
            brightness_slider,
            join_mode_select,
            settings_save_inflight: false,
            settings_save_dirty: false,

            session_list_scroll_handle: ScrollHandle::new(),
            table_feed: TableFeed::default(),
            contributor_scroll: ScrollHandle::new(),
            contributor_moment: ContributorMoment::default(),
            table_hscroll: ScrollHandle::new(),
            chart_zoom: ChartZoom::default(),
            chart_plot: PlotGeometry::default(),
            brush_plot: PlotGeometry::default(),
            chart_zoom_session: None,
            chart_cache: ChartCache::default(),
            dash_gate: QueryGate::default(),
            stashed_tables: std::collections::HashMap::new(),
            // Saved widths (restored at launch); a table whose column count changed uses defaults.
            col_widths: TableWidths::from_layout(&recorder_for_lock.table_layout()),
            col_drag: None,
            col_changed_at: None,
            table_list: Self::make_table_list(DetailTab::Timeline, 0, cx),
            table_view: (0, 0),
            table_unseen: 0,
            page_scroll_handle: ScrollHandle::new(),
            settings_scroll_handle: ScrollHandle::new(),
            settings_focus: cx.focus_handle(),
            table_focus: cx.focus_handle(),
            last_view_key: None,

            _subscriptions: subscriptions,
            _poll_task: poll_task,
        };

        // Initial query to populate session list
        view.trigger_dashboard_query(cx);
        Self::schedule_overlay_restore(cx);
        view
    }

    /// Reopen the overlay once the main window exists (if it was open when the app last quit).
    fn schedule_overlay_restore(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |view, cx| view.restore_overlay(cx));
        })
        .detach();
    }

    fn poll(&mut self, cx: &mut Context<Self>, poll_dashboard: bool) {
        let was_active = self.snapshot.active;
        self.snapshot = self.recorder.snapshot();
        let just_finished = was_active && !self.snapshot.active;

        if self.snapshot.active && poll_dashboard {
            // While the chart is being dragged or zoomed the live refresh waits (the gesture's own
            // settled query brings everything up to date), so it cannot start a query mid-gesture.
            let charting = self.stats_tab == StatsTab::Overview && self.chart_zoom.gesture_active();
            if !charting {
                self.trigger_dashboard_query(cx);
            }
            // Timeline: new rows are fetched by cursor so nothing already loaded moves.
            self.load_table_live(cx);
        } else if just_finished {
            // Final refresh so session status transitions from RECORDING to STOPPED or LIVE ENDED in the session list
            self.trigger_dashboard_query(cx);
        }

        self.poll_table(cx);
        self.flush_col_widths_if_settled(cx);
        self.flush_chart_zoom(cx);

        // Verify if overlay is still alive
        let _ = self.is_overlay_open(cx);
        cx.notify();
    }

    fn is_overlay_open(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(handle) = self.overlay_handle {
            if handle.update(cx, |_, _, _| ()).is_ok() {
                return true;
            }
        }
        self.overlay_handle = None;
        self.overlay_view = None;
        false
    }

    /// Remember whether the overlay is open and locked (and where it is, when known). The save
    /// waits for the database writer, so it runs on the background executor.
    fn save_overlay_window(&self, open: bool, bounds: Option<[f32; 4]>, cx: &mut Context<Self>) {
        let mut state = self.recorder.overlay_window_state();
        state.open = open;
        state.locked = self.overlay_locked;
        if bounds.is_some() {
            state.bounds = bounds;
        }
        let recorder = self.recorder.clone();
        cx.background_executor()
            .spawn(async move {
                let _ = recorder.save_overlay_window_state(state);
            })
            .detach();
    }

    fn handle_toggle_overlay(&mut self, cx: &mut Context<Self>) {
        if self.is_overlay_open(cx) {
            // The final position goes in with `open = false`, so the next launch stays closed.
            let bounds = self
                .overlay_view
                .as_ref()
                .and_then(|v| v.read(cx).last_bounds());
            if let Some(handle) = self.overlay_handle.take() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            self.overlay_view = None;
            self.save_overlay_window(false, bounds, cx);
        } else {
            self.open_overlay_window(cx);
        }
        cx.notify();
    }

    /// Open the overlay in the current lock mode and remember that it is open.
    fn open_overlay_window(&mut self, cx: &mut Context<Self>) {
        match open_overlay(self.recorder.clone(), self.overlay_locked, cx) {
            Ok((handle, view)) => {
                self.overlay_handle = Some(handle);
                self.overlay_view = Some(view);
                self.save_overlay_window(true, None, cx);
            }
            Err(err) => {
                self.local_error = Some(err.clone());
                self.pending_error_toast = Some(err);
            }
        }
    }

    /// At launch: bring the overlay back if it was open when the app last quit.
    pub fn restore_overlay(&mut self, cx: &mut Context<Self>) {
        if self.recorder.overlay_window_state().open && !self.is_overlay_open(cx) {
            self.open_overlay_window(cx);
            cx.notify();
        }
    }

    fn handle_toggle_lock(&mut self, cx: &mut Context<Self>) {
        self.overlay_locked = !self.overlay_locked;
        let locked = self.overlay_locked;
        // Saved right away; `open` stays whatever it currently is.
        let open = self.recorder.overlay_window_state().open;
        self.save_overlay_window(open, None, cx);
        if self.is_overlay_open(cx) {
            if let Some(ref view) = self.overlay_view {
                view.update(cx, |v, _| {
                    v.set_locked(locked);
                });
            }
            if let Some(handle) = self.overlay_handle {
                let settings = self.overlay_settings.clone();
                let res = handle.update(cx, |_, window, _| {
                    crate::native::apply_overlay(window, locked, &settings)
                });
                if let Ok(Err(err)) = res {
                    self.local_error = Some(err.clone());
                    self.pending_error_toast = Some(err);
                }
            }
        }
        cx.notify();
    }

    /// Apply the current settings to the open overlay without touching the database. Used while a
    /// slider is being dragged, so the overlay follows the thumb frame by frame.
    fn preview_overlay_settings(&mut self, cx: &mut Context<Self>) {
        self.overlay_settings = self.overlay_settings.clone().clamped();
        if self.is_overlay_open(cx) {
            if let Some(ref view) = self.overlay_view {
                let s = self.overlay_settings.clone();
                view.update(cx, |v, _| v.update_settings(s));
            }
        }
        cx.notify();
    }

    /// Persist the current settings. Only one save runs at a time, and whatever the settings are
    /// when it finishes is saved next, so an older value can never overwrite a newer one.
    fn persist_overlay_settings(&mut self, cx: &mut Context<Self>) {
        if self.settings_save_inflight {
            self.settings_save_dirty = true;
            return;
        }
        self.settings_save_inflight = true;
        self.settings_save_dirty = false;
        let settings = self.overlay_settings.clone();
        let recorder = self.recorder.clone();
        // save_overlay_settings blocks on the DuckDB writer: background executor only.
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { recorder.save_overlay_settings(settings) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.settings_save_inflight = false;
                if let Err(err) = res {
                    view.local_error = Some(err.clone());
                    view.pending_error_toast = Some(err);
                }
                if view.settings_save_dirty {
                    view.persist_overlay_settings(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_overlay_setting_change(&mut self, cx: &mut Context<Self>) {
        self.overlay_settings = self.overlay_settings.clone().clamped();
        self.persist_overlay_settings(cx);

        if self.is_overlay_open(cx) {
            let current_settings = self.overlay_settings.clone();
            if let Some(ref view) = self.overlay_view {
                let s = current_settings.clone();
                view.update(cx, |v, _| {
                    v.update_settings(s);
                });
            }
            if let Some(handle) = self.overlay_handle {
                let locked = self.overlay_locked;
                let res = handle.update(cx, |_, window, _| {
                    crate::native::apply_overlay(window, locked, &current_settings)
                });
                if let Ok(Err(err)) = res {
                    self.local_error = Some(err.clone());
                    self.pending_error_toast = Some(err);
                }
            }
        }
        cx.notify();
    }

    /// The dropdown labels quote the slider values ("show for 5 seconds"); keep them current.
    fn refresh_join_mode_labels(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = join_mode_items(
            self.overlay_settings.join_duration_secs,
            self.overlay_settings.join_max_lines,
        );
        self.join_mode_select
            .update(cx, |select, cx| select.set_items(items, window, cx));
    }

    /// A reply that carries a chart arrived: remember the session's whole span (the zoom limits),
    /// reset the zoom if the session changed, and let a view that follows the end slide along as
    /// the recording grows. If the view moved, the points are asked for again (debounced).
    fn note_chart_reply(&mut self, data: &DashboardData, cx: &mut Context<Self>) {
        let session = data.selected.as_ref().map(|s| s.session_id.clone());
        if session != self.chart_zoom_session {
            // A different session: zoom is per session, so start from the whole one. If the old
            // zoom put a range on this request, the points that came back are for that range, so
            // ask again for the whole session.
            let had_zoom = self.chart_zoom.view.is_some();
            self.chart_zoom = ChartZoom::default();
            self.chart_zoom_session = session;
            if had_zoom {
                self.chart_zoom_touched(cx);
            }
            // A moment picked in another session means nothing here: show this one's latest.
            if self.contributor_moment.is_past() {
                self.contributor_moment = ContributorMoment::default();
                self.trigger_dashboard_query(cx);
            }
        }
        if let Some(span) = data.chart_span {
            // A view that follows the end slides along as the recording grows; the reply's points
            // were for the old range, so ask again for the new one (debounced like any other move).
            if self.chart_zoom.span_changed(span) {
                self.chart_zoom_touched(cx);
            }
        }
    }

    /// The view changed: remember when, and make sure a timer will look at it once it has stopped
    /// changing for `CHART_DEBOUNCE`. One timer at a time; a change while it runs just pushes the due
    /// time back, and the timer re-arms itself until the view settles. Nothing here touches the
    /// database: that is `flush_chart_zoom`, once, after the gesture.
    fn chart_zoom_touched(&mut self, cx: &mut Context<Self>) {
        self.chart_zoom.dirty_since = Some(Instant::now());
        if self.chart_zoom.timer_pending {
            return;
        }
        self.chart_zoom.timer_pending = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(CHART_DEBOUNCE + Duration::from_millis(15))
                    .await;
                let again = this
                    .update(cx, |view, cx| {
                        if view.chart_zoom.query_due(Instant::now()) {
                            view.chart_zoom.timer_pending = false;
                            view.flush_chart_zoom(cx);
                            false
                        } else if view.chart_zoom.dirty_since.is_some() {
                            true // moved again meanwhile: wait for it to settle
                        } else {
                            view.chart_zoom.timer_pending = false;
                            false
                        }
                    })
                    .unwrap_or(false);
                if !again {
                    break;
                }
            }
        })
        .detach();
    }

    /// The mouse wheel over the chart.
    ///
    /// * plain wheel: zoom the time axis around the pointer;
    /// * Ctrl (or Alt) + wheel: zoom the value axes around the pointer;
    /// * Shift + wheel, or a sideways swipe: move left / right.
    ///
    /// Only the local view changes (and the view is told to redraw only when it did); the points
    /// already in memory are drawn at once. Returns whether the wheel was used (so the page does not
    /// scroll under the pointer).
    fn chart_wheel(&mut self, event: &gpui_kit::ScrollEvent, cx: &mut Context<Self>) -> bool {
        let (Some(view), Some(span)) = (self.chart_zoom.shown(), self.chart_zoom.span) else {
            return false; // nothing to zoom yet: let the page scroll
        };
        let delta = event.delta.pixel_delta(px(40.));
        let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
        let changed;
        if event.modifiers.control || event.modifiers.alt {
            let (_, top, _, height) = self.chart_plot.rect();
            let anchor = 1.0 - plot_anchor(f32::from(event.position.y), top, height);
            let next = zoom_y_range(self.chart_zoom.y_zoom, wheel_zoom_factor(dy), anchor);
            changed = next != self.chart_zoom.y_zoom;
            self.chart_zoom.y_zoom = next;
        } else if event.modifiers.shift {
            // A horizontal gesture (or Shift + wheel, which Windows reports as horizontal) moves
            // sideways; a notch moves a tenth of what is visible.
            let steps = if dx != 0.0 { dx } else { dy } / 40.0;
            let by = (range_width(view) as f64 * 0.1 * f64::from(steps)) as i64;
            changed = self.chart_zoom.set_view(pan_view(view, span, -by));
        } else {
            let (left, width) = self.chart_plot.plot();
            let anchor = plot_anchor(f32::from(event.position.x), left, width);
            changed =
                self.chart_zoom
                    .set_view(zoom_view(view, span, wheel_zoom_factor(dy), anchor));
        }
        if changed {
            self.chart_zoom.hover = None;
            self.chart_zoom_touched(cx);
            cx.notify();
        }
        true
    }

    /// The zoom buttons: `factor > 1` zooms in on the middle of what is shown, `< 1` zooms out.
    fn chart_zoom_by(&mut self, factor: f64, cx: &mut Context<Self>) {
        if let (Some(view), Some(span)) = (self.chart_zoom.shown(), self.chart_zoom.span) {
            if self.chart_zoom.set_view(zoom_view(view, span, factor, 0.5)) {
                self.chart_zoom_touched(cx);
                cx.notify();
            }
        }
    }

    /// "Whole session": back to the full range, with the values auto-fitted.
    fn chart_zoom_reset(&mut self, cx: &mut Context<Self>) {
        self.chart_zoom.reset();
        self.chart_zoom.pan = None;
        self.chart_zoom.brush = None;
        self.chart_zoom_touched(cx);
        cx.notify();
    }

    /// "Fit": the value axes auto-fit the visible data again.
    fn chart_fit_y(&mut self, cx: &mut Context<Self>) {
        if self.chart_zoom.y_zoom.take().is_some() {
            cx.notify();
        }
    }

    /// A press on the chart starts a drag.
    fn chart_pan_begin(&mut self, x: f32, y: f32) {
        if let Some(view) = self.chart_zoom.shown() {
            self.chart_zoom.pan = Some((view, self.chart_zoom.y_zoom, x, y));
        }
    }

    /// The pointer moved during a drag: the chart follows it one to one. Sideways moves time; when
    /// the values are zoomed, up and down move them too. Only a real change redraws.
    fn chart_pan_move(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        let (Some((start, y_start, x0, y0)), Some(span)) =
            (self.chart_zoom.pan, self.chart_zoom.span)
        else {
            return;
        };
        let (_, top_unused, width, height) = self.chart_plot.rect();
        let _ = top_unused;
        let by = pixels_to_ms(start, width, x - x0);
        let mut changed = self.chart_zoom.set_view(pan_view(start, span, -by));
        if let Some(z) = y_start {
            // Dragging down brings higher values into view.
            let frac = if height > 1.0 {
                f64::from(y - y0) / f64::from(height) * (z.max - z.min)
            } else {
                0.0
            };
            let next = pan_y_range(Some(z), frac);
            if next != self.chart_zoom.y_zoom {
                self.chart_zoom.y_zoom = next;
                changed = true;
            }
        }
        if changed {
            self.chart_zoom_touched(cx);
            cx.notify();
        }
    }

    /// The pointer moved over the chart without a button: show the crosshair at the nearest bucket.
    /// Redraws only when the bucket under the pointer changed.
    fn chart_hover(&mut self, x: f32, cx: &mut Context<Self>) {
        let Some(view) = self.chart_zoom.shown() else {
            return;
        };
        let (left, width) = self.chart_plot.plot();
        let cache = &self.chart_cache;
        let frac = plot_anchor(x, left, width);
        let inside = x >= left && x <= left + width;
        let hit = inside
            .then(|| nearest_bucket(&cache.points, cache.bucket_ms, view, frac))
            .flatten();
        if hit != self.chart_zoom.hover {
            self.chart_zoom.hover = hit;
            cx.notify();
        }
    }

    fn chart_hover_end(&mut self, cx: &mut Context<Self>) {
        if self.chart_zoom.hover.take().is_some() {
            cx.notify();
        }
    }

    /// A press on the overview strip: grab the window's edge or middle, or jump the window there.
    fn brush_begin(&mut self, x: f32, cx: &mut Context<Self>) {
        let (Some(view), Some(span)) = (self.chart_zoom.shown(), self.chart_zoom.span) else {
            return;
        };
        let (left, width) = self.brush_plot.plot();
        let at = plot_anchor(x, left, width);
        let frac = view_fractions(view, span);
        let mode = match brush_hit(frac, at, BRUSH_EDGE) {
            Some(mode) => mode,
            None => {
                // A press outside the window recentres it there, then drags it from that spot.
                let time = span.0 + (range_width(span) as f64 * at) as i64;
                let centred = centered_view(time, range_width(view), span);
                if self.chart_zoom.set_view(centred) {
                    self.chart_zoom_touched(cx);
                    cx.notify();
                }
                BrushDrag::Move
            }
        };
        let start = self.chart_zoom.shown().unwrap_or(view);
        self.chart_zoom.brush = Some((mode, start, x));
    }

    fn brush_move(&mut self, x: f32, cx: &mut Context<Self>) {
        let (Some((mode, start, x0)), Some(span)) = (self.chart_zoom.brush, self.chart_zoom.span)
        else {
            return;
        };
        let (_, width) = self.brush_plot.plot();
        // The strip shows the whole session, so a pixel of dragging is session time, not view time.
        let by = pixels_to_ms(span, width, x - x0);
        if self
            .chart_zoom
            .set_view(brush_drag_view(start, span, mode, by))
        {
            self.chart_zoom_touched(cx);
            cx.notify();
        }
    }

    /// The button went up: the gesture is over. The debounce timer (already running) then asks the
    /// database once, if what is in memory no longer covers the view.
    fn chart_drag_end(&mut self) {
        self.chart_zoom.pan = None;
        self.chart_zoom.brush = None;
    }

    /// The view stopped changing: ask the database for points only if the ones in memory no longer
    /// cover it (it came near the edge of what was loaded, or the bucket size should change by 2x).
    /// Otherwise nothing is queried: panning and small zooms are served from memory.
    fn flush_chart_zoom(&mut self, cx: &mut Context<Self>) {
        self.chart_zoom.dirty_since = None;
        if self.stats_tab != StatsTab::Overview || self.current_page != CurrentPage::Detail {
            return;
        }
        if self.chart_zoom.pan.is_some() || self.chart_zoom.brush.is_some() {
            // Still dragging (a pause longer than the debounce): wait for the button to go up.
            self.chart_zoom_touched(cx);
            return;
        }
        if chart_needs_fetch(
            self.chart_zoom.view,
            self.chart_zoom.span,
            &self.chart_cache,
        ) {
            self.trigger_dashboard_query(cx);
        }
    }

    /// What the visible tab asks the backend for. Each tab sends only the filters it shows, so
    /// nothing is filtered by an input that is hidden on that tab.
    fn current_request(&self, cx: &Context<Self>) -> DashboardRequest {
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let mut r = DashboardRequest {
            session_id: self.selected_session_id.clone(),
            tab: self.stats_tab.data_tab(),
            // The statistics table pages by offset; the cursor fields stay unset.
            offset: self.offset,
            // A zoomed chart asks for its range plus half of it on each side (so panning and small
            // zooms are served from memory) at the bucket size for it; `None` = whole session.
            chart_range: self.chart_zoom.padded_request_range(),
            ..Default::default()
        };
        match self.stats_tab {
            // The cards and charts come with every reply; one row is all this tab needs.
            StatsTab::Overview => r.limit = 1,
            // Same one row, plus the standings and their changes (only asked for here).
            StatsTab::Contributors => {
                r.limit = 1;
                r.contributors = true;
                // A clicked change row pins the standings to its moment; the ~2 s refresh keeps
                // asking for that same moment until "Back to latest".
                r.contributors_at = self.contributor_moment.at_ms;
            }
            StatsTab::Events => {
                r.search = text(&self.timeline_search_input);
                r.user_search = text(&self.user_search_input);
                r.gift_search = text(&self.gift_search_input);
                r.event_type = self.filter_event_type.clone();
                r.start_time = text(&self.start_time_input);
                r.end_time = text(&self.end_time_input);
                r.repeat_only = self.filter_repeat_only;
            }
            // The same timeline, locked to chat messages.
            StatsTab::Chat => {
                r.search = text(&self.chat_search_input);
                r.event_type = Some("chat".into());
            }
            StatsTab::Users => {
                r.user_search = text(&self.user_search_input);
                r.start_time = text(&self.start_time_input);
                r.end_time = text(&self.end_time_input);
                r.user_sort = self.user_sort;
                r.sort_descending = self.user_sort_descending;
                r.min_chats = u32::from(self.only_chatters);
            }
            StatsTab::Gifts => {
                r.gift_search = text(&self.gift_search_input);
                r.user_search = text(&self.user_search_input);
            }
        }
        r
    }

    /// Ask for fresh dashboard data. One query runs at a time: a request made while one is running
    /// is remembered and runs (with the newest state, so the ones in between are dropped) when the
    /// first returns.
    pub fn trigger_dashboard_query(&mut self, cx: &mut Context<Self>) {
        if self.dash_gate.want() {
            self.start_dashboard_query(cx);
        }
    }

    fn start_dashboard_query(&mut self, cx: &mut Context<Self>) {
        self.query_generation = self.query_generation.wrapping_add(1);
        let query_gen = self.query_generation;
        let request = self.current_request(cx);
        let request_for_table = request.clone();
        let recorder = self.recorder.clone();
        // Identifies *what is being looked at*. The ~2 s live refresh keeps the same value, so it
        // never yanks the user's scroll position; a tab/filter/sort/session change does.
        let view_key = view_signature(&request);

        self.is_loading_query = true;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { recorder.dashboard(request) })
                .await;

            let _ = this.update(cx, |view, cx| {
                // The query that was waiting (if any) starts now, with the newest state.
                let again = view.dash_gate.done();
                // A reply for a view the user has already left (another tab, filter or session,
                // with a newer query waiting) is dropped, as before the gate existed.
                let left_view = again && view_signature(&view.current_request(cx)) != view_key;
                if view.query_generation == query_gen && !left_view {
                    view.is_loading_query = false;
                    match result {
                        Ok(data) => {
                            if view.selected_session_id.is_none() {
                                if let Some(ref sel) = data.selected {
                                    view.selected_session_id = Some(sel.session_id.clone());
                                }
                            }
                            if let Some(target_id) = view.pending_import_single_id.take() {
                                let user = data
                                    .sessions
                                    .iter()
                                    .find(|s| s.session_id == target_id)
                                    .map(|s| s.username.as_str());
                                view.pending_success_toast = Some(import_success_toast(1, user));
                            }
                            // Reply rows go into the table feed, not into `dashboard_data`: the
                            // feed owns what the table shows. A cursor-less reply carries the
                            // chart; keep the last one if this reply has none.
                            let mut data = data;
                            let rows = std::mem::take(&mut data.rows);
                            // Only cursor (paging) replies leave the chart out; a full reply with
                            // no points means this session has no chart, so it clears the old one.
                            let paging = request_for_table.before.is_some()
                                || request_for_table.after.is_some();
                            if paging {
                                data.chart_bucket_secs = view.dashboard_data.chart_bucket_secs;
                                data.chart_span = view.dashboard_data.chart_span;
                            } else {
                                // The points go into the shared cache (one copy, made here, not
                                // per frame); `dashboard_data` keeps only the numbers.
                                let chart = std::mem::take(&mut data.chart);
                                view.chart_cache = ChartCache::new(
                                    &chart,
                                    data.chart_bucket_secs,
                                    request_for_table.chart_range,
                                    data.chart_span,
                                );
                                view.note_chart_reply(&data, cx);
                            }
                            let total = data.total_rows;
                            view.dashboard_data = data;
                            view.dashboard_error = None;
                            let changed_view =
                                view.last_view_key.as_deref() != Some(view_key.as_str());
                            if request_for_table.limit == 1 {
                                // Overview: the cards and charts above are all it needs. The one
                                // row that came with them must not become the table's contents.
                                view.last_view_key = Some(view_key.clone());
                            } else if changed_view {
                                // A different tab, filter, sort or session: start over.
                                view.last_view_key = Some(view_key.clone());
                                view.reset_table(&request_for_table, rows, total, cx);
                                view.session_list_scroll_handle.set_offset(gpui_kit::point(
                                    gpui_kit::px(0.),
                                    gpui_kit::px(0.),
                                ));
                            } else {
                                view.refresh_table(&request_for_table, rows, total, cx);
                            }
                        }
                        Err(err) => {
                            view.dashboard_error = Some(err.clone());
                            view.pending_error_toast = Some(err);
                        }
                    }
                    cx.notify();
                }
                if again {
                    view.start_dashboard_query(cx);
                }
            });
        })
        .detach();
    }

    /// Resume an interrupted session in the SAME database (not a new session).
    fn handle_continue_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if self.snapshot.active || self.session_action_pending {
            return;
        }
        self.session_action_pending = true;
        self.local_error = None;
        let recorder = self.recorder.clone();
        let id = session_id.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { recorder.continue_session(id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.session_action_pending = false;
                match res {
                    Ok(()) => {
                        view.snapshot = view.recorder.snapshot();
                        view.selected_session_id = Some(session_id);
                        view.offset = 0;
                        view.trigger_dashboard_query(cx);
                    }
                    Err(err) => {
                        view.local_error = Some(err.clone());
                        view.pending_error_toast = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Mark an interrupted session as stopped; no recorded events are removed.
    fn handle_finalize_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if self.session_action_pending {
            return;
        }
        self.session_action_pending = true;
        let recorder = self.recorder.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { recorder.finalize_session(session_id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.session_action_pending = false;
                match res {
                    Ok(()) => view.trigger_dashboard_query(cx),
                    Err(err) => {
                        view.local_error = Some(err.clone());
                        view.pending_error_toast = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Single recording toggle: stops when a recording is active (including
    /// connecting/retrying), otherwise starts. Ignored while a stop is in flight.
    fn handle_toggle_recording(&mut self, cx: &mut Context<Self>) {
        if self.snapshot.active {
            if self.snapshot.status.starts_with("Stopping") {
                return;
            }
            self.handle_stop(cx);
        } else {
            self.handle_connect(cx);
        }
    }

    fn handle_connect(&mut self, cx: &mut Context<Self>) {
        if self.snapshot.active {
            return;
        }
        let username = self.recorder_username_input.read(cx).value().to_string();
        self.local_error = None;
        if let Err(err) = self.recorder.start(username) {
            self.local_error = Some(err.clone());
            self.pending_error_toast = Some(err);
        } else {
            self.snapshot = self.recorder.snapshot();
            self.selected_session_id = None; // auto-track new live
            self.offset = 0;
            self.trigger_dashboard_query(cx);
        }
        cx.notify();
    }

    fn handle_stop(&mut self, cx: &mut Context<Self>) {
        if !self.snapshot.active {
            return;
        }
        if let Err(err) = self.recorder.stop() {
            self.local_error = Some(err.clone());
            self.pending_error_toast = Some(err);
        } else {
            self.local_error = None;
            self.snapshot = self.recorder.snapshot();
            self.trigger_dashboard_query(cx);
        }
        cx.notify();
    }

    /// Opens the centered confirmation popup for one specific session. The session is captured
    /// by value here, so a later list refresh or selection change can never retarget the delete.
    fn open_delete_dialog(
        &mut self,
        session: SessionSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_deleting {
            return;
        }
        let view = cx.entity();
        window.open_alert_dialog(cx, move |alert, _, cx| {
            let confirm_view = view.clone();
            let target = session.clone();
            let danger = cx.theme().danger;
            let muted = cx.theme().muted_foreground;
            alert
                .width(px(480.))
                .centered()
                .confirm()
                .icon(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(20.))
                        .text_color(danger),
                )
                .title("Permanently delete this recording?")
                .description(
                    v_flex()
                        .gap_2()
                        .child(div().min_w_0().child(format!(
                            "@{} — started {}",
                            session.username,
                            short_time(&session.started_at)
                        )))
                        .child(div().min_w_0().text_color(muted).child(format!(
                            "Database size on disk: {}",
                            format_bytes(session.database_size_bytes)
                        )))
                        .child(div().min_w_0().child(
                            "All recorded joins, chats, gifts and follows for this session will be \
                             permanently removed from disk. This cannot be undone.",
                        )),
                )
                .ok_text("Delete Recording")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("Cancel")
                .on_ok(move |_, _, cx| {
                    let target = target.clone();
                    confirm_view.update(cx, |this, cx| this.handle_confirm_delete(target, cx));
                    true
                })
        });
    }

    fn handle_confirm_delete(&mut self, session: SessionSummary, cx: &mut Context<Self>) {
        if self.is_deleting {
            return;
        }

        // Guard against deleting currently active session (backend re-checks authoritatively)
        if self.snapshot.active
            && (session.status == "recording"
                || self.snapshot.database_path.as_deref() == Some(&session.database_path))
        {
            let msg =
                "Cannot delete a live session while recording is active. Stop recording first."
                    .to_string();
            self.local_error = Some(msg.clone());
            self.pending_error_toast = Some(msg);
            cx.notify();
            return;
        }

        self.is_deleting = true;
        let session_id = session.session_id.clone();
        let recorder = self.recorder.clone();
        let was_selected = self.selected_session_id.as_deref() == Some(&session_id);

        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { recorder.delete_session(session_id) })
                .await;

            let _ = this.update(cx, |view, cx| {
                view.is_deleting = false;
                match res {
                    Ok(()) => {
                        if was_selected {
                            view.selected_session_id = None;
                            view.offset = 0;
                            view.current_page = CurrentPage::Sessions;
                        }
                        view.trigger_dashboard_query(cx);
                    }
                    Err(err) => {
                        view.local_error = Some(err.clone());
                        view.pending_error_toast = Some(err);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Opens the native file picker to choose one or more .duckdb session files to import.
    fn handle_open_import_dialog(&mut self, cx: &mut Context<Self>) {
        if self.is_importing {
            return;
        }
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Import".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            let _ = this.update(cx, |view, cx| view.import_paths(paths, cx));
        })
        .detach();
    }

    /// Import session files in the background, reporting successes and failures through toasts.
    fn import_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() || self.is_importing {
            return;
        }
        self.is_importing = true;
        let recorder = self.recorder.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let (successes, errors) = cx
                .background_executor()
                .spawn(async move {
                    let mut successes = Vec::new();
                    let mut errors = Vec::new();
                    for path in paths {
                        match recorder.import_session(path) {
                            Ok(id) => successes.push(id),
                            Err(err) => errors.push(err),
                        }
                    }
                    (successes, errors)
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                view.is_importing = false;
                if !errors.is_empty() {
                    view.pending_error_toast = Some(errors.join(" • "));
                }
                if !successes.is_empty() {
                    let count = successes.len();
                    let first_id = successes[0].clone();
                    view.selected_session_id = Some(first_id.clone());
                    if count == 1 {
                        view.pending_import_single_id = Some(first_id);
                    } else {
                        view.pending_success_toast = Some(import_success_toast(count, None));
                    }
                    view.trigger_dashboard_query(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Change the statistics tab. This is the only place "Repeats Only" is switched off by
    /// something other than its own button (or Reset): it stays on across other filter
    /// changes and refreshes, and clears when the tab really changes.
    fn switch_tab(&mut self, tab: StatsTab, cx: &mut Context<Self>) {
        if tab_switch_clears_repeat_only(self.stats_tab, tab) {
            self.filter_repeat_only = false;
        }
        if self.stats_tab != tab {
            // The table shows one tab at a time; keep what the tab being left was looking at so
            // coming back to it is instant, then load the new one.
            self.stash_table(cx);
            // A past moment of the contributor standings belongs to that tab visit: coming back
            // later shows the live list again.
            self.contributor_moment = ContributorMoment::default();
        }
        self.stats_tab = tab;
        self.offset = 0;
        // A remembered table is shown at once; the query below then brings it up to date (or, if
        // its filters changed meanwhile, starts a fresh load).
        self.restore_table(tab, cx);
        self.trigger_dashboard_query(cx);
    }

    fn handle_clear_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chat_search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.timeline_search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.user_search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.gift_search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.start_time_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.end_time_input
            .update(cx, |input, cx| input.set_value("", window, cx));

        self.filter_event_type = None;
        self.filter_repeat_only = false;
        self.only_chatters = false;
        self.user_sort = UserSort::Joins;
        self.user_sort_descending = true;
        self.offset = 0;
        self.trigger_dashboard_query(cx);
    }

    /// A click on a change row: show the standings as they were at that row's moment (a second click
    /// on the same row goes back to the latest). The ~2 s refresh keeps asking for this moment, so a
    /// live recording does not pull the view back to the latest.
    fn contributor_row_click(&mut self, at_ms: i64, user_id: i64, cx: &mut Context<Self>) {
        self.contributor_moment.click(at_ms, user_id);
        self.trigger_dashboard_query(cx);
        cx.notify();
    }

    /// "Back to latest": show (and keep following) the newest standings again.
    fn contributor_back_to_latest(&mut self, cx: &mut Context<Self>) {
        if self.contributor_moment.is_past() {
            self.contributor_moment = ContributorMoment::default();
            self.trigger_dashboard_query(cx);
            cx.notify();
        }
    }

    /// ↑ / ↓ while a moment is selected: step to the previous / next moment in the changes list.
    fn contributor_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(current) = self.contributor_moment.at_ms else {
            return; // nothing selected: the arrow keys do nothing here
        };
        let changes = &self.dashboard_data.contributor_changes;
        let Some(next) = step_moment(changes, Some(current), forward) else {
            return;
        };
        if next == current {
            return;
        }
        // The user to highlight: the first change at that moment.
        let user_id = changes
            .iter()
            .find(|c| c.at_ms == next)
            .map(|c| c.user_id)
            .unwrap_or_default();
        self.contributor_moment = ContributorMoment {
            at_ms: Some(next),
            user_id: Some(user_id),
        };
        self.trigger_dashboard_query(cx);
        cx.notify();
    }

    /// The Contributors tab: the latest standings on top, and below them every change of the
    /// session (who moved up or down, who entered or dropped out, who gained points), newest at
    /// the bottom like the other tables. Sessions recorded before this was stored show an empty
    /// state instead.
    fn render_contributors(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let standings = self.dashboard_data.contributors.clone();
        let changes = self.dashboard_data.contributor_changes.clone();
        let moment = self.contributor_moment;
        let theme = cx.theme().clone();
        let grid = grid_color(theme.border, theme.background);
        let muted = theme.muted_foreground;

        if standings.is_empty() && changes.is_empty() {
            return v_flex()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap_1p5()
                .p_6()
                .rounded_lg()
                .border_1()
                .border_color(grid)
                .bg(theme.group_box)
                .child(Icon::new(IconName::Info).size(px(24.)).text_color(muted.opacity(0.5)))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(muted)
                        .child(if self.is_loading_query {
                            "Loading…"
                        } else {
                            "No top-contributor data for this session: recorded with an older version"
                        }),
                )
                .into_any_element();
        }

        // --- latest standings ---
        let standings_block = v_flex()
            .flex_shrink_0()
            .rounded_lg()
            .border_1()
            .border_color(grid)
            .bg(theme.group_box)
            .overflow_hidden()
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .bg(theme.muted.opacity(0.35))
                    .border_b_1()
                    .border_color(grid)
                    .text_size(px(11.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(muted)
                    .child(div().w(px(54.)).child("RANK"))
                    .child(div().w(px(70.)).child("MOVE"))
                    .child(div().flex_1().min_w_0().child("CONTRIBUTOR"))
                    .child(div().w(px(110.)).child("POINTS"))
                    .child(div().w(px(90.)).child("SINCE LAST"))
                    .child(div().w(px(80.)).child("BEST RANK")),
            )
            .children(standings.iter().enumerate().map(|(ix, s)| {
                let m = crate::overlay::movement(s.rank, s.previous_rank);
                let kind = match m {
                    crate::overlay::Movement::Up(_) => ChangeKind::Up,
                    crate::overlay::Movement::Down(_) => ChangeKind::Down,
                    crate::overlay::Movement::New => ChangeKind::Entered,
                    crate::overlay::Movement::Same => ChangeKind::Points,
                };
                let name = contributor_name(&s.nickname, &s.username, s.user_id);
                // The user whose change was clicked stands out in the list as it was then.
                let picked = moment.is_past() && moment.user_id == Some(s.user_id);
                h_flex()
                    .id(("standing", ix))
                    .items_center()
                    .px_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(grid)
                    .when(picked, |d| d.bg(theme.primary.opacity(0.14)))
                    .text_size(px(12.))
                    .child(div().w(px(54.)).font_weight(FontWeight::BOLD).child(sel(
                        ix,
                        0,
                        format!("#{}", s.rank),
                    )))
                    .child(
                        div()
                            .w(px(70.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(change_color(kind, &theme))
                            .child(sel(ix, 1, m.marker())),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(standing_avatar(s.avatar_url.as_deref()))
                            .child(div().min_w_0().whitespace_normal().child(sel(ix, 2, name))),
                    )
                    .child(
                        div()
                            .w(px(110.))
                            .font_family(theme.mono_font_family.clone())
                            .child(sel(ix, 3, format_coins(s.score))),
                    )
                    .child(
                        div()
                            .w(px(90.))
                            .font_family(theme.mono_font_family.clone())
                            .text_color(change_color(ChangeKind::Up, &theme))
                            .child(sel(ix, 4, crate::overlay::points_gained(s.score_change))),
                    )
                    .child(
                        div()
                            .w(px(80.))
                            .font_family(theme.mono_font_family.clone())
                            .child(sel(ix, 5, format!("#{}", s.best_rank))),
                    )
            }));

        // --- changes timeline (oldest → newest, so the newest is at the bottom) ---
        let widths = self.col_widths.get(StatsTab::Contributors).clone();
        let flex = flex_column(StatsTab::Contributors);
        let last = table_columns(StatsTab::Contributors).len() - 1;
        let changes_block = v_flex()
            .flex_1()
            .min_h(px(180.))
            .rounded_lg()
            .border_1()
            .border_color(grid)
            .bg(theme.group_box)
            .overflow_hidden()
            .child(self.render_table_header(cx))
            .child(
                v_flex()
                    .id("contributor-changes")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.contributor_scroll)
                    .children(changes.iter().enumerate().map(|(ix, c)| {
                        let kind = change_kind(c.old_rank, c.new_rank);
                        let cell = |i: usize| col_div(&widths, i, flex, last, grid);
                        let who = contributor_name(&c.nickname, &c.username, c.user_id);
                        // Every row at the picked moment is tinted (they all happened in that one
                        // list); the exact row that was clicked gets a stronger tint.
                        let same_moment = change_row_selected(c.at_ms, moment.at_ms);
                        let clicked = change_row_clicked(c.at_ms, c.user_id, &moment);
                        let (at_ms, user_id) = (c.at_ms, c.user_id);
                        let primary = theme.primary;
                        h_flex()
                            .id(("change", ix))
                            .w_full()
                            .items_stretch()
                            .border_b_1()
                            .border_color(grid)
                            .cursor_pointer()
                            .when(same_moment, |d| d.bg(primary.opacity(0.10)))
                            .when(clicked, |d| d.bg(primary.opacity(0.22)))
                            .hover(move |d| d.bg(primary.opacity(0.14)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                // A drag-select (or a double-click on a word) is not a click.
                                if TextSelection::has_selection(window, cx) {
                                    return;
                                }
                                this.contributor_row_click(at_ms, user_id, cx);
                            }))
                            .text_size(px(12.))
                            .child(
                                cell(0)
                                    .id(("change-time", ix))
                                    .py_1p5()
                                    .whitespace_nowrap()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_size(px(11.))
                                    .tooltip(ago_tooltip(c.at_ms))
                                    .child(sel(ix, 0, short_time(&c.timestamp))),
                            )
                            .child(
                                cell(1)
                                    .py_1p5()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .child(sel(ix, 1, who)),
                            )
                            .child(
                                cell(2)
                                    .py_1p5()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(change_color(kind, &theme))
                                    .child(sel(
                                        ix,
                                        2,
                                        change_text(
                                            c.old_rank,
                                            c.new_rank,
                                            c.old_score,
                                            c.new_score,
                                        ),
                                    )),
                            )
                            .child(
                                cell(3)
                                    .py_1p5()
                                    .whitespace_nowrap()
                                    .font_family(theme.mono_font_family.clone())
                                    .child(sel(ix, 3, score_text(c.old_score, c.new_score))),
                            )
                    })),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px_3()
                    .py_1p5()
                    .text_size(px(11.))
                    .text_color(muted)
                    .child(format!(
                        "{} change{} recorded (newest at the bottom)",
                        format_count(changes.len() as u64),
                        if changes.len() == 1 { "" } else { "s" }
                    )),
            );

        v_flex()
            .flex_1()
            .min_h_0()
            .gap_3()
            .id("contributors-view")
            .track_focus(&self.table_focus)
            // ? / ? step through the moments while one is selected.
            .on_key_down(cx.listener(|this, e: &gpui_kit::KeyDownEvent, _, cx| {
                match e.keystroke.key.as_str() {
                    "up" => this.contributor_step(false, cx),
                    "down" => this.contributor_step(true, cx),
                    "escape" => this.contributor_back_to_latest(cx),
                    _ => {}
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.table_focus.focus(window, cx)),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::BOLD)
                            .child(standings_heading(moment.at_ms)),
                    )
                    // What the list is: live and following, or frozen at a picked moment.
                    .child(if moment.is_past() {
                        div()
                            .text_size(px(11.))
                            .text_color(theme.primary)
                            .child("How the list stood then. Click the row again, press Esc, or use the button to go back.")
                    } else {
                        div()
                            .text_size(px(11.))
                            .text_color(muted)
                            .child("Click a row in Changes to see the list at that moment")
                    })
                    .when(moment.is_past(), |d| {
                        d.child(
                            Button::new("contributors-back-to-latest")
                                .primary()
                                .compact()
                                .icon(gpui_kit::assets::IconName::RotateCcw)
                                .label("Back to latest")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.contributor_back_to_latest(cx)
                                })),
                        )
                    }),
            )
            .child(standings_block)
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(13.))
                    .font_weight(FontWeight::BOLD)
                    .child("Changes"),
            )
            .child(changes_block)
            .into_any_element()
    }

    /// The tab bar of the statistics page: Overview / Events / Chat / Users / Gifts.
    fn render_stats_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .flex_shrink_0()
            .gap_2()
            .items_center()
            .children(StatsTab::ALL.into_iter().map(|tab| {
                let btn = Button::new(("stats-tab", tab_slot(tab) as usize))
                    .label(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| this.switch_tab(tab, cx)));
                if self.stats_tab == tab {
                    btn.primary()
                } else {
                    btn.ghost()
                }
            }))
    }

    /// The activity chart on the Overview tab: viewers (left axis) and joins and chats (right axis)
    /// as three lines in ONE chart. It is drawn straight from the points in memory, so a frame costs
    /// microseconds and zooming and panning follow the pointer one to one:
    ///
    /// * mouse wheel: zoom time around the pointer;
    /// * Ctrl (or Alt) + wheel: zoom the values around the pointer ("Fit" resets them);
    /// * drag: move in time (and, once the values are zoomed, up and down);
    /// * Shift + wheel or a sideways swipe: move in time;
    /// * the + / − / Whole session / Fit buttons;
    /// * the strip under the chart shows the whole session with the visible range highlighted:
    ///   drag the window to move, its edges to resize, press elsewhere to jump there.
    ///
    /// The database is asked again only after the movement stops, and only when the points loaded
    /// no longer cover the view (see `chart_needs_fetch`).
    fn render_activity_chart(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let zoom = &self.chart_zoom;
        let cache = &self.chart_cache;
        let bucket_secs = (cache.bucket_ms / 1000) as u32;
        let bucket = bucket_label(bucket_secs);
        let (theme_border, primary, muted, popover, popover_fg, group) = {
            let t = cx.theme();
            (
                t.border,
                t.primary,
                t.muted_foreground,
                t.popover,
                t.popover_foreground,
                t.group_box,
            )
        };
        // Three clearly different hues (not three blues), readable on light and dark themes.
        let colors = ChartColors {
            viewers: hsla(0.59, 0.80, 0.56, 1.0),
            joins: hsla(0.37, 0.65, 0.42, 1.0),
            chats: hsla(0.08, 0.90, 0.55, 1.0),
            muted,
            grid: theme_border.opacity(0.55),
            axis: theme_border,
            tip_bg: popover,
            tip_fg: popover_fg,
            surface: group,
        };
        let legend = |color: gpui_kit::Hsla, text: &'static str| {
            h_flex()
                .gap_1()
                .items_center()
                .child(div().w(px(10.)).h(px(10.)).rounded_sm().bg(color))
                .child(div().text_size(px(11.)).text_color(muted).child(text))
        };

        let shown = zoom.shown();
        let zoomed = zoom.view.is_some();
        let y_zoomed = zoom.y_zoom.is_some();
        let can_zoom = zoom.span.is_some();
        let range_text = shown
            .map(|v| view_text(v, nice_time_step(range_width(v)) < 60_000))
            .unwrap_or_default();
        let hint = "Wheel: zoom time · Ctrl+wheel: zoom values · Drag: move";

        let toolbar = h_flex()
            .flex_wrap()
            .justify_between()
            .items_center()
            .gap_2()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::BOLD)
                            .child("Activity"),
                    )
                    .child(legend(colors.viewers, "Viewers"))
                    .child(legend(colors.joins, "Joins"))
                    .child(legend(colors.chats, "Chats")),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    // "13:05 – 13:42 · one point = 5 s"
                    .when(!range_text.is_empty(), |d| {
                        d.child(
                            div()
                                .text_size(px(11.))
                                .text_color(if zoomed { primary } else { muted })
                                .child(if bucket.is_empty() {
                                    range_text.clone()
                                } else {
                                    format!("{range_text} · one point = {bucket}")
                                }),
                        )
                    })
                    .child(
                        Button::new("chart-zoom-out")
                            .ghost()
                            .compact()
                            .icon(Icon::new(gpui_kit::assets::IconName::ZoomOut))
                            .tooltip(hint)
                            .disabled(!can_zoom || !zoomed)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.chart_zoom_by(1.0 / ZOOM_BUTTON, cx)
                            })),
                    )
                    .child(
                        Button::new("chart-zoom-in")
                            .ghost()
                            .compact()
                            .icon(Icon::new(gpui_kit::assets::IconName::ZoomIn))
                            .tooltip(hint)
                            .disabled(!can_zoom)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.chart_zoom_by(ZOOM_BUTTON, cx)),
                            ),
                    )
                    .child(
                        Button::new("chart-fit-values")
                            .ghost()
                            .compact()
                            .label("Fit")
                            .tooltip(
                                "Fit the value axes to the visible data (Ctrl+wheel zooms them)",
                            )
                            .disabled(!y_zoomed)
                            .on_click(cx.listener(|this, _, _, cx| this.chart_fit_y(cx))),
                    )
                    .child(
                        Button::new("chart-zoom-reset")
                            .ghost()
                            .compact()
                            .icon(Icon::new(gpui_kit::assets::IconName::RotateCcw))
                            .label("Whole session")
                            .tooltip("Show the whole session again")
                            .disabled(!zoomed && !y_zoomed)
                            .on_click(cx.listener(|this, _, _, cx| this.chart_zoom_reset(cx))),
                    ),
            );

        // The chart itself: one canvas that takes the wheel, the drag and the hover. It draws from
        // the shared points; nothing is copied per frame.
        let paint = shown.map(|view| ChartPaint {
            points: cache.points.clone(),
            view,
            y: zoom.y_zoom,
            hover_ms: zoom.hover,
            has_viewers: cache.has_viewers,
            colors,
            geometry: self.chart_plot.clone(),
        });
        let charts = div()
            .id("chart-area")
            .relative()
            .w_full()
            .h(px(CHART_HEIGHT))
            .when(can_zoom, |d| d.cursor_grab())
            .on_scroll(cx.listener(|this, e: &gpui_kit::ScrollEvent, _, cx| {
                // Only claim the wheel when it zoomed or panned; otherwise the page scrolls as usual.
                if this.chart_wheel(e, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, _| {
                    this.chart_pan_begin(f32::from(e.position.x), f32::from(e.position.y));
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &gpui_kit::MouseMoveEvent, _, cx| {
                let (x, y) = (f32::from(e.position.x), f32::from(e.position.y));
                match e.pressed_button {
                    Some(MouseButton::Left) if this.chart_zoom.pan.is_some() => {
                        this.chart_pan_move(x, y, cx)
                    }
                    None => this.chart_hover(x, cx),
                    _ => {}
                }
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !*hovered {
                    this.chart_hover_end(cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.chart_drag_end()),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.chart_drag_end()),
            )
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        if let Some(p) = paint {
                            paint_chart(p, bounds, window, cx);
                        }
                    },
                )
                .size_full(),
            );

        // The overview strip: the whole session as a bar, the visible range as a highlighted window.
        let strip = self.render_chart_brush(cx, theme_border, primary, muted);

        v_flex()
            .flex_shrink_0()
            .gap_2()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(group)
            .child(toolbar)
            .child(charts)
            .when(can_zoom, |d| d.child(strip))
    }

    /// The overview strip under the chart. It always shows the whole session; the highlighted window
    /// is what the chart shows. Drag the window to move it, its edges to resize it, or press outside
    /// it to jump there. It lines up with the plot above it.
    fn render_chart_brush(
        &self,
        cx: &mut Context<Self>,
        border: gpui_kit::Hsla,
        primary: gpui_kit::Hsla,
        muted: gpui_kit::Hsla,
    ) -> AnyElement {
        let zoom = &self.chart_zoom;
        let (Some(span), Some(view)) = (zoom.span, zoom.shown()) else {
            return div().into_any_element();
        };
        let (l, r) = view_fractions(view, span);
        let plot = self.brush_plot.clone();
        // The window is never thinner than a few pixels, so it can always be grabbed.
        let width_frac = ((r - l) as f32).max(0.004);
        let whole = view_is_whole(view, span);

        v_flex()
            .gap_1()
            .pl(px(CHART_LEFT_GUTTER))
            .pr(px(CHART_RIGHT_GUTTER))
            .child(
                h_flex()
                    .justify_between()
                    .text_size(px(10.))
                    .text_color(muted)
                    .child(div().child(axis_label(span.0, false)))
                    .child(div().child(if whole {
                        "whole session: scroll over the chart to zoom".to_string()
                    } else {
                        "drag the window to move, its edges to resize".to_string()
                    }))
                    .child(div().child(axis_label(span.1, false))),
            )
            .child(
                div()
                    .on_children_prepainted({
                        let plot = plot.clone();
                        move |bounds, _, _| {
                            if let Some(b) = bounds.first() {
                                // The first child spans the strip, which is as wide as the plot.
                                plot.set(f32::from(b.origin.x), f32::from(b.size.width));
                            }
                        }
                    })
                    .id("chart-brush")
                    .relative()
                    .h(px(BRUSH_H))
                    .w_full()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(muted.opacity(0.12))
                    .overflow_hidden()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, e: &MouseDownEvent, _, cx| {
                            this.brush_begin(f32::from(e.position.x), cx);
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, e: &gpui_kit::MouseMoveEvent, _, cx| {
                        if e.pressed_button == Some(MouseButton::Left)
                            && this.chart_zoom.brush.is_some()
                        {
                            this.brush_move(f32::from(e.position.x), cx);
                        }
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, _, _| this.chart_drag_end()),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _, _, _| this.chart_drag_end()),
                    )
                    // Full-width spacer so the strip's own bounds are measured.
                    .child(div().absolute().top_0().bottom_0().left_0().right_0())
                    // The visible window.
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(gpui_kit::relative(l as f32))
                            .w(gpui_kit::relative(width_frac))
                            .bg(primary.opacity(0.28))
                            .border_x_2()
                            .border_color(primary)
                            .cursor_ew_resize(),
                    ),
            )
            .into_any_element()
    }

    /// The table's header and body inside ONE horizontal scroller.
    ///
    /// Every column keeps its set width (the flex column never goes below `FLEX_MIN`), so when the
    /// window is narrower than the columns the table scrolls sideways instead of squeezing or
    /// overlapping them. The header and the rows are siblings inside the same scrolling content,
    /// so they move together and the column lines and resize handles stay aligned. Rows still scroll
    /// vertically in the virtual list (it owns the vertical wheel); "Jump to latest" and the
    /// loading rows sit over / around the scroller, outside the sideways movement.
    fn render_table_scroller(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.stats_tab;
        let has_rows = self.table_feed.len() > 0;
        let rows = self.table_feed.rows.clone();
        let weak = cx.weak_entity();
        // The rows use the same widths as the header, so a dragged border moves both.
        let widths = self.col_widths.get(tab).clone();
        // The scrolled content is exactly as wide as the columns when they do not fit the window
        // (and fills the window when they do, so the flex column can grow).
        let content_w = table_content_width(&widths);
        let table = list(self.table_list.clone(), move |ix, _window, app| match rows
            .borrow()
            .get(ix)
        {
            Some(row) => table_row(tab, ix, row, &widths, app, weak.clone()),
            None => div().into_any_element(),
        })
        .size_full();
        let timeline = tab.data_tab() == DetailTab::Timeline;
        let scrolled_up = timeline && has_rows && !self.table_list.is_following_tail();
        let unseen = self.table_unseen;
        let loading_older = self.table_feed.loading_up && timeline;
        let loading_more = self.table_feed.loading_down;
        let hscroll = self.table_hscroll.clone();
        let header = self.render_table_header(cx);

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(
                // The sideways scroller. `min_w` is the columns' total, so a narrow window makes
                // this content wider than its viewport and it scrolls; a wide window leaves it
                // filling the viewport.
                div()
                    .id("table-hscroll")
                    .size_full()
                    .overflow_x_scroll()
                    // Without this a plain mouse wheel (vertical) would also slide the table
                    // sideways while the list scrolls its rows. Now only a horizontal gesture
                    // (Shift + wheel, a trackpad swipe, the scrollbar) moves it.
                    .restrict_scroll_to_axis()
                    .track_scroll(&hscroll)
                    .child(
                        v_flex()
                            .h_full()
                            .w_full()
                            .min_w(px(content_w))
                            .child(header)
                            .child(
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .when(has_rows, |d| {
                                        d.child(
                                            v_flex()
                                                .size_full()
                                                // Placeholder rows: a page is on its way.
                                                .when(loading_older, |v| {
                                                    v.child(loading_row("Loading older…", cx))
                                                })
                                                .child(div().flex_1().min_h_0().child(table))
                                                .when(loading_more, |v| {
                                                    v.child(loading_row("Loading more…", cx))
                                                }),
                                        )
                                    })
                                    .when(!has_rows, |d| {
                                        d.child(
                                            v_flex()
                                                .size_full()
                                                .justify_center()
                                                .items_center()
                                                .gap_1p5()
                                                .p_6()
                                                .child(
                                                    Icon::new(IconName::Info)
                                                        .size(px(24.))
                                                        .text_color(
                                                            cx.theme().muted_foreground.opacity(0.5),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(13.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(if self.is_loading_query {
                                                            "Loading…"
                                                        } else {
                                                            "No records match the selected session and filters"
                                                        }),
                                                ),
                                        )
                                    }),
                            ),
                    ),
            )
            // The vertical scrollbar of the rows. It overlays the whole table viewport, so it
            // stays at the right edge of the window however far the table is scrolled sideways.
            .child(
                div()
                    .absolute()
                    .top(px(HEADER_H))
                    .right_0()
                    .bottom_0()
                    .w(px(12.))
                    .child(div().relative().size_full().vertical_scrollbar(&self.table_list)),
            )
            // The horizontal scrollbar, only while the columns do not fit.
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(px(12.))
                    .child(div().relative().size_full().horizontal_scrollbar(&hscroll)),
            )
            // The one scroll control: it sits above the bottom-right corner, clear of the
            // scrollbar, and only while the view is scrolled away from the newest row.
            .when(scrolled_up, |d| {
                d.child(
                    div().absolute().bottom(px(10.)).right(px(22.)).child(
                        h_flex()
                            .id("table-jump-to-latest")
                            .cursor_pointer()
                            .gap_1()
                            .items_center()
                            .px_3()
                            .py_1()
                            .rounded_full()
                            .bg(cx.theme().primary)
                            .text_color(cx.theme().primary_foreground)
                            .shadow_md()
                            .hover(|b| b.opacity(0.9))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.jump_table_to_latest(cx);
                            }))
                            .child(Icon::new(IconName::ArrowDown).size(px(12.)))
                            .child(
                                div()
                                    .whitespace_nowrap()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(if unseen > 0 {
                                        format!("Jump to latest · {unseen} new")
                                    } else {
                                        "Jump to latest".to_string()
                                    }),
                            ),
                    ),
                )
            })
    }

    /// The fixed header row. Every cell has the width of its column; a thin handle on the right
    /// edge of each cell (except the last) drags that border. Users columns that can be sorted
    /// keep the click-to-sort behaviour and the ▲/▼ marker.
    fn render_table_header(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.stats_tab;
        let widths = self.col_widths.get(tab).clone();
        let flex = flex_column(tab);
        let cols = table_columns(tab);
        let last = cols.len() - 1;
        let primary = cx.theme().primary;
        let foreground = cx.theme().foreground;
        let border = cx.theme().border;
        let grid = grid_color(cx.theme().border, cx.theme().background);
        let mut header = h_flex()
            .flex_shrink_0()
            // A fixed height, so the rows' vertical scrollbar can start right below it.
            .h(px(HEADER_H))
            // No gap and no side padding: the cells carry both (see `col_div`), so the column
            // lines of the header and of every body row land on the same x.
            .items_stretch()
            .bg(cx.theme().muted.opacity(0.35))
            .border_b_1()
            .border_color(border)
            .text_size(px(11.))
            .font_weight(FontWeight::BOLD)
            .text_color(cx.theme().muted_foreground);
        for (i, spec) in cols.iter().enumerate() {
            let label = match spec.sort {
                Some(sort) => format!(
                    "{}{}",
                    spec.label,
                    sort_indicator(self.user_sort, self.user_sort_descending, sort)
                ),
                None => spec.label.to_string(),
            };
            let active = spec.sort.is_some_and(|s| s == self.user_sort);
            // The label itself (sortable or not).
            let text = div()
                .id(("col-label", i))
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .when(active, |d| d.text_color(primary))
                .when_some(spec.sort, |d, sort| {
                    d.cursor_pointer()
                        .hover(move |d| d.text_color(foreground))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.handle_user_sort(sort, cx)),
                        )
                })
                .child(label);
            // The drag handle sits over the cell's right border, centred on the line (the line
            // itself is the cell's own border, so it matches the body rows exactly). It is wide
            // enough to grab, tinted on hover, and takes no layout space.
            let handle = (i < last).then(|| {
                div()
                    .id(("col-resize", i))
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right(px(-5.))
                    .w(px(10.))
                    .cursor_col_resize()
                    .hover(move |d| d.bg(primary.opacity(0.25)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            this.begin_col_resize(i, f32::from(e.position.x), cx);
                            cx.stop_propagation();
                        }),
                    )
                    .on_drag(ColResize(i), |_, _, _, cx| cx.new(|_| ColResizeGhost))
            });
            header = header.child(
                col_div(&widths, i, flex, last, grid)
                    .relative()
                    .py_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(text)
                    .children(handle),
            );
        }
        header
            // The drag is tracked on the header so it keeps working while the pointer leaves the
            // thin handle (and the header), up to the window edge.
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<ColResize>, _, cx| {
                this.update_col_resize(f32::from(e.event.position.x), cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.end_col_resize(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.end_col_resize(cx)),
            )
    }

    /// Put the table of the tab being left aside, with its rows, paging state and scroll position
    /// (they live together in the feed and its list), so coming back to the tab shows it as it was.
    fn stash_table(&mut self, cx: &mut Context<Self>) {
        let tab = self.stats_tab;
        if !tab.has_table() || self.table_feed.len() == 0 {
            return;
        }
        let feed = std::mem::take(&mut self.table_feed);
        let list = std::mem::replace(
            &mut self.table_list,
            Self::make_table_list(tab.data_tab(), 0, cx),
        );
        self.stashed_tables.insert(tab_slot(tab), (feed, list));
    }

    /// Bring back the stashed table of `tab`. Only done when its filters still match what the tab
    /// would ask for now (a changed filter means a fresh load). Returns whether one was restored.
    fn restore_table(&mut self, tab: StatsTab, cx: &mut Context<Self>) -> bool {
        let Some((feed, list)) = self.stashed_tables.remove(&tab_slot(tab)) else {
            return false;
        };
        let wanted = view_signature(&self.current_request(cx));
        if view_signature(&feed.base_request) != wanted {
            return false;
        }
        self.table_feed = feed;
        self.table_list = list;
        self.last_view_key = Some(wanted);
        self.table_unseen = 0;
        true
    }

    fn begin_col_resize(&mut self, handle: usize, x: f32, _cx: &mut Context<Self>) {
        let tab = self.stats_tab;
        self.col_drag = Some((tab, handle, self.col_widths.get(tab).clone(), x));
    }

    fn update_col_resize(&mut self, x: f32, cx: &mut Context<Self>) {
        let Some((tab, handle, start, x0)) = self.col_drag.clone() else {
            return;
        };
        let widths = resize_columns(&start, flex_column(tab), handle, x - x0, &min_widths(tab));
        if widths != *self.col_widths.get(tab) {
            self.col_widths.set(tab, widths);
            self.col_changed_at = Some(Instant::now());
            cx.notify();
        }
    }

    fn end_col_resize(&mut self, cx: &mut Context<Self>) {
        if self.col_drag.take().is_some() {
            // The debounce window starts from the last movement, so a drag that just stopped
            // is saved ~0.5 s later.
            self.col_changed_at = Some(Instant::now());
            cx.notify();
        }
    }

    /// "Reset columns": this table goes back to its default widths and the saved entry is removed.
    fn reset_columns(&mut self, cx: &mut Context<Self>) {
        let tab = self.stats_tab;
        self.col_widths.set(tab, default_widths(tab));
        self.col_drag = None;
        self.col_changed_at = None;
        self.save_table_layout(cx);
        cx.notify();
    }

    /// Save the widths once the user stopped dragging for `LAYOUT_DEBOUNCE`.
    fn flush_col_widths_if_settled(&mut self, cx: &mut Context<Self>) {
        let Some(changed) = self.col_changed_at else {
            return;
        };
        if self.col_drag.is_some() || !layout_settled(changed, Instant::now()) {
            return;
        }
        self.col_changed_at = None;
        self.save_table_layout(cx);
    }

    /// Write the widths on the background executor (it waits for the database writer).
    fn save_table_layout(&self, cx: &mut Context<Self>) {
        let layout = self.col_widths.to_layout();
        let recorder = self.recorder.clone();
        cx.background_executor()
            .spawn(async move {
                let _ = recorder.save_table_layout(layout);
            })
            .detach();
    }

    /// Sort the Users table by a column header click.
    fn handle_user_sort(&mut self, column: UserSort, cx: &mut Context<Self>) {
        let (sort, descending) = next_user_sort(self.user_sort, self.user_sort_descending, column);
        self.user_sort = sort;
        self.user_sort_descending = descending;
        self.offset = 0;
        self.trigger_dashboard_query(cx);
    }

    fn handle_user_row_click(
        &mut self,
        row: &DetailRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filter_name = if !row.username.is_empty() {
            row.username.clone()
        } else if let Some(id) = row.user_id {
            id.to_string()
        } else if !row.nickname.is_empty() {
            row.nickname.clone()
        } else {
            return;
        };

        // Specifically set request.user_search to avoid partial text matching against message bodies
        self.user_search_input
            .update(cx, |input, cx| input.set_value(&filter_name, window, cx));
        self.timeline_search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.gift_search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.switch_tab(StatsTab::Events, cx);
    }

    fn handle_gift_row_click(
        &mut self,
        row: &DetailRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let gift_filter = if !row.gift_name.is_empty() {
            row.gift_name.clone()
        } else if let Some(id) = row.gift_id {
            id.to_string()
        } else {
            return;
        };

        self.filter_event_type = Some("gift".into());
        // Specifically set request.gift_search to avoid partial text matching against message bodies
        self.gift_search_input
            .update(cx, |input, cx| input.set_value(&gift_filter, window, cx));
        self.timeline_search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.user_search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.switch_tab(StatsTab::Events, cx);
    }
}

/// Estimated row height, only used to guess how many rows are visible when a scrollbar drag moves
/// the list without a scroll event.
const TABLE_ROW_ESTIMATE: f32 = 30.0;

/// A small rounded label (JOIN, CHAT, ...), sized to its text.
fn pill(label: String, color: gpui_kit::Hsla, bg: gpui_kit::Hsla) -> gpui_kit::Div {
    div()
        .px_2()
        .py_0p5()
        .rounded_full()
        .flex_shrink_0()
        .whitespace_nowrap()
        .bg(bg)
        .text_color(color)
        .text_size(px(10.))
        .font_weight(FontWeight::BOLD)
        .child(label)
}

/// One statistics row, rendered from the shared buffer by the list (no view access needed).
/// `widths` are the table's current column widths, the same ones the header uses, so a resized
/// column stays aligned in every row. Cells are grid cells (padding + right border inside their
/// width), and every text cell is selectable so it can be copied with Ctrl+C.
fn table_row(
    tab: StatsTab,
    ix: usize,
    row: &DetailRow,
    widths: &[f32],
    app: &App,
    weak: gpui_kit::WeakEntity<RecorderView>,
) -> AnyElement {
    let theme = app.theme();
    let mono = theme.mono_font_family.clone();
    let tint = |h: f32, s: f32, l: f32| (hsla(h / 360.0, s, l, 1.0), hsla(h / 360.0, s, l, 0.15));
    let type_badge = match row.event_type.as_str() {
        "join" => {
            let (c, b) = tint(205.0, 0.85, 0.60);
            pill("JOIN".into(), c, b)
        }
        "chat" => {
            let (c, b) = tint(152.0, 0.80, 0.50);
            pill("CHAT".into(), c, b)
        }
        "gift" => {
            let (c, b) = tint(42.0, 0.95, 0.55);
            pill("GIFT".into(), c, b)
        }
        "follow" => {
            let (c, b) = tint(340.0, 0.85, 0.62);
            pill("FOLLOW".into(), c, b)
        }
        "like" => {
            let (c, b) = tint(350.0, 0.90, 0.62);
            pill("LIKE".into(), c, b)
        }
        other => pill(
            other.to_uppercase(),
            theme.muted_foreground,
            theme.muted.opacity(0.3),
        ),
    };
    let viewer_display = if !row.nickname.is_empty() && !row.username.is_empty() {
        format!("{} (@{})", row.nickname, row.username)
    } else if !row.nickname.is_empty() {
        row.nickname.clone()
    } else if !row.username.is_empty() {
        format!("@{}", row.username)
    } else if let Some(id) = row.user_id {
        format!("ID: {id}")
    } else {
        "Unknown".to_string()
    };
    let flex = flex_column(tab);
    let grid = grid_color(theme.border, theme.background);
    let last = table_columns(tab).len() - 1;
    // A grid cell for column `i`. Short cells (times, numbers) sit on one line when their column
    // is wide enough; a column dragged narrower wraps them (at the space between date and time,
    // or before "(+10 min)") instead of letting the text run over the next column. Clipped as a
    // last resort, never ellipsized (ellipsized text can't be selected).
    let cell = |i: usize| col_div(widths, i, flex, last, grid);
    let short = |i: usize| {
        cell(i)
            .min_w_0()
            .overflow_hidden()
            .whitespace_normal()
            .font_family(mono.clone())
            .text_size(px(11.))
    };
    // Free text (names, messages, gift names) is NOT ellipsized: the selection engine cannot
    // select truncated text, so it wraps inside its column and the row grows to fit.
    let wrap = |i: usize| cell(i).min_w_0().whitespace_normal().overflow_hidden();
    // The rest of this function works with the backend table the rows came from; Chat is the
    // same table as Events with its own, shorter column set.
    let chat_view = tab == StatsTab::Chat;
    let tab = tab.data_tab();
    let accent = theme.accent;
    let primary = theme.primary;

    // Users: the whole row opens that user's timeline. Timeline rows do nothing. Gifts has two
    // separate targets (sender, gift name), so the row itself is not clickable.
    let click_row = row.clone();
    let row_weak = weak.clone();

    h_flex()
        .id(("detail-row", ix))
        .w_full()
        .items_stretch()
        .border_b_1()
        .border_color(grid)
        .hover(move |s| s.bg(accent.opacity(0.12)))
        .when(tab == DetailTab::Users, |d| {
            d.cursor_pointer().on_click(move |_, window, app| {
                // A drag-select (or double-click on a word) that ends here is not a click.
                if TextSelection::has_selection(window, app) {
                    return;
                }
                let row = click_row.clone();
                let _ =
                    row_weak.update(app, |view, cx| view.handle_user_row_click(&row, window, cx));
            })
        })
        .text_size(px(12.))
        .map(|this| match tab {
            // Chat: time, viewer, message. The message gets nearly all the width and wraps, so a
            // long message is shown (and can be selected) in full.
            DetailTab::Timeline if chat_view => this
                .child(
                    short(0)
                        .id(("time", ix))
                        .py_1p5()
                        .tooltip(ago_tooltip(row.received_at_ms))
                        .child(sel(ix, 0, short_time(&row.timestamp))),
                )
                .child(wrap(1).py_1p5().child(sel(ix, 1, viewer_display)))
                .child(wrap(2).py_1p5().child(message_cell(ix, 2, row))),
            DetailTab::Timeline => this
                .child(
                    short(0)
                        .id(("time", ix))
                        .py_1p5()
                        .tooltip(ago_tooltip(row.received_at_ms))
                        .child(sel(ix, 0, short_time(&row.timestamp))),
                )
                // The pill is sized to its text and left-aligned inside its column.
                .child(
                    cell(1)
                        .py_1p5()
                        .flex()
                        .flex_row()
                        .items_center()
                        .child(type_badge),
                )
                .child(wrap(2).py_1p5().child(sel(ix, 2, viewer_display)))
                .child(wrap(3).py_1p5().child(message_cell(ix, 3, row)))
                .child(short(4).py_1p5().child(sel(
                    ix,
                    4,
                    if row.coins != 0 {
                        format_coins(row.coins)
                    } else {
                        "-".into()
                    },
                ))),
            DetailTab::Users => this
                .child(
                    short(0).py_1p5().child(sel(
                        ix,
                        0,
                        row.user_id
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| "-".into()),
                    )),
                )
                .child(wrap(1).py_1p5().child(sel(ix, 1, viewer_display)))
                // Number of chats this user sent (0 shows as a dash).
                .child(short(2).py_1p5().child(sel(
                    ix,
                    2,
                    if row.chats > 0 {
                        format_count(row.chats)
                    } else {
                        "-".into()
                    },
                )))
                .child(short(3).py_1p5().child(sel(
                    ix,
                    3,
                    if row.follows > 0 {
                        format_count(row.follows)
                    } else {
                        "-".into()
                    },
                )))
                // Like taps (TikTok batches them, so this is taps, not messages).
                .child(short(4).py_1p5().child(sel(
                    ix,
                    4,
                    if row.likes > 0 {
                        format_count(row.likes)
                    } else {
                        "-".into()
                    },
                )))
                .child(short(5).py_1p5().child(sel(ix, 5, format_count(row.count))))
                .child(short(6).py_1p5().child(sel(ix, 6, format_coins(row.coins))))
                .child(
                    short(7)
                        .id(("first-seen", ix))
                        .py_1p5()
                        .tooltip(ago_tooltip(row.first_seen_ms))
                        .child(sel(ix, 7, short_time(&row.first_seen))),
                )
                // Last seen: the time, then how long after first seen it was (`+10 min`).
                .child(
                    // Unlike the other time cells this one may wrap: the time always fits on the
                    // first line (the column's minimum is a full time), and a long span such as
                    // "(+1 h 5 min)" continues on the next line instead of being cut off.
                    cell(8)
                        .whitespace_normal()
                        .overflow_hidden()
                        .font_family(mono.clone())
                        .text_size(px(11.))
                        .id(("last-seen", ix))
                        .py_1p5()
                        .tooltip(ago_tooltip(row.received_at_ms))
                        .child(sel(
                            ix,
                            8,
                            last_seen_text(
                                &short_time(&row.timestamp),
                                row.first_seen_ms,
                                row.received_at_ms,
                            ),
                        )),
                ),
            DetailTab::Gifts => {
                let sender_row = row.clone();
                let sender_weak = weak.clone();
                let gift_row = row.clone();
                let gift_weak = weak.clone();
                this.child(
                    short(0)
                        .id(("time", ix))
                        .py_1p5()
                        .tooltip(ago_tooltip(row.received_at_ms))
                        .child(sel(ix, 0, short_time(&row.timestamp))),
                )
                // Sender: opens that user's timeline (same as a row on the Users tab).
                .child(
                    wrap(1)
                        .id(("gift-sender", ix))
                        .py_1p5()
                        .cursor_pointer()
                        .hover(move |s| s.text_color(primary))
                        .on_click(move |_, window, app| {
                            if TextSelection::has_selection(window, app) {
                                return;
                            }
                            let row = sender_row.clone();
                            let _ = sender_weak.update(app, |view, cx| {
                                view.handle_user_row_click(&row, window, cx)
                            });
                        })
                        .child(sel(ix, 1, viewer_display)),
                )
                // Gift: filters the list to this gift.
                .child(
                    wrap(2)
                        .id(("gift-name", ix))
                        .py_1p5()
                        .cursor_pointer()
                        .font_weight(FontWeight::MEDIUM)
                        .hover(move |s| s.text_color(primary))
                        .on_click(move |_, window, app| {
                            if TextSelection::has_selection(window, app) {
                                return;
                            }
                            let row = gift_row.clone();
                            let _ = gift_weak.update(app, |view, cx| {
                                view.handle_gift_row_click(&row, window, cx)
                            });
                        })
                        .child(sel(ix, 2, gift_label(row.gift_id, &row.gift_name))),
                )
                // `×N` only for a combo; a single gift shows nothing, like the overlay.
                .child(
                    short(3)
                        .py_1p5()
                        .child(sel(ix, 3, gift_quantity(row.count))),
                )
                .child(
                    short(4)
                        .py_1p5()
                        .text_color(hsla(42.0 / 360.0, 0.95, 0.55, 1.0))
                        .child(sel(ix, 4, format_coins(row.coins))),
                )
            }
        })
        .into_any_element()
}

impl RecorderView {
    /// A fresh list for the statistics table. The Timeline is bottom-aligned and follows the
    /// newest row (chat order); Users and Gifts read top to bottom. The alignment is fixed when a
    /// list is made, so a tab change makes a new one.
    fn make_table_list(tab: DetailTab, count: usize, cx: &mut Context<Self>) -> ListState {
        let alignment = if tab == DetailTab::Timeline {
            ListAlignment::Bottom
        } else {
            ListAlignment::Top
        };
        let state = ListState::new(count, alignment, px(600.));
        if tab == DetailTab::Timeline {
            state.set_follow_mode(FollowMode::Tail);
        }
        let weak = cx.weak_entity();
        state.set_scroll_handler(move |event, _window, app| {
            let (first, end) = (event.visible_range.start, event.visible_range.end);
            let following = event.is_following_tail;
            let weak = weak.clone();
            // The list calls this while its own state is borrowed, and the handler splices that
            // same state: run it once the borrow is released.
            app.defer(move |app| {
                let _ = weak.update(app, |view, cx| {
                    view.on_table_scroll(first, end, following, cx)
                });
            });
        });
        state
    }

    fn on_table_scroll(
        &mut self,
        first: usize,
        end: usize,
        following: bool,
        cx: &mut Context<Self>,
    ) {
        self.table_view = (first, end);
        self.check_table_edges(first, end, following, cx);
        cx.notify();
    }

    /// Rows `[first, end)` the list shows right now, guessed from its scroll position. Used when
    /// a scrollbar drag moves the list without a scroll event.
    fn table_viewport_estimate(&self) -> (usize, usize) {
        let len = self.table_feed.len();
        let top = self.table_list.logical_scroll_top().item_ix.min(len);
        let visible = (f32::from(self.table_list.viewport_bounds().size.height)
            / TABLE_ROW_ESTIMATE)
            .ceil() as usize;
        (top, (top + visible.max(1)).min(len))
    }

    /// The paging rules: decide whether to load more rows, unload far ones, or come back to the
    /// newest rows. Cheap (no database access unless a request is actually needed).
    fn check_table_edges(
        &mut self,
        first: usize,
        end: usize,
        following: bool,
        cx: &mut Context<Self>,
    ) {
        if self.current_page != CurrentPage::Detail || !self.stats_tab.has_table() {
            return;
        }
        let timeline = self.table_feed.tab == DetailTab::Timeline;
        if timeline && following {
            self.table_unseen = 0;
            if self.table_feed.tail_detached {
                // Back at the bottom of what is loaded, but the newest rows were unloaded: start
                // over from the newest page instead of showing a gap.
                self.reload_table_from_newest(cx);
                return;
            }
            let n = self.table_feed.trim_front(TABLE_ROW_CAP);
            if n > 0 {
                self.table_list.splice(0..n, 0);
            }
        } else {
            let before = self.table_feed.len();
            let (front, back) = self.table_feed.apply_cap(first, end);
            if back > 0 {
                self.table_list.splice(before - back..before, 0);
            }
            if front > 0 {
                self.table_list.splice(0..front, 0);
            }
            let (first, end) = (first.saturating_sub(front), end.saturating_sub(front));
            if timeline {
                if self.table_feed.wants_older(first) {
                    self.load_table_older(cx);
                }
            } else {
                if self.table_feed.wants_more_below(end) {
                    self.load_table_below(cx);
                }
                if self.table_feed.wants_more_above(first) {
                    self.load_table_above(cx);
                }
            }
        }
    }

    /// A fresh first page: new list (the alignment depends on the tab), scrolled to the newest
    /// row for the Timeline and to the top for Users / Gifts.
    fn reset_table(
        &mut self,
        request: &DashboardRequest,
        rows: Vec<DetailRow>,
        total: u64,
        cx: &mut Context<Self>,
    ) {
        let count = rows.len();
        self.table_feed.reset(request, rows, total);
        self.table_list = Self::make_table_list(request.tab, count, cx);
        self.table_view = (0, count.min(20));
        self.table_unseen = 0;
    }

    /// The ~2 s refresh of an unchanged view. Users / Gifts rewrite their loaded first page in
    /// place; the Timeline only needs its live rows (loaded by the cursor request), and its
    /// total.
    fn refresh_table(
        &mut self,
        request: &DashboardRequest,
        rows: Vec<DetailRow>,
        total: u64,
        cx: &mut Context<Self>,
    ) {
        let _ = (request, cx);
        if self.table_feed.tab == DetailTab::Timeline {
            // A first load that found nothing (e.g. just started recording) is filled now.
            if self.table_feed.len() == 0 && !rows.is_empty() {
                let count = rows.len();
                self.table_feed.reset(request, rows, total);
                self.table_list.splice(0..0, count);
            } else {
                self.table_feed.total = total;
            }
            return;
        }
        let at = self.table_feed.len();
        let appended = self.table_feed.refresh_first_page(rows, total);
        if appended > 0 {
            self.table_list.splice(at..at, appended);
        }
    }

    /// Timeline: rows older than the top one, spliced in at index 0 so the anchor holds.
    fn load_table_older(&mut self, cx: &mut Context<Self>) {
        let Some(cursor) = self.table_feed.cursor_top() else {
            return;
        };
        self.table_feed.loading_up = true;
        let generation = self.table_feed.generation;
        let mut request = self.table_feed.base_request.clone();
        request.before = Some(cursor);
        request.after = None;
        request.offset = 0;
        request.limit = TABLE_PAGE;
        let recorder = self.recorder.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { recorder.dashboard(request) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if generation != view.table_feed.generation {
                    return; // the view was reset while this was in flight
                }
                view.table_feed.loading_up = false;
                match result {
                    Ok(data) => {
                        view.table_feed.total = data.total_rows;
                        let added = view
                            .table_feed
                            .prepend_older(data.rows, TABLE_PAGE as usize);
                        if added > 0 {
                            view.table_list.splice(0..0, added);
                        }
                    }
                    Err(err) => view.table_load_failed(err),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Users / Gifts: the next 100 rows below what is loaded (same sort order).
    fn load_table_below(&mut self, cx: &mut Context<Self>) {
        self.table_feed.loading_down = true;
        let generation = self.table_feed.generation;
        let offset = self.table_feed.base + self.table_feed.len() as u64;
        let mut request = self.table_feed.base_request.clone();
        request.offset = offset;
        let recorder = self.recorder.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { recorder.dashboard(request) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if generation != view.table_feed.generation {
                    return;
                }
                view.table_feed.loading_down = false;
                match result {
                    Ok(data) => {
                        let at = view.table_feed.len();
                        if let Some(n) =
                            view.table_feed
                                .append_more(data.rows, offset, data.total_rows)
                        {
                            if n > 0 {
                                view.table_list.splice(at..at, n);
                            }
                        }
                    }
                    Err(err) => view.table_load_failed(err),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Users / Gifts: rows that were unloaded above come back when the user scrolls up to them.
    fn load_table_above(&mut self, cx: &mut Context<Self>) {
        self.table_feed.loading_up = true;
        let generation = self.table_feed.generation;
        let expected_base = self.table_feed.base;
        let new_base = expected_base.saturating_sub(TABLE_PAGE as u64);
        let mut request = self.table_feed.base_request.clone();
        request.offset = new_base;
        let recorder = self.recorder.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { recorder.dashboard(request) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if generation != view.table_feed.generation {
                    return;
                }
                view.table_feed.loading_up = false;
                match result {
                    Ok(data) => {
                        let n = view
                            .table_feed
                            .prepend_above(data.rows, expected_base, new_base);
                        if n > 0 {
                            view.table_list.splice(0..0, n);
                        }
                    }
                    Err(err) => view.table_load_failed(err),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// A page request failed: stop asking until something resets the view, and tell the user.
    fn table_load_failed(&mut self, err: String) {
        self.table_feed.exhausted_up = true;
        self.table_feed.exhausted_down = true;
        self.dashboard_error = Some(err.clone());
        self.pending_error_toast = Some(err);
    }

    /// Is the selected session the one being recorded right now?
    fn selected_session_is_live(&self) -> bool {
        let Some(sel) = self.dashboard_data.selected.as_ref() else {
            return false;
        };
        self.snapshot.active
            && self.snapshot.database_path.as_deref() == Some(sel.database_path.as_str())
    }

    /// Timeline, while recording: rows newer than the bottom one, appended (every ~2 s).
    fn load_table_live(&mut self, cx: &mut Context<Self>) {
        let feed = &self.table_feed;
        if self.current_page != CurrentPage::Detail
            || !self.stats_tab.has_table()
            || feed.tab != DetailTab::Timeline
            || feed.loading_live
            || feed.tail_detached
            || !self.selected_session_is_live()
        {
            return;
        }
        let Some(cursor) = feed.cursor_bottom() else {
            return; // nothing loaded yet: the normal refresh loads the first page
        };
        self.table_feed.loading_live = true;
        let generation = self.table_feed.generation;
        let mut request = self.table_feed.base_request.clone();
        request.after = Some(cursor);
        request.before = None;
        request.offset = 0;
        request.limit = TABLE_LIVE_PAGE;
        let recorder = self.recorder.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { recorder.dashboard(request) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if generation != view.table_feed.generation {
                    return;
                }
                view.table_feed.loading_live = false;
                match result {
                    Ok(data) => {
                        let full_page = data.rows.len() >= TABLE_LIVE_PAGE as usize;
                        view.table_feed.total = data.total_rows;
                        // At the bottom the list follows the newest row by itself.
                        let following = view.table_list.is_following_tail();
                        let at = view.table_feed.len();
                        let added = view.table_feed.append_live(data.rows);
                        if added > 0 {
                            view.table_list.splice(at..at, added);
                            if following {
                                view.table_unseen = 0;
                                let n = view.table_feed.trim_front(TABLE_ROW_CAP);
                                if n > 0 {
                                    view.table_list.splice(0..n, 0);
                                }
                            } else {
                                view.table_unseen += added;
                            }
                        }
                        if full_page {
                            view.load_table_live(cx); // more waiting: catch up now
                        }
                    }
                    Err(err) => view.table_load_failed(err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Timeline "Jump to latest": back to the newest rows and follow them again.
    fn jump_table_to_latest(&mut self, cx: &mut Context<Self>) {
        self.table_unseen = 0;
        if self.table_feed.tab == DetailTab::Timeline && self.table_feed.tail_detached {
            self.reload_table_from_newest(cx);
            return;
        }
        self.table_list.set_follow_mode(FollowMode::Tail);
        self.table_list.scroll_to_end();
        let n = self.table_feed.trim_front(TABLE_ROW_CAP);
        if n > 0 {
            self.table_list.splice(0..n, 0);
        }
        cx.notify();
    }

    /// Forget everything loaded and fetch the newest page again.
    fn reload_table_from_newest(&mut self, cx: &mut Context<Self>) {
        self.last_view_key = None;
        self.trigger_dashboard_query(cx);
    }

    /// Dragging the scrollbar thumb moves the list without a scroll event, so look at it on the
    /// regular tick. Only while dragging: the last reported viewport goes stale after every
    /// splice, and acting on it would keep loading pages that nobody scrolled to.
    fn poll_table(&mut self, cx: &mut Context<Self>) {
        if self.current_page != CurrentPage::Detail
            || self.table_feed.len() == 0
            || !self.table_list.is_scrollbar_dragging()
        {
            return;
        }
        let (first, end) = self.table_viewport_estimate();
        let following = self.table_list.is_following_tail();
        self.check_table_edges(first, end, following, cx);
        cx.notify();
    }
}

impl Render for RecorderView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Fire toast for new snapshot error revision
        if self.snapshot.error_revision > self.last_error_revision {
            self.last_error_revision = self.snapshot.error_revision;
            if let Some(ref err) = self.snapshot.error {
                window
                    .push_notification(Notification::error(err.clone()).title("Stream Notice"), cx);
            }
        }

        // Fire toast for local validation / query / native errors
        if let Some(err) = self.pending_error_toast.take() {
            window.push_notification(Notification::error(err).title("Application Alert"), cx);
        }

        // Fire toast for successful operations (e.g. session import)
        if let Some(msg) = self.pending_success_toast.take() {
            window.push_notification(Notification::success(msg).title("Import"), cx);
        }

        let is_recording = self.snapshot.status == "Recording";
        let is_active = self.snapshot.active;
        let overlay_open = self.is_overlay_open(cx);
        let active_error = self.local_error.as_ref().or(self.snapshot.error.as_ref());
        let has_error = active_error.is_some();

        // One recording toggle: Start when idle, Stop while connecting/recording/retrying.
        // While the stop request is being flushed it is disabled so it can't be re-sent.
        let is_stopping = is_active && self.snapshot.status.starts_with("Stopping");
        let record_label = if is_stopping {
            "Stopping…"
        } else if is_active {
            "Stop Recording"
        } else {
            "Start Recording"
        };

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .p_4()
            .gap_3()
            // --- TOP TOOLBAR (Username, Start/Stop toggle, Overlay Open/Close, Lock/Unlock toggle, Settings) ---
            .child(
                h_flex()
                    .flex_shrink_0()
                    .justify_between()
                    .items_center()
                    .p_2p5()
                    .rounded_lg()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().group_box)
                    .child(
                        h_flex()
                            .gap_2p5()
                            .items_center()
                            .child(
                                div().w(px(200.)).child(
                                    Input::new(&self.recorder_username_input)
                                        .cleanable(true)
                                        .disabled(is_active),
                                ),
                            )
                            .child({
                                let btn = Button::new("record-toggle-btn")
                                    .icon(if is_active {
                                        IconName::Square
                                    } else {
                                        IconName::Play
                                    })
                                    .label(record_label)
                                    .loading(is_stopping)
                                    .disabled(is_stopping)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.handle_toggle_recording(cx);
                                    }));
                                if is_active {
                                    btn.danger()
                                } else {
                                    btn.primary()
                                }
                            })
                            .child(div().w(px(1.)).h(px(16.)).bg(cx.theme().border))
                            // Open / Close Overlay Button
                            .child({
                                let btn = Button::new("toggle-overlay-btn")
                                    .icon(IconName::Globe)
                                    .label(if overlay_open {
                                        "Close Overlay"
                                    } else {
                                        "Open Overlay"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.handle_toggle_overlay(cx);
                                    }));
                                if overlay_open {
                                    btn.danger()
                                } else {
                                    btn.secondary()
                                }
                            })
                            // Unlock / Lock Overlay Button
                            .child(
                                Button::new("toggle-lock-btn")
                                    .ghost()
                                    .icon(if self.overlay_locked {
                                        IconName::Ban
                                    } else {
                                        IconName::Check
                                    })
                                    .label(if self.overlay_locked {
                                        "Unlock Overlay"
                                    } else {
                                        "Lock Overlay"
                                    })
                                    .disabled(!overlay_open)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.handle_toggle_lock(cx);
                                    })),
                            )
                            // Overlay Settings Modal Trigger
                            .child(
                                Button::new("settings-btn")
                                    .ghost()
                                    .icon(IconName::Settings)
                                    .label("Settings")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.show_settings_modal = !this.show_settings_modal;
                                        if this.show_settings_modal {
                                            // Focus the popup so Escape reaches its key handler.
                                            this.settings_focus.focus(window, cx);
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    // Status Badge Pill
                    .child(if is_recording {
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .px_2p5()
                            .py_1()
                            .rounded_full()
                            .bg(cx.theme().success.opacity(0.15))
                            .border_1()
                            .border_color(cx.theme().success.opacity(0.4))
                            .child(div().size(px(7.)).rounded_full().bg(cx.theme().success))
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(cx.theme().success)
                                    .child("RECORDING LIVE"),
                            )
                    } else if is_active {
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .px_2p5()
                            .py_1()
                            .rounded_full()
                            .bg(cx.theme().warning.opacity(0.15))
                            .border_1()
                            .border_color(cx.theme().warning.opacity(0.4))
                            .child(div().size(px(7.)).rounded_full().bg(cx.theme().warning))
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(cx.theme().warning)
                                    .child(self.snapshot.status.to_uppercase()),
                            )
                    } else if has_error {
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .px_2p5()
                            .py_1()
                            .rounded_full()
                            .bg(cx.theme().danger.opacity(0.15))
                            .border_1()
                            .border_color(cx.theme().danger.opacity(0.4))
                            .child(div().size(px(7.)).rounded_full().bg(cx.theme().danger))
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(cx.theme().danger)
                                    .child("ERROR"),
                            )
                    } else {
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .px_2p5()
                            .py_1()
                            .rounded_full()
                            .bg(cx.theme().muted.opacity(0.3))
                            .border_1()
                            .border_color(cx.theme().border)
                            .child(
                                div()
                                    .size(px(7.))
                                    .rounded_full()
                                    .bg(cx.theme().muted_foreground),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().muted_foreground)
                                    .child("IDLE"),
                            )
                    }),
            )
            // Error banner if any active/validation error exists
            .when_some(active_error, |this, error_msg| {
                this.child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_2()
                        .px_3()
                        .py_1p5()
                        .rounded_md()
                        .bg(cx.theme().danger.opacity(0.12))
                        .border_1()
                        .border_color(cx.theme().danger.opacity(0.35))
                        .items_center()
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .size(px(14.))
                                .text_color(cx.theme().danger),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(cx.theme().danger)
                                .font_weight(FontWeight::MEDIUM)
                                .child(error_msg.clone()),
                        ),
                )
            })
            // --- EVERYTHING UNDER THE TOOLBAR: ONE scroll area ---
            // The sessions list and the statistics page share this single container, so whatever
            // is taller than the window can be scrolled to. The statistics table keeps its own
            // inner scroll + pagination; there is no other nested scroll area. Settings is a popup
            // (below), not part of this layout.
            .child({
                let page = match self.current_page {
                    CurrentPage::Sessions => {
                        self.render_sessions_landing_page(cx).into_any_element()
                    }
                    CurrentPage::Detail => self.render_session_detail_page(cx).into_any_element(),
                };
                let page_handle = self.page_scroll_handle.clone();
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .vertical_scrollbar(&page_handle)
                    .child(
                        v_flex()
                            .id("page-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&page_handle)
                            .child(
                                v_flex()
                                    .w_full()
                                    .h_full()
                                    .min_h(px(PAGE_MIN_HEIGHT))
                                    .child(div().flex().flex_col().flex_1().min_h_0().child(page)),
                            ),
                    )
            })
            // --- SETTINGS POPUP ---
            // Rendered from this view's state (not a static dialog builder), so every control shows
            // the current value while the overlay updates live behind it.
            .when(self.show_settings_modal, |this| {
                this.child(self.render_settings_popup(window, cx))
            })
    }
}

impl RecorderView {
    /// Settings as a centered popup: a dim backdrop (click to close), a bounded-width card with a
    /// title + Close (×), and a body that scrolls so every setting is reachable at any window size.
    /// Escape also closes it. Nothing is hidden behind the toolbar: the card sits above the page.
    fn render_settings_popup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let viewport = window.viewport_size();
        let width = popup_width(f32::from(viewport.width));
        let max_h = popup_max_height(f32::from(viewport.height));
        let body_max = popup_body_max_height(max_h);
        let stack = popup_stacks_columns(width);
        let appearance = self.render_appearance_panel(cx).into_any_element();
        let overlay = self.render_settings_panel(stack, cx).into_any_element();
        let data_section = self.render_data_section(cx).into_any_element();
        let scroll = self.settings_scroll_handle.clone();

        div()
            .id("settings-popup")
            .track_focus(&self.settings_focus)
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .occlude()
            // Escape closes the popup (it owns focus while it is open).
            .key_context("SettingsPopup")
            .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _window, cx| {
                if event.keystroke.key == "escape" {
                    this.show_settings_modal = false;
                    cx.notify();
                }
            }))
            // Backdrop: dims the page and closes on click.
            .child(
                div()
                    .id("settings-backdrop")
                    .absolute()
                    .inset_0()
                    .bg(hsla(0.0, 0.0, 0.0, 0.45))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_settings_modal = false;
                        cx.notify();
                    })),
            )
            // The card. Clicks inside must not reach the backdrop.
            .child(
                v_flex()
                    .id("settings-card")
                    .w(px(width))
                    .max_h(px(max_h))
                    .rounded_xl()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().background)
                    .overflow_hidden()
                    .occlude()
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .justify_between()
                            .items_center()
                            .px_4()
                            .py_3()
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(15.))
                                            .font_weight(FontWeight::BOLD)
                                            .child("Settings"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(cx.theme().muted_foreground)
                                            .child("Changes apply immediately and are saved automatically."),
                                    ),
                            )
                            .child(
                                Button::new("close-settings-btn")
                                    .ghost()
                                    .icon(IconName::Close)
                                    .accessibility_label("Close settings")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_settings_modal = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                    // Body: the only scroll area in the popup. Its height is capped with a real
                    // pixel value (card max height minus the header): a `size_full` child of a
                    // card that has only a max height never overflows, which is why wheel
                    // scrolling did nothing. Slider drags are handled by the slider itself (it
                    // captures the pointer), so they don't scroll this.
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .max_h(px(body_max))
                            .overflow_hidden()
                            .vertical_scrollbar(&scroll)
                            .child(
                                v_flex()
                                    .id("settings-scroll")
                                    .w_full()
                                    .max_h(px(body_max))
                                    .overflow_y_scroll()
                                    .track_scroll(&scroll)
                                    .child(
                                        v_flex()
                                            .gap_5()
                                            .p_4()
                                            .child(appearance)
                                            .child(div().h(px(1.)).w_full().bg(cx.theme().border))
                                            .child(overlay)
                                            .child(div().h(px(1.)).w_full().bg(cx.theme().border))
                                            .child(data_section),
                                    ),
                            ),
                    ),
            )
    }

    /// Renders the Settings Panel to configure overlay HUD layers and window behavior.
    fn render_settings_panel(&mut self, stack: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let show_chat = self.overlay_settings.show_chat;
        let show_joins = self.overlay_settings.show_joins;
        let show_gifts = self.overlay_settings.show_gifts;
        let show_gift_counter = self.overlay_settings.show_gift_counter;
        let show_likes = self.overlay_settings.show_likes;
        let show_like_rows = self.overlay_settings.show_like_rows;
        let show_viewers = self.overlay_settings.show_viewers;
        let click_through = self.overlay_settings.click_through;
        let resizable = self.overlay_settings.resizable;
        let always_on_top = self.overlay_settings.always_on_top;

        // The popup supplies the title, Close button and scrolling; this is only the sections.
        v_flex()
            .flex_shrink_0()
            .gap_3()
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::BOLD)
                    .child("Live Overlay & Interaction"),
            )
            .child(
                h_flex()
                    .gap_x_6()
                    .gap_y_4()
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .when(stack, |d| d.flex_col().items_stretch())
                    // Column 1: Content toggles
                    .child(
                        v_flex()
                            .min_w_0()
                            .when(!stack, |d| d.flex_1())
                            .when(stack, |d| d.w_full())
                            .gap_2p5()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(cx.theme().primary)
                                    .child("HUD CONTENT LAYERS"),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(div().text_size(px(12.)).child("Live Chat Feed"))
                                    .child(
                                        Switch::new("switch-chat")
                                            .checked(show_chat)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.show_chat = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(div().text_size(px(12.)).child("Join & Follow Alerts"))
                                    .child(
                                        Switch::new("switch-joins")
                                            .checked(show_joins)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.show_joins = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(div().text_size(px(12.)).child("Gift Notifications"))
                                    .child(
                                        Switch::new("switch-gifts")
                                            .checked(show_gifts)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.show_gifts = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(div().text_size(px(12.)).child("Coin Counter"))
                                    .child(
                                        Switch::new("switch-gift-counter")
                                            .checked(show_gift_counter)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.show_gift_counter = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(div().text_size(px(12.)).child("Likes Counter"))
                                    .child(
                                        Switch::new("switch-likes")
                                            .checked(show_likes)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.show_likes = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(div().text_size(px(12.)).child("Like Alerts"))
                                    .child(
                                        Switch::new("switch-like-rows")
                                            .checked(show_like_rows)
                                            .tooltip("A feed row each time a viewer likes (very frequent)")
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.show_like_rows = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(div().text_size(px(12.)).child("Viewers & Unique Count"))
                                    .child(
                                        Switch::new("switch-viewers")
                                            .checked(show_viewers)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.show_viewers = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            ),
                    )
                    // Column 2: Window & interaction behavior
                    .child(
                        v_flex()
                            .min_w_0()
                            .when(!stack, |d| d.flex_1())
                            .when(stack, |d| d.w_full())
                            .gap_2p5()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(cx.theme().primary)
                                    .child("WINDOW & INTERACTION BEHAVIOR"),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        v_flex()
                                            // Takes the leftover width and wraps, so the switch next to
                                            // it is never pushed out of the popup.
                                            .flex_1()
                                            .min_w_0()
                                            .pr_3()
                                            .child(div().text_size(px(12.)).child("Click-Through when Locked"))
                                            .child(div().text_size(px(10.)).text_color(cx.theme().muted_foreground).child("Clicks pass through directly to game / app")),
                                    )
                                    .child(
                                        Switch::new("switch-click-through")
                                            .checked(click_through)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.click_through = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        v_flex()
                                            // Takes the leftover width and wraps, so the switch next to
                                            // it is never pushed out of the popup.
                                            .flex_1()
                                            .min_w_0()
                                            .pr_3()
                                            .child(div().text_size(px(12.)).child("Resizable when Unlocked"))
                                            .child(div().text_size(px(10.)).text_color(cx.theme().muted_foreground).child("Shows resize borders when unlocked")),
                                    )
                                    .child(
                                        Switch::new("switch-resizable")
                                            .checked(resizable)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.resizable = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        v_flex()
                                            // Takes the leftover width and wraps, so the switch next to
                                            // it is never pushed out of the popup.
                                            .flex_1()
                                            .min_w_0()
                                            .pr_3()
                                            .child(div().text_size(px(12.)).child("Always on Top"))
                                            .child(div().text_size(px(10.)).text_color(cx.theme().muted_foreground).child("Keeps overlay topmost above full-screen windows")),
                                    )
                                    .child(
                                        Switch::new("switch-always-on-top")
                                            .checked(always_on_top)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.always_on_top = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            // Look & content options added for the overlay
            .child(
                h_flex()
                    .gap_x_6()
                    .gap_y_4()
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .when(stack, |d| d.flex_col().items_stretch())
                    .child(
                        v_flex()
                            .min_w_0()
                            .when(!stack, |d| d.flex_1())
                            .when(stack, |d| d.w_full())
                            .gap_2p5()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(cx.theme().primary)
                                    .child("OVERLAY LOOK"),
                            )
                            // Join alerts: one dropdown, then only the slider that mode uses.
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_size(px(12.)).child("Join alerts"))
                                    .child(
                                        Select::new(&self.join_mode_select)
                                            .id("join-mode-select")
                                            .accessibility_label("Join alerts")
                                            .menu_width(px(340.)),
                                    ),
                            )
                            .when(self.overlay_settings.join_mode == JoinMode::TimeBased, |this| {
                                this.child(Self::slider_row(
                                    "Show each join for",
                                    format!("{} s", self.overlay_settings.join_duration_secs),
                                    &self.join_secs_slider,
                                    false,
                                ))
                            })
                            .when(self.overlay_settings.join_mode == JoinMode::LineBased, |this| {
                                this.child(Self::slider_row(
                                    "Maximum join lines",
                                    format!("{}", self.overlay_settings.join_max_lines),
                                    &self.join_lines_slider,
                                    false,
                                ))
                            })
                            .child(Self::slider_row(
                                "Size (text, avatars, spacing)",
                                format!("{}%", self.overlay_settings.scale_percent),
                                &self.scale_slider,
                                false,
                            ))
                            .child(Self::slider_row(
                                "Background opacity",
                                format!("{}%", self.overlay_settings.background_opacity),
                                &self.opacity_slider,
                                false,
                            ))
                            .child(Self::slider_row(
                                "Background brightness",
                                format!("{}%", self.overlay_settings.background_brightness),
                                &self.brightness_slider,
                                false,
                            ))
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        v_flex()
                                            // Takes the leftover width and wraps, so the switch next to
                                            // it is never pushed out of the popup.
                                            .flex_1()
                                            .min_w_0()
                                            .pr_3()
                                            .child(div().text_size(px(12.)).child("Background blur"))
                                            .child(div().text_size(px(10.)).text_color(cx.theme().muted_foreground).child("On/off only. How strong the glass looks is set by the opacity and brightness sliders.")),
                                    )
                                    .child(
                                        Switch::new("switch-blur")
                                            .checked(self.overlay_settings.background_blur)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.background_blur = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .min_w_0()
                            .when(!stack, |d| d.flex_1())
                            .when(stack, |d| d.w_full())
                            .gap_2p5()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(cx.theme().primary)
                                    .child("EXTRA PANELS"),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(div().text_size(px(12.)).child("Unique / repeat joiners"))
                                    .child(
                                        Switch::new("switch-unique-joiners")
                                            .checked(self.overlay_settings.show_unique_joiners)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.show_unique_joiners = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        v_flex()
                                            // Takes the leftover width and wraps, so the switch next to
                                            // it is never pushed out of the popup.
                                            .flex_1()
                                            .min_w_0()
                                            .pr_3()
                                            .child(div().text_size(px(12.)).child("Top contributors"))
                                            .child(div().text_size(px(10.)).text_color(cx.theme().muted_foreground).child("Known top supporters reported by the live room, not every viewer")),
                                    )
                                    .child(
                                        Switch::new("switch-rankings")
                                            .checked(self.overlay_settings.show_rankings)
                                            .on_click(cx.listener(move |this, val, _, cx| {
                                                this.overlay_settings.show_rankings = *val;
                                                this.save_overlay_setting_change(cx);
                                            })),
                                    ),
                            ),
                    ),
            )
    }

    /// The "Data" section of the Settings popup: where the recordings live, and a button that opens
    /// that folder. It is the folder, never a database file path.
    fn render_data_section(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let folder = self.recorder.data_dir().display().to_string();
        v_flex()
            .flex_shrink_0()
            .gap_2()
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::BOLD)
                    .child("Data"),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(cx.theme().muted_foreground)
                    .child("Every live is saved in its own database in this folder."),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        "Session files in the sessions folder are listed automatically; you can also copy files there or use Import.",
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    // The folder path takes the leftover width and is cut with an ellipsis, so a
                    // long path never pushes the button out of the popup.
                    .child(
                        div()
                            .id("data-dir-path")
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .py_1p5()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().muted.opacity(0.3))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(11.))
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(folder),
                    )
                    .child(
                        Button::new("open-data-dir-btn")
                            .icon(IconName::FolderOpen)
                            .label("Open data folder")
                            .on_click(cx.listener(|this, _, _, cx| this.handle_open_data_dir(cx))),
                    ),
            )
    }

    /// Open the data folder in Explorer. The recorder call only launches Explorer and returns, so it
    /// is safe on the UI thread; a failure shows as an error toast.
    fn handle_open_data_dir(&mut self, cx: &mut Context<Self>) {
        if let Err(err) = self.recorder.open_data_dir() {
            self.local_error = Some(err.clone());
            self.pending_error_toast = Some(err);
        }
        cx.notify();
    }

    /// `label        value` over a real slider. A disabled row keeps its value but is greyed.
    fn slider_row(
        label: &'static str,
        value: String,
        state: &Entity<SliderState>,
        disabled: bool,
    ) -> impl IntoElement {
        v_flex()
            .gap_1()
            .when(disabled, |d| d.opacity(0.45))
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().min_w_0().text_size(px(12.)).child(label))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(12.))
                            .font_weight(FontWeight::BOLD)
                            .child(value),
                    ),
            )
            .child(Slider::new(state).disabled(disabled))
    }

    /// Appearance (System / Light / Dark) — separate from the overlay options.
    fn render_appearance_panel(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.theme_preference.clone();
        let saving = self.theme_saving;
        let option =
            |id: &'static str, value: &'static str, label: &'static str, cx: &mut Context<Self>| {
                let btn = Button::new(id)
                    .label(label)
                    .disabled(saving)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.handle_set_theme(value.to_string(), cx);
                    }));
                if current == value {
                    btn.primary()
                } else {
                    btn.ghost()
                }
            };
        v_flex()
            .flex_shrink_0()
            .gap_2p5()
            .child(
                v_flex()
                    .gap_0p5()
                    .child(div().text_size(px(14.)).font_weight(FontWeight::BOLD).child("Appearance"))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child("System follows your Windows light/dark setting. The overlay is always white text on a dark background."),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(option("theme-system", "system", "System", cx))
                    .child(option("theme-light", "light", "Light", cx))
                    .child(option("theme-dark", "dark", "Dark", cx)),
            )
    }

    fn handle_set_theme(&mut self, preference: String, cx: &mut Context<Self>) {
        if self.theme_saving || preference == self.theme_preference {
            return;
        }
        let previous = std::mem::replace(&mut self.theme_preference, preference.clone());
        cx.set_global(CurrentThemePreference(preference.clone()));
        apply_theme_preference(&preference, cx);
        self.theme_saving = true;
        let recorder = self.recorder.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let to_save = preference.clone();
            let res = cx
                .background_executor()
                .spawn(async move { recorder.save_theme_preference(to_save) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.theme_saving = false;
                if let Err(err) = res {
                    // Not persisted: go back to what is actually saved.
                    view.theme_preference = previous.clone();
                    cx.set_global(CurrentThemePreference(previous.clone()));
                    apply_theme_preference(&previous, cx);
                    view.local_error = Some(err.clone());
                    view.pending_error_toast = Some(err);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Renders the clean Sessions landing page with quiet whitespace and vertical session rows.
    fn render_sessions_landing_page(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .flex_1()
            .min_h_0()
            .gap_3()
            // Sessions Header
            .child(
                h_flex()
                    .flex_shrink_0()
                    .justify_between()
                    .items_center()
                    .px_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::BOLD)
                                    .child("Recorded Sessions"),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(cx.theme().muted.opacity(0.4))
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{}", self.dashboard_data.sessions.len())),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child("Select a session to inspect detailed analytics and timeline"),
                            )
                            .child(
                                Button::new("import-session-btn")
                                    .ghost()
                                    .compact()
                                    .icon(gpui_kit::assets::IconName::FileUp)
                                    .label(if self.is_importing {
                                        "Importing…"
                                    } else {
                                        "Import session"
                                    })
                                    .tooltip("Import .duckdb session files into your sessions folder")
                                    .disabled(self.is_importing)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.handle_open_import_dialog(cx);
                                    })),
                            ),
                    ),
            )
            // Vertical Sessions List Container: its own scroll area + scrollbar
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .rounded_lg()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().group_box)
                    .overflow_hidden()
                    .vertical_scrollbar(&self.session_list_scroll_handle)
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                        let duckdb_files = filter_duckdb_paths(paths.paths());
                        if !duckdb_files.is_empty() {
                            this.import_paths(duckdb_files, cx);
                        }
                    }))
                    .child(
                v_flex()
                    .id("sessions-scroll-container")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.session_list_scroll_handle)
                    .map(|this| {
                        if self.dashboard_data.sessions.is_empty() {
                            this.child(
                                v_flex()
                                    .size_full()
                                    .justify_center()
                                    .items_center()
                                    .gap_2()
                                    .p_12()
                                    .child(
                                        Icon::new(IconName::Globe)
                                            .size(px(36.))
                                            .text_color(cx.theme().muted_foreground.opacity(0.4)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(15.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child("No Live Sessions Recorded Yet"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(cx.theme().muted_foreground)
                                            .child("Enter a TikTok username above and click Start Recording to archive your first stream."),
                                    )
                                    .child(
                                        Button::new("empty-import-session-btn")
                                            .ghost()
                                            .compact()
                                            .icon(gpui_kit::assets::IconName::FileUp)
                                            .label(if self.is_importing {
                                                "Importing…"
                                            } else {
                                                "Import session"
                                            })
                                            .tooltip("Import .duckdb session files into your sessions folder")
                                            .disabled(self.is_importing)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.handle_open_import_dialog(cx);
                                            })),
                                    ),
                            )
                        } else {
                            this.children(self.dashboard_data.sessions.iter().enumerate().map(|(ix, session)| {
                                let session_id = session.session_id.clone();
                                let is_active_session = session.status == "recording";
                                let is_ended = session.status == "live_ended";
                                let is_interrupted = session.status == "interrupted";

                                let status_badge = if is_interrupted {
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(cx.theme().warning.opacity(0.15))
                                        .text_color(cx.theme().warning)
                                        .text_size(px(10.))
                                        .font_weight(FontWeight::BOLD)
                                        .child("INTERRUPTED")
                                } else if is_active_session {
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(cx.theme().success.opacity(0.15))
                                        .text_color(cx.theme().success)
                                        .text_size(px(10.))
                                        .font_weight(FontWeight::BOLD)
                                        .child("RECORDING")
                                } else if is_ended {
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(cx.theme().info.opacity(0.15))
                                        .text_color(cx.theme().info)
                                        .text_size(px(10.))
                                        .font_weight(FontWeight::BOLD)
                                        .child("LIVE ENDED")
                                } else {
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(cx.theme().muted.opacity(0.4))
                                        .text_color(cx.theme().muted_foreground)
                                        .text_size(px(10.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child("STOPPED")
                                };

                                h_flex()
                                    .id(("session-row", ix))
                                    .px_4()
                                    .py_3()
                                    .justify_between()
                                    .items_center()
                                    .border_b_1()
                                    .border_color(cx.theme().border.opacity(0.4))
                                    .hover(|s| s.bg(cx.theme().accent.opacity(0.08)))
                                    .child(
                                        h_flex()
                                            .gap_3()
                                            .items_center()
                                            .child(
                                                // A flex box, so the icon is centred both ways (a plain
                                                // div ignores the centring and puts it at the top).
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .size(px(34.))
                                                    .rounded_md()
                                                    .bg(if is_active_session {
                                                        cx.theme().success.opacity(0.12)
                                                    } else {
                                                        cx.theme().muted.opacity(0.3)
                                                    })
                                                    .justify_center()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(if is_active_session {
                                                            IconName::Globe
                                                        } else {
                                                            IconName::HardDrive
                                                        })
                                                        .size(px(16.))
                                                        .text_color(if is_active_session {
                                                            cx.theme().success
                                                        } else {
                                                            cx.theme().muted_foreground
                                                        }),
                                                    ),
                                            )
                                            .child(
                                                v_flex()
                                                    .gap_0p5()
                                                    .child(
                                                        h_flex()
                                                            .gap_2()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .text_size(px(14.))
                                                                    .font_weight(FontWeight::BOLD)
                                                                    .child(format!("@{}", session.username)),
                                                            )
                                                            .child(status_badge),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .gap_2()
                                                            .text_size(px(11.))
                                                            .text_color(cx.theme().muted_foreground)
                                                            .child(format!("Started: {}", short_time(&session.started_at)))
                                                            .when_some(session.finished_at.as_ref(), |this, fin| {
                                                                this.child("•").child(format!("Finished: {}", short_time(fin)))
                                                            })
                                                            .child("•")
                                                            .child(format!("DB size: {}", format_bytes(session.database_size_bytes))),
                                                    ),
                                            ),
                                    )
                                    // Actions at right: View Statistics + Delete
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .when(is_interrupted, |this| {
                                                let continue_id = session.session_id.clone();
                                                let stop_id = session.session_id.clone();
                                                let busy = self.snapshot.active || self.session_action_pending;
                                                this.child(
                                                    Button::new(("continue-session-btn", ix))
                                                        .icon(IconName::Play)
                                                        .label("Continue Recording")
                                                        .disabled(busy)
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.handle_continue_session(continue_id.clone(), cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new(("mark-stopped-btn", ix))
                                                        .ghost()
                                                        .icon(IconName::Square)
                                                        .label("Mark Stopped")
                                                        .disabled(self.session_action_pending)
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.handle_finalize_session(stop_id.clone(), cx);
                                                        })),
                                                )
                                            })
                                            // Finished sessions (stopped / live ended) can be resumed
                                            // too: it records into the same session again. If the
                                            // streamer has since started a new live, the recorder
                                            // puts that in a new session instead.
                                            .when(!is_interrupted && !is_active_session, |this| {
                                                let resume_id = session.session_id.clone();
                                                let busy = self.snapshot.active || self.session_action_pending;
                                                this.child(
                                                    Button::new(("resume-session-btn", ix))
                                                        .ghost()
                                                        .icon(IconName::Play)
                                                        .label("Resume")
                                                        .tooltip("Continue recording into this session (same live only)")
                                                        .disabled(busy)
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.handle_continue_session(resume_id.clone(), cx);
                                                        })),
                                                )
                                            })
                                            .child(
                                                Button::new(("view-stats-btn", ix))
                                                    .primary()
                                                    // A chart: it sits centred with the label (the page icon
                                                    // drawn top-heavy looked too high).
                                                    .icon(gpui_kit::assets::IconName::ChartColumn)
                                                    .label("View Statistics")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.selected_session_id = Some(session_id.clone());
                                                        this.current_page = CurrentPage::Detail;
                                                        this.offset = 0;
                                                        this.trigger_dashboard_query(cx);
                                                    })),
                                            )
                                            .child({
                                                let session_clone = session.clone();
                                                let is_currently_active = is_active_session
                                                    || (self.snapshot.active
                                                        && self.snapshot.database_path.as_deref()
                                                            == Some(&session.database_path));
                                                let is_deleting = self.is_deleting;
                                                Button::new(("delete-session-btn", ix))
                                                    .ghost()
                                                    .danger()
                                                    .icon(IconName::Delete)
                                                    .label("Delete")
                                                    .disabled(is_currently_active || is_deleting)
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        this.open_delete_dialog(session_clone.clone(), window, cx);
                                                    }))
                                            }),
                                    )
                            }))
                        }
                    }),
                    ),
            )
    }

    /// Renders the rich analytics dashboard with KPIs, tabs, filters, and timeline table.
    fn render_session_detail_page(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let session_title = self
            .dashboard_data
            .selected
            .as_ref()
            .map(|s| {
                format!(
                    "@{} - Live Session on {}",
                    s.username,
                    short_time(&s.started_at)
                )
            })
            .unwrap_or_else(|| "Session Analytics".into());
        let overview = self.stats_tab == StatsTab::Overview;
        let has_table = self.stats_tab.has_table();
        // The user's own time zone ("UTC+7"): every time on this page is shown in it.
        let zone = crate::localtime::zone_label();

        v_flex()
            .flex_1()
            .min_h_0()
            .gap_3()
            // --- TOP NAVIGATION: Back Button + Session Info + Database Copy ---
            .child(
                h_flex()
                    .flex_shrink_0()
                    .justify_between()
                    .items_center()
                    .p_2p5()
                    .rounded_lg()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().group_box)
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(
                                Button::new("back-to-sessions-btn")
                                    .ghost()
                                    .icon(IconName::ArrowLeft)
                                    .label("Back to Sessions")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.current_page = CurrentPage::Sessions;
                                        this.trigger_dashboard_query(cx);
                                    })),
                            )
                            .child(div().w(px(1.)).h(px(18.)).bg(cx.theme().border))
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::BOLD)
                                            .child(session_title),
                                    )
                                    .when_some(self.dashboard_data.selected.as_ref(), |this, sel| {
                                        this.child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .text_size(px(11.))
                                                .text_color(cx.theme().muted_foreground)
                                                .child(format!(
                                                    "Room ID: {} • DB size: {} (database + WAL)",
                                                    sel.room_id,
                                                    format_bytes(sel.database_size_bytes)
                                                )),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_2()
                            .items_center()
                            .when(self.dashboard_data.selected.is_some(), |this| {
                                let sel = self.dashboard_data.selected.clone().unwrap();
                                let is_active_session = sel.status == "recording"
                                    || (self.snapshot.active
                                        && self.snapshot.database_path.as_deref()
                                            == Some(&sel.database_path));
                                let is_deleting = self.is_deleting;
                                this.child(
                                    Button::new("delete-detail-session-btn")
                                        .ghost()
                                        .danger()
                                        .icon(IconName::Delete)
                                        .label("Delete")
                                        .disabled(is_active_session || is_deleting)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_delete_dialog(sel.clone(), window, cx);
                                        })),
                                )
                            }),
                    ),
            )
            // --- TAB BAR: Overview / Events / Chat / Users / Gifts ---
            .child(self.render_stats_tab_bar(cx))
            // --- OVERVIEW: metric cards + activity charts. This tab has the room, and scrolls on
            // its own if the window is short. ---
            .when(overview, |this| this.child(
                v_flex()
                    .id("overview-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap_3()
            // --- KPI CARDS (DEDUPLICATED) ---
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_3()
                    .items_stretch()
                    // Joins (Total, Unique, Repeat, Unknown)
                    .child(
                        v_flex()
                            .flex_1()
                            .p_3()
                            .gap_1()
                            .rounded_lg()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().group_box)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(cx.theme().muted_foreground)
                                            .child("JOINS ANALYSIS"),
                                    )
                                    .child(
                                        Icon::new(IconName::User)
                                            .size(px(14.))
                                            .text_color(hsla(205.0 / 360.0, 0.85, 0.60, 1.0)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::BOLD)
                                    .child(format_count(self.dashboard_data.metrics.total_joins)),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .text_size(px(10.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{} unique", format_count(self.dashboard_data.metrics.unique_joiners)))
                                    .child("•")
                                    .child(format!("{} repeat", format_count(self.dashboard_data.metrics.repeat_joins)))
                                    .when(self.dashboard_data.metrics.unknown_joins > 0, |this| {
                                        this.child("•").child(format!("{} unk", format_count(self.dashboard_data.metrics.unknown_joins)))
                                    }),
                            ),
                    )
                    // Chats
                    .child(
                        v_flex()
                            .flex_1()
                            .p_3()
                            .gap_1()
                            .rounded_lg()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().group_box)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(cx.theme().muted_foreground)
                                            .child("CHAT MESSAGES"),
                                    )
                                    .child(
                                        Icon::new(gpui_kit::assets::IconName::MessageCircle)
                                            .size(px(14.))
                                            .text_color(hsla(152.0 / 360.0, 0.80, 0.50, 1.0)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::BOLD)
                                    .child(format_count(self.dashboard_data.metrics.chats)),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child("Audience comments"),
                            ),
                    )
                    // Follows
                    .child(
                        v_flex()
                            .flex_1()
                            .p_3()
                            .gap_1()
                            .rounded_lg()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().group_box)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(cx.theme().muted_foreground)
                                            .child("NEW FOLLOWS"),
                                    )
                                    .child(
                                        Icon::new(IconName::Heart)
                                            .size(px(14.))
                                            .text_color(hsla(340.0 / 360.0, 0.85, 0.62, 1.0)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::BOLD)
                                    .child(format_count(self.dashboard_data.metrics.follows)),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child("Viewer conversions"),
                            ),
                    )
                    // Likes: taps by identified viewers (TikTok's room total is on the overlay).
                    .child(
                        v_flex()
                            .flex_1()
                            .p_3()
                            .gap_1()
                            .rounded_lg()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().group_box)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(cx.theme().muted_foreground)
                                            .child("LIKES"),
                                    )
                                    .child(
                                        Icon::new(gpui_kit::assets::IconName::ThumbsUp)
                                            .size(px(14.))
                                            .text_color(hsla(350.0 / 360.0, 0.90, 0.62, 1.0)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::BOLD)
                                    .child(format_count(self.dashboard_data.metrics.like_taps)),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!(
                                        "from {} viewers",
                                        format_count(self.dashboard_data.metrics.likers)
                                    )),
                            ),
                    )
                    // Coins & completed gifts (combo repeats are already removed by the backend)
                    .child(
                        v_flex()
                            .flex_1()
                            .p_3()
                            .gap_1()
                            .rounded_lg()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().group_box)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(cx.theme().muted_foreground)
                                            .child("COINS"),
                                    )
                                    .child(
                                        Icon::new(IconName::Star)
                                            .size(px(14.))
                                            .text_color(hsla(42.0 / 360.0, 0.95, 0.55, 1.0)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::BOLD)
                                    .child(format_coins(self.dashboard_data.metrics.coins)),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .text_size(px(10.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{} gifts", format_count(self.dashboard_data.metrics.gifts)))
                                    .when(self.dashboard_data.metrics.unknown_gift_values > 0, |this| {
                                        this.child("•").child(format!("+{} unvalued", self.dashboard_data.metrics.unknown_gift_values))
                                    }),
                            ),
                    ),
            )
            // --- ACTIVITY CHART (viewers, joins and chats as lines) ---
            // The points live in `chart_cache` (moved out of each reply), not `dashboard_data`.
            .when(!self.chart_cache.points.is_empty(), |this| {
                this.child(self.render_activity_chart(cx))
            })
            ))
            // --- CONTRIBUTORS: latest standings + the changes timeline ---
            .when(self.stats_tab == StatsTab::Contributors, |this| {
                this.child(self.render_contributors(cx))
            })
            // --- TABLE TABS (Events / Chat / Users / Gifts): filter row, endless list, footer ---
            .when(has_table, |this| this
            .child(
                v_flex()
                    .flex_shrink_0()
                    .gap_2()
                    // Contextual filter row: only what the visible tab can filter by
                    .child(match self.stats_tab {
                        // Chat: the same timeline, locked to chat messages. No type chips (it is
                        // chat only) and no Repeats Only: just the message search and a reset.
                        StatsTab::Chat => h_flex()
                            .flex_wrap()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(260.))
                                    .child(Input::new(&self.chat_search_input).cleanable(true)),
                            )
                            .child(
                                Button::new("apply-chat-search-btn")
                                    .primary()
                                    .icon(IconName::Search)
                                    .label("Search")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.offset = 0;
                                        this.trigger_dashboard_query(cx);
                                    })),
                            )
                            .child(
                                Button::new("clear-chat-filters-btn")
                                    .ghost()
                                    .label("Reset")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.handle_clear_filters(window, cx);
                                    })),
                            ),
                        // Overview has no table; this arm is never shown (the whole section is
                        // skipped) but keeps the match complete.
                        StatsTab::Overview | StatsTab::Contributors => h_flex(),
                        StatsTab::Events => {
                            let active_user = self.user_search_input.read(cx).value().to_string();
                            let active_gift = self.gift_search_input.read(cx).value().to_string();
                            let has_user_filter = !active_user.is_empty();
                            let has_gift_filter = !active_gift.is_empty();

                            h_flex()
                                .flex_wrap()
                                .gap_2()
                                .items_center()
                                // Active user filter chip if jumped from Users tab
                                .when(has_user_filter, |this| {
                                    let user_display = active_user.clone();
                                    this.child(
                                        h_flex()
                                            .gap_1()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_full()
                                            .bg(cx.theme().primary.opacity(0.15))
                                            .border_1()
                                            .border_color(cx.theme().primary.opacity(0.4))
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(10.))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(cx.theme().primary)
                                                    .child(format!("User: {user_display}")),
                                            )
                                            .child(
                                                Button::new("clear-timeline-user-filter")
                                                    .ghost()
                                                    .label("✕")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.user_search_input
                                                            .update(cx, |input, cx| input.set_value("", window, cx));
                                                        this.offset = 0;
                                                        this.trigger_dashboard_query(cx);
                                                    })),
                                            ),
                                    )
                                })
                                // Active gift filter chip if jumped from Gifts tab
                                .when(has_gift_filter, |this| {
                                    let gift_display = active_gift.clone();
                                    this.child(
                                        h_flex()
                                            .gap_1()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_full()
                                            .bg(cx.theme().warning.opacity(0.15))
                                            .border_1()
                                            .border_color(cx.theme().warning.opacity(0.4))
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(10.))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(cx.theme().warning)
                                                    .child(format!("Gift: {gift_display}")),
                                            )
                                            .child(
                                                Button::new("clear-timeline-gift-filter")
                                                    .ghost()
                                                    .label("✕")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.gift_search_input
                                                            .update(cx, |input, cx| input.set_value("", window, cx));
                                                        this.offset = 0;
                                                        this.trigger_dashboard_query(cx);
                                                    })),
                                            ),
                                    )
                                })
                                // Event Type filter buttons
                                .child({
                                    let is_all = self.filter_event_type.is_none();
                                    let btn = Button::new("filter-all").label("All").on_click(cx.listener(|this, _, _, cx| {
                                        this.filter_event_type = None;
                                        this.offset = 0;
                                        this.trigger_dashboard_query(cx);
                                    }));
                                    if is_all { btn.primary() } else { btn.ghost() }
                                })
                                .child({
                                    let is_join = self.filter_event_type.as_deref() == Some("join");
                                    let btn = Button::new("filter-join").label("Joins").on_click(cx.listener(|this, _, _, cx| {
                                        this.filter_event_type = Some("join".into());
                                        this.offset = 0;
                                        this.trigger_dashboard_query(cx);
                                    }));
                                    if is_join { btn.primary() } else { btn.ghost() }
                                })
                                .child({
                                    let is_chat = self.filter_event_type.as_deref() == Some("chat");
                                    let btn = Button::new("filter-chat").label("Chats").on_click(cx.listener(|this, _, _, cx| {
                                        this.filter_event_type = Some("chat".into());
                                        this.offset = 0;
                                        this.trigger_dashboard_query(cx);
                                    }));
                                    if is_chat { btn.primary() } else { btn.ghost() }
                                })
                                .child({
                                    let is_gift = self.filter_event_type.as_deref() == Some("gift");
                                    let btn = Button::new("filter-gift").label("Gifts").on_click(cx.listener(|this, _, _, cx| {
                                        this.filter_event_type = Some("gift".into());
                                        this.offset = 0;
                                        this.trigger_dashboard_query(cx);
                                    }));
                                    if is_gift { btn.primary() } else { btn.ghost() }
                                })
                                .child({
                                    let is_follow = self.filter_event_type.as_deref() == Some("follow");
                                    let btn = Button::new("filter-follow").label("Follows").on_click(cx.listener(|this, _, _, cx| {
                                        this.filter_event_type = Some("follow".into());
                                        this.offset = 0;
                                        this.trigger_dashboard_query(cx);
                                    }));
                                    if is_follow { btn.primary() } else { btn.ghost() }
                                })
                                .child({
                                    let is_like = self.filter_event_type.as_deref() == Some("like");
                                    let btn = Button::new("filter-like").label("Likes").on_click(cx.listener(|this, _, _, cx| {
                                        this.filter_event_type = Some("like".into());
                                        this.offset = 0;
                                        this.trigger_dashboard_query(cx);
                                    }));
                                    if is_like { btn.primary() } else { btn.ghost() }
                                })
                                // Repeat only toggle
                                .child({
                                    let btn = Button::new("filter-repeat")
                                        .label(if self.filter_repeat_only { "Repeats Only ✓" } else { "Repeats Only" })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.filter_repeat_only = !this.filter_repeat_only;
                                            this.offset = 0;
                                            this.trigger_dashboard_query(cx);
                                        }));
                                    if self.filter_repeat_only { btn.primary() } else { btn.ghost() }
                                })
                                // Search Input
                                .child(div().flex_1().min_w(px(220.)).child(Input::new(&self.timeline_search_input).cleanable(true)))
                                // Start/End Time Inputs
                                .child(time_filter_input("start-time", &self.start_time_input, time_filter_hint(&zone)))
                                .child(time_filter_input("end-time", &self.end_time_input, time_filter_hint(&zone)))
                                // Apply & Reset
                                .child(
                                    Button::new("apply-filters-btn")
                                        .primary()
                                        .icon(IconName::Search)
                                        .label("Filter")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.offset = 0;
                                            this.trigger_dashboard_query(cx);
                                        })),
                                )
                                .child(
                                    Button::new("clear-filters-btn")
                                        .ghost()
                                        .label("Reset")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.handle_clear_filters(window, cx);
                                        })),
                                )
                        }
                        StatsTab::Users => {
                            h_flex()
                                .flex_wrap()
                                .gap_2()
                                .items_center()
                                .child(div().flex_1().min_w(px(220.)).child(Input::new(&self.user_search_input).cleanable(true)))
                                // Only users who sent at least one chat in the chosen time range.
                                .child({
                                    let btn = Button::new("filter-only-chatters")
                                        .label(if self.only_chatters { "Only users who chatted ✓" } else { "Only users who chatted" })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.only_chatters = !this.only_chatters;
                                            this.offset = 0;
                                            this.trigger_dashboard_query(cx);
                                        }));
                                    if self.only_chatters { btn.primary() } else { btn.ghost() }
                                })
                                // The same local-time range inputs the Timeline uses: they limit what is counted.
                                .child(time_filter_input("start-time", &self.start_time_input, time_filter_hint(&zone)))
                                .child(time_filter_input("end-time", &self.end_time_input, time_filter_hint(&zone)))
                                .child(
                                    Button::new("apply-user-search-btn")
                                        .primary()
                                        .icon(IconName::Search)
                                        .label("Search Users")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.offset = 0;
                                            this.trigger_dashboard_query(cx);
                                        })),
                                )
                                .child(
                                    Button::new("clear-user-filters-btn")
                                        .ghost()
                                        .label("Reset")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.handle_clear_filters(window, cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(cx.theme().muted_foreground)
                                        .child("Click a user to inspect their event timeline"),
                                )
                        }
                        StatsTab::Gifts => {
                            h_flex()
                                .flex_wrap()
                                .gap_2()
                                .items_center()
                                // Gift name / ID, and the sender (the same sender filter the Timeline uses).
                                .child(div().flex_1().min_w(px(200.)).child(Input::new(&self.gift_search_input).cleanable(true)))
                                .child(div().flex_1().min_w(px(200.)).child(Input::new(&self.user_search_input).cleanable(true)))
                                .child(
                                    Button::new("apply-gift-search-btn")
                                        .primary()
                                        .icon(IconName::Search)
                                        .label("Search Gifts")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.offset = 0;
                                            this.trigger_dashboard_query(cx);
                                        })),
                                )
                                .child(
                                    Button::new("clear-gift-filters-btn")
                                        .ghost()
                                        .label("Reset")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.handle_clear_filters(window, cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(cx.theme().muted_foreground)
                                        .child("Click a sender to open their timeline, a gift to filter the list"),
                                )
                        }
                    }),
            )
            // --- DATA TABLE (endless scroll; columns can be resized) ---
            .child(
                v_flex()
                    .id("stats-table")
                    .track_focus(&self.table_focus)
                    // Focus the table on a left press, so Ctrl+C reaches the Root's Copy binding.
                    // The event is not stopped: the text selection starts in the bubble phase.
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.table_focus.focus(window, cx);
                        }),
                    )
                    .flex_1()
                    .min_h(px(140.))
                    .rounded_lg()
                    .border_1()
                    .border_color(grid_color(cx.theme().border, cx.theme().background))
                    .bg(cx.theme().group_box)
                    .overflow_hidden()
                    // Header + body share ONE horizontal scroller, so when the window is narrower than
                    // the columns they scroll sideways together and stay aligned. Inside it the body
                    // is a virtual list (rows scroll vertically; only the rows on screen are laid out),
                    // and the header stays on top of it.
                    .child(self.render_table_scroller(cx))
            )
            // --- SUMMARY FOOTER (outside the list: always visible) ---
            .child(
                h_flex()
                    .flex_shrink_0()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child(table_summary(
                                self.table_feed.len(),
                                self.table_feed.total,
                                self.stats_tab,
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .when(self.is_loading_query, |d| {
                                d.child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(cx.theme().primary)
                                        .child("Updating…"),
                                )
                            })
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(match self.stats_tab.data_tab() {
                                        DetailTab::Timeline => "Scroll up for older rows",
                                        _ => "Scroll down for more",
                                    }),
                            )
                            // Which clock every time in the table is on.
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("Times in your local time zone ({zone})")),
                            )
                            // Back to this table's default widths (and forget the saved ones).
                            .child(
                                Button::new("reset-columns-btn")
                                    .ghost()
                                    .label("Reset columns")
                                    .on_click(cx.listener(|this, _, _, cx| this.reset_columns(cx))),
                            ),
                    ),
            )
            ) // end of the table tabs section
    }
}

/// "Loading older…" style placeholder row shown while a page is being fetched.
fn loading_row(label: &'static str, cx: &App) -> gpui_kit::Div {
    div()
        .flex_shrink_0()
        .px_3()
        .py_1p5()
        .text_size(px(11.))
        .text_color(cx.theme().muted_foreground)
        .bg(cx.theme().muted.opacity(0.25))
        .child(label)
}

/// "Showing N of M" for the footer. The Timeline counts loaded events; Users and Gifts count the
/// rows loaded so far out of everything that matches.
fn table_summary(loaded: usize, total: u64, tab: StatsTab) -> String {
    let what = match tab {
        StatsTab::Overview | StatsTab::Events => "events",
        StatsTab::Chat => "messages",
        StatsTab::Users => "users",
        StatsTab::Gifts => "gifts",
        StatsTab::Contributors => "changes",
    };
    if total == 0 && loaded == 0 {
        return format!("No {what}");
    }
    format!(
        "Showing {} of {} {what} loaded",
        format_count(loaded as u64),
        format_count(total.max(loaded as u64))
    )
}

/// The saved appearance choice, readable from platform callbacks that have no view handle.
struct CurrentThemePreference(String);
impl Global for CurrentThemePreference {}

/// GPUI's default HTTP client rejects every request, so avatar URLs would never load.
fn http_client() -> Arc<dyn HttpClient> {
    match reqwest_client::ReqwestClient::user_agent("TTOverlay/0.1") {
        Ok(client) => Arc::new(client),
        Err(_) => Arc::new(reqwest_client::ReqwestClient::new()),
    }
}

pub fn run(recorder: Recorder) {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .with_http_client(http_client())
        .run(move |cx| {
            gpui_kit::init(cx);

            // Theme must be correct before the first window is created.
            let saved_theme = recorder.theme_preference();
            apply_theme_preference(&saved_theme, cx);
            cx.set_global(CurrentThemePreference(saved_theme));

            let initial_snapshot = recorder.snapshot();
            let initial_username = initial_snapshot.username.clone();

            let window_bounds = WindowBounds::centered(size(px(1040.), px(720.)), cx);
            let options = WindowOptions {
                window_bounds: Some(window_bounds),
                titlebar: Some(TitlebarOptions {
                    title: Some("TikTok Live Analytics & Stream Archive".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(880.), px(560.))),
                ..Default::default()
            };

            let recorder_clone = recorder.clone();
            let shutdown_recorder = recorder.clone();

            // Retain on_app_quit and on_window_closed subscriptions using .detach()
            cx.on_app_quit(move |_| {
                shutdown_recorder.shutdown();
                async {}
            })
            .detach();

            let (main_window_handle, _view) = gpui_kit::open_window(options, cx, |window, cx| {
                let recorder_username_input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("Username (e.g. tiktok)")
                        .default_value(&initial_username)
                });
                // Placeholders are short enough to show in full at the default window width; the
                // longer explanation lives in a tooltip next to the input.
                let timeline_search_input =
                    cx.new(|cx| InputState::new(window, cx).placeholder("Search messages, names…"));
                let user_search_input =
                    cx.new(|cx| InputState::new(window, cx).placeholder("Search users"));
                let gift_search_input =
                    cx.new(|cx| InputState::new(window, cx).placeholder("Search gifts"));
                let start_time_input =
                    cx.new(|cx| InputState::new(window, cx).placeholder("Start time"));
                let end_time_input =
                    cx.new(|cx| InputState::new(window, cx).placeholder("End time"));

                cx.new(|cx| {
                    RecorderView::new(
                        recorder_clone,
                        (
                            recorder_username_input,
                            timeline_search_input,
                            user_search_input,
                            gift_search_input,
                            start_time_input,
                            end_time_input,
                        ),
                        window,
                        cx,
                    )
                })
            })
            .expect("failed to open main window");

            #[cfg(target_os = "windows")]
            {
                let _ = main_window_handle.update(cx, |_view, window, cx| {
                    if let Some(tray) = crate::tray::Tray::install(window) {
                        let tray = Rc::new(tray);
                        let close_tray = tray.clone();
                        window.on_window_should_close(cx, move |_, _| !close_tray.hide());
                        let quit_tray = tray.clone();
                        cx.on_app_quit(move |_| {
                            quit_tray.remove();
                            async {}
                        })
                        .detach();
                        let weak_tray = Rc::downgrade(&tray);
                        cx.spawn(async move |cx| {
                            loop {
                                cx.background_executor()
                                    .timer(Duration::from_millis(100))
                                    .await;
                                let Some(tray) = weak_tray.upgrade() else {
                                    break;
                                };
                                if !tray.alive() {
                                    break;
                                }
                                if tray.exit_requested() {
                                    cx.update(|cx| cx.quit());
                                    break;
                                }
                            }
                        })
                        .detach();
                    }
                });
            }

            let main_window_id = main_window_handle.window_id();
            // Actual destruction remains a fallback for terminating the application.
            cx.on_window_closed(move |cx, closed_id| {
                if closed_id == main_window_id || cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
        });
}

/// Fallback GUI dialog for startup errors so Windows subsystem doesn't fail silently.
pub fn show_startup_error(error: String) {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(size(px(480.), px(220.)), cx)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Startup Error - TikTok Live Analytics".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let err_msg = error.clone();
            let _ = gpui_kit::open_window(options, cx, move |_window, cx| {
                cx.new(move |_| StartupErrorView {
                    message: err_msg.clone(),
                })
            });
        });
}

pub struct StartupErrorView {
    message: String,
}

impl Render for StartupErrorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .p_5()
            .justify_between()
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .size(px(28.))
                            .text_color(cx.theme().danger),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .flex_1()
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::BOLD)
                                    .child("Failed to Initialize Recorder"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(self.message.clone()),
                            ),
                    ),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("close-error-btn")
                        .primary()
                        .label("Close")
                        .on_click({
                            move |_, window, cx| {
                                window.remove_window();
                                cx.quit();
                            }
                        }),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{ThemeMode, format_bytes, gift_label, resolve_theme_mode, short_time};

    #[test]
    fn formats_human_readable_sizes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(13_002_342), "12.4 MiB");
        assert_eq!(format_bytes(5 * 1024 * 1024 * 1024), "5.0 GiB");
        assert!(format_bytes(u64::MAX).ends_with("PiB"));
    }

    #[test]
    fn short_time_drops_fractional_seconds_only() {
        assert_eq!(
            short_time("2026-11-22 14:03:09.123456"),
            "2026-11-22 14:03:09"
        );
        assert_eq!(short_time("2026-11-22 14:03:09"), "2026-11-22 14:03:09");
        assert_eq!(short_time("short"), "short");
    }

    #[test]
    fn gift_label_prefers_name_then_id() {
        assert_eq!(gift_label(Some(5), "Rose"), "Rose");
        assert_eq!(gift_label(Some(5), "  "), "Gift #5");
        assert_eq!(gift_label(None, ""), "Gift");
    }

    #[test]
    fn theme_preference_resolves_against_system() {
        assert_eq!(resolve_theme_mode("dark", false), ThemeMode::Dark);
        assert_eq!(resolve_theme_mode("light", true), ThemeMode::Light);
        assert_eq!(resolve_theme_mode("system", true), ThemeMode::Dark);
        assert_eq!(resolve_theme_mode("system", false), ThemeMode::Light);
        assert_eq!(resolve_theme_mode("bogus", true), ThemeMode::Dark);
    }

    #[test]
    fn popup_is_bounded_by_the_window() {
        use super::{popup_max_height, popup_width};
        assert_eq!(popup_width(2000.0), 720.0); // wide window: capped at ~720
        assert_eq!(popup_width(880.0), 720.0);
        assert_eq!(popup_width(600.0), 552.0); // narrow: window minus margin
        assert_eq!(popup_width(100.0), 280.0); // never collapses
        assert_eq!(popup_max_height(750.0), 702.0);
        assert_eq!(popup_max_height(100.0), 240.0);
    }

    fn cp(ms: i64, viewers: Option<i64>, joins: u64, chats: u64) -> crate::dashboard::ChartPoint {
        crate::dashboard::ChartPoint {
            bucket_start_ms: ms,
            viewers,
            joins,
            chats,
            ..Default::default()
        }
    }

    #[test]
    fn bucket_times_read_as_hh_mm_in_utc() {
        use super::hhmm;
        assert_eq!(hhmm(0), "00:00");
        assert_eq!(hhmm(14 * 3_600_000 + 5 * 60_000 + 59_999), "14:05");
        assert_eq!(hhmm(86_400_000 + 60_000), "00:01"); // wraps at midnight
        assert_eq!(hhmm(-60_000), "23:59"); // before the epoch still formats
    }

    #[test]
    fn no_viewer_data_is_detected_and_does_not_hide_the_other_lines() {
        use super::{build_scene, has_no_viewer_data};
        let chart = [
            cp(T0, Some(10), 0, 0),
            cp(T0 + 60_000, None, 1, 0),
            cp(T0 + 120_000, Some(14), 0, 2),
        ];
        assert!(!has_no_viewer_data(&chart));
        // A viewers bucket with no reading is skipped (a gap), not drawn as 0; joins and chats keep
        // every bucket.
        let s = build_scene(
            &chart,
            (T0, T0 + 120_000),
            None,
            600.0,
            200.0,
            0,
            None,
            true,
        );
        assert_eq!((s.viewers.len(), s.joins.len(), s.chats.len()), (2, 3, 3));
        // Old sessions have no viewers at all: that line is empty but joins and chats still draw.
        let old = [cp(T0, None, 3, 1), cp(T0 + 60_000, None, 0, 0)];
        assert!(has_no_viewer_data(&old));
        assert!(has_no_viewer_data(&[]));
        let s = build_scene(&old, (T0, T0 + 60_000), None, 600.0, 200.0, 0, None, false);
        assert!(s.viewers.is_empty());
        assert_eq!(s.joins.len(), 2);
        // Zeros are real zeros: the quiet bucket sits on the baseline (the bottom).
        assert_eq!(s.joins[1].1, 200.0);
    }

    #[test]
    fn the_two_value_axes_fit_their_own_data() {
        use super::{build_scene, nice_scale_max};
        // Viewers around 500, joins and chats 0-5: each axis fits itself, so neither line is flat.
        let chart: Vec<_> = (0..10)
            .map(|i| {
                cp(
                    T0 + i * 10_000,
                    Some(480 + i * 4),
                    (i % 6) as u64,
                    (i % 4) as u64,
                )
            })
            .collect();
        let s = build_scene(&chart, (T0, T0 + 90_000), None, 600.0, 200.0, 0, None, true);
        assert!(s.left_top >= 516.0 && s.left_top < 700.0, "{}", s.left_top);
        assert!(s.right_top >= 5.0 && s.right_top <= 8.0, "{}", s.right_top);
        // The biggest joins value reaches high on the plot (it is not squashed by the viewer scale).
        let min_y = s.joins.iter().map(|p| p.1).fold(f32::MAX, f32::min);
        assert!(min_y < 80.0, "joins peak sits at y={min_y}");
        // ...while on one shared 0..600 scale it would hug the baseline (y ~ 198 of 200).
        // Axis tops are round and split into four equal steps.
        assert_eq!(nice_scale_max(0.0), 4.0);
        assert_eq!(nice_scale_max(3.0), 4.0);
        assert_eq!(nice_scale_max(5.0), 8.0);
        assert_eq!(nice_scale_max(520.0), 600.0);
        assert!(nice_scale_max(1_234.0) >= 1_234.0);
        for raw in [0.0, 1.0, 7.0, 19.0, 21.0, 99.0, 515.0, 9_999.0] {
            assert!(nice_scale_max(raw) >= raw, "{raw}");
        }
    }

    #[test]
    fn time_labels_are_round_times_in_the_view() {
        use super::{nice_time_step, tick_label, time_ticks};
        // The step grows with the span: about 4-6 labels whatever the zoom.
        assert_eq!(nice_time_step(30_000), 5_000);
        assert_eq!(nice_time_step(60_000), 10_000);
        assert_eq!(nice_time_step(600_000), 120_000);
        assert_eq!(nice_time_step(3_600_000), 600_000);
        assert_eq!(nice_time_step(6 * 3_600_000), 3_600_000);
        assert_eq!(nice_time_step(1), 1_000, "never below a second");
        // Every label is a multiple of the step, inside the view, the first at or after the start.
        let view = (T0 + 1_234, T0 + 61_234);
        let (step, ticks) = time_ticks(view, 0);
        assert_eq!(step, 10_000);
        assert!(!ticks.is_empty());
        assert!(ticks[0] >= view.0 && *ticks.last().unwrap() <= view.1);
        assert!(ticks.iter().all(|t| t % step == 0));
        assert!(ticks.windows(2).all(|w| w[1] - w[0] == step));
        assert!(ticks[0] - view.0 < step, "none missing at the left edge");
        assert!(
            view.1 - ticks.last().unwrap() < step,
            "none missing at the right edge"
        );
        // A zone that is not a whole number of hours off UTC still gets round *wall-clock* times.
        let (step, local) = time_ticks((0, 3_600_000), 5 * 3_600_000 + 30 * 60_000);
        assert_eq!(step, 600_000);
        assert!(
            local
                .iter()
                .all(|t| (t + 5 * 3_600_000 + 30 * 60_000) % step == 0)
        );
        // Seconds appear in the label only while the step is under a minute.
        let t = 13 * 3_600_000 + 5 * 60_000 + 20_000;
        assert_eq!(tick_label(t, 10_000), "13:05:20");
        assert_eq!(tick_label(t, 30_000), "13:05:20");
        assert_eq!(tick_label(t, 60_000), "13:05");
        assert_eq!(tick_label(t, 600_000), "13:05");
    }

    #[test]
    fn a_label_slides_with_the_data_as_the_view_moves() {
        use super::{time_ticks, time_to_px};
        // Same tick, view moved by a quarter of its width: it moves by a quarter of the plot.
        let w = 800.0;
        let view = (T0, T0 + 60_000);
        let (_, ticks) = time_ticks(view, 0);
        let t = ticks[2];
        let x0 = time_to_px(t, view, w);
        let moved = (view.0 + 15_000, view.1 + 15_000);
        let x1 = time_to_px(t, moved, w);
        assert!((x0 - x1 - 200.0).abs() < 0.01, "{x0} -> {x1}");
        // Edges of the view map to the edges of the plot.
        assert_eq!(time_to_px(view.0, view, w), 0.0);
        assert_eq!(time_to_px(view.1, view, w), w);
        // A data point and a label at the same time land on the same pixel.
        let p = cp(t, Some(1), 0, 0);
        let s = super::build_scene(&[p], view, None, w, 100.0, 0, None, true);
        assert!((s.viewers[0].0 - x0).abs() < 0.01);
    }

    #[test]
    fn buckets_keep_their_time_so_points_do_not_wobble() {
        use super::time_to_px;
        // Absolute-time buckets (start - start % bucket): panning only shifts the pixel, by exactly
        // the pan distance. Two views 5 s apart place the same bucket 5 s * px_per_ms apart.
        let w = 600.0; // 60 s over 600 px: 10 px per second
        let a = (T0, T0 + 60_000);
        let b = (T0 + 5_000, T0 + 65_000);
        let bucket = T0 + 20_000;
        assert!((time_to_px(bucket, a, w) - time_to_px(bucket, b, w) - 50.0).abs() < 0.01);
    }

    #[test]
    fn the_drawn_points_are_only_those_in_view_plus_one_each_side() {
        use super::build_scene;
        let chart: Vec<_> = (0..240)
            .map(|i| cp(T0 + i * 10_000, Some(500), 1, 1))
            .collect();
        let view = (T0 + 600_000, T0 + 900_000); // 31 buckets inside
        let s = build_scene(&chart, view, None, 800.0, 200.0, 0, None, true);
        assert_eq!(
            s.chats.len(),
            33,
            "31 inside + one each side so lines run off the edge"
        );
        assert!(s.chats.first().unwrap().0 < 0.0 && s.chats.last().unwrap().0 > 800.0);
        // Whole data in view: all of it, no padding past the ends.
        let all = build_scene(
            &chart,
            (T0, T0 + 2_390_000),
            None,
            800.0,
            200.0,
            0,
            None,
            true,
        );
        assert_eq!(all.chats.len(), 240);
        // A view past the data draws nothing and does not panic.
        let none = build_scene(
            &chart,
            (T0 + 9_000_000, T0 + 9_100_000),
            None,
            800.0,
            200.0,
            0,
            None,
            true,
        );
        assert!(none.chats.len() <= 1);
        assert!(
            build_scene(&[], view, None, 800.0, 200.0, 0, None, true)
                .chats
                .is_empty()
        );
        // Few points in view get dots; many do not.
        assert!(
            build_scene(
                &chart,
                (T0, T0 + 100_000),
                None,
                800.0,
                200.0,
                0,
                None,
                true
            )
            .dots
        );
        assert!(!all.dots);
    }

    #[test]
    fn the_value_window_zooms_around_the_pointer_and_never_goes_below_zero() {
        use super::{
            MIN_Y_SPAN, YZoom, clamp_y_range, pan_y_range, y_range_is_fitted, zoom_y_range,
        };
        // Fitted: nothing zoomed.
        assert!(y_range_is_fitted(None));
        assert!(y_range_is_fitted(Some(YZoom::default())));
        // Zoom in 2x at the bottom: the window is the bottom half, 0 stays at the baseline.
        let z = zoom_y_range(None, 2.0, 0.0).unwrap();
        assert!((z.min - 0.0).abs() < 1e-9 && (z.max - 0.5).abs() < 1e-9);
        // Zoom in 2x at the top: the top half.
        let z = zoom_y_range(None, 2.0, 1.0).unwrap();
        assert!((z.min - 0.5).abs() < 1e-9 && (z.max - 1.0).abs() < 1e-9);
        // The value under the pointer stays under it: anchor 0.25 of a 0.4..0.8 window is 0.5.
        let cur = Some(YZoom { min: 0.4, max: 0.8 });
        let z = zoom_y_range(cur, 2.0, 0.25).unwrap();
        let at = z.min + (z.max - z.min) * 0.25;
        assert!(
            (at - 0.5).abs() < 1e-9,
            "value under the pointer moved to {at}"
        );
        // Zooming back out all the way is auto-fit again.
        assert_eq!(
            zoom_y_range(Some(YZoom { min: 0.0, max: 0.5 }), 0.5, 0.0),
            None
        );
        assert_eq!(
            zoom_y_range(None, 0.5, 0.5),
            None,
            "cannot zoom out past the fit"
        );
        // Never thinner than the minimum, never below 0 or above the top, whatever the input.
        let mut z = None;
        for _ in 0..40 {
            z = zoom_y_range(z, 2.0, 0.3);
        }
        let z = z.unwrap();
        assert!((z.max - z.min - MIN_Y_SPAN).abs() < 1e-9);
        assert!(z.min >= 0.0 && z.max <= 1.0);
        let w = clamp_y_range(-3.0, -2.0);
        assert!(w.min >= 0.0 && w.max <= 1.0);
        let w = clamp_y_range(5.0, 9.0);
        assert!(w.min >= 0.0 && w.max <= 1.0);
        // Panning keeps the height and stops at the bottom and the top; fit has nothing to move.
        let win = Some(YZoom { min: 0.2, max: 0.6 });
        let up = pan_y_range(win, 0.1).unwrap();
        assert!((up.min - 0.3).abs() < 1e-9 && (up.max - 0.7).abs() < 1e-9);
        let bottom = pan_y_range(win, -5.0).unwrap();
        assert_eq!(bottom.min, 0.0);
        assert!((bottom.max - 0.4).abs() < 1e-9);
        let top = pan_y_range(win, 5.0).unwrap();
        assert_eq!(top.max, 1.0);
        assert!((top.max - top.min - 0.4).abs() < 1e-9);
        assert_eq!(pan_y_range(None, 0.3), None);
    }

    #[test]
    fn the_value_window_moves_both_axes_the_same_way() {
        use super::{YZoom, build_scene};
        let chart: Vec<_> = (0..10)
            .map(|i| {
                cp(
                    T0 + i * 10_000,
                    Some(400 + i * 20),
                    (i % 5) as u64,
                    (i % 3) as u64,
                )
            })
            .collect();
        let view = (T0, T0 + 90_000);
        let fit = build_scene(&chart, view, None, 600.0, 200.0, 0, None, true);
        let z = Some(YZoom { min: 0.0, max: 0.5 });
        let zoomed = build_scene(&chart, view, z, 600.0, 200.0, 0, None, true);
        // The same window (here: the bottom half) applies to both axes, so every value moves by
        // the same factor on screen and the lines keep their relation.
        for (a, b) in fit.viewers.iter().zip(&zoomed.viewers) {
            assert!(((200.0 - b.1) - 2.0 * (200.0 - a.1)).abs() < 0.01);
        }
        for (a, b) in fit.joins.iter().zip(&zoomed.joins) {
            assert!(((200.0 - b.1) - 2.0 * (200.0 - a.1)).abs() < 0.01);
        }
        // The labels read the values that window covers: the top label is half the axis top.
        assert!((zoomed.left_ticks[4].1 - f64::from(fit.left_top) / 2.0).abs() < 1e-6);
        assert!((zoomed.right_ticks[4].1 - f64::from(fit.right_top) / 2.0).abs() < 1e-6);
        assert_eq!(zoomed.left_ticks[0].1, 0.0, "the bottom stays at zero");
    }

    #[test]
    fn value_labels_read_cleanly_at_any_zoom() {
        use super::format_axis_value;
        assert_eq!(format_axis_value(0.0, 100.0), "0");
        assert_eq!(format_axis_value(150.0, 150.0), "150");
        assert_eq!(format_axis_value(2_000.0, 1_000.0), "2k");
        assert_eq!(format_axis_value(2_500.0, 1_000.0), "2.5k");
        assert_eq!(format_axis_value(1.25, 0.25), "1.25");
        assert_eq!(format_axis_value(0.5, 0.5), "0.5");
        assert_eq!(format_axis_value(512.0, 1.0), "512");
    }

    #[test]
    fn the_tooltip_shows_all_three_values_and_a_dash_for_no_viewer_reading() {
        use super::{nearest_bucket, tooltip_rows};
        let p = cp(13 * 3_600_000 + 56 * 60_000 + 11_000, Some(512), 3, 1);
        let (title, rows) = tooltip_rows(&p);
        assert_eq!(title, "13:56:11");
        assert_eq!(rows, ["Viewers 512", "Joins 3", "Chats 1"]);
        let (_, rows) = tooltip_rows(&cp(0, None, 0, 0));
        assert_eq!(rows[0], "Viewers –", "no reading is a dash, not 0");
        // The bucket nearest the pointer; none when the pointer is far from any bucket.
        let chart: Vec<_> = (0..10)
            .map(|i| cp(T0 + i * 10_000, Some(1), 0, 0))
            .collect();
        let view = (T0, T0 + 90_000);
        assert_eq!(nearest_bucket(&chart, 10_000, view, 0.0), Some(T0));
        assert_eq!(
            nearest_bucket(&chart, 10_000, view, 0.52),
            Some(T0 + 50_000)
        );
        assert_eq!(nearest_bucket(&chart, 10_000, view, 1.0), Some(T0 + 90_000));
        assert_eq!(nearest_bucket(&[], 10_000, view, 0.5), None);
        let far = (T0 + 500_000, T0 + 590_000);
        assert_eq!(nearest_bucket(&chart, 10_000, far, 0.5), None);
    }

    #[test]
    fn the_request_carries_the_view_with_padding_and_stays_inside_the_session() {
        use super::{ChartZoom, padded_range, range_width};
        let view = (T0 + 1_200_000, T0 + 1_800_000);
        let p = padded_range(view, SPAN);
        assert_eq!(
            p,
            (T0 + 900_000, T0 + 2_100_000),
            "half a view on each side"
        );
        // Near the ends the padding is cut by the session.
        let near = padded_range((T0 + 100_000, T0 + 400_000), SPAN);
        assert_eq!(near.0, T0);
        let end = padded_range((SPAN.1 - 200_000, SPAN.1), SPAN);
        assert_eq!(end.1, SPAN.1);
        // Not zoomed: no range (the whole session).
        let mut z = ChartZoom {
            span: Some(SPAN),
            ..Default::default()
        };
        assert_eq!(z.padded_request_range(), None);
        z.set_view(view);
        assert_eq!(z.padded_request_range(), Some(p));
        assert!(range_width(p) <= range_width(SPAN));
    }

    #[test]
    fn panning_and_small_zooms_are_served_from_memory_and_edges_trigger_one_fetch() {
        use super::{ChartCache, chart_needs_fetch, padded_range};
        // A 13 min 20 s view; its padded range is 26 min 40 s, whose bucket size is 10 s (the
        // backend picks steps of 1, 5, 10, 30 s...: 1600 s / 240 + 1 = 7 -> 10 s).
        let view = (T0 + 1_200_000, T0 + 2_000_000);
        let asked = padded_range(view, SPAN);
        assert_eq!(asked, (T0 + 800_000, T0 + 2_400_000));
        let chart: Vec<_> = (0..=160)
            .map(|i| cp(asked.0 + i * 10_000, Some(1), 0, 0))
            .collect();
        let cache = ChartCache::new(&chart, 10, Some(asked), Some(SPAN));
        // The view itself, and small moves: served from memory, no query.
        assert!(!chart_needs_fetch(Some(view), Some(SPAN), &cache));
        let slid = (view.0 + 60_000, view.1 + 60_000);
        assert!(!chart_needs_fetch(Some(slid), Some(SPAN), &cache));
        let slid_back = (view.0 - 60_000, view.1 - 60_000);
        assert!(!chart_needs_fetch(Some(slid_back), Some(SPAN), &cache));
        // A small zoom in (still the same bucket size): no query.
        let zin = (view.0 + 50_000, view.1 - 50_000);
        assert!(!chart_needs_fetch(Some(zin), Some(SPAN), &cache));
        // Near the loaded edge (within a quarter of the view): fetch, once.
        let near = (asked.1 - 850_000, asked.1 - 50_000);
        assert!(chart_needs_fetch(Some(near), Some(SPAN), &cache));
        let near_left = (asked.0 + 50_000, asked.0 + 850_000);
        assert!(chart_needs_fetch(Some(near_left), Some(SPAN), &cache));
        // Far away in time: fetch.
        let away = (T0 + 2_700_000, T0 + 3_500_000);
        assert!(chart_needs_fetch(Some(away), Some(SPAN), &cache));
        // A deep zoom wants buckets 2x or more finer than loaded: fetch.
        let deep = (view.0 + 200_000, view.0 + 260_000);
        assert!(chart_needs_fetch(Some(deep), Some(SPAN), &cache));
        // A far zoom-out wants coarser buckets: fetch.
        let wide = (T0, T0 + 3_600_000);
        assert!(chart_needs_fetch(Some(wide), Some(SPAN), &cache));
        // At the start of the session the left edge cannot move further: no fetch for it.
        let first_view = (T0, T0 + 800_000);
        let asked0 = padded_range(first_view, SPAN);
        let chart0: Vec<_> = (0..=120)
            .map(|i| cp(asked0.0 + i * 10_000, Some(1), 0, 0))
            .collect();
        let cache0 = ChartCache::new(&chart0, 10, Some(asked0), Some(SPAN));
        assert!(!chart_needs_fetch(Some(first_view), Some(SPAN), &cache0));
        // Nothing loaded yet: fetch. No session span yet: nothing to ask about.
        assert!(chart_needs_fetch(
            Some(view),
            Some(SPAN),
            &ChartCache::default()
        ));
        assert!(!chart_needs_fetch(Some(view), None, &ChartCache::default()));
        // Back to the whole session while a zoomed range is loaded: fetch; when whole is loaded: no.
        assert!(chart_needs_fetch(None, Some(SPAN), &cache));
        let whole = ChartCache::new(&chart, 10, None, Some(SPAN));
        assert!(!chart_needs_fetch(None, Some(SPAN), &whole));
    }
    #[test]
    fn only_one_query_runs_and_only_the_latest_wish_runs_after_it() {
        use super::QueryGate;
        let mut g = QueryGate::default();
        assert!(g.want(), "idle: start at once");
        // Twenty more wishes while it runs are folded into one.
        for _ in 0..20 {
            assert!(!g.want());
        }
        assert!(g.done(), "one more run, with the newest state");
        // That run is itself in flight: wishes during it queue again, one run after.
        assert!(!g.want());
        assert!(g.done());
        assert!(!g.done() || false, "nothing waiting: idle");
        assert!(g.want(), "idle again");
        assert!(!g.done());
    }

    #[test]
    fn the_live_refresh_waits_while_a_gesture_is_active() {
        use super::ChartZoom;
        use std::time::Instant;
        let mut z = ChartZoom {
            span: Some(SPAN),
            ..Default::default()
        };
        assert!(!z.gesture_active());
        z.pan = Some(((T0, T0 + 600_000), None, 10.0, 10.0));
        assert!(z.gesture_active());
        z.pan = None;
        z.dirty_since = Some(Instant::now()); // moved, not yet settled
        assert!(z.gesture_active());
        z.dirty_since = None;
        assert!(!z.gesture_active());
    }

    #[test]
    fn an_unchanged_view_does_not_count_as_a_change() {
        use super::ChartZoom;
        let mut z = ChartZoom {
            span: Some(SPAN),
            ..Default::default()
        };
        let v = (T0 + 600_000, T0 + 1_200_000);
        assert!(z.set_view(v));
        z.dirty_since = None;
        // The same view again (a wheel notch at the zoom limit, a drag that went nowhere): nothing
        // changed, so nothing is redrawn and no timer starts.
        assert!(!z.set_view(v));
        assert_eq!(z.dirty_since, None);
        // Whole session while already whole is no change either.
        let mut whole = ChartZoom {
            span: Some(SPAN),
            ..Default::default()
        };
        assert!(!whole.set_view(SPAN));
    }

    #[test]
    fn whole_session_resets_the_values_too() {
        use super::{ChartZoom, YZoom};
        let mut z = ChartZoom {
            span: Some(SPAN),
            y_zoom: Some(YZoom { min: 0.2, max: 0.4 }),
            ..Default::default()
        };
        z.set_view((T0 + 600_000, T0 + 1_200_000));
        z.reset();
        assert_eq!(z.view, None);
        assert_eq!(z.y_zoom, None);
    }

    #[test]
    fn drawing_a_frame_of_240_points_in_three_series_is_far_under_a_frame() {
        use super::{ChartCache, build_scene};
        // The real data shape: 240 buckets, three series, viewers with a few gaps.
        let chart: Vec<_> = (0..240)
            .map(|i| {
                cp(
                    T0 + i * 10_000,
                    (i % 17 != 0).then_some(500 + (i * 7) % 40),
                    (i % 6) as u64,
                    (i % 4) as u64,
                )
            })
            .collect();
        let cache = ChartCache::new(&chart, 10, None, Some((T0, T0 + 2_390_000)));
        let n = 2_000u32;
        let mut sink = 0usize;
        // A frame while panning: a different view each time, the shared points are only borrowed.
        let t = std::time::Instant::now();
        for i in 0..n {
            let shift = i64::from(i % 400) * 1_000;
            let view = (T0 + shift, T0 + shift + 600_000);
            let pts = cache.points.clone(); // an Rc clone, as the render does
            let s = build_scene(
                &pts,
                view,
                None,
                900.0,
                200.0,
                0,
                Some(T0 + shift + 100_000),
                cache.has_viewers,
            );
            sink += s.viewers.len() + s.joins.len() + s.chats.len() + s.x_ticks.len();
        }
        let per_frame = t.elapsed() / n;
        // The widest case: everything in view.
        let t = std::time::Instant::now();
        for _ in 0..n {
            let s = build_scene(
                &cache.points,
                (T0, T0 + 2_390_000),
                None,
                900.0,
                200.0,
                0,
                None,
                true,
            );
            sink += s.viewers.len() + s.chats.len();
        }
        let widest = t.elapsed() / n;
        println!(
            "chart frame, 240 points x 3 series: panning {per_frame:?}, everything in view {widest:?} ({sink})"
        );
        // Debug build, so generous; the release build is several times faster still.
        assert!(
            per_frame < std::time::Duration::from_millis(2),
            "{per_frame:?}"
        );
        assert!(widest < std::time::Duration::from_millis(2), "{widest:?}");
    }

    #[test]
    fn dots_are_drawn_only_while_there_are_few_points() {
        use super::DOT_LIMIT;
        assert!(DOT_LIMIT >= 24 && DOT_LIMIT <= 60);
    }

    #[test]
    fn bucket_widths_read_naturally() {
        use super::bucket_label;
        assert_eq!(bucket_label(0), "");
        assert_eq!(bucket_label(10), "10 s");
        assert_eq!(bucket_label(300), "5 min");
        assert_eq!(bucket_label(3600), "1 h");
        assert_eq!(bucket_label(90), "90 s");
    }

    #[test]
    fn dragging_a_border_left_of_the_flex_column_resizes_that_column() {
        use super::{COL_MIN, resize_columns};
        // Timeline: columns 0..=4, the flex column is 3.
        let start = [150.0, 76.0, 260.0, 420.0, 80.0];
        let mins = [COL_MIN; 5];
        let w = resize_columns(&start, 3, 2, 40.0, &mins);
        assert_eq!(w, [150.0, 76.0, 300.0, 420.0, 80.0]); // only the dragged column changes
        let w = resize_columns(&start, 3, 2, -500.0, &mins);
        assert_eq!(w[2], COL_MIN); // never narrower than the minimum
    }

    #[test]
    fn the_border_after_the_flex_column_moves_the_next_column_the_other_way() {
        use super::{COL_MIN, resize_columns};
        let start = [150.0, 76.0, 260.0, 420.0, 80.0];
        let mins = [COL_MIN; 5];
        // Dragging right makes the last column narrower (the flex column takes the space).
        let w = resize_columns(&start, 3, 3, 15.0, &mins);
        assert_eq!(w[4], 65.0);
        assert_eq!(w[3], 420.0);
        assert_eq!(resize_columns(&start, 3, 3, 500.0, &mins)[4], COL_MIN);
    }

    #[test]
    fn two_fixed_neighbours_trade_width_right_of_the_flex_column() {
        use super::{COL_MIN, resize_columns};
        // Users: flex column is 1; borders 2..=6 are right of it.
        let start = [96.0, 280.0, 72.0, 86.0, 72.0, 112.0, 140.0, 140.0];
        let mins = [COL_MIN; 8];
        let w = resize_columns(&start, 1, 4, 20.0, &mins);
        assert_eq!((w[4], w[5]), (92.0, 92.0)); // one grows by what the other loses
        assert_eq!(w[4] + w[5], start[4] + start[5]);
        // Neither can be squeezed below the minimum.
        let w = resize_columns(&start, 1, 4, 400.0, &mins);
        assert_eq!(w[5], COL_MIN);
        assert_eq!(w[4] + w[5], start[4] + start[5]);
        // The last column has no border to its right.
        assert_eq!(resize_columns(&start, 1, 7, 50.0, &mins), start.to_vec());
    }

    // ---- chart zoom and pan -------------------------------------------------------------------
    // A one-hour session starting at an arbitrary moment; times are Unix milliseconds.
    const T0: i64 = 1_700_000_000_000;
    const SPAN: (i64, i64) = (T0, T0 + 3_600_000);

    #[test]
    fn zooming_keeps_the_moment_under_the_pointer_where_it_is() {
        use super::{range_width, zoom_view};
        let view = SPAN;
        // Pointer at 25 % across: the moment there stays at 25 % of the narrower view.
        let at = view.0 + range_width(view) / 4;
        let z = zoom_view(view, SPAN, 2.0, 0.25);
        assert_eq!(range_width(z), 1_800_000, "twice as narrow");
        let frac = (at - z.0) as f64 / range_width(z) as f64;
        assert!(
            (frac - 0.25).abs() < 0.001,
            "pointer moment drifted to {frac}"
        );
        // Pointer at the left edge: the left end stays; at the right edge: the right end stays.
        assert_eq!(zoom_view(view, SPAN, 2.0, 0.0).0, view.0);
        assert_eq!(zoom_view(view, SPAN, 2.0, 1.0).1, view.1);
        // Zooming back out around the same point restores the whole session.
        assert_eq!(zoom_view(z, SPAN, 0.5, 0.25), SPAN);
    }

    #[test]
    fn zoom_never_goes_below_the_minimum_or_past_the_session() {
        use super::{MIN_VIEW_MS, range_width, zoom_view};
        // Zooming in a lot stops at the minimum width, still inside the session.
        let mut v = SPAN;
        for _ in 0..50 {
            v = zoom_view(v, SPAN, 2.0, 0.5);
        }
        assert_eq!(range_width(v), MIN_VIEW_MS);
        assert!(v.0 >= SPAN.0 && v.1 <= SPAN.1);
        // Zooming out a lot stops at the whole session.
        for _ in 0..50 {
            v = zoom_view(v, SPAN, 0.5, 0.5);
        }
        assert_eq!(v, SPAN);
        // A session shorter than the minimum can only show itself.
        let tiny = (T0, T0 + 5_000);
        assert_eq!(zoom_view(tiny, tiny, 2.0, 0.5), tiny);
        // A wild pointer position or factor cannot escape the limits.
        let z = zoom_view((T0 + 600_000, T0 + 1_200_000), SPAN, 1e9, 5.0);
        assert!(range_width(z) >= MIN_VIEW_MS && z.0 >= SPAN.0 && z.1 <= SPAN.1);
        let z = zoom_view((T0 + 600_000, T0 + 1_200_000), SPAN, 0.0, -3.0);
        assert!(z.0 >= SPAN.0 && z.1 <= SPAN.1);
    }

    #[test]
    fn panning_moves_the_view_and_stops_at_the_ends() {
        use super::{pan_view, range_width};
        let view = (T0 + 600_000, T0 + 1_200_000);
        let moved = pan_view(view, SPAN, 120_000);
        assert_eq!(moved, (view.0 + 120_000, view.1 + 120_000));
        assert_eq!(
            range_width(moved),
            range_width(view),
            "panning never resizes"
        );
        // Past the start: stuck at the start, same width.
        let start = pan_view(view, SPAN, -10_000_000);
        assert_eq!(start, (SPAN.0, SPAN.0 + range_width(view)));
        // Past the end: stuck at the end.
        let end = pan_view(view, SPAN, 10_000_000);
        assert_eq!(end, (SPAN.1 - range_width(view), SPAN.1));
        // The whole session cannot move at all.
        assert_eq!(pan_view(SPAN, SPAN, 5_000), SPAN);
    }

    #[test]
    fn dragging_pixels_become_time_on_the_visible_range() {
        use super::pixels_to_ms;
        // 600 px across a 10-minute view: 1 px = 1 s.
        let view = (T0, T0 + 600_000);
        assert_eq!(pixels_to_ms(view, 600.0, 100.0), 100_000);
        assert_eq!(pixels_to_ms(view, 600.0, -50.0), -50_000);
        // A zoomed-in view covers less time per pixel.
        assert_eq!(pixels_to_ms((T0, T0 + 60_000), 600.0, 100.0), 10_000);
        // No measured width yet: no movement rather than a wild jump.
        assert_eq!(pixels_to_ms(view, 0.0, 100.0), 0);
        assert_eq!(pixels_to_ms(view, 1.0, 100.0), 0);
    }

    #[test]
    fn a_view_at_the_end_keeps_following_new_data_and_any_other_stays_put() {
        use super::{range_width, view_after_growth, view_is_at_end};
        let grown = (T0, SPAN.1 + 300_000); // five more minutes recorded
        // Following the end: same width, slid to the new end.
        let following = (SPAN.1 - 600_000, SPAN.1);
        assert!(view_is_at_end(following, SPAN));
        let slid = view_after_growth(following, SPAN, grown);
        assert_eq!(slid, (grown.1 - 600_000, grown.1));
        assert_eq!(range_width(slid), range_width(following));
        // Within the slack of the end still counts as following.
        let nearly = (SPAN.1 - 600_000, SPAN.1 - 1_500);
        assert!(view_is_at_end(nearly, SPAN));
        // Somewhere in the middle: fixed, however much the session grows.
        let middle = (T0 + 600_000, T0 + 1_200_000);
        assert!(!view_is_at_end(middle, SPAN));
        assert_eq!(view_after_growth(middle, SPAN, grown), middle);
    }

    #[test]
    fn the_whole_session_counts_as_not_zoomed_and_is_not_requested_as_a_range() {
        use super::{ChartZoom, view_is_whole};
        let mut z = ChartZoom {
            span: Some(SPAN),
            ..Default::default()
        };
        assert!(view_is_whole(SPAN, SPAN));
        // Not zoomed: no range on the request (the backend then returns the whole session).
        assert_eq!(z.request_range(), None);
        assert_eq!(z.shown(), Some(SPAN));
        // Zoomed: the request carries the range.
        z.set_view((T0 + 600_000, T0 + 1_200_000));
        assert_eq!(z.request_range(), Some((T0 + 600_000, T0 + 1_200_000)));
        // Zooming all the way back out is "not zoomed" again.
        z.set_view(SPAN);
        assert_eq!(z.view, None);
        assert_eq!(z.request_range(), None);
        // "Whole session" resets.
        z.set_view((T0, T0 + 600_000));
        z.reset();
        assert_eq!(z.view, None);
    }

    #[test]
    fn a_growing_session_moves_only_a_following_view_and_reports_it() {
        use super::ChartZoom;
        // Not zoomed: the span just updates; nothing to re-request.
        let mut z = ChartZoom::default();
        assert!(!z.span_changed(SPAN));
        assert!(!z.span_changed((T0, SPAN.1 + 60_000)));
        assert_eq!(z.span, Some((T0, SPAN.1 + 60_000)));
        // Zoomed in the middle: stays put, no re-request.
        let mut z = ChartZoom {
            span: Some(SPAN),
            ..Default::default()
        };
        z.set_view((T0 + 600_000, T0 + 1_200_000));
        assert!(!z.span_changed((T0, SPAN.1 + 300_000)));
        assert_eq!(z.view, Some((T0 + 600_000, T0 + 1_200_000)));
        // Zoomed at the end: slides with it and says the points need refreshing.
        let mut z = ChartZoom {
            span: Some(SPAN),
            ..Default::default()
        };
        z.set_view((SPAN.1 - 600_000, SPAN.1));
        let new_end = SPAN.1 + 300_000;
        assert!(z.span_changed((T0, new_end)));
        assert_eq!(z.view, Some((new_end - 600_000, new_end)));
    }

    #[test]
    fn queries_wait_until_the_view_stops_moving() {
        use super::{CHART_DEBOUNCE, ChartZoom};
        use std::time::{Duration, Instant};
        let mut z = ChartZoom {
            span: Some(SPAN),
            ..Default::default()
        };
        let t0 = Instant::now();
        assert!(!z.query_due(t0), "nothing changed: nothing to ask");
        z.dirty_since = Some(t0);
        assert!(!z.query_due(t0), "just moved");
        assert!(!z.query_due(t0 + CHART_DEBOUNCE - Duration::from_millis(1)));
        assert!(z.query_due(t0 + CHART_DEBOUNCE));
        // A clock that goes backwards never fires early.
        z.dirty_since = Some(t0 + Duration::from_secs(5));
        assert!(!z.query_due(t0));
        // The wait is the 150–250 ms the brief asked for.
        assert!(CHART_DEBOUNCE >= Duration::from_millis(150));
        assert!(CHART_DEBOUNCE <= Duration::from_millis(250));
    }

    // ---- contributors: click a change to see the list at that moment ---------------------------
    fn chg(at_ms: i64, user_id: i64) -> crate::dashboard::ContributorChange {
        crate::dashboard::ContributorChange {
            at_ms,
            user_id,
            ..Default::default()
        }
    }

    #[test]
    fn clicking_a_change_pins_the_standings_to_its_moment_and_a_second_click_undoes_it() {
        use super::ContributorMoment;
        let mut m = ContributorMoment::default();
        assert!(!m.is_past(), "starts on the latest list");
        m.click(5_000, 7);
        assert_eq!(m.at_ms, Some(5_000));
        assert_eq!(m.user_id, Some(7));
        assert!(m.is_past());
        // Another row: moves to it.
        m.click(9_000, 8);
        assert_eq!((m.at_ms, m.user_id), (Some(9_000), Some(8)));
        // The same row again: back to the latest.
        m.click(9_000, 8);
        assert_eq!(m, ContributorMoment::default());
        // A different user at the same moment is a different row: it just changes who is picked.
        m.click(9_000, 8);
        m.click(9_000, 9);
        assert_eq!((m.at_ms, m.user_id), (Some(9_000), Some(9)));
    }

    #[test]
    fn rows_at_the_same_moment_are_all_selected_but_only_one_is_the_clicked_row() {
        use super::{
            ContributorMoment, change_row_clicked, change_row_selected, rows_at_same_moment,
        };
        // Three changes in one list at t=2000, one earlier and one later.
        let changes = [
            chg(1_000, 1),
            chg(2_000, 2),
            chg(2_000, 3),
            chg(2_000, 4),
            chg(3_000, 5),
        ];
        assert_eq!(rows_at_same_moment(&changes, 1), [1, 2, 3]);
        assert_eq!(
            rows_at_same_moment(&changes, 3),
            [1, 2, 3],
            "same group from any member"
        );
        assert_eq!(rows_at_same_moment(&changes, 0), [0]);
        assert!(rows_at_same_moment(&changes, 99).is_empty());
        // The view tints by the picked moment...
        let mut m = ContributorMoment::default();
        m.click(2_000, 3);
        let tinted: Vec<usize> = (0..changes.len())
            .filter(|&i| change_row_selected(changes[i].at_ms, m.at_ms))
            .collect();
        assert_eq!(tinted, rows_at_same_moment(&changes, 1));
        // ...and marks only the exact row that was clicked more strongly.
        let strong: Vec<usize> = (0..changes.len())
            .filter(|&i| change_row_clicked(changes[i].at_ms, changes[i].user_id, &m))
            .collect();
        assert_eq!(strong, [2]);
        // Nothing picked: nothing tinted.
        assert!(!change_row_selected(2_000, None));
    }

    #[test]
    fn the_standings_heading_names_the_moment_in_local_time() {
        use super::standings_heading;
        assert_eq!(standings_heading(None), "Latest standings");
        // (Tests run in UTC.) 13:05:42 on some day.
        let at = 13 * 3_600_000 + 5 * 60_000 + 42_000;
        assert_eq!(standings_heading(Some(at)), "Standings at 13:05:42");
        assert_eq!(
            standings_heading(Some(at + 86_400_000)),
            "Standings at 13:05:42",
            "only the time of day is shown"
        );
    }

    #[test]
    fn stepping_goes_one_distinct_moment_at_a_time_and_stops_at_the_ends() {
        use super::step_moment;
        // Moments: 1000, 2000 (three changes at once), 3000.
        let changes = [
            chg(1_000, 1),
            chg(2_000, 2),
            chg(2_000, 3),
            chg(2_000, 4),
            chg(3_000, 5),
        ];
        // Forward skips the tie in one step, backward likewise.
        assert_eq!(step_moment(&changes, Some(1_000), true), Some(2_000));
        assert_eq!(step_moment(&changes, Some(2_000), true), Some(3_000));
        assert_eq!(step_moment(&changes, Some(3_000), false), Some(2_000));
        assert_eq!(step_moment(&changes, Some(2_000), false), Some(1_000));
        // At either end it stays where it is.
        assert_eq!(step_moment(&changes, Some(3_000), true), Some(3_000));
        assert_eq!(step_moment(&changes, Some(1_000), false), Some(1_000));
        // Nothing selected: back starts at the newest moment, forward does nothing.
        assert_eq!(step_moment(&changes, None, false), Some(3_000));
        assert_eq!(step_moment(&changes, None, true), None);
        // No changes at all: nowhere to go.
        assert_eq!(step_moment(&[], None, false), None);
        assert_eq!(step_moment(&[], Some(5), true), Some(5));
    }

    #[test]
    fn a_picked_moment_is_its_own_view_and_asks_the_backend_for_that_moment() {
        use super::view_signature;
        use crate::dashboard::DashboardRequest;
        let latest = DashboardRequest {
            limit: 1,
            contributors: true,
            ..Default::default()
        };
        let past = DashboardRequest {
            contributors_at: Some(5_000),
            ..latest.clone()
        };
        let other = DashboardRequest {
            contributors_at: Some(6_000),
            ..latest.clone()
        };
        assert_ne!(view_signature(&latest), view_signature(&past));
        assert_ne!(view_signature(&past), view_signature(&other));
        // The ~2 s refresh of the same picked moment is the same view (no scroll reset).
        assert_eq!(view_signature(&past), view_signature(&past.clone()));
    }

    #[test]
    fn the_overview_strip_grabs_edges_before_the_middle() {
        use super::{BRUSH_EDGE, BrushDrag, brush_hit};
        let window = (0.30, 0.60);
        assert_eq!(brush_hit(window, 0.30, BRUSH_EDGE), Some(BrushDrag::Left));
        assert_eq!(brush_hit(window, 0.305, BRUSH_EDGE), Some(BrushDrag::Left));
        assert_eq!(brush_hit(window, 0.60, BRUSH_EDGE), Some(BrushDrag::Right));
        assert_eq!(brush_hit(window, 0.45, BRUSH_EDGE), Some(BrushDrag::Move));
        // Outside the window: nothing grabbed (the strip jumps the window there instead).
        assert_eq!(brush_hit(window, 0.10, BRUSH_EDGE), None);
        assert_eq!(brush_hit(window, 0.90, BRUSH_EDGE), None);
        // A window thinner than two edge zones still has a grabbable edge.
        assert!(brush_hit((0.50, 0.505), 0.502, BRUSH_EDGE).is_some());
    }

    #[test]
    fn dragging_the_overview_window_moves_and_resizes_the_view() {
        use super::{BrushDrag, MIN_VIEW_MS, brush_drag_view, range_width};
        let start = (T0 + 600_000, T0 + 1_200_000);
        // Move: same width, clamped to the session.
        let m = brush_drag_view(start, SPAN, BrushDrag::Move, 300_000);
        assert_eq!(m, (start.0 + 300_000, start.1 + 300_000));
        assert_eq!(
            brush_drag_view(start, SPAN, BrushDrag::Move, 99_000_000).1,
            SPAN.1
        );
        // Left edge: the right end stays; cannot cross the right end (minimum width) or leave the session.
        let l = brush_drag_view(start, SPAN, BrushDrag::Left, -200_000);
        assert_eq!((l.0, l.1), (start.0 - 200_000, start.1));
        let l = brush_drag_view(start, SPAN, BrushDrag::Left, 99_000_000);
        assert_eq!(range_width(l), MIN_VIEW_MS);
        assert_eq!(
            brush_drag_view(start, SPAN, BrushDrag::Left, -99_000_000).0,
            SPAN.0
        );
        // Right edge: the left end stays.
        let r = brush_drag_view(start, SPAN, BrushDrag::Right, 200_000);
        assert_eq!((r.0, r.1), (start.0, start.1 + 200_000));
        let r = brush_drag_view(start, SPAN, BrushDrag::Right, -99_000_000);
        assert_eq!(range_width(r), MIN_VIEW_MS);
        assert_eq!(
            brush_drag_view(start, SPAN, BrushDrag::Right, 99_000_000).1,
            SPAN.1
        );
    }

    #[test]
    fn the_overview_window_is_drawn_from_the_view_as_fractions_of_the_session() {
        use super::view_fractions;
        assert_eq!(view_fractions(SPAN, SPAN), (0.0, 1.0));
        let (l, r) = view_fractions((T0 + 900_000, T0 + 1_800_000), SPAN);
        assert!((l - 0.25).abs() < 1e-9 && (r - 0.5).abs() < 1e-9);
        // A degenerate span cannot divide by zero.
        let (l, r) = view_fractions((T0, T0), (T0, T0));
        assert!((0.0..=1.0).contains(&l) && (0.0..=1.0).contains(&r));
    }

    #[test]
    fn wheel_zoom_is_gentle_per_notch_and_symmetric() {
        use super::{ZOOM_STEP, wheel_zoom_factor};
        // One notch (40 px) is one step; up zooms in (factor > 1), down zooms out (< 1).
        assert!((wheel_zoom_factor(40.0) - ZOOM_STEP).abs() < 1e-9);
        assert!((wheel_zoom_factor(-40.0) - 1.0 / ZOOM_STEP).abs() < 1e-9);
        assert_eq!(wheel_zoom_factor(0.0), 1.0);
        // A huge fling is capped, so one swipe cannot jump from the whole session to the minimum.
        assert!(wheel_zoom_factor(100_000.0) <= ZOOM_STEP.powi(4) + 1e-9);
        assert!(wheel_zoom_factor(-100_000.0) >= 1.0 / ZOOM_STEP.powi(4) - 1e-9);
    }

    #[test]
    fn the_pointer_maps_across_the_plot_and_stays_inside_it() {
        use super::{centered_view, plot_anchor, range_width};
        assert_eq!(plot_anchor(100.0, 100.0, 400.0), 0.0);
        assert_eq!(plot_anchor(300.0, 100.0, 400.0), 0.5);
        assert_eq!(plot_anchor(500.0, 100.0, 400.0), 1.0);
        // Over the axis labels or past the right edge: clamped, not extrapolated.
        assert_eq!(plot_anchor(10.0, 100.0, 400.0), 0.0);
        assert_eq!(plot_anchor(9_000.0, 100.0, 400.0), 1.0);
        // Not measured yet: the middle.
        assert_eq!(plot_anchor(300.0, 100.0, 0.0), 0.5);
        // Recentring on a moment keeps the width and stays inside the session.
        let c = centered_view(T0 + 1_800_000, 600_000, SPAN);
        assert_eq!(c, (T0 + 1_500_000, T0 + 2_100_000));
        assert_eq!(range_width(centered_view(T0, 600_000, SPAN)), 600_000);
        assert_eq!(centered_view(T0, 600_000, SPAN).0, SPAN.0);
    }

    #[test]
    fn times_read_with_seconds_only_when_asked() {
        use super::{axis_label, view_text};
        // (Tests run in UTC.)
        let t = 13 * 3_600_000 + 5 * 60_000 + 9_000;
        assert_eq!(axis_label(t, false), "13:05");
        assert_eq!(axis_label(t, true), "13:05:09");
        assert_eq!(view_text((t, t + 37 * 60_000), false), "13:05 – 13:42");
        assert_eq!(view_text((t, t + 30_000), true), "13:05:09 – 13:05:39");
    }

    #[test]
    fn every_tables_default_widths_fit_the_default_window_with_a_real_name_column() {
        use super::StatsTab::{Chat, Contributors, Events, Gifts, Users};
        use super::{
            DEFAULT_WINDOW_W, FLEX_MIN, MIN_WINDOW_W, default_widths, flex_column, min_widths,
            table_avail_width, table_content_width,
        };
        let avail = table_avail_width(DEFAULT_WINDOW_W);
        for tab in [Events, Chat, Users, Gifts, Contributors] {
            let w = default_widths(tab);
            let flex = flex_column(tab);
            // Every column at its default width fits the default window without scrolling sideways.
            let total = table_content_width(&w);
            assert!(
                total <= avail,
                "{tab:?}: {total} px of columns > {avail} px available"
            );
            // The name / message column, once it takes whatever the others leave, is at least its
            // floor. (It is a flex column, so it grows into the space that remains.)
            let others = total - w[flex];
            let name_width = (avail - others).max(w[flex]);
            assert!(
                name_width >= min_widths(tab)[flex].max(FLEX_MIN),
                "{tab:?}: name column only {name_width} px"
            );
            // Defaults never go below any column's own minimum.
            for (width, min) in w.iter().zip(min_widths(tab)) {
                assert!(
                    *width >= min,
                    "{tab:?}: default {width} below minimum {min}"
                );
            }
            // And the table can be scrolled sideways at the smallest window instead of squeezing:
            // the sum of the *minimums* is what the narrowest window has to offer or scroll over.
            assert!(table_content_width(&min_widths(tab)) > 0.0);
            let _ = MIN_WINDOW_W;
        }
    }

    #[test]
    fn the_users_name_column_gets_a_sensible_width_at_the_default_window() {
        use super::StatsTab::Users;
        use super::{DEFAULT_WINDOW_W, default_widths, flex_column, table_avail_width};
        let w = default_widths(Users);
        let flex = flex_column(Users);
        let others: f32 = w.iter().sum::<f32>() - w[flex];
        // The window has this much for names once every other column is at its default.
        let name = table_avail_width(DEFAULT_WINDOW_W) - others;
        assert!(name >= 180.0, "names get only {name} px");
        // ...and the name column keeps its set width as a floor, never less.
        assert!(w[flex] >= 180.0);
    }

    #[test]
    fn numeric_headers_and_their_sort_arrows_fit_their_columns() {
        use super::StatsTab::Users;
        use super::{default_widths, header_min_width, table_columns};
        let widths = default_widths(Users);
        for (spec, width) in table_columns(Users).iter().zip(widths) {
            if spec.sort.is_some() {
                assert!(
                    header_min_width(spec) <= width,
                    "{} header needs {} px but its column is {width}",
                    spec.label,
                    header_min_width(spec)
                );
            }
        }
    }

    #[test]
    fn a_saved_layout_below_the_minimums_is_raised_not_trusted() {
        use super::StatsTab::Users;
        use super::{FLEX_MIN, flex_column, min_widths, resolve_widths, table_columns};
        let cols = table_columns(Users).len();
        let flex = flex_column(Users);
        // An old or hand-dragged layout that crushed every column to nothing.
        let crushed = vec![1.0; cols];
        let got = resolve_widths(Users, Some(&crushed));
        assert_eq!(got.len(), cols);
        assert!(
            got[flex] >= FLEX_MIN,
            "name column crushed to {}",
            got[flex]
        );
        for (w, min) in got.iter().zip(min_widths(Users)) {
            assert!(*w >= min);
        }
    }

    #[test]
    fn a_time_column_is_never_narrower_than_a_full_time() {
        use super::StatsTab::{Chat, Events, Gifts, Users};
        use super::{COLUMN_GAP, min_widths, mono_text_width, table_columns};
        let time_needs = mono_text_width(19) + COLUMN_GAP;
        for tab in [Events, Chat, Gifts, Users] {
            let first = &table_columns(tab)[0];
            assert!(
                min_widths(tab)[0] >= time_needs - 0.01,
                "{tab:?} first column ({}) minimum {} < {time_needs}",
                first.label,
                min_widths(tab)[0]
            );
        }
    }

    #[test]
    fn the_local_time_forms_produce_well_formed_output_on_any_machine() {
        // Tests pin UTC elsewhere; this exercises the real local-zone functions the app uses, whose
        // exact output depends on the machine's zone, so it checks shape only.
        let full = crate::localtime::utc_text("2026-11-23 06:05:09.123456");
        assert_eq!(full.len(), 19, "{full}");
        assert_eq!(&full[4..5], "-");
        assert_eq!(&full[13..14], ":");
        let hm = crate::localtime::hhmm(1_000_000_000_000);
        assert_eq!(hm.len(), 5, "{hm}");
        assert_eq!(&hm[2..3], ":");
        // Text that is not a time passes through untouched (just trimmed).
        assert_eq!(crate::localtime::utc_text("  n/a "), "n/a");
        // A typed wall-clock time maps to some real Unix time within a day of itself, whatever the
        // zone, and the zone label is never empty.
        let typed = 1_700_000_000_000_i64;
        let utc = crate::localtime::wall_ms_to_utc(typed);
        assert!((utc - typed).abs() <= 24 * 3_600_000);
        assert!(crate::localtime::zone_label().starts_with("UTC"));
    }

    #[test]
    fn the_time_filter_hint_names_the_format_and_the_zone() {
        use super::time_filter_hint;
        let hint = time_filter_hint("UTC+7");
        assert!(hint.contains("YYYY-MM-DD HH:MM:SS"));
        assert!(hint.contains("local time"));
        assert!(hint.contains("UTC+7"));
        // No stale "UTC only" wording.
        assert!(!hint.contains("(UTC)"));
    }

    #[test]
    fn a_drag_cannot_crush_the_name_column_or_cut_a_header() {
        use super::StatsTab::{Events, Gifts, Users};
        use super::{FLEX_MIN, flex_column, min_widths, resize_columns, table_columns};
        // Users: the name column is the flex column. Dragging the border before the *next* column
        // to the right shrinks that next column (not the name), and dragging the border before the
        // name column far left cannot take the column before it below its own minimum.
        let tab = Users;
        let mins = min_widths(tab);
        let start: Vec<f32> = table_columns(tab).iter().map(|c| c.width).collect();
        let flex = flex_column(tab);
        // Shrinking the user-id column (left of the name) stops at its minimum.
        let w = resize_columns(&start, flex, 0, -10_000.0, &mins);
        assert_eq!(w[0], mins[0]);
        // The name column itself is never narrower than `FLEX_MIN` in any table.
        for tab in [Events, Users, Gifts] {
            assert!(min_widths(tab)[flex_column(tab)] >= FLEX_MIN, "{tab:?}");
        }
        // Every column's minimum still fits its header (label + sort arrow) when its default does.
        for tab in [Events, Users, Gifts] {
            for (spec, min) in table_columns(tab).iter().zip(min_widths(tab)) {
                assert!(
                    min <= spec.width.max(super::FLEX_MIN),
                    "{} min {min}",
                    spec.label
                );
            }
        }
    }
    #[test]
    fn saved_widths_are_used_only_when_the_column_count_still_matches() {
        use super::StatsTab::{Events as Timeline, Gifts, Users};
        use super::{default_widths, resolve_widths, table_columns};
        for tab in [Timeline, Users, Gifts] {
            assert_eq!(table_columns(tab).len(), default_widths(tab).len());
        }
        // Gifts used to have 4 columns; that old list is ignored now.
        assert_eq!(
            resolve_widths(Gifts, Some(&vec![100.0, 200.0, 140.0, 140.0])),
            default_widths(Gifts)
        );
        // A matching list is used (and kept inside the allowed range).
        let saved = vec![160.0, 90.0, 5000.0, 400.0, 10.0];
        let got = resolve_widths(Timeline, Some(&saved));
        assert_eq!(got, [160.0, 90.0, 1500.0, 400.0, 60.0]);
        // Nothing saved, or damaged: defaults.
        assert_eq!(resolve_widths(Users, None), default_widths(Users));
        assert_eq!(
            resolve_widths(Timeline, Some(&vec![f32::NAN; 5])),
            default_widths(Timeline)
        );
    }

    #[test]
    fn only_tables_that_differ_from_their_defaults_are_saved_and_reset_removes_them() {
        use super::StatsTab::{Events as Timeline, Gifts, Users};
        use super::{TableWidths, default_widths};
        let mut w = TableWidths::from_layout(&crate::recorder::TableLayout::default());
        assert!(w.to_layout().widths.is_empty()); // all defaults: nothing stored
        let mut changed = default_widths(Users);
        changed[1] = 333.0;
        w.set(Users, changed.clone());
        let layout = w.to_layout();
        assert_eq!(layout.widths.get("users"), Some(&changed));
        assert!(!layout.widths.contains_key("timeline") && !layout.widths.contains_key("gifts"));
        // It round-trips through a restart.
        assert_eq!(TableWidths::from_layout(&layout).get(Users), &changed);
        assert_eq!(
            TableWidths::from_layout(&layout).get(Timeline),
            &default_widths(Timeline)
        );
        // "Reset columns": back to defaults, so the entry is gone from the saved layout.
        w.set(Users, default_widths(Users));
        assert!(w.to_layout().widths.is_empty());
        let _ = Gifts;
    }

    #[test]
    fn the_gift_quantity_shows_only_for_combos() {
        use super::gift_quantity;
        assert_eq!(gift_quantity(0), "");
        assert_eq!(gift_quantity(1), ""); // a single gift: no "×1"
        assert_eq!(gift_quantity(5), "×5");
        assert_eq!(gift_quantity(1200), "×1,200");
    }

    #[test]
    fn column_widths_are_saved_only_after_the_drag_settles() {
        use super::layout_settled;
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        assert!(!layout_settled(t0, t0));
        assert!(!layout_settled(t0, t0 + Duration::from_millis(499)));
        assert!(layout_settled(t0, t0 + Duration::from_millis(500)));
        assert!(!layout_settled(t0 + Duration::from_secs(1), t0)); // clock going backwards
    }

    fn trow(key: &str, at: i64) -> super::DetailRow {
        super::DetailRow {
            event_key: key.to_string(),
            received_at_ms: at,
            ..Default::default()
        }
    }

    fn urow(id: i64) -> super::DetailRow {
        super::DetailRow {
            user_id: Some(id),
            ..Default::default()
        }
    }

    fn keys(f: &super::TableFeed) -> Vec<String> {
        f.rows
            .borrow()
            .iter()
            .map(|r| r.event_key.clone())
            .collect()
    }

    fn timeline_feed(rows: Vec<super::DetailRow>, total: u64) -> super::TableFeed {
        let mut f = super::TableFeed::default();
        let req = crate::dashboard::DashboardRequest::default();
        f.reset(&req, rows, total);
        f
    }

    fn users_feed(n: i64, total: u64) -> super::TableFeed {
        let mut f = super::TableFeed::default();
        let req = crate::dashboard::DashboardRequest {
            tab: crate::dashboard::DetailTab::Users,
            ..Default::default()
        };
        f.reset(&req, (0..n).map(urow).collect(), total);
        f
    }

    #[test]
    fn timeline_older_rows_go_in_front_and_overlap_is_skipped() {
        let mut f = timeline_feed(vec![trow("c", 30), trow("d", 40)], 4);
        assert!(f.wants_older(0));
        // The page overlaps the held rows at the boundary.
        let added = f.prepend_older(vec![trow("a", 10), trow("b", 20), trow("c", 30)], 3);
        assert_eq!(added, 2);
        assert_eq!(keys(&f), ["a", "b", "c", "d"]);
        assert_eq!(f.cursor_top().unwrap().event_key, "a");
        assert_eq!(f.cursor_bottom().unwrap().event_key, "d");
    }

    #[test]
    fn a_short_or_empty_older_page_ends_the_paging() {
        let mut f = timeline_feed(vec![trow("c", 30)], 10);
        assert_eq!(f.prepend_older(vec![trow("b", 20)], 100), 1); // fewer than asked: last page
        assert!(f.exhausted_up);
        assert!(!f.wants_older(0));
        let mut g = timeline_feed(vec![trow("c", 30)], 10);
        assert_eq!(g.prepend_older(Vec::new(), 100), 0);
        assert!(g.exhausted_up);
    }

    #[test]
    fn only_one_older_request_at_a_time_and_only_near_the_top() {
        let mut f = timeline_feed(vec![trow("a", 1)], 50);
        assert!(!f.wants_older(super::TABLE_EDGE + 1));
        assert!(f.wants_older(super::TABLE_EDGE));
        f.loading_up = true;
        assert!(!f.wants_older(0));
    }

    #[test]
    fn a_fully_loaded_timeline_never_asks_for_older_rows() {
        let f = timeline_feed(vec![trow("a", 1), trow("b", 2)], 2);
        assert!(f.exhausted_up);
        assert!(!f.wants_older(0));
    }

    #[test]
    fn live_rows_append_without_duplicating_what_is_held() {
        let mut f = timeline_feed(vec![trow("a", 1), trow("b", 2)], 2);
        let added = f.append_live(vec![trow("b", 2), trow("c", 3), trow("d", 4)]);
        assert_eq!(added, 2);
        assert_eq!(keys(&f), ["a", "b", "c", "d"]);
        assert_eq!(f.cursor_bottom().unwrap().event_key, "d");
    }

    #[test]
    fn users_load_the_next_page_by_offset_and_drop_stale_replies() {
        let mut f = users_feed(100, 250);
        assert!(!f.exhausted_down);
        assert!(f.wants_more_below(96));
        assert!(!f.wants_more_below(50)); // not near the bottom
        // A reply for some other offset (the view moved on) is ignored.
        assert_eq!(f.append_more((0..100).map(urow).collect(), 0, 250), None);
        assert_eq!(
            f.append_more((100..200).map(urow).collect(), 100, 250),
            Some(100)
        );
        assert_eq!(f.len(), 200);
        // The last, short page ends the paging.
        assert_eq!(
            f.append_more((200..250).map(urow).collect(), 200, 250),
            Some(50)
        );
        assert!(f.exhausted_down);
        assert!(!f.wants_more_below(249));
    }

    #[test]
    fn users_refresh_rewrites_the_first_page_in_place() {
        let mut f = users_feed(3, 3);
        let mut changed = urow(1);
        changed.count = 9;
        let appended = f.refresh_first_page(vec![urow(0), changed, urow(2), urow(7)], 4);
        assert_eq!(appended, 1); // the new row at the end
        assert_eq!(f.len(), 4);
        assert_eq!(f.rows.borrow()[1].count, 9);
        assert_eq!(f.total, 4);
    }

    #[test]
    fn the_row_cap_unloads_from_the_far_side_and_keeps_rows_near_the_viewport() {
        use super::{TABLE_KEEP_AWAY, cap_plan};
        // Within the cap: nothing to do.
        assert_eq!(cap_plan(900, 400, 420, 1000), (0, 0));
        // Viewing the bottom of 1200 rows: drop 200 from the front.
        assert_eq!(cap_plan(1200, 1100, 1200, 1000), (200, 0));
        // Viewing the top: drop from the back.
        assert_eq!(cap_plan(1200, 0, 20, 1000), (0, 200));
        // Never closer than the keep-away distance to the viewport.
        let (front, _) = cap_plan(1200, 150, 170, 1000);
        assert!(front <= 150 - TABLE_KEEP_AWAY);
    }

    #[test]
    fn unloading_the_front_shifts_the_base_and_unloading_the_back_detaches_the_live_tail() {
        let mut f = users_feed(1200, 5000);
        let (front, back) = f.apply_cap(1100, 1200);
        assert_eq!((front, back), (200, 0));
        assert_eq!(f.base, 200);
        assert_eq!(f.len(), 1000);
        // Rows above can come back, and more below are wanted again.
        assert!(f.wants_more_above(0));

        let mut t = timeline_feed((0..1200).map(|i| trow(&format!("k{i}"), i)).collect(), 5000);
        let (front, back) = t.apply_cap(0, 20);
        assert_eq!((front, back), (0, 200));
        assert!(
            t.tail_detached,
            "live append must stop: the newest rows were unloaded"
        );
    }

    #[test]
    fn rows_unloaded_above_come_back_through_prepend_above() {
        let mut f = users_feed(1200, 5000);
        f.apply_cap(1100, 1200); // base becomes 200
        // The backend returns a whole page from offset 100; only rows 100..200 are missing.
        let page: Vec<_> = (100..200).map(urow).collect();
        assert_eq!(f.prepend_above(page.clone(), 200, 100), 100);
        assert_eq!(f.base, 100);
        assert_eq!(f.len(), 1100);
        // A reply for a base we are no longer at is dropped.
        assert_eq!(f.prepend_above(page, 200, 100), 0);
    }

    #[test]
    fn resetting_starts_a_fresh_generation_and_clears_the_flags() {
        let mut f = timeline_feed(vec![trow("a", 1)], 9);
        f.loading_up = true;
        f.tail_detached = true;
        let before = f.generation;
        let req = crate::dashboard::DashboardRequest::default();
        f.reset(&req, vec![trow("z", 9)], 1);
        assert_ne!(f.generation, before);
        assert!(!f.loading_up && !f.tail_detached);
        assert_eq!(keys(&f), ["z"]);
    }

    #[test]
    fn the_footer_says_how_many_rows_are_loaded_of_the_total() {
        use super::StatsTab::{Chat, Events as Timeline, Gifts, Users};
        use super::table_summary;
        assert_eq!(
            table_summary(100, 812, Timeline),
            "Showing 100 of 812 events loaded"
        );
        assert_eq!(
            table_summary(40, 40, Chat),
            "Showing 40 of 40 messages loaded"
        );
        assert_eq!(table_summary(0, 0, Users), "No users");
        assert_eq!(table_summary(3, 3, Gifts), "Showing 3 of 3 gifts loaded");
        assert_eq!(
            table_summary(1500, 1200, Timeline),
            "Showing 1,500 of 1,500 events loaded"
        );
    }

    #[test]
    fn repeats_only_clears_on_a_real_tab_switch_only() {
        use super::StatsTab::{Chat, Events, Gifts, Overview, Users};
        use super::tab_switch_clears_repeat_only as clears;
        assert!(clears(Events, Users));
        assert!(clears(Users, Gifts));
        assert!(clears(Gifts, Events));
        assert!(clears(Events, Chat));
        assert!(clears(Events, Overview)); // leaving Events for Overview counts as switching
        // Clicking the tab you are already on keeps it.
        assert!(!clears(Events, Events));
        assert!(!clears(Users, Users));
    }

    const SEC: i64 = 1000;
    const MIN: i64 = 60 * SEC;
    const HOUR: i64 = 60 * MIN;
    const DAY: i64 = 24 * HOUR;

    #[test]
    fn spans_since_first_seen_use_compact_units() {
        use super::format_span;
        // Nothing to show for no span (never "+0 s"), a sub-second blip, or a backwards clock.
        assert_eq!(format_span(0), "");
        assert_eq!(format_span(999), "");
        assert_eq!(format_span(-5 * MIN), "");
        // Seconds only under a minute.
        assert_eq!(format_span(SEC), "+1 s");
        assert_eq!(format_span(45 * SEC), "+45 s");
        assert_eq!(format_span(59 * SEC), "+59 s");
        assert_eq!(format_span(59 * SEC + 999), "+59 s");
        // Minutes from 60 s, seconds dropped.
        assert_eq!(format_span(60 * SEC), "+1 min");
        assert_eq!(format_span(10 * MIN + 30 * SEC), "+10 min");
        assert_eq!(format_span(59 * MIN), "+59 min");
        assert_eq!(format_span(59 * MIN + 59 * SEC), "+59 min");
        // Hours: minutes only when there are some.
        assert_eq!(format_span(HOUR), "+1 h");
        assert_eq!(format_span(HOUR + 5 * MIN), "+1 h 5 min");
        assert_eq!(format_span(23 * HOUR + 59 * MIN), "+23 h 59 min");
        // Days: hours only when there are some, never minutes.
        assert_eq!(format_span(DAY), "+1 d");
        assert_eq!(format_span(DAY + 30 * MIN), "+1 d");
        assert_eq!(format_span(2 * DAY + 3 * HOUR), "+2 d 3 h");
        assert_eq!(format_span(2 * DAY + 3 * HOUR + 59 * MIN), "+2 d 3 h");
    }

    #[test]
    fn ago_reads_naturally_and_clock_skew_is_just_now() {
        use super::format_ago;
        // Under a second, exactly now, or in the future (clock skew): "just now".
        assert_eq!(format_ago(0), "just now");
        assert_eq!(format_ago(999), "just now");
        assert_eq!(format_ago(-1), "just now");
        assert_eq!(format_ago(-10 * MIN), "just now");
        assert_eq!(format_ago(i64::MIN), "just now");
        assert_eq!(format_ago(SEC), "1 s ago");
        assert_eq!(format_ago(45 * SEC), "45 s ago");
        assert_eq!(format_ago(59 * SEC), "59 s ago");
        assert_eq!(format_ago(60 * SEC), "1 min ago");
        assert_eq!(format_ago(10 * MIN), "10 min ago");
        assert_eq!(format_ago(59 * MIN), "59 min ago");
        assert_eq!(format_ago(HOUR), "1 h ago");
        assert_eq!(format_ago(HOUR + 5 * MIN), "1 h 5 min ago");
        assert_eq!(format_ago(24 * HOUR), "1 d ago");
        assert_eq!(format_ago(2 * DAY), "2 d ago");
        assert_eq!(format_ago(2 * DAY + 3 * HOUR + 7 * MIN), "2 d 3 h ago");
        // A huge span still formats (no overflow, no panic).
        assert!(format_ago(i64::MAX / 2).ends_with("ago"));
    }

    #[test]
    fn last_seen_adds_the_span_only_when_there_is_one() {
        use super::last_seen_text;
        let t = "2026-11-22 23:14:19";
        let first = 1_000_000_000_000;
        // 2 min after first seen.
        assert_eq!(
            last_seen_text(t, first, first + 2 * MIN),
            "2026-11-22 23:14:19 (+2 min)"
        );
        assert_eq!(
            last_seen_text(t, first, first + HOUR + 5 * MIN),
            "2026-11-22 23:14:19 (+1 h 5 min)"
        );
        // Same moment: just the time, no "(+0 s)".
        assert_eq!(last_seen_text(t, first, first), t);
        // The time always comes first, so a copy starts with it.
        assert!(last_seen_text(t, first, first + 45 * SEC).starts_with(t));
        // Missing or backwards timestamps: just the time.
        assert_eq!(last_seen_text(t, 0, first), t);
        assert_eq!(last_seen_text(t, first, 0), t);
        assert_eq!(last_seen_text(t, first, first - MIN), t);
    }

    #[test]
    fn the_last_seen_column_is_wide_enough_for_its_span() {
        use super::StatsTab::Users;
        use super::{default_widths, table_columns};
        let cols = table_columns(Users);
        let last = cols.len() - 1;
        assert_eq!(cols[last].label, "LAST SEEN");
        let widths = default_widths(Users);
        // Wider than first seen, which only holds a plain time.
        assert!(widths[last] > widths[last - 1]);
    }

    #[test]
    fn contributor_changes_are_phrased_like_the_brief() {
        use super::change_text;
        // Moved up / down: arrow, old place → new place.
        assert_eq!(
            change_text(Some(3), Some(1), Some(900), Some(1200)),
            "▲ 3 → 1"
        );
        assert_eq!(
            change_text(Some(1), Some(2), Some(900), Some(900)),
            "▼ 1 → 2"
        );
        // Entered and dropped out.
        assert_eq!(change_text(None, Some(3), None, Some(500)), "NEW at 3");
        assert_eq!(
            change_text(Some(2), None, Some(500), None),
            "dropped out (was 2)"
        );
        // Same place, more points.
        assert_eq!(
            change_text(Some(2), Some(2), Some(1000), Some(1150)),
            "+150 points"
        );
        assert_eq!(
            change_text(Some(2), Some(2), Some(1000), Some(900)),
            "-100 points"
        );
        // Same place and the same score: nothing to say, never an empty line.
        assert_eq!(
            change_text(Some(2), Some(2), Some(1000), Some(1000)),
            "no change"
        );
        assert_eq!(change_text(Some(2), Some(2), None, None), "no change");
    }

    #[test]
    fn contributor_points_show_old_to_new() {
        use super::score_text;
        assert_eq!(score_text(Some(1200), Some(1350)), "1,200 → 1,350");
        assert_eq!(score_text(Some(1200), Some(1200)), "1,200");
        assert_eq!(score_text(None, Some(500)), "500"); // entered: just the new score
        assert_eq!(score_text(Some(500), None), "500"); // dropped out: the last known score
        assert_eq!(score_text(None, None), "-");
    }

    #[test]
    fn contributor_change_kinds_pick_the_marker_colour() {
        use super::{ChangeKind, change_kind};
        assert_eq!(change_kind(Some(3), Some(1)), ChangeKind::Up);
        assert_eq!(change_kind(Some(1), Some(3)), ChangeKind::Down);
        assert_eq!(change_kind(None, Some(2)), ChangeKind::Entered);
        assert_eq!(change_kind(Some(2), None), ChangeKind::Dropped);
        assert_eq!(change_kind(Some(2), Some(2)), ChangeKind::Points);
    }

    #[test]
    fn contributors_are_named_with_whatever_identity_exists() {
        use super::contributor_name;
        assert_eq!(contributor_name("Ann", "ann_1", 7), "Ann (@ann_1)");
        assert_eq!(contributor_name("Ann", "", 7), "Ann");
        assert_eq!(contributor_name("", "ann_1", 7), "@ann_1");
        assert_eq!(contributor_name("", "", 7), "ID: 7");
    }

    #[test]
    fn the_contributors_tab_has_no_table_and_asks_for_the_standings() {
        use super::StatsTab::{self, Contributors, Gifts};
        use crate::dashboard::DetailTab;
        // It has its own layout, not the shared endless list, and comes after Gifts.
        assert!(!Contributors.has_table());
        assert!(Contributors.data_tab() == DetailTab::Timeline);
        assert_eq!(StatsTab::ALL.last(), Some(&Contributors));
        assert_eq!(
            StatsTab::ALL.iter().position(|t| *t == Gifts).unwrap() + 1,
            StatsTab::ALL
                .iter()
                .position(|t| *t == Contributors)
                .unwrap()
        );
        assert_eq!(Contributors.label(), "Contributors");
    }

    #[test]
    fn a_view_with_standings_is_a_different_view_from_overview() {
        use super::view_signature;
        use crate::dashboard::DashboardRequest;
        let overview = DashboardRequest {
            limit: 1,
            ..Default::default()
        };
        let contributors = DashboardRequest {
            limit: 1,
            contributors: true,
            ..Default::default()
        };
        assert_ne!(view_signature(&overview), view_signature(&contributors));
    }

    #[test]
    fn chat_stickers_and_unicode_text_stay_selectable() {
        use super::{sticker_strip, timeline_detail};
        use crate::dashboard::DetailRow;
        use crate::emoji::InlineEmote;
        // [shortcodes] become real emoji in the (selectable) text.
        let row = DetailRow {
            event_type: "chat".into(),
            text: "[laughwithtears] ok".into(),
            ..Default::default()
        };
        let shown = timeline_detail(&row);
        assert!(!shown.contains('['), "shortcode must be converted: {shown}");
        assert!(shown.ends_with("ok"));
        // No stickers: no strip. Stickers on a chat: a strip. Never on other kinds.
        assert!(sticker_strip(&row).is_none());
        let with = DetailRow {
            emotes: vec![InlineEmote {
                pos: 0,
                url: Some("https://x/a.png".into()),
            }],
            ..row.clone()
        };
        assert!(sticker_strip(&with).is_some());
        let join = DetailRow {
            event_type: "join".into(),
            ..with
        };
        assert!(sticker_strip(&join).is_none());
    }

    #[test]
    fn cell_reading_order_runs_left_to_right_then_top_to_bottom() {
        use super::cell_order;
        // Within a row: by column.
        assert!(cell_order(3, 0) < cell_order(3, 1));
        assert!(cell_order(3, 1) < cell_order(3, 7));
        // Across rows: every cell of a row comes before any cell of the next, even the widest
        // table (8 columns) and a column index far past it.
        assert!(cell_order(3, 31) < cell_order(4, 0));
        assert!(cell_order(3, 7) < cell_order(4, 0));
        // An out-of-range column can't spill into the next row's order.
        assert_eq!(cell_order(3, 500), cell_order(3, 31));
        assert!(cell_order(3, 500) < cell_order(4, 0));
        // All of a table's cells, taken in order, are strictly increasing.
        let mut all: Vec<u64> = (0..50)
            .flat_map(|r| (0..8).map(move |c| cell_order(r, c)))
            .collect();
        let sorted = {
            let mut s = all.clone();
            s.sort_unstable();
            s.dedup();
            s
        };
        all.dedup();
        assert_eq!(all, sorted);
        assert_eq!(all.len(), 50 * 8);
    }

    #[test]
    fn grid_lines_stay_visible_on_dark_and_light_themes() {
        use super::grid_color;
        use gpui_kit::hsla;
        // Dark card: a subtle border is pushed lighter; light card: pushed darker.
        let border = hsla(0.0, 0.0, 0.25, 1.0);
        let dark = grid_color(border, hsla(0.0, 0.0, 0.10, 1.0));
        assert!(dark.l > border.l, "dark theme lines get lighter");
        let light_border = hsla(0.0, 0.0, 0.85, 1.0);
        let light = grid_color(light_border, hsla(0.0, 0.0, 0.98, 1.0));
        assert!(light.l < light_border.l, "light theme lines get darker");
        // Always clearly drawn (not the old 0.3-opacity hairline), and the hue is kept.
        assert!(dark.a >= 0.8 && light.a >= 0.8);
        let tinted = grid_color(hsla(0.6, 0.2, 0.3, 1.0), hsla(0.6, 0.1, 0.1, 1.0));
        assert_eq!(tinted.h, 0.6);
        assert!(tinted.l >= 0.0 && tinted.l <= 1.0);
    }

    #[test]
    fn selectable_cells_skip_empty_text() {
        // A single gift has no quantity text; it must not become an empty selectable run.
        assert_eq!(super::gift_quantity(1), "");
    }

    #[test]
    fn each_tab_has_its_own_columns_widths_and_saved_key() {
        use super::StatsTab::{self, Chat, Events, Gifts, Overview, Users};
        use super::{default_widths, flex_column, layout_key, table_columns};
        // Overview shares the Events table (it has none of its own); Chat has its own layout.
        assert_eq!(layout_key(Events), "timeline");
        assert_eq!(layout_key(Overview), "timeline");
        assert_eq!(layout_key(Chat), "chat");
        assert_eq!(layout_key(Users), "users");
        assert_eq!(layout_key(Gifts), "gifts");
        for tab in StatsTab::ALL {
            let cols = table_columns(tab).len();
            assert_eq!(default_widths(tab).len(), cols);
            assert!(flex_column(tab) < cols, "{tab:?}: flex column must exist");
        }
        // Chat is a reading view: the message column is by far the widest, and it is the flex one.
        let w = default_widths(Chat);
        assert_eq!(table_columns(Chat).len(), 3);
        assert!(w[2] > w[0] + w[1]);
        assert_eq!(flex_column(Chat), 2);
    }

    #[test]
    fn tabs_read_the_right_backend_table_and_only_overview_has_none() {
        use super::StatsTab::{self, Chat, Events, Gifts, Overview, Users};
        use crate::dashboard::DetailTab;
        // (`DetailTab` has no `Debug`, so compare with `==`.)
        assert!(Overview.data_tab() == DetailTab::Timeline);
        assert!(Events.data_tab() == DetailTab::Timeline);
        assert!(Chat.data_tab() == DetailTab::Timeline);
        assert!(Users.data_tab() == DetailTab::Users);
        assert!(Gifts.data_tab() == DetailTab::Gifts);
        assert!(!Overview.has_table());
        assert!(StatsTab::ALL.iter().filter(|t| t.has_table()).count() == 4);
        // A session opens on Overview.
        assert_eq!(StatsTab::default(), Overview);
        assert_eq!(
            StatsTab::ALL.map(StatsTab::label),
            [
                "Overview",
                "Events",
                "Chat",
                "Users",
                "Gifts",
                "Contributors"
            ]
        );
    }

    #[test]
    fn chat_and_overview_do_not_look_like_the_events_view() {
        use super::view_signature;
        use crate::dashboard::{DashboardRequest, DetailTab};
        let events = DashboardRequest {
            tab: DetailTab::Timeline,
            ..Default::default()
        };
        let chat = DashboardRequest {
            event_type: Some("chat".into()),
            ..events.clone()
        };
        let overview = DashboardRequest {
            limit: 1,
            ..events.clone()
        };
        // Switching between them is a different view, so the table starts a fresh load.
        assert_ne!(view_signature(&events), view_signature(&chat));
        assert_ne!(view_signature(&events), view_signature(&overview));
        assert_ne!(view_signature(&chat), view_signature(&overview));
    }

    #[test]
    fn clicking_a_users_header_sorts_then_flips() {
        use super::{next_user_sort, sort_indicator};
        use crate::dashboard::UserSort::{Chats, Joins, LastSeen};
        // Default is Joins, high → low.
        assert_eq!(next_user_sort(Joins, true, Chats), (Chats, true)); // new column: high → low
        assert_eq!(next_user_sort(Chats, true, Chats), (Chats, false)); // same column: flips
        assert_eq!(next_user_sort(Chats, false, Chats), (Chats, true)); // and back
        assert_eq!(next_user_sort(Chats, false, LastSeen), (LastSeen, true)); // another: resets
        assert_eq!(sort_indicator(Joins, true, Joins), " ▼");
        assert_eq!(sort_indicator(Joins, false, Joins), " ▲");
        assert_eq!(sort_indicator(Joins, true, Chats), ""); // only the active column
    }

    #[test]
    fn users_sort_and_filters_change_the_view_signature() {
        use super::view_signature;
        use crate::dashboard::{DashboardRequest, DetailTab, UserSort};
        let base = DashboardRequest {
            tab: DetailTab::Users,
            ..Default::default()
        };
        let same = base.clone();
        assert_eq!(view_signature(&base), view_signature(&same));
        let mut sorted = base.clone();
        sorted.user_sort = UserSort::Chats;
        assert_ne!(view_signature(&base), view_signature(&sorted));
        let mut flipped = base.clone();
        flipped.sort_descending = true;
        assert_ne!(view_signature(&base), view_signature(&flipped));
        let mut chatted = base.clone();
        chatted.min_chats = 1;
        assert_ne!(view_signature(&base), view_signature(&chatted));
    }

    #[test]
    fn popup_body_is_capped_below_the_card_and_columns_stack_when_narrow() {
        use super::{popup_body_max_height, popup_stacks_columns};
        // 750 px window -> 702 px card -> 638 px body (header leaves room).
        assert_eq!(popup_body_max_height(702.0), 638.0);
        assert_eq!(popup_body_max_height(240.0), 176.0);
        assert_eq!(popup_body_max_height(100.0), 160.0); // never collapses
        assert!(!popup_stacks_columns(720.0));
        assert!(popup_stacks_columns(552.0));
    }

    #[test]
    fn view_signature_changes_only_when_the_visible_rows_change() {
        use super::{DashboardRequest, DetailTab, view_signature};
        let base = DashboardRequest {
            session_id: Some("s1".into()),
            ..Default::default()
        };
        // A background refresh builds an identical request: must not reset scrolling.
        assert_eq!(view_signature(&base), view_signature(&base.clone()));
        // Paging, tab, filter and session changes must.
        let mut next = base.clone();
        next.offset = 100;
        assert_ne!(view_signature(&base), view_signature(&next));
        let mut tab = base.clone();
        tab.tab = DetailTab::Users;
        assert_ne!(view_signature(&base), view_signature(&tab));
        let mut filt = base.clone();
        filt.repeat_only = true;
        assert_ne!(view_signature(&base), view_signature(&filt));
        let mut sess = base.clone();
        sess.session_id = Some("s2".into());
        assert_ne!(view_signature(&base), view_signature(&sess));
    }

    #[test]
    fn import_toast_formats_single_and_multiple_imports() {
        use super::import_success_toast;
        assert_eq!(
            import_success_toast(1, Some("duong")),
            "Imported @duong's session"
        );
        assert_eq!(import_success_toast(1, Some("")), "Imported 1 session");
        assert_eq!(import_success_toast(1, None), "Imported 1 session");
        assert_eq!(
            import_success_toast(3, Some("duong")),
            "Imported 3 sessions"
        );
        assert_eq!(import_success_toast(5, None), "Imported 5 sessions");
    }

    #[test]
    fn dropped_files_are_filtered_to_duckdb_only() {
        use super::filter_duckdb_paths;
        use std::path::PathBuf;
        let paths = vec![
            PathBuf::from("session_1.duckdb"),
            PathBuf::from("notes.txt"),
            PathBuf::from("archive.DUCKDB"),
            PathBuf::from(".import-temp"),
            PathBuf::from("video.mp4"),
        ];
        let filtered = filter_duckdb_paths(&paths);
        assert_eq!(
            filtered,
            vec![
                PathBuf::from("session_1.duckdb"),
                PathBuf::from("archive.DUCKDB"),
            ]
        );
    }
}

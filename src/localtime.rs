//! Times are stored in UTC and shown in the computer's own time zone (Windows setting).
//!
//! Every function has a `_in` form taking any `chrono::TimeZone`, so tests can pin a zone; the
//! plain forms use `chrono::Local`.

use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};

/// The display format for a full time: `2026-11-23 13:05:09`.
const FULL: &str = "%Y-%m-%d %H:%M:%S";

/// A stored UTC time as DuckDB prints it (`2026-11-23 06:05:09.123456`, fraction optional).
fn parse_utc(ts: &str) -> Option<NaiveDateTime> {
    let ts = ts.trim();
    NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(ts, FULL))
        .ok()
}

/// `2026-11-23 06:05:09.123456` (UTC) → `2026-11-23 13:05:09` in `tz`. Text that isn't a time
/// comes back trimmed, unchanged.
pub fn utc_text_in<Tz: TimeZone>(ts: &str, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match parse_utc(ts) {
        Some(naive) => Utc
            .from_utc_datetime(&naive)
            .with_timezone(tz)
            .format(FULL)
            .to_string(),
        None => ts.trim().to_string(),
    }
}

/// A stored UTC time shown in the local time zone.
pub fn utc_text(ts: &str) -> String {
    utc_text_in(ts, &Local)
}

/// `HH:MM` in `tz` for a Unix time in milliseconds.
pub fn hhmm_in<Tz: TimeZone>(epoch_ms: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match DateTime::from_timestamp_millis(epoch_ms) {
        Some(t) => t.with_timezone(tz).format("%H:%M").to_string(),
        None => String::new(),
    }
}

/// `HH:MM` in the local time zone for a Unix time in milliseconds.
pub fn hhmm(epoch_ms: i64) -> String {
    hhmm_in(epoch_ms, &Local)
}

/// A typed wall-clock time (already parsed, given as milliseconds *as if it were UTC*) → the
/// real Unix time when that wall-clock reading is in `tz`. In a DST gap the earliest valid
/// moment is used; a reading that can't exist at all is returned unchanged.
pub fn wall_ms_to_utc_in<Tz: TimeZone>(wall_ms: i64, tz: &Tz) -> i64 {
    let Some(naive) = DateTime::from_timestamp_millis(wall_ms).map(|t| t.naive_utc()) else {
        return wall_ms;
    };
    tz.from_local_datetime(&naive)
        .earliest()
        .map(|t| t.timestamp_millis())
        .unwrap_or(wall_ms)
}

/// A typed local wall-clock time → Unix time (see [`wall_ms_to_utc_in`]).
pub fn wall_ms_to_utc(wall_ms: i64) -> i64 {
    wall_ms_to_utc_in(wall_ms, &Local)
}

/// Short name of the local offset for labels, e.g. `UTC+7` or `UTC-3:30`.
pub fn zone_label() -> String {
    zone_label_for(Local::now().offset().local_minus_utc())
}

fn zone_label_for(offset_secs: i32) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let mins = offset_secs.unsigned_abs() / 60;
    match (mins / 60, mins % 60) {
        (0, 0) => "UTC".into(),
        (h, 0) => format!("UTC{sign}{h}"),
        (h, m) => format!("UTC{sign}{h}:{m:02}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn plus7() -> FixedOffset {
        FixedOffset::east_opt(7 * 3600).unwrap()
    }

    #[test]
    fn stored_utc_text_is_shown_in_the_zone() {
        // The user's case: 06:05 UTC is 13:05 in UTC+7.
        assert_eq!(
            utc_text_in("2026-11-23 06:05:09.123456", &plus7()),
            "2026-11-23 13:05:09"
        );
        assert_eq!(
            utc_text_in("2026-11-23 20:00:00", &plus7()),
            "2026-11-24 03:00:00",
            "crosses midnight into the next day"
        );
        assert_eq!(
            utc_text_in("2026-11-23 06:05:09", &Utc),
            "2026-11-23 06:05:09"
        );
        assert_eq!(utc_text_in(" not a time ", &plus7()), "not a time");
    }

    #[test]
    fn chart_labels_use_the_zone() {
        let six_am_utc = 6 * 3_600_000;
        assert_eq!(hhmm_in(six_am_utc, &plus7()), "13:00");
        assert_eq!(hhmm_in(six_am_utc + 5 * 60_000, &Utc), "06:05");
    }

    #[test]
    fn typed_local_times_become_utc() {
        // "13:00" typed in UTC+7 is 06:00 UTC.
        let typed_as_if_utc = 13 * 3_600_000;
        assert_eq!(wall_ms_to_utc_in(typed_as_if_utc, &plus7()), 6 * 3_600_000);
        assert_eq!(wall_ms_to_utc_in(typed_as_if_utc, &Utc), typed_as_if_utc);
    }

    #[test]
    fn zone_labels() {
        assert_eq!(zone_label_for(0), "UTC");
        assert_eq!(zone_label_for(7 * 3600), "UTC+7");
        assert_eq!(zone_label_for(-(3 * 3600 + 30 * 60)), "UTC-3:30");
        assert_eq!(zone_label_for(5 * 3600 + 45 * 60), "UTC+5:45");
    }
}

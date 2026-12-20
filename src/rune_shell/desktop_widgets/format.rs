//! Pure text and scale helpers for the desktop widgets.

const GIB: f64 = 1024. * 1024. * 1024.;

/// 0..=100 as a meter fraction; unknown or non-finite values draw empty.
pub(super) fn fraction(percent: Option<f64>) -> f32 {
    percent
        .filter(|p| p.is_finite())
        .map_or(0., |p| (p / 100.).clamp(0., 1.) as f32)
}

pub(super) fn percent(value: Option<f64>) -> String {
    value
        .filter(|v| v.is_finite())
        .map_or_else(|| "—".into(), |v| format!("{v:.0} %"))
}

pub(super) fn memory(used: Option<u64>, total: Option<u64>) -> (Option<f64>, String) {
    match (used, total) {
        (Some(used), Some(total)) if total > 0 => (
            Some(100. * used as f64 / total as f64),
            format!("{:.1} / {:.0} GiB", used as f64 / GIB, total as f64 / GIB),
        ),
        _ => (None, "—".into()),
    }
}

pub(super) fn rate(bytes_per_second: Option<f64>) -> String {
    let Some(rate) = bytes_per_second.filter(|r| r.is_finite() && *r >= 0.) else {
        return "—".into();
    };
    match rate {
        r if r >= 1e9 => format!("{:.1} GB/s", r / 1e9),
        r if r >= 1e6 => format!("{:.1} MB/s", r / 1e6),
        r => format!("{:.0} kB/s", r / 1e3),
    }
}

pub(super) fn uptime(seconds: u64) -> String {
    let (days, hours, minutes) = (seconds / 86_400, seconds / 3600 % 24, seconds / 60 % 60);
    if days > 0 {
        format!("{days} d {hours} h")
    } else {
        format!("{hours} h {minutes:02}")
    }
}

/// Compact age, e.g. "now", "5 min", "19 h", "3 d".
pub(super) fn age(seconds: i64) -> String {
    match seconds.max(0) {
        s if s < 60 => "now".into(),
        s if s < 3600 => format!("{} min", s / 60),
        s if s < 86_400 => format!("{} h", s / 3600),
        s => format!("{} d", s / 86_400),
    }
}

pub(super) fn track_time(microseconds: i64) -> String {
    let seconds = microseconds.max(0) / 1_000_000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// Contribution counts as levels 0..=4 relative to the busiest reported day.
pub(super) fn levels(weeks: &[Vec<Option<u32>>]) -> Vec<Vec<Option<u8>>> {
    let max = u64::from(
        weeks
            .iter()
            .flatten()
            .flatten()
            .copied()
            .max()
            .unwrap_or(0)
            .max(1),
    );
    let level = |n: u32| u64::from(n).saturating_mul(4).div_ceil(max).min(4) as u8;
    weeks
        .iter()
        .map(|week| week.iter().map(|day| day.map(level)).collect())
        .collect()
}

/// "Today", "Tomorrow", or the short local date for later days.
pub(super) fn day_label(now: &glib::DateTime, at: &glib::DateTime) -> String {
    let day = |t: &glib::DateTime| (t.year(), t.day_of_year());
    let tomorrow = now.add_days(1).ok();
    if day(at) == day(now) {
        "Today".into()
    } else if tomorrow.is_some_and(|t| day(&t) == day(at)) {
        "Tomorrow".into()
    } else {
        at.format("%a %-d %b")
            .map(|s| s.to_string())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_render_honestly_when_missing() {
        assert_eq!(fraction(None), 0.);
        assert_eq!(fraction(Some(f64::NAN)), 0.);
        assert_eq!(fraction(Some(150.)), 1.);
        assert_eq!(percent(None), "—");
        assert_eq!(memory(Some(1), Some(0)).1, "—");
        assert_eq!(rate(None), "—");
        let (share, text) = memory(Some(3 * GIB as u64), Some(16 * GIB as u64));
        assert_eq!((share, text.as_str()), (Some(18.75), "3.0 / 16 GiB"));
    }

    #[test]
    fn compact_units() {
        assert_eq!(rate(Some(1_500.)), "2 kB/s");
        assert_eq!(rate(Some(2_500_000.)), "2.5 MB/s");
        assert_eq!(uptime(10 * 3600 + 57 * 60), "10 h 57");
        assert_eq!(uptime(2 * 86_400 + 3600), "2 d 1 h");
        assert_eq!(age(30), "now");
        assert_eq!(age(19 * 3600 + 5), "19 h");
        assert_eq!(age(-5), "now");
        assert_eq!(track_time(192_000_000), "3:12");
    }

    #[test]
    fn contribution_levels_scale_to_busiest_day() {
        let levels = levels(&[vec![Some(0), Some(1), None], vec![Some(5), Some(10)]]);
        assert_eq!(
            levels,
            [vec![Some(0), Some(1), None], vec![Some(2), Some(4)]]
        );
        assert_eq!(super::levels(&[vec![Some(1)]]), [vec![Some(4)]]);
    }

    #[test]
    fn agenda_day_labels() {
        let tz = glib::TimeZone::utc();
        let now = glib::DateTime::new(&tz, 2026, 12, 31, 22, 0, 0.).unwrap();
        let at = |d: i32| now.add_days(d).unwrap();
        assert_eq!(day_label(&now, &at(0)), "Today");
        assert_eq!(day_label(&now, &at(1)), "Tomorrow");
        assert_ne!(day_label(&now, &at(2)), "Tomorrow");
    }
}

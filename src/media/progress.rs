use crate::state::PlaybackStatus;
use std::time::Instant;

#[derive(Clone, Copy)]
pub(crate) struct Progress {
    pub position_us: i64,
    pub length_us: Option<i64>,
    pub status: PlaybackStatus,
    pub started_at: Option<Instant>,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            position_us: 0,
            length_us: None,
            status: PlaybackStatus::Stopped,
            started_at: None,
        }
    }
}

pub(crate) fn progress_fraction(position_us: i64, length_us: Option<i64>) -> f64 {
    let Some(length) = length_us.filter(|length| *length > 0) else {
        return 0.0;
    };
    (position_us.max(0) as f64 / length as f64).clamp(0.0, 1.0)
}

pub(crate) fn interpolated_position(progress: &Progress, now: Instant) -> i64 {
    let position = if progress.status == PlaybackStatus::Playing {
        progress
            .position_us
            .saturating_add(progress.started_at.map_or(0, |started| {
                now.saturating_duration_since(started)
                    .as_micros()
                    .min(i64::MAX as u128) as i64
            }))
    } else {
        progress.position_us
    };
    position.max(0).min(
        progress
            .length_us
            .filter(|length| *length > 0)
            .unwrap_or(i64::MAX),
    )
}

pub(crate) fn interpolated_progress(progress: &Progress, now: Instant) -> f64 {
    progress_fraction(interpolated_position(progress, now), progress.length_us)
}

fn format_timestamp(position_us: i64) -> String {
    let seconds = position_us.max(0) / 1_000_000;
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

pub(crate) fn time_readout(progress: &Progress, now: Instant) -> String {
    let elapsed = format_timestamp(interpolated_position(progress, now));
    let total = progress
        .length_us
        .filter(|length| *length > 0)
        .map_or_else(|| "--:--".to_owned(), format_timestamp);
    format!("{elapsed} / {total}")
}

use std::{ffi::CStr, sync::LazyLock};

use glib::DateTime;
use rune::{El, Key};

use super::{
    panel::{button, card, row, tinted},
    *,
};

/// The day grid, which keeps focus inside itself until Escape.
pub(super) const KEY: &str = "calendar";

struct CalendarWeek {
    /// Sunday is zero, as in GtkCalendar and the libc weekday names.
    start: i32,
    labels: [String; 7],
}

static WEEK: LazyLock<CalendarWeek> = LazyLock::new(CalendarWeek::from_locale);

impl CalendarWeek {
    fn from_locale() -> Self {
        let mut week = Self {
            start: 0,
            labels: ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"].map(str::to_owned),
        };
        // Read LC_TIME from the environment without changing the daemon's
        // process locale or racing other service threads.
        // SAFETY: both locale name and base are valid for newlocale.
        let locale =
            unsafe { libc::newlocale(libc::LC_TIME_MASK, c"".as_ptr(), std::ptr::null_mut()) };
        if locale.is_null() {
            return week;
        }
        // SAFETY: locale is live; borrowed langinfo strings are copied before it is freed.
        unsafe {
            #[cfg(target_env = "gnu")]
            let codeset = {
                // glibc langinfo.h LC_TIME item indexes, relative to ABDAY_1.
                const WEEK_ORIGIN: libc::nl_item = libc::ABDAY_1 + 102;
                const FIRST_WEEKDAY: libc::nl_item = libc::ABDAY_1 + 104;
                const TIME_CODESET: libc::nl_item = libc::ABDAY_1 + 110;
                // glibc returns the origin through a pointer/word union.
                // Like GTK, read the word without comparing the unused bits.
                #[repr(C)]
                union LocaleWord {
                    pointer: *mut libc::c_char,
                    word: libc::c_uint,
                }
                let origin = LocaleWord {
                    pointer: libc::nl_langinfo_l(WEEK_ORIGIN, locale),
                }
                .word;
                let first = *libc::nl_langinfo_l(FIRST_WEEKDAY, locale).cast::<u8>();
                week.start = locale_week_start(origin, first);
                CStr::from_ptr(libc::nl_langinfo_l(TIME_CODESET, locale))
                    .to_str()
                    .unwrap_or("UTF-8")
            };
            #[cfg(not(target_env = "gnu"))]
            let codeset = "UTF-8";
            for (index, label) in week.labels.iter_mut().enumerate() {
                let day = libc::nl_langinfo_l(libc::ABDAY_1 + index as libc::nl_item, locale);
                let raw = CStr::from_ptr(day).to_bytes();
                if let Ok((bytes, _)) = glib::convert(raw, "UTF-8", codeset)
                    && let Ok(text) = std::str::from_utf8(&bytes)
                    && !text.is_empty()
                {
                    *label = text.to_owned();
                }
            }
            libc::freelocale(locale);
        }
        week
    }

    fn labels(&self) -> impl Iterator<Item = &str> {
        self.labels
            .iter()
            .cycle()
            .skip(self.start as usize)
            .take(7)
            .map(String::as_str)
    }
}

#[cfg(any(target_env = "gnu", test))]
fn locale_week_start(origin: libc::c_uint, first: u8) -> i32 {
    // GtkCalendar interprets the numeric weekday relative to the locale's origin.
    let origin = match origin {
        19971130 => 0,
        19971201 => 1,
        _ => return 0,
    };
    if !(1..=7).contains(&first) {
        return 0;
    }
    (origin + i32::from(first) - 1) % 7
}

fn leading_days(first_weekday: i32, week_start: i32) -> i32 {
    // GtkCalendar always includes at least one day from the previous month.
    (first_weekday - week_start - 1).rem_euclid(7) + 1
}

// Keep the selected date, not just a month offset: GLib clamps January 31
// to the real last day of February and handles year/DST boundaries.
fn month_start(day: &DateTime) -> Option<DateTime> {
    DateTime::from_local(day.year(), day.month(), 1, 12, 0, 0.).ok()
}

impl Island {
    pub(super) fn calendar(&self, me: &Me<Self>) -> Option<El> {
        let today = DateTime::now_local().ok()?;
        let day = self.calendar_day.as_ref().unwrap_or(&today);
        let first = month_start(day)?;
        let (colors, rem) = (self.colors, self.rem());
        let nav = [
            (-12, "Previous year", "«"),
            (-1, "Previous month", "‹"),
            (1, "Next month", "›"),
            (12, "Next year", "»"),
        ]
        .map(|(months, label, symbol)| {
            let next = day.add_months(months).ok();
            button(label, symbol, colors, rem)
                .help(label)
                .on_press(me.on(move |island, _| {
                    if let Some(next) = &next {
                        island.calendar_day = Some(next.clone());
                    }
                }))
        });
        let [previous_year, previous, next, next_year] = nav;
        let month = day.format("%B %Y").ok()?;
        let header = row(rem)
            .child(previous_year)
            .child(previous)
            .child(
                panel::bold(month.as_str(), colors, rem)
                    .grow(1.)
                    .align(Align::Center),
            )
            .child(next)
            .child(next_year);
        let offset = leading_days(first.day_of_week(), WEEK.start);
        let chosen = day.clone();
        Some(
            card(rune::col(), colors, rem)
                .key(KEY)
                .role("grid")
                .label("Calendar")
                .focusable(true)
                .tab_index(-1)
                .no_focus_ring()
                .on_key(me.on_key(move |island, event, tx| {
                    let date = match event.key {
                        Key::Left => chosen.add_days(-1),
                        Key::Right => chosen.add_days(1),
                        Key::Up => chosen.add_days(-7),
                        Key::Down => chosen.add_days(7),
                        Key::PageUp => chosen.add_months(-1),
                        Key::PageDown => chosen.add_months(1),
                        Key::Home => DateTime::now_local(),
                        _ => return false,
                    };
                    if let Ok(date) = date {
                        tx.focus(cell_key(&date), true);
                        island.calendar_day = Some(date);
                    }
                    true
                }))
                .child(header)
                .child(rune::row().children(WEEK.labels().map(|label| {
                    tinted(label, colors.muted, rem)
                        .grow(1.)
                        .shrink()
                        .align(Align::Center)
                })))
                .children((0..6).map(|week| {
                    rune::row().children((0..7).map(|column| {
                        let cell = rune::row()
                            .grow(1.)
                            .shrink()
                            .h(rem * 1.45)
                            .justify_center()
                            .radius(rem * 0.375);
                        let Ok(date) = first.add_days(week * 7 + column - offset) else {
                            return cell;
                        };
                        let selected = date.ymd() == day.ymd();
                        let ink = if selected {
                            colors.on_primary
                        } else if date.month() == first.month() {
                            colors.text
                        } else {
                            colors.muted.alpha(0.62)
                        };
                        let key = cell_key(&date);
                        let mut cell = cell
                            .key(key.as_str())
                            .role("gridcell")
                            .label(key)
                            .a11y_selected(selected)
                            .focusable(true)
                            .tab_index(if selected { 0 } else { -1 })
                            .focus_ring(1., 0., colors.tertiary.into())
                            .cursor(rune::Cursor::Pointer)
                            .child(tinted(date.day_of_month().to_string(), ink, rem));
                        if date.ymd() == today.ymd() {
                            cell = cell.border(1., colors.primary.into());
                        }
                        cell = if selected {
                            cell.fill(colors.primary.into())
                        } else {
                            cell.hover_fill(colors.raised.into())
                        };
                        cell.on_press(me.on(move |island, _| {
                            island.calendar_day = Some(date.clone());
                        }))
                    }))
                })),
        )
    }
}

fn cell_key(date: &DateTime) -> String {
    let (year, month, day) = date.ymd();
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grid_respects_both_week_policies_and_preserves_leap_year_navigation() {
        let leap = DateTime::from_local(2024, 1, 31, 12, 0, 0.)
            .unwrap()
            .add_months(1)
            .unwrap();
        assert_eq!(leap.ymd(), (2024, 2, 29));
        let start = month_start(&leap).unwrap();
        for (origin, first, first_date, thursday_column) in [
            (19971130, 1, (2024, 1, 28), 4),
            (19971130, 2, (2024, 1, 29), 3),
            (19971201, 1, (2024, 1, 29), 3),
        ] {
            let policy = CalendarWeek {
                start: locale_week_start(origin, first),
                labels: ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"].map(str::to_owned),
            };
            let offset = leading_days(start.day_of_week(), policy.start);
            assert_eq!(offset, thursday_column);
            assert_eq!(start.add_days(-offset).unwrap().ymd(), first_date);
            assert_eq!(policy.labels().nth(offset as usize), Some("Th"));
        }
        assert_eq!(leading_days(7, 0), 7); // Sunday in a Sunday-first locale.
        assert_eq!(leading_days(1, 1), 7); // Monday in a Monday-first locale.
        assert_eq!(leap.add_months(12).unwrap().ymd(), (2025, 2, 28));
    }
}

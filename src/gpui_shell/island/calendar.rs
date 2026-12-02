use super::*;
use glib::DateTime;
use std::{ffi::CStr, sync::LazyLock};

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
    pub(super) fn calendar(&self, cx: &Context<Self>) -> Option<Stateful<Div>> {
        let today = DateTime::now_local().ok()?;
        let day = self.calendar_day.as_ref().unwrap_or(&today);
        let first = month_start(day)?;
        let colors = self.colors;
        let nav = [
            (-12, "Previous year", "«"),
            (-1, "Previous month", "‹"),
            (1, "Next month", "›"),
            (12, "Next year", "»"),
        ]
        .map(|(months, label, symbol)| {
            let next = day.add_months(months).ok();
            button(label, symbol, colors)
                .aria_label(label)
                .tooltip(tip(label, colors))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(next) = &next {
                        this.calendar_day = Some(next.clone());
                        cx.notify();
                    }
                }))
        });
        let [previous_year, previous, next, next_year] = nav;
        let chosen = day.clone();
        let header = panel::row()
            .child(previous_year)
            .child(previous)
            .child(
                div()
                    .text_center()
                    .flex_1()
                    .font_weight(FontWeight::BOLD)
                    .child(day.format("%B %Y").ok()?.to_string()),
            )
            .child(next)
            .child(next_year);
        let offset = leading_days(first.day_of_week(), WEEK.start);
        Some(
            panel::card(colors)
                .id("weather-calendar")
                .track_focus(&self.calendar_focus)
                .role(Role::Grid)
                .aria_label("Calendar")
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    let date = match event.keystroke.key.as_str() {
                        "left" => chosen.add_days(-1),
                        "right" => chosen.add_days(1),
                        "up" => chosen.add_days(-7),
                        "down" => chosen.add_days(7),
                        "pageup" => chosen.add_months(-1),
                        "pagedown" => chosen.add_months(1),
                        "home" => DateTime::now_local(),
                        _ => return,
                    };
                    if let Ok(date) = date {
                        this.calendar_day = Some(date);
                        cx.notify();
                    }
                    cx.stop_propagation();
                }))
                .child(header)
                .child(panel::row().gap_0().children(WEEK.labels().map(|label| {
                    div()
                        .flex_1()
                        .text_center()
                        .text_color(colors.muted)
                        .child(label)
                })))
                .children((0..6).map(|w| {
                    panel::row().gap_0().children((0..7).map(|col| {
                        let n = w * 7 + col - offset;
                        let cell = div()
                            .flex_1()
                            .min_w_0()
                            .h(rems(1.45))
                            .text_center()
                            .rounded_md();
                        let Ok(date) = first.add_days(n) else {
                            return cell.into_any_element();
                        };
                        let selected = date.ymd() == day.ymd();
                        cell.id(("date", (w * 7 + col) as usize))
                            .role(Role::GridCell)
                            .aria_label(date.format("%F").map_or_else(
                                |_| date.day_of_month().to_string(),
                                |d| d.to_string(),
                            ))
                            .aria_selected(selected)
                            .focusable()
                            .tab_stop(selected)
                            .cursor_pointer()
                            .text_color(if date.month() == first.month() {
                                colors.text
                            } else {
                                colors.muted.opacity(0.62)
                            })
                            .when(date.ymd() == today.ymd(), |e| {
                                e.border_1().border_color(colors.primary)
                            })
                            .when(selected, |e| {
                                e.bg(colors.primary).text_color(colors.on_primary)
                            })
                            .hover(move |e| e.bg(colors.raised).text_color(colors.text))
                            .focus_visible(move |e| e.border_1().border_color(colors.tertiary))
                            .child(date.day_of_month().to_string())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.calendar_day = Some(date.clone());
                                cx.notify();
                            }))
                            .into_any_element()
                    }))
                })),
        )
    }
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

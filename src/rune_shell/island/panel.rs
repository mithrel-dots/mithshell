//! Cards of the dashboard, peek and weather pages.

use rune::El;

use super::{
    content::{Dashboard, Forecast, Hardware},
    *,
};

impl Island {
    pub(super) fn tabs(&self, _me: &Me<Self>, _selected: Tab, _header: &Header) -> El {
        rune::row()
    }

    /// `width` is the live inner width of the panel.
    pub(super) fn hardware(&self, _data: &Hardware, _width: f32) -> El {
        rune::col()
    }

    pub(super) fn dashboard(&self, _me: &Me<Self>, _data: &Dashboard) -> El {
        rune::col()
    }

    pub(super) fn forecast(&self, _forecast: Option<&Forecast>, _unavailable: bool) -> El {
        rune::col()
    }
}

pub(super) fn inhibition() -> Option<(bool, Option<String>)> {
    let (active, remaining) = notices::displayed_inhibition()?;
    Some((
        active,
        remaining.map(crate::notifications::format_inhibition_remaining),
    ))
}

pub(super) fn row(rem: f32) -> El {
    rune::row().items_center().gap(rem * 0.5)
}

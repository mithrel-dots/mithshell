//! What a row shows, and where on the monitor each part of it is.
use super::*;

/// In logical pixels from the monitor's top left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// One picture: a whole workspace, or one window of it.
pub(super) struct Tile {
    /// Hyprland's stable window ID. Empty for a whole workspace.
    pub window: String,
    pub class: String,
    pub rect: Rect,
    /// Hyprland has a picture only of a window that touches the monitor.
    pub on_monitor: bool,
}

/// A window that Left and Right can select.
pub(super) struct Choice {
    pub window: String,
    pub address: String,
    pub rect: Rect,
}

pub(super) struct Row {
    pub workspace: String,
    /// From back to front.
    pub tiles: Vec<Tile>,
    /// The tiled windows of a scrolling layout, from left to right.
    pub choices: Vec<Choice>,
    pub focused: usize,
}

impl Row {
    /// A workspace is one picture the size of the monitor. One that scrolls beyond the monitor
    /// is shown window by window instead, to have all of it.
    // shortcut: a layout that scrolls vertically shows only the monitor's part, handle the other
    // axis when someone uses one.
    pub fn new(space: &navigation::Space, m: &Monitor, clients: &[Client]) -> Self {
        let (w, h) = m.size();
        let name = &space.workspace.name;
        let mut windows: Vec<_> = clients
            .iter()
            .filter(|c| c.workspace.name == *name && c.mapped && !c.hidden)
            .collect();
        let mut tiled = windows.clone();
        tiled.retain(|c| !c.floating && space.layout == "scrolling");
        tiled.sort_by_key(|c| c.at);
        let beyond = tiled.iter().any(|c| {
            let r = m.place(c);
            r.x < 0. || r.x + r.w > w
        });
        windows.sort_by_key(|c| (c.fullscreen > 0, c.floating, -c.history));
        let tiles = if beyond {
            let tile = |c: &Client| Tile {
                window: c.stable.clone(),
                class: c.class.clone(),
                rect: m.place(c),
                on_monitor: !m.offscreen(c),
            };
            windows.into_iter().map(tile).collect()
        } else {
            vec![Tile {
                window: String::new(),
                class: String::new(),
                rect: Rect { x: 0., y: 0., w, h },
                on_monitor: true,
            }]
        };
        Self {
            workspace: name.clone(),
            tiles,
            focused: (0..tiled.len())
                .min_by_key(|i| tiled[*i].history)
                .unwrap_or(0),
            choices: tiled
                .into_iter()
                .map(|c| Choice {
                    window: c.stable.clone(),
                    address: c.address.clone(),
                    rect: m.place(c),
                })
                .collect(),
        }
    }

    pub fn special(&self) -> bool {
        self.workspace.starts_with("special:")
    }

    /// Whether it is shown window by window.
    pub fn scrolls(&self) -> bool {
        self.tiles.iter().any(|tile| !tile.window.is_empty())
    }

    /// How far its windows have to move for the chosen one to be on the monitor. That is as
    /// little as possible, like Hyprland's own scrolling.
    pub fn shift_to(&self, window: Option<&str>, width: f64) -> f64 {
        // About Hyprland's gaps. It corrects the rest when the window gets the focus.
        const GAP: f64 = 12.;
        let Some(Choice { rect, .. }) = self.chosen(window) else {
            return 0.;
        };
        let end = width - rect.w;
        if (0. ..=end).contains(&rect.x) {
            0.
        } else if end < 2. * GAP {
            end / 2. - rect.x
        } else {
            rect.x.clamp(GAP, end - GAP) - rect.x
        }
    }

    pub fn chosen(&self, window: Option<&str>) -> Option<&Choice> {
        self.choices
            .iter()
            .find(|c| Some(c.window.as_str()) == window)
            .or_else(|| self.choices.get(self.focused))
    }
}

impl State {
    /// Select the next window to the left or right. Whether there is one.
    pub fn select(&mut self, key: navigation::Arrow) -> bool {
        let Some(row) = &self.rows[1] else {
            return false;
        };
        let step = if key == navigation::Arrow::Left {
            -1
        } else {
            1
        };
        let next = row
            .chosen(self.selected.as_deref())
            .and_then(|now| row.choices.iter().position(|c| c.window == now.window))
            .and_then(|i| i.checked_add_signed(step))
            .and_then(|i| row.choices.get(i));
        if let Some(next) = next {
            self.selected = Some(next.window.clone());
        }
        next.is_some()
    }

    /// The window to focus on closing, when it is not the focused one already.
    pub fn choice(&self) -> Option<&Choice> {
        let row = self.rows[1].as_ref()?;
        let chosen = row.chosen(self.selected.as_deref())?;
        (chosen.window != row.choices[row.focused].window).then_some(chosen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use navigation::Arrow;

    fn monitor() -> Monitor {
        serde_json::from_value(serde_json::json!({
            "id": 1, "name": "test", "focused": true,
            "x": 640, "y": -2160, "width": 3840, "height": 2160,
            "scale": 1, "transform": 0,
            "activeWorkspace": {"name": "10"}, "specialWorkspace": {"name": "special:special"}
        }))
        .unwrap()
    }

    fn space(layout: &str) -> navigation::Space {
        serde_json::from_value(serde_json::json!({
            "name": "special:special", "monitor": "test", "windows": 3, "tiledLayout": layout
        }))
        .unwrap()
    }

    fn client(id: &str, x: i32, history: i32) -> Client {
        serde_json::from_value(serde_json::json!({
            "monitor": 1, "at": [x, -2079], "size": [3624, 2027], "address": format!("0x{id}"),
            "mapped": true, "hidden": false, "class": id, "title": "", "stableId": id,
            "focusHistoryID": history, "workspace": {"name": "special:special"}
        }))
        .unwrap()
    }

    #[test]
    fn a_workspace_that_scrolls_beyond_the_monitor_is_shown_window_by_window() {
        let clients = [
            client("c", 4492, 2),
            client("a", -2804, 1),
            client("b", 844, 0),
            client("d", 8140, 3),
        ];
        let row = Row::new(&space("scrolling"), &monitor(), &clients);
        assert!(row.scrolls());
        let ids: Vec<_> = row.choices.iter().map(|c| c.window.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c", "d"]);
        let hidden = |t: &&Tile| !t.on_monitor;
        let hidden: Vec<_> = row.tiles.iter().filter(hidden).map(|t| &t.window).collect();
        assert_eq!(hidden, ["d", "c"]);

        // Any other layout, and one that fits, stay one picture.
        for (space, clients) in [
            (space("dwindle"), &clients[..]),
            (space("scrolling"), &clients[2..3]),
        ] {
            let row = Row::new(&space, &monitor(), clients);
            assert_eq!(row.tiles.len(), 1);
            assert!(!row.scrolls());
        }
    }

    #[test]
    fn left_and_right_select_a_window_and_stop_at_the_ends() {
        let clients = [
            client("a", -2804, 1),
            client("b", 844, 0),
            client("c", 4492, 2),
        ];
        let row = Row::new(&space("scrolling"), &monitor(), &clients);
        let mut s = State {
            rows: [None, Some(row), None],
            ..Default::default()
        };
        assert!(s.choice().is_none());
        let by = |s: &State| {
            let row = s.rows[1].as_ref().unwrap();
            row.shift_to(s.selected.as_deref(), 3840.)
        };
        assert_eq!(by(&s), 0.);
        assert!(s.select(Arrow::Right));
        assert_eq!(s.choice().unwrap().address, "0xc");
        // From 3852, to end 12 before the right edge.
        assert_eq!(by(&s), 3840. - 12. - 3624. - 3852.);
        assert!(!s.select(Arrow::Right));
        assert!(s.select(Arrow::Left));
        assert!(s.choice().is_none(), "back at the focused window");
        assert!(s.select(Arrow::Left));
        assert!(!s.select(Arrow::Left));
        assert_eq!(by(&s), 12. + 3444.);
        assert_eq!(s.choice().unwrap().address, "0xa");
    }
}

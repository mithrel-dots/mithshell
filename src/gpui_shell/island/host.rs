use super::*;

impl LayerView for Island {
    // The panel animates on the non-keyboard layer during hover and closing.
    const THROTTLE_WHEN_INACTIVE: bool = false;
    // Retiring an island leaves a compositor fade snapshot over the next page.
    const RETAIN_NATIVE_LAYER: bool = true;

    fn layer_host(&mut self) -> &mut LayerHost<Self> {
        &mut self.layer
    }

    fn attach_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.column.is_some() {
            return self.attach_column(window, cx);
        }
        if self.tray_ui.read(cx).island_menu_retired(window, &[]) {
            self.tray_ui.update(cx, TrayUi::dismiss);
        }
        window.set_rem_size(self.layout.scaled(16.));
        let input = if self.locked.get() {
            vec![]
        } else {
            self.input_region()
        };
        window.set_input_region(Some(&input));
        self.frame_pending = false;
        self.volume_drag = None;
        if let Some(view) = &self.launcher {
            let visible = self.content.stage() == Stage::Search;
            view.update(cx, |view, cx| view.attach_island(window, visible, cx));
        } else if !self.locked.get()
            && matches!(self.content.stage(), Stage::Dashboard | Stage::Weather)
        {
            window.focus(&self.focus, cx);
        }
        self.subscriptions = vec![
            cx.observe_in(&self.model, window, |island, _, window, cx| {
                if window.is_visible() || island.osd.is_some() || island.circles.is_some() {
                    island.refresh(window, cx);
                }
            }),
            cx.observe_window_visibility(window, |island, _, window, cx| {
                island.sync_clock(window, cx);
                if window.is_visible() {
                    island.refresh(window, cx);
                    cx.notify();
                }
            }),
            cx.observe_in(&self.tray_ui, window, |island, _, window, cx| {
                if !island.tray_ui.read(cx).menu_open() && !window.is_window_hovered() {
                    island.hovered = false;
                }
                island.refresh(window, cx);
            }),
            cx.observe_window_bounds(window, |island, window, cx| {
                // GPUI echoes the configure size after these observers run.
                if window.viewport_size() != island.size {
                    cx.on_next_frame(window, |island, window, _| window.resize(island.size));
                }
            }),
        ];
        if let Some(circles) = &self.circles {
            self.subscriptions
                .push(cx.observe_in(circles, window, |island, _, window, cx| {
                    island.sync_layers(window, cx);
                }));
        }
        self.clock_task = None;
        self.sync_clock(window, cx);
        self.sync_layers(window, cx);
    }

    fn dismiss_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.launcher.is_some() {
            crate::gpui_shell::request_from_island(
                IpcCommand::Close {
                    monitor: MonitorTarget::Named(self.monitor.clone()),
                },
                cx,
            );
        } else {
            self.hovered = false;
            self.show(Page::Compact, window, cx);
        }
    }

    fn before_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.osd.is_some() {
            self.dismiss_osd(window, cx);
            return true;
        }
        if self.content.stage() == Stage::Weather
            && self.calendar_focus.contains_focused(window, cx)
        {
            window.focus(&self.focus, cx);
            return true;
        }
        if let Some(view) = self
            .launcher
            .as_ref()
            .filter(|view| view.read(cx).has_escape_step())
        {
            let view = view.clone();
            window.defer(cx, move |window, cx| {
                view.update(cx, |view, cx| view.before_escape(window, cx));
            });
            return true;
        }
        false
    }
}

impl Island {
    pub(super) fn sync_layers(&mut self, window: &Window, cx: &mut Context<Self>) {
        let menu_open = self.tray_ui.read(cx).menu_open();
        let role = if self.locked.get() {
            layers::Role::Resting
        } else if matches!(
            self.content.stage(),
            Stage::Dashboard | Stage::Weather | Stage::Search
        ) {
            layers::Role::Modal
        } else if self
            .content
            .header()
            .is_some_and(|header| !header.tray.is_empty())
        {
            if self.tray_ui.read(cx).menu_open_on(window) {
                layers::Role::GrabParent
            } else {
                layers::Role::MenuAnchor
            }
        } else if menu_open
            || self
                .circles
                .as_ref()
                .is_some_and(|host| host.read(cx).full_active(cx))
        {
            layers::Role::Raised
        } else {
            layers::Role::Resting
        };
        self.layer.request(role, self.size, window, cx);
        if let Some(circles) = &self.circles {
            let central = self.central_bounds();
            let usable = Bounds::new(point(px(0.), px(0.)), self.layout.output);
            circles.update(cx, |host, cx| {
                host.place(central, usable, self.layout.scale, cx);
                host.set_raised(self.layer.desired() != layers::Role::Resting, cx);
                host.set_hidden(self.content.stage() == Stage::Search, cx);
            });
        }
    }
}

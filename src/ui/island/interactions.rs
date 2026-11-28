//! Input wiring: gestures, motion controllers, keyboard capture, and the
//! widget callbacks that translate them into `IslandActions`.

use super::*;

use std::{rc::Rc, time::Duration};

use gtk::{GestureClick, gdk, glib};

use super::{IslandWindow, OverlayButtons, dominant_scroll_direction};

impl IslandWindow {
    fn dismiss_from_outside(self: &Rc<Self>) {
        if self.dismiss_full_circle() {
            return;
        }
        // Search can inherit a pinned Dashboard/Weather hover. Its pointer
        // setter deliberately does not change that pin, so clear it explicitly
        // before close() chooses the Compact destination, regardless of page.
        self.set_pointer_in_hover_region(false);
        self.island_hovered.set(false);
        self.close();
    }

    /// Exclusive layer focus on Hyprland routes pointer events outside the
    /// input region back to the exclusive native window, bypassing the Top
    /// catcher. Observe that native root too (including negative/out-of-window
    /// coordinates), without claiming clicks on content or popup controls.
    pub(super) fn connect_exclusive_outside_click(
        self: &Rc<Self>,
        root: &gtk::Widget,
        search: bool,
    ) {
        let click = GestureClick::new();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let started_outside = Rc::new(Cell::new(false));
        let weak = Rc::downgrade(self);
        let pressed_outside = started_outside.clone();
        click.connect_pressed(move |gesture, _, x, y| {
            let outside = weak
                .upgrade()
                .is_some_and(|island| island.exclusive_click_is_outside(gesture, x, y, search));
            pressed_outside.set(outside);
            if outside {
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
        });
        let weak = Rc::downgrade(self);
        click.connect_released(move |gesture, _, x, y| {
            if started_outside.replace(false)
                && let Some(island) = weak.upgrade()
                && island.exclusive_click_is_outside(gesture, x, y, search)
            {
                island.dismiss_from_outside();
            }
        });
        root.add_controller(click);
    }

    fn exclusive_click_is_outside(
        &self,
        gesture: &GestureClick,
        x: f64,
        y: f64,
        search: bool,
    ) -> bool {
        let active = if search {
            self.search_open.get()
                && self.launcher_presentation == crate::config::LauncherPresentation::Independent
        } else {
            matches!(
                self.current_view.get(),
                View::Dashboard | View::Weather | View::Search
            )
        };
        if !active {
            return false;
        }
        let Some(root) = gesture.widget() else {
            return false;
        };
        // A tray/search popover has its own native surface, but GTK can
        // propagate its controls through this root. Its content may extend
        // beyond the main input shape; only redirected main-surface events
        // are outside clicks, never events delivered to a native popup.
        if gesture.current_event().and_then(|event| event.surface())
            != root.native().and_then(|native| native.surface())
        {
            return false;
        }
        let fixed = if search {
            &self.search_fixed
        } else {
            &self.fixed
        };
        let Some(point) = root.compute_point(fixed, &gtk::graphene::Point::new(x as f32, y as f32))
        else {
            return false;
        };
        let region = if search {
            let geometry = self.search_geometry.get();
            gtk::cairo::Region::create_rectangle(&gtk::cairo::RectangleInt::new(
                (self.metrics.search_window_width - geometry.width.round() as i32) / 2,
                geometry.y.round() as i32,
                geometry.width.round() as i32,
                geometry.height.round() as i32,
            ))
        } else if self.circles.borrow().is_some() {
            self.circle_input_region()
        } else {
            self.island_input_region(self.geometry.get())
        };
        !region.contains_point(point.x().floor() as i32, point.y().floor() as i32)
    }

    pub(super) fn update_pointer_from_root(self: &Rc<Self>, x: f64, y: f64) {
        // The layer/root is intentionally much larger than the visible pill
        // (it also hosts the dashboard and overlay controls). Use the current
        // rendered pill bounds so that the broad transparent surface cannot
        // trigger hover from hundreds of pixels away. A small logical-pixel
        // slop keeps edge crossings stable while the pill animates.
        const HOVER_SLOP: f64 = 4.0;
        let rect_contains = |widget: &gtk::Widget| {
            widget.compute_bounds(&self.fixed).is_some_and(|bounds| {
                x >= f64::from(bounds.x()) - HOVER_SLOP
                    && x < f64::from(bounds.x() + bounds.width()) + HOVER_SLOP
                    && y >= f64::from(bounds.y()) - HOVER_SLOP
                    && y < f64::from(bounds.y() + bounds.height()) + HOVER_SLOP
            })
        };
        let pill = match self.current_view.get() {
            View::Compact | View::Dashboard | View::Weather => {
                Some(self.compact.clone().upcast::<gtk::Widget>())
            }
            View::Media => Some(self.media.clone().upcast::<gtk::Widget>()),
            _ => None,
        };
        let pill_inside = pill.as_ref().is_some_and(&rect_contains);
        let panel_inside = self.current_view.get() == View::Compact
            && self.island_hovered.get()
            && rect_contains(&self.dashboard.clone().upcast::<gtk::Widget>());
        let dashboard_panel_inside =
            matches!(self.current_view.get(), View::Dashboard | View::Weather)
                && rect_contains(&self.dashboard.clone().upcast::<gtk::Widget>());
        // Invisible hover bridge immediately above the resting pill prevents
        // the pointer from losing the island during its downward translation.
        let bridge_inside = if self.current_view.get() == View::Compact && self.island_hovered.get()
        {
            self.compact
                .compute_bounds(&self.fixed)
                .is_some_and(|bounds| {
                    let lift = f64::from(self.metrics.spacing(20));
                    x >= f64::from(bounds.x())
                        && x < f64::from(bounds.x() + bounds.width())
                        && y >= f64::from(bounds.y()) - lift
                        && y < f64::from(bounds.y())
                })
        } else {
            false
        };
        let inside = pill_inside || panel_inside || dashboard_panel_inside || bridge_inside;
        self.set_pointer_in_hover_region(inside);
        if let Some(circles) = self.circles.borrow().as_ref() {
            circles.update_pointer(x, y);
        }
    }

    #[cfg(test)]
    pub(crate) fn test_emit_dismiss_click(&self) {
        if let Some(click) = self.dismiss_click.borrow().as_ref() {
            click.emit_by_name::<()>("pressed", &[&1_i32, &0.0_f64, &0.0_f64]);
            click.emit_by_name::<()>("released", &[&1_i32, &0.0_f64, &0.0_f64]);
        }
    }

    pub(super) fn connect_interactions(
        self: &Rc<Self>,
        buttons: OverlayButtons<'_>,
        _dismiss_area: &gtk::Box,
    ) {
        self.connect_exclusive_outside_click(self.window.upcast_ref(), false);
        self.connect_exclusive_outside_click(self.search_window.upcast_ref(), true);
        let OverlayButtons {
            mute_button,
            search_back_button,
            search_reload_button,
        } = buttons;
        for pill in [&self.compact, self.media.upcast_ref()] {
            let click = GestureClick::new();
            click.set_button(gdk::BUTTON_PRIMARY);
            let weak = Rc::downgrade(self);
            click.connect_released(move |_, _, _, _| {
                if let Some(island) = weak.upgrade() {
                    island.toggle();
                }
            });
            pill.add_controller(click);
        }

        // The layer input region is authoritative at the compositor boundary.
        // Keep a root fallback only for a press whose GTK pick is exactly the
        // pill background.  Never claim a descendant button/control: those
        // must continue through their normal gesture path.
        let central_click = GestureClick::new();
        central_click.set_button(gdk::BUTTON_PRIMARY);
        central_click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        central_click.connect_released(move |gesture, _, x, y| {
            let Some(island) = weak.upgrade() else {
                return;
            };
            let central = island.central_circle_rect();
            let in_central = x >= central.x
                && x < central.x + central.width
                && y >= central.y
                && y < central.y + central.height;
            let picked_pill = [
                island.compact.clone().upcast::<gtk::Widget>(),
                island.media.clone().upcast::<gtk::Widget>(),
            ]
            .into_iter()
            .find_map(|pill| {
                let mut local_x = x;
                let mut local_y = y;
                let mut current = pill.clone();
                while current != island.fixed.clone().upcast::<gtk::Widget>() {
                    #[allow(deprecated)]
                    let allocation = current.allocation();
                    local_x -= f64::from(allocation.x());
                    local_y -= f64::from(allocation.y());
                    current = current.parent()?;
                }
                if local_x < 0.0
                    || local_y < 0.0
                    || local_x >= f64::from(pill.width())
                    || local_y >= f64::from(pill.height())
                {
                    return None;
                }
                let picked = pill.pick(local_x, local_y, gtk::PickFlags::DEFAULT)?;
                let mut current = picked;
                let mut descendant_has_click = false;
                loop {
                    if current != pill {
                        let controllers = current.observe_controllers();
                        descendant_has_click = (0..controllers.n_items()).any(|index| {
                            controllers
                                .item(index)
                                .is_some_and(|controller| controller.is::<GestureClick>())
                        });
                        if descendant_has_click {
                            break;
                        }
                    }
                    if current == pill {
                        break;
                    }
                    current = current.parent()?;
                }
                Some(current == pill && !descendant_has_click)
            })
            .unwrap_or(in_central);
            if picked_pill
                && matches!(island.current_view.get(), View::Compact | View::Media)
                && in_central
            {
                island.toggle();
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
        });
        self.fixed.add_controller(central_click);

        // Observe motion in capture phase on the actual GTK root. The old
        // transparent sibling could win picking over the pill and report
        // enter/leave for stale geometry. Root coordinates remain stable while
        // the pill grows and this controller never becomes the target.
        let surface_motion = gtk::EventControllerMotion::new();
        surface_motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        surface_motion.connect_enter(move |_, x, y| {
            if let Some(island) = weak.upgrade() {
                island.update_pointer_from_root(x, y);
            }
        });
        let weak = Rc::downgrade(self);
        surface_motion.connect_motion(move |_, x, y| {
            if let Some(island) = weak.upgrade() {
                island.update_pointer_from_root(x, y);
            }
        });
        let weak = Rc::downgrade(self);
        surface_motion.connect_leave(move |_| {
            if let Some(island) = weak.upgrade() {
                island.set_pointer_in_hover_region(false);
                if let Some(circles) = island.circles.borrow().as_ref() {
                    circles.clear_pointer();
                }
            }
        });
        self.fixed.add_controller(surface_motion);

        let mut notification_views = vec![self.notification.clone()];
        if let Some(overlay) = &self.pill_overlay {
            notification_views.push(overlay.root.clone());
        }
        for notification in notification_views {
            let click = GestureClick::new();
            click.set_button(0);
            let weak = Rc::downgrade(self);
            click.connect_released(move |gesture, _, _, _| {
                let Some(island) = weak.upgrade() else {
                    return;
                };
                match gesture.current_button() {
                    gdk::BUTTON_PRIMARY => island.activate_current_notification(),
                    gdk::BUTTON_SECONDARY => island.dismiss_current_notification(),
                    _ => {}
                }
            });
            notification.add_controller(click);
        }

        let weak = Rc::downgrade(self);
        search_back_button.connect_clicked(move |_| {
            if let Some(island) = weak.upgrade() {
                island.search_back();
            }
        });

        for (tab, weather) in [(&self.dashboard_tab, false), (&self.weather_tab, true)] {
            let weak = Rc::downgrade(self);
            tab.connect_toggled(move |tab| {
                if let Some(island) = weak.upgrade()
                    && tab.is_active()
                    && !island.updating_view_switch.get()
                {
                    if weather {
                        island.open_weather();
                    } else {
                        island.open();
                    }
                }
            });
            let keys = gtk::EventControllerKey::new();
            let weak = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, key, _, _| {
                let target_weather = match key {
                    gdk::Key::Left | gdk::Key::Right => !weather,
                    gdk::Key::Home => false,
                    gdk::Key::End => true,
                    _ => return glib::Propagation::Proceed,
                };
                if let Some(island) = weak.upgrade() {
                    let target = if target_weather {
                        &island.weather_tab
                    } else {
                        &island.dashboard_tab
                    };
                    target.set_active(true);
                    target.grab_focus();
                }
                glib::Propagation::Stop
            });
            tab.add_controller(keys);
        }

        let weak = Rc::downgrade(self);
        mute_button.connect_clicked(move |_| {
            if let Some(island) = weak.upgrade() {
                // A later mute gesture supersedes any slider value still in
                // the debounce window. Otherwise that older value could run
                // afterward and unmute audio on the worker queue.
                island
                    .volume_generation
                    .set(island.volume_generation.get().wrapping_add(1));
                (island.actions.toggle_mute)();
            }
        });

        let weak = Rc::downgrade(self);
        search_reload_button.connect_clicked(move |_| {
            if let Some(island) = weak.upgrade() {
                island.search_status.set_label("RELOADING TARRAGON");
                (island.actions.tarragon_reload)();
            }
        });

        let weak = Rc::downgrade(self);
        self.search_plugin_toggle.connect_toggled(move |button| {
            if let Some(island) = weak.upgrade() {
                island.search_selection.set(None);
                if button.is_active() {
                    island.search_stack.set_visible_child_name("plugins");
                    // Rendering is skipped while the pane is hidden, so build
                    // it now that it is about to be shown.
                    island.render_plugin_list();
                    island.show_plugin_summary();
                    (island.actions.tarragon_status)();
                } else {
                    island.search_stack.set_visible_child_name("results");
                    let snapshot = island.search_snapshot.borrow().clone();
                    if let Some(snapshot) = snapshot {
                        island.update_tarragon_results(&snapshot);
                    } else {
                        island.search_status.set_label("READY  //  TYPE TO SEARCH");
                    }
                    island.search_entry.grab_focus();
                }
            }
        });

        // Invalidate the previous submission synchronously, even if the text
        // changes back before GTK's delayed `search-changed` signal would fire.
        // `schedule_search` owns the throttle for outgoing queries.
        let weak = Rc::downgrade(self);
        self.search_entry.connect_changed(move |entry| {
            if let Some(island) = weak.upgrade() {
                if !island.search_history_recalling.get() {
                    island.search_history.borrow_mut().reset_navigation();
                }
                island.schedule_search(entry.text().to_string());
            }
        });

        let weak = Rc::downgrade(self);
        self.search_entry.connect_activate(move |_| {
            if let Some(island) = weak.upgrade() {
                let index = island
                    .search_results
                    .selected_row()
                    .map_or(0, |row| row.index());
                island.activate_search_result(index);
            }
        });

        let weak = Rc::downgrade(self);
        self.search_results.connect_row_activated(move |_, row| {
            if let Some(island) = weak.upgrade() {
                island.activate_search_result(row.index());
            }
        });

        let weak = Rc::downgrade(self);
        self.search_results.connect_row_selected(move |_, row| {
            if let (Some(island), Some(row)) = (weak.upgrade(), row) {
                island.update_search_preview(row.index());
            }
        });

        let search_keys = gtk::EventControllerKey::new();
        search_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        search_keys.connect_key_pressed(move |_, key, _, modifiers| {
            let Some(island) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if island.launcher_presentation == crate::config::LauncherPresentation::Integrated
                && island.current_view.get() != View::Search
            {
                return glib::Propagation::Proceed;
            }
            let results_active = island.search_open.get()
                && island.search_stack.visible_child_name().as_deref() == Some("results");
            // t0: capture the moment a text-mutating key arrives, before the
            // entry's own search-delay and the debounce timer run.
            if island.search_open.get()
                && (key.to_unicode().is_some()
                    || matches!(key, gdk::Key::BackSpace | gdk::Key::Delete))
            {
                crate::latency::mark_keystroke();
            }
            match key {
                gdk::Key::Left
                    if results_active && modifiers.contains(gdk::ModifierType::ALT_MASK) =>
                {
                    island.search_back();
                    glib::Propagation::Stop
                }
                gdk::Key::Escape => {
                    if !island.search_back() {
                        island.close();
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::Return | gdk::Key::KP_Enter
                    if results_active && modifiers.contains(gdk::ModifierType::SHIFT_MASK) =>
                {
                    let index = island
                        .search_results
                        .selected_row()
                        .map_or(0, |row| row.index());
                    if let Some(row) = island.search_results.row_at_index(index) {
                        island.open_search_actions(index, &row);
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::Up | gdk::Key::Down
                    if results_active && modifiers.contains(gdk::ModifierType::ALT_MASK) =>
                {
                    island.recall_search_query(key == gdk::Key::Up);
                    glib::Propagation::Stop
                }
                gdk::Key::Down if results_active => {
                    island.move_search_selection(1);
                    glib::Propagation::Stop
                }
                gdk::Key::Up if results_active => {
                    island.move_search_selection(-1);
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        if self.launcher_presentation == crate::config::LauncherPresentation::Integrated {
            // The main layer is the keyboard host while the launcher replaces
            // the island; the separate search window is not mapped in this
            // mode. Capture-phase routing preserves entry typing while giving
            // Escape/navigation/actions a single owner.
            self.window.add_controller(search_keys);
        } else {
            self.search_window.add_controller(search_keys);
        }

        let overlay_keys = gtk::EventControllerKey::new();
        overlay_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        overlay_keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(island) = weak.upgrade()
            {
                if !island.search_back() {
                    island.close();
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        self.window.add_controller(overlay_keys);

        // t5: the frame carrying the updated results reached the compositor.
        // Only wired when tracing is on, so normal runs pay nothing.
        if crate::latency::enabled() {
            self.search_window.connect_realize(|window| {
                if let Some(clock) = window.frame_clock() {
                    clock.connect_after_paint(|_| crate::latency::mark_paint());
                }
            });
        }

        for workspaces in [&self.compact_workspaces, &self.media_workspaces] {
            let scroll = gtk::EventControllerScroll::new(
                gtk::EventControllerScrollFlags::BOTH_AXES
                    | gtk::EventControllerScrollFlags::DISCRETE,
            );
            let weak = Rc::downgrade(self);
            scroll.connect_scroll(move |_, dx, dy| {
                if let Some(island) = weak.upgrade() {
                    island.scroll_workspace(dx, dy);
                }
                glib::Propagation::Stop
            });
            workspaces.add_controller(scroll);
        }

        let media_scroll = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::BOTH_AXES | gtk::EventControllerScrollFlags::DISCRETE,
        );
        let weak = Rc::downgrade(self);
        media_scroll.connect_scroll(move |_, dx, dy| {
            if let Some(island) = weak.upgrade() {
                island.scroll_volume(dx, dy);
            }
            glib::Propagation::Stop
        });
        self.media_center.add_controller(media_scroll);

        let weak = Rc::downgrade(self);
        self.surface
            .hadjustment()
            .connect_value_changed(move |adjustment| {
                if let Some(island) = weak.upgrade() {
                    let target = f64::from(
                        (island.metrics.window_width - island.geometry.get().width.round() as i32)
                            / 2,
                    );
                    if (adjustment.value() - target).abs() > f64::EPSILON {
                        adjustment.set_value(target);
                    }
                }
            });
        self.surface
            .vadjustment()
            .connect_value_changed(|adjustment| {
                if adjustment.value().abs() > f64::EPSILON {
                    adjustment.set_value(0.0);
                }
            });

        let dismiss_click = GestureClick::new();
        let trace_press = super::window::trace_catcher();
        dismiss_click.connect_pressed(move |_, _, x, y| {
            if trace_press {
                log::info!("dismiss catcher GTK press received x={x:.1} y={y:.1}");
            }
        });
        let weak = Rc::downgrade(self);
        dismiss_click.connect_released(move |_, _, _, _| {
            if super::window::trace_catcher() {
                log::info!("dismiss catcher GTK release received");
            }
            if let Some(island) = weak.upgrade() {
                island.dismiss_from_outside();
            }
        });
        // Listen at the window root.  The full-size child remains pickable for
        // the mapped surface, while the root capture phase is reliable when a
        // layer-shell backend has a stale child pick region during the first
        // mapped allocation. A GTK event controller can only belong to one
        // widget, so do not attach this instance to both widgets.
        dismiss_click.set_propagation_phase(gtk::PropagationPhase::Capture);
        self.dismiss_window.add_controller(dismiss_click.clone());
        *self.dismiss_click.borrow_mut() = Some(dismiss_click);

        if super::window::trace_catcher() {
            let motion = gtk::EventControllerMotion::new();
            motion.connect_enter(|_, x, y| {
                log::info!("dismiss catcher GTK enter received x={x:.1} y={y:.1}");
            });
            motion.connect_leave(|_| log::info!("dismiss catcher GTK leave received"));
            self.dismiss_window.add_controller(motion);
        }

        let header_click = GestureClick::new();
        header_click.set_propagation_phase(gtk::PropagationPhase::Bubble);
        let weak = Rc::downgrade(self);
        header_click.connect_released(move |gesture, _, _, y| {
            if gesture.current_button() == 1
                && let Some(island) = weak.upgrade()
                && y <= f64::from(island.metrics.dashboard_header_height)
            {
                island.close();
            }
        });
        self.dashboard.add_controller(header_click);

        let weather_header_click = GestureClick::new();
        weather_header_click.set_propagation_phase(gtk::PropagationPhase::Bubble);
        let weak = Rc::downgrade(self);
        weather_header_click.connect_released(move |gesture, _, _, y| {
            if gesture.current_button() == 1
                && y <= f64::from(
                    weak.upgrade()
                        .map_or(78, |island| island.metrics.spacing(78)),
                )
                && let Some(island) = weak.upgrade()
            {
                island.close();
            }
        });
        self.weather.add_controller(weather_header_click);

        let clear_notifications = self.actions.notification_clear_all.clone();
        self.notification_clear_button
            .connect_clicked(move |_| clear_notifications());

        let weak = Rc::downgrade(self);
        self.notification_inhibit_button
            .connect_toggled(move |button| {
                if let Some(island) = weak.upgrade()
                    && !island.updating_notification_inhibit.get()
                {
                    (island.actions.notification_inhibit)(button.is_active());
                }
            });

        let weak = Rc::downgrade(self);
        self.volume_scale.connect_value_changed(move |scale| {
            if let Some(island) = weak.upgrade()
                && !island.updating_controls.get()
            {
                let value = scale.value().round().clamp(0.0, 100.0) as u8;
                island.volume_value.set_label(&format!("{value}%"));
                let generation = island.volume_generation.get().wrapping_add(1);
                island.volume_generation.set(generation);
                let weak = Rc::downgrade(&island);
                glib::timeout_add_local_once(Duration::from_millis(70), move || {
                    if let Some(island) = weak.upgrade()
                        && island.volume_generation.get() == generation
                    {
                        (island.actions.set_volume)(value);
                    }
                });
            }
        });
    }

    fn scroll_workspace(&self, dx: f64, dy: f64) {
        let direction = dominant_scroll_direction(dx, dy);
        let Some(active) = self
            .latest_hyprland
            .borrow()
            .monitor(&self.monitor_name)
            .map(|monitor| monitor.active_workspace.id)
        else {
            return;
        };
        let target = if direction > 0 {
            active.saturating_add(1)
        } else if direction < 0 {
            (active - 1).max(1)
        } else {
            active
        };
        if target != active {
            (self.actions.switch_workspace)(&self.monitor_name, target);
        }
    }

    fn scroll_volume(&self, dx: f64, dy: f64) {
        let direction = dominant_scroll_direction(dx, dy);
        if direction == 0 || !self.volume_scale.is_sensitive() {
            return;
        }
        let delta = if direction > 0 { -5.0 } else { 5.0 };
        self.volume_scale
            .set_value((self.volume_scale.value() + delta).clamp(0.0, 100.0));
    }
}

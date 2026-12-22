use rune::{El, FieldMenuRequest, KeyEvent, PointerEvent, Spring, TextEdit, Tx};

use super::*;
use crate::rune_shell::{
    layers::{Layered, Role},
    ui::{Frame as Turn, State, View},
};

impl View for Island {
    const OBSERVES_MODEL: bool = true;

    fn attached(&mut self, me: &Me<Self>) {
        self.me = Some(me.clone());
        self.host.attach(me);
        self.tray_ui.borrow_mut().attach(me);
        if self.column.is_none() {
            self.circles =
                Circles::new(&self.output, &self.monitor, &self.tray_ui, &self.config, me);
        }
        self.refresh();
        self.sync_clock();
        self.sync_layers();
        // An island opened before its first frame still fades from the pill's rim.
        let default = self.pill_border_default();
        self.pill_border
            .step(geometry::face_style(self.content.stage()), default);
    }

    fn view(&self, me: &Me<Self>, edit: &TextEdit, cx: &mut rune::Cx<State>) -> El {
        // Nothing of the desktop's stays readable or reachable while the session is locked.
        if locked() {
            return rune::el();
        }
        if let Some(column) = &self.column {
            return self.column_view(me, column);
        }
        let mut root = rune::el()
            .w_full()
            .h_full()
            // A fill lands with the text color on it, which has no spring.
            .motion(Spring::NONE)
            .children(kit::input(&self.input_region()))
            .on_pointer_move_local(me.on_with(|island, event: PointerEvent, tx| {
                if !island.set_pointer(Some((event.x, event.y))) {
                    tx.live_only();
                }
            }))
            .on_hover_change(me.on_with(|island, inside: bool, _| {
                if !inside {
                    island.set_pointer(None);
                }
            }));
        if let Some(previous) = self.outgoing.as_ref().filter(|_| self.sample.outgoing > 0.) {
            root = root.child(self.page(me, previous, true, edit, cx));
        }
        root.child(self.page(me, &self.content, false, edit, cx))
    }

    fn poll(&mut self, tx: &mut Tx) -> Turn {
        if std::mem::take(&mut self.blur) {
            tx.blur();
        }
        if let Some(column) = &mut self.column {
            return column.poll(Instant::now());
        }
        let mut turn = match &self.launcher {
            Some(view) if self.content.stage() == Stage::Search => view.borrow_mut().poll(tx),
            _ => Turn::Idle,
        };
        if let Some((start, animation)) = &self.animation {
            let elapsed = start.elapsed();
            if elapsed >= animation.duration {
                self.finish_animation();
                // The last frame can uncover the pointer, which starts the next animation.
                turn = if self.animation.is_some() {
                    Turn::Moving
                } else {
                    Turn::Changed
                };
            } else {
                self.sample = animation.sample(elapsed);
                self.apply_frame();
                turn = Turn::Moving;
                if let Some(rows) = self.rows.get() {
                    let read = self.me().on_with(move |island, rect: Option<[f32; 4]>, _| {
                        if let Some([_, _, _, height]) = rect {
                            island.measured(rows, height);
                        }
                    });
                    tx.read_layout("natural", read);
                }
            }
        }
        let stage = self.content.stage();
        if !stage.persistent() {
            self.pill_border = Default::default();
        } else {
            let default = self.pill_border_default();
            if self.pill_border.step(geometry::face_style(stage), default) {
                turn = Turn::Moving;
            }
        }
        if self.decorative_motion()
            && !locked()
            && let Some(header) = self.content.header()
        {
            let wave =
                self.config.battery.wave && header.battery.is_some_and(|p| (1..100).contains(&p));
            let reveal = header.levels.is_some()
                && self.spectrum.amount(Instant::now()) != f32::from(self.spectrum.target);
            if reveal {
                turn = Turn::Moving;
            } else if wave && turn != Turn::Moving {
                // Only the wave repaints, without rebuilding the view.
                self.wave_frame.bump();
                tx.wake_after(Duration::ZERO);
            }
        }
        turn
    }

    fn key_edit(&mut self, event: &KeyEvent, edit: &mut TextEdit, tx: &mut Tx) -> bool {
        match &self.launcher {
            Some(view) if self.content.stage() == Stage::Search => {
                view.borrow_mut().key_edit(event, edit, tx)
            }
            _ => false,
        }
    }

    fn field_menu(&mut self, request: FieldMenuRequest, tx: &mut Tx) {
        match &self.launcher {
            Some(view) => view.borrow_mut().field_menu(request, tx),
            None => tx.resolve_field_menu(None),
        }
    }

    fn origin(&self) -> (f32, f32) {
        if self.column.is_some() {
            return (0., column::margin(&self.layout));
        }
        let x = (self.layout.output.width - self.size.width) / 2.;
        (x, self.layout.layer_top())
    }

    fn model_changed(&mut self, _: &mut Tx) -> bool {
        self.refresh()
    }
}

impl Layered for Island {
    fn dismiss(&mut self, escape: bool, tx: &mut Tx) {
        if escape {
            if self.osd.is_some() {
                return self.dismiss_osd();
            }
            if self.content.stage() == Stage::Weather && tx.focus_within(calendar::KEY) {
                return tx.blur();
            }
            if let Some(view) = &self.launcher
                && view.borrow_mut().before_escape(tx)
            {
                return;
            }
        }
        if self.launcher.is_some() {
            crate::rune_shell::request_from_island(IpcCommand::Close {
                monitor: MonitorTarget::Named(self.monitor.clone()),
            });
        } else {
            self.hovered = false;
            self.show(Page::Compact);
        }
    }
}

impl Island {
    /// The output, its size and the root font size, for the tray menus of this output.
    pub(in crate::rune_shell) fn screen(&self) -> (&rune::DisplayId, Size, f32) {
        (&self.output.id, self.layout.output, self.rem())
    }

    /// A tray menu opened or closed.
    pub(in crate::rune_shell) fn tray_changed(&mut self) {
        let closed = !self.tray_ui.borrow().menu_open();
        self.uncovered = closed.then(|| {
            self.me().after(Duration::from_millis(150), |island, _| {
                island.uncovered = None;
                island.hovered &= island.pointer.is_some();
                island.refresh();
            })
        });
        self.refresh();
    }

    pub(super) fn sync_layers(&mut self) {
        // A tray menu is on Overlay already. Raising the island for it would cover the menu.
        let raised = self.circles.as_ref().is_some_and(Circles::full_active);
        let stage = self.content.stage();
        let role = if self.column.is_some() || locked() {
            Role::Resting
        } else if matches!(stage, Stage::Dashboard | Stage::Weather | Stage::Search) {
            Role::Modal
        } else if raised {
            Role::Raised
        } else {
            Role::Resting
        };
        self.host.request(role);
        let central = self.central_bounds();
        if let Some(circles) = &mut self.circles {
            circles.place(central, self.layout.output, self.layout.scale);
            circles.set_raised(self.host.role() != Role::Resting);
            circles.set_hidden(stage == Stage::Search);
        }
    }
}

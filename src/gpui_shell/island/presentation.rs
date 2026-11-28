use super::geometry::{PANEL_STYLE, PILL_STYLE, face_style, styled_radius};
use super::*;

fn positioned(bounds: Bounds<Pixels>) -> Div {
    div()
        .absolute()
        .left(bounds.origin.x)
        .top(bounds.origin.y)
        .w(bounds.size.width)
        .h(bounds.size.height)
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct OsdFace {
    label: &'static str,
    icon: Icon,
    value: u8,
    colors: Colors,
}

impl OsdFace {
    pub(super) fn new(state: &OsdState, colors: Colors) -> Self {
        let (label, icon) = match state.kind {
            OsdKind::Volume if state.muted => ("Muted", Icon::VolumeMuted),
            OsdKind::Volume if state.value == 0 => ("Volume", Icon::VolumeLow),
            OsdKind::Volume if state.value < 50 => ("Volume", Icon::VolumeMedium),
            OsdKind::Volume => ("Volume", Icon::VolumeHigh),
            OsdKind::Brightness => ("Brightness", Icon::Brightness),
            OsdKind::Workspace => ("Workspace", Icon::Workspace),
        };
        Self {
            label,
            icon,
            value: state.value,
            colors,
        }
    }

    fn row(self, icon_size: Pixels, cx: &mut App) -> Div {
        div()
            .size_full()
            .flex()
            .items_center()
            .gap(rems(0.625))
            .px_4()
            .text_color(self.colors.text)
            .font_family("monospace")
            .text_size(rems(0.8))
            .map(|s| styles::apply(cx, "box.island-surface box.osd-content", s))
            .child(styles::chrome(
                cx,
                self.icon,
                "box.island-surface box.osd-content",
                ".osd-icon",
                icon_size,
                self.colors.primary,
            ))
            .child(styles::apply(
                cx,
                "box.island-surface box.osd-content label.osd-title",
                div().child(self.label),
            ))
            .child(div().flex_1().child(meter(
                f32::from(self.value) / 100.,
                self.colors,
                cx,
                "box.island-surface box.osd-content progressbar.osd-progress",
                "progress",
            )))
            .child(
                div()
                    .text_color(self.colors.primary)
                    .font_weight(FontWeight::BOLD)
                    .map(|s| {
                        styles::apply(cx, "box.island-surface box.osd-content label.osd-value", s)
                    })
                    .child(self.value.to_string()),
            )
    }
}

impl Render for OsdFace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let extent = window.viewport_size();
        let limit = extent.height.min(extent.width) / 2.;
        let radius = styled_radius(cx, face_style(Stage::Osd), window.rem_size())
            .unwrap_or(limit)
            .min(limit);
        div()
            .overflow_hidden()
            .bg(self.colors.surface)
            .border_1()
            .border_color(self.colors.outline)
            .size_full()
            .map(|s| styles::apply(cx, "box.island-surface", s))
            .rounded(radius)
            .child(self.row(window.rem_size(), cx))
    }
}

impl Island {
    fn osd_row(&self, face: OsdFace, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id("dismiss-osd")
            .size_full()
            .role(Role::Button)
            .aria_label(format!("{}: {}. Dismiss", face.label, face.value))
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| this.dismiss_osd(window, cx)))
            .child(face.row(self.layout.scaled(16.), cx))
    }

    fn paint_page(
        &self,
        content: &Content,
        outgoing: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let frame = self.layout.feedback_frame(self.sample.frame, content);
        let stage = content.stage();
        let (header, panel) = self.layout.parts(frame, self.size);
        let opacity = if outgoing {
            self.sample.outgoing
        } else {
            self.sample.incoming
        };
        let mut root = div()
            .id(if outgoing { "outgoing" } else { "current" })
            .absolute()
            .inset_0();
        // Panel-to-panel transitions keep one viewport and one set of shared rows.
        let both_panels = self.content.stage().panel()
            && self
                .outgoing
                .as_ref()
                .is_some_and(|page| page.stage().panel());
        if stage.panel() && !(both_panels && outgoing) {
            let mut viewport = styles::apply(
                cx,
                PANEL_STYLE,
                positioned(panel)
                    .overflow_hidden()
                    .border_b_2()
                    .border_x_2()
                    .border_color(self.colors.primary.opacity(0.35))
                    .bg(self.colors.surface),
            )
            .rounded_t(frame.panel_top_radius)
            .rounded_b(frame.panel_bottom_radius);
            // shortcut: GPUI clips children to a rectangle; inscribe it inside the curve
            // until GPUI supports rounded child masks.
            let radius = frame.panel_top_radius.max(frame.panel_bottom_radius);
            let gutter = self
                .layout
                .scaled(12.)
                .max((radius * (1. - std::f32::consts::FRAC_1_SQRT_2)).ceil());
            let edge_clip = |radius: Pixels| {
                let r = f32::from(radius);
                let run = f32::from((radius - gutter).max(px(0.)));
                px((r - (r * r - run * run).sqrt()).ceil())
            };
            let top_clip = edge_clip(frame.panel_top_radius);
            let bottom_clip = edge_clip(frame.panel_bottom_radius);
            let border = &viewport.style().border_widths;
            let border_width = [border.left, border.right]
                .into_iter()
                .flatten()
                .map(|width| width.to_pixels(window.rem_size()))
                .sum::<Pixels>();
            let inset = gutter * 2. + border_width;
            let hardware_width = (panel.size.width - inset).max(px(1.));
            let tabs_progress = if both_panels {
                self.sample.tabs
            } else {
                f32::from(stage.tabs())
            };
            let tab_space = window.rem_size() * 3.;
            let mut body = div().flex().flex_col();
            if tabs_progress > 0.
                && let Some(tab_header) = content.header()
            {
                let tab = if stage == Stage::Weather {
                    Tab::Weather
                } else {
                    Tab::Dashboard
                };
                body = body.child(
                    div()
                        .h(tab_space * tabs_progress)
                        .w(hardware_width)
                        .flex_none()
                        .overflow_hidden()
                        .opacity(tabs_progress)
                        .child(self.tabs(tab, tab_header, cx).h(window.rem_size() * 2.5)),
                );
            }
            let hardware = match content {
                Content::Peek(_, data) => Some(data),
                Content::Dashboard(_, details) => Some(&details.hardware),
                _ => None,
            };
            if let Some(data) = hardware {
                body = body.child(
                    self.hardware(data, hardware_width, cx)
                        .id("shared-hardware"),
                );
            }
            match content {
                Content::Dashboard(_, details) => {
                    body = body.child(
                        self.dashboard(details, cx)
                            .mt_2()
                            .opacity(self.sample.dashboard),
                    );
                }
                Content::Peek(..) if both_panels => {
                    if let Some(Content::Dashboard(_, details)) = self.outgoing.as_ref() {
                        body = body.child(
                            div().relative().h(px(0.)).child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .w_full()
                                    .pt_2()
                                    .opacity(self.sample.dashboard)
                                    .child(self.dashboard(details, cx))
                                    .child(div().absolute().inset_0().occlude()),
                            ),
                        );
                    }
                }
                Content::Weather(_, forecast, unavailable) => {
                    body = body.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .opacity(opacity)
                            .child(self.forecast(forecast.as_ref(), *unavailable))
                            .children(self.calendar(cx)),
                    );
                }
                _ => {}
            }
            let height_correction = tab_space * (f32::from(stage.tabs()) - tabs_progress);
            // The viewport clips height; all rows use its live inner width.
            let natural = div()
                .w(hardware_width)
                .flex_none()
                .pt((self.layout.scaled(28.) - top_clip).max(px(0.)))
                .child(body);
            let observed = self.panel_height;
            let output = self.layout.output;
            let this = cx.weak_entity();
            let scroll = div()
                .on_children_prepainted(move |children, window, cx| {
                    if !outgoing && let Some(child) = children.first() {
                        let height =
                            (child.size.height + height_correction).ceil() + top_clip + gutter;
                        if observed != Some((stage, height)) && height > px(0.) {
                            let this = this.clone();
                            window.defer(cx, move |window, cx| {
                                let _ = this.update(cx, |island, cx| {
                                    if island.content.stage() == stage
                                        && island.layout.output == output
                                        && island.layer.window.get().window_id()
                                            == window.window_handle().window_id()
                                        && island.panel_height != Some((stage, height))
                                    {
                                        island.panel_height = Some((stage, height));
                                        if island.retarget(stage, window, cx) {
                                            cx.notify();
                                        }
                                    }
                                });
                            });
                        }
                    }
                })
                .id("panel-scroll")
                .size_full()
                .overflow_y_scroll()
                .overflow_x_hidden()
                .child(natural);
            root = root.child(
                viewport
                    .when(
                        !(both_panels || stage == Stage::Dashboard && self.persistent_header())
                            && opacity < 1.,
                        |s| s.opacity(opacity),
                    )
                    .child(
                        div()
                            .size_full()
                            .px(gutter)
                            .pt(top_clip)
                            .pb(bottom_clip)
                            .child(scroll),
                    ),
            );
        }
        if let Some(data) = content.header() {
            let persistent = self.persistent_header() && stage.persistent();
            if !outgoing || !persistent {
                let pill = face_style(stage);
                let closing_panel = matches!(stage, Stage::Idle | Stage::Media)
                    && self
                        .outgoing
                        .as_ref()
                        .is_some_and(|page| page.stage().panel());
                let contents = self.header(data, self.tab.is_some(), cx);
                let contents = if stage == Stage::Media {
                    let target = self.layout.target(content, None);
                    div().size_full().flex().justify_center().child(
                        div()
                            .w(header.size.width.min(target.width))
                            .h_full()
                            .child(contents),
                    )
                } else {
                    div().size_full().child(contents)
                };
                let face = positioned(header)
                    .overflow_hidden()
                    .border_2()
                    .border_color(if self.sample.date > 0. {
                        self.colors.primary.opacity(0.42)
                    } else {
                        self.colors.outline
                    })
                    .bg(self.colors.surface)
                    .map(|s| styles::apply(cx, "box.island-surface", s))
                    .map(|s| {
                        if !outgoing && stage.persistent() {
                            styles::paint_pill_border(
                                cx,
                                window,
                                pill,
                                s,
                                &mut self.pill_border.borrow_mut(),
                                // Closing retains a dashboard-sized buffer behind the pill.
                                !closing_panel,
                            )
                        } else {
                            styles::apply(cx, pill, s).hover(|s| {
                                styles::apply(cx, &format!("{pill}:hover"), s).rounded(frame.radius)
                            })
                        }
                    })
                    .rounded(frame.radius)
                    .when(!persistent && opacity < 1., |s| s.opacity(opacity))
                    .when_some(
                        data.battery.filter(|p| *p > 0 && self.config.battery.wave),
                        |s, percent| {
                            let phase = if self.decorative_motion(cx) {
                                self.wave_epoch.elapsed().as_secs_f32() * 1.4
                            } else {
                                0.
                            };
                            s.child(visuals::battery(
                                percent,
                                self.config.battery,
                                self.colors.primary,
                                phase,
                            ))
                        },
                    )
                    .child(contents);
                root = root.child(face);
            }
        } else {
            let bounds = Bounds::new(header.origin, size(frame.width, frame.height));
            let block = positioned(bounds)
                .overflow_hidden()
                .border_1()
                .border_color(self.colors.outline)
                .bg(self.colors.surface)
                .map(|s| styles::apply(cx, "box.island-surface", s))
                .map(|mut block| {
                    if stage != Stage::Search {
                        block.style().box_shadow = styles::apply(cx, PILL_STYLE, div())
                            .style()
                            .box_shadow
                            .take();
                    } else if let Some(shadows) = block.style().box_shadow.as_mut() {
                        // The surface is exactly card-wide, so an outer shadow would
                        // be clipped into a square-edged box above and below the card.
                        shadows.retain(|shadow| shadow.inset);
                    }
                    block
                })
                .rounded(frame.radius)
                .when(opacity < 1., |s| s.opacity(opacity));
            root = root.child(match content {
                Content::Search(view, _) => block.child(view.clone()),
                Content::Notification(pill) => block.child(pill.element(cx)),
                Content::Osd(face) => block.child(self.osd_row(*face, cx)),
                _ => unreachable!(),
            });
        }
        if outgoing || opacity == 0. && !stage.persistent() {
            root = root.child(div().absolute().inset_0().occlude());
        }
        root
    }
}

impl Render for Island {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Observe the lock flag without subscribing paint to unrelated model updates.
        if self.locked.get() {
            *self.pill_border.get_mut() = Default::default();
            return div().id("locked-island").size_full();
        }
        if !self.content.stage().persistent() {
            *self.pill_border.get_mut() = Default::default();
        }
        if window.is_visible()
            && self.decorative_motion(cx)
            && let Some(h) = self.content.header()
        {
            let wave = self.config.battery.wave && h.battery.is_some_and(|p| (1..100).contains(&p));
            let reveal = h.levels.is_some()
                && self.spectrum.amount(Instant::now()) != f32::from(self.spectrum.target);
            if wave || reveal {
                window.request_animation_frame();
            }
        }
        if self.animation.is_some() && !self.frame_pending && window.is_visible() {
            self.frame_pending = true;
            cx.on_next_frame(window, |view, window, cx| {
                if view.layer.window.get().window_id() != window.window_handle().window_id() {
                    return;
                }
                view.frame_pending = false;
                if let Some((start, anim, _)) = &view.animation {
                    let elapsed = start.elapsed();
                    if elapsed >= anim.duration {
                        view.finish_animation(window, cx);
                    } else {
                        view.sample = anim.sample(elapsed);
                        view.apply_frame(true, window, cx);
                        cx.notify();
                    }
                }
            });
        }
        let mut root = div()
            .id("island")
            .size_full()
            .relative()
            .overflow_hidden()
            // A background click in mounted search must not move keyboard
            // focus from the launcher to its island ancestor.
            .when(self.content.stage() != Stage::Search, |root| {
                root.track_focus(&self.focus)
            })
            .text_color(self.colors.text)
            .font_family("monospace")
            .text_size(rems(0.8))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "escape" if this.osd.is_some() => this.dismiss_osd(window, cx),
                    "escape" if this.tab.is_some() => this.show(Page::Compact, window, cx),
                    "tab" if event.keystroke.modifiers.shift => window.focus_prev(cx),
                    "tab" => window.focus_next(cx),
                    _ => return,
                }
                cx.stop_propagation();
            }));
        if let Some(previous) = self.outgoing.as_ref().filter(|_| self.sample.outgoing > 0.) {
            root = root.child(self.paint_page(previous, true, window, cx));
        }
        root.child(self.paint_page(&self.content, false, window, cx))
            .child(self.pointer_events(cx))
            .when_some(self.layer.outside.as_ref(), |root, outside| {
                root.child(outside.listener(self.input_region()))
            })
    }
}

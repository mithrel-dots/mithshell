use std::{cell::Cell, path::Path, process::Command, rc::Rc};

use gpui::{
    AccessibleAction, DispatchPhase, MouseExitEvent, MouseMoveEvent, MouseUpEvent, ScrollDelta,
    accesskit::ActionData, canvas,
};

use super::{
    panel::{card, queue_audio, volume_at},
    *,
};
use crate::{
    state::AudioState,
    system::{self, AudioMutation},
};

const DEBOUNCE: Duration = Duration::from_millis(70);
// How long audio events keep echoing earlier values after a set was sent.
const SETTLE: Duration = Duration::from_millis(1000);

/// The volume the thumb follows: from the pointer until the set is sent,
/// then until the system's older echoes have passed.
pub(super) struct VolumeHold {
    value: u8,
    sent: Option<Instant>,
}

impl VolumeHold {
    /// Only an unsent value is a duplicate; a sent one may have been overtaken since.
    fn is_pending(&self, value: u8) -> bool {
        self.sent.is_none() && self.value == value
    }

    fn shown(&self, system: u8, now: Instant) -> u8 {
        match self.sent {
            Some(sent) if now.duration_since(sent) >= SETTLE => system,
            _ => self.value,
        }
    }
}

fn absolute_volume(data: Option<&ActionData>) -> Option<u8> {
    match data {
        Some(ActionData::NumericValue(n)) if n.is_finite() => Some(n.clamp(0., 100.).round() as u8),
        _ => None,
    }
}

pub(super) struct Drag {
    bounds: Bounds<Pixels>,
    value: u8,
}

impl Drag {
    fn moved(&mut self, x: Pixels) -> Option<u8> {
        let value = volume_at(x, self.bounds)?;
        (std::mem::replace(&mut self.value, value) != value).then_some(value)
    }
}

// GPUI deltas describe content movement; Hyprland workspaces and GTK wheel
// events follow the wheel direction. Vertical wins ties on a diagonal swipe.
fn wheel_step(delta: ScrollDelta) -> i8 {
    let p = delta.pixel_delta(px(1.));
    let major = if p.y.abs() >= p.x.abs() { p.y } else { p.x };
    if major < px(0.) {
        1
    } else if major > px(0.) {
        -1
    } else {
        0
    }
}

impl Island {
    pub(super) fn scroll_workspace(&self, delta: ScrollDelta, cx: &mut App) {
        let snapshot = &self.model.read(cx).hyprland;
        let output =
            content::workspace_output(snapshot, &self.monitor, self.config.shell.workspace_monitor);
        if let Some(m) = snapshot.monitor(output) {
            let current = m.active_workspace.id;
            let next = current.saturating_add(wheel_step(delta).into()).max(1);
            if current > 0 && next != current {
                switch_workspace(m.name.clone(), next, self.monitor.clone(), cx);
            }
        }
    }

    pub(super) fn scroll_volume(&mut self, delta: ScrollDelta, cx: &mut Context<Self>) {
        if let Some(audio) = self.model.read(cx).system.audio {
            let previous = self.volume_shown(audio.percent);
            let next = (i16::from(previous) - i16::from(wheel_step(delta)) * 5).clamp(0, 100) as u8;
            if next != previous {
                self.set_volume(next, cx);
            }
        }
    }

    fn set_volume(&mut self, value: u8, cx: &mut Context<Self>) {
        let Some(permit) = super::super::action_permit(cx) else {
            return;
        };
        if self
            .volume_draft
            .as_ref()
            .is_some_and(|d| d.0.is_pending(value))
        {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let sent = this.update(cx, |island, cx| {
                queue_audio(&island.model, AudioMutation::SetVolume(value), permit, cx);
                if let Some((hold, _)) = &mut island.volume_draft {
                    hold.sent = Some(Instant::now());
                }
            });
            if sent.is_err() {
                return;
            }
            cx.background_executor().timer(SETTLE).await;
            let _ = this.update(cx, |island, cx| {
                island.volume_draft = None;
                cx.notify();
            });
        });
        self.volume_draft = Some((VolumeHold { value, sent: None }, task));
        cx.notify();
    }

    fn volume_shown(&self, system: u8) -> u8 {
        self.volume_draft
            .as_ref()
            .map_or(system, |d| d.0.shown(system, Instant::now()))
    }

    fn volume_slider(&self, value: u8, cx: &Context<Self>) -> Stateful<Div> {
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let bar = bounds.clone();
        let colors = self.colors;
        let up = cx.entity();
        let down = cx.entity();
        let set = cx.entity();
        div()
            .on_children_prepainted(move |children, _, _| {
                if let Some(track) = children.first() {
                    bar.set(*track);
                }
            })
            .id("volume")
            .role(Role::Slider)
            .aria_label("Volume")
            .aria_numeric_value(f64::from(value))
            .aria_min_numeric_value(0.)
            .aria_max_numeric_value(100.)
            .aria_numeric_value_step(1.)
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.bg(colors.raised))
            .cursor_pointer()
            .flex_1()
            .min_w_0()
            .h(rems(1.8))
            .flex()
            .items_center()
            .child(meter(
                f32::from(value) / 100.,
                colors,
                cx,
                "box.island-panel-viewport box.dashboard-content scale.control-scale",
                "highlight",
            ))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    if let Some(value) = volume_at(event.position.x, bounds.get()) {
                        this.volume_drag = Some(Drag {
                            bounds: bounds.get(),
                            value,
                        });
                        this.set_volume(value, cx);
                        cx.notify();
                    }
                }),
            )
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                let next = match event.keystroke.key.as_str() {
                    "left" | "down" => value.saturating_sub(1),
                    "right" | "up" => value.saturating_add(1).min(100),
                    "home" => 0,
                    "end" => 100,
                    _ => return,
                };
                this.set_volume(next, cx);
                cx.stop_propagation();
            }))
            .on_a11y_action(AccessibleAction::Increment, move |_, _, cx| {
                up.update(cx, |this, cx| {
                    this.set_volume(value.saturating_add(1).min(100), cx)
                })
            })
            .on_a11y_action(AccessibleAction::Decrement, move |_, _, cx| {
                down.update(cx, |this, cx| this.set_volume(value.saturating_sub(1), cx))
            })
            .on_a11y_action(AccessibleAction::SetValue, move |data, _, cx| {
                if let Some(next) = absolute_volume(data) {
                    set.update(cx, |this, cx| {
                        if matches!(this.content, Content::Dashboard(..))
                            && let Some(audio) = this.model.read(cx).system.audio
                            && this.volume_shown(audio.percent) != next
                        {
                            this.set_volume(next, cx);
                        }
                    });
                }
            })
    }

    // Native enter/motion/leave are authoritative. The hit-test order changes
    // as pages crossfade, even under a stationary pointer.
    pub(super) fn pointer_events(&self, cx: &Context<Self>) -> impl IntoElement {
        let movement = cx.listener(|this, event: &MouseMoveEvent, w, cx| {
            // Wayland already picked the rounded input region. A second motion
            // can still have pre-configure coordinates during a layer resize.
            if event.pressed_button.is_none() {
                this.set_hovered(true, w, cx);
            }
            if event.pressed_button == Some(MouseButton::Left)
                && let Some(drag) = &mut this.volume_drag
                && let Some(value) = drag.moved(event.position.x)
            {
                this.set_volume(value, cx);
            }
        });
        let leave = cx.listener(|this, _: &MouseExitEvent, w, cx| this.set_hovered(false, w, cx));
        let release = cx.listener(|this, event: &MouseUpEvent, _, cx| {
            if event.button == MouseButton::Left
                && let Some(mut drag) = this.volume_drag.take()
            {
                if let Some(value) = drag.moved(event.position.x) {
                    this.set_volume(value, cx);
                }
                cx.notify();
            }
        });
        canvas(
            |_, _, _| (),
            move |_, _, w, _| {
                w.on_mouse_event(move |e: &MouseMoveEvent, phase, w, cx| {
                    if phase == DispatchPhase::Capture {
                        movement(e, w, cx);
                    }
                });
                w.on_mouse_event(move |e: &MouseUpEvent, phase, w, cx| {
                    if phase == DispatchPhase::Capture {
                        release(e, w, cx);
                    }
                });
                w.on_mouse_event(move |e: &MouseExitEvent, phase, w, cx| {
                    if phase == DispatchPhase::Capture {
                        leave(e, w, cx);
                    }
                });
            },
        )
        .absolute()
        .inset_0()
        .size_full()
    }

    fn set_hovered(&mut self, inside: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.column.is_some() {
            return;
        }
        // The surface shrinks under a stationary pointer without a leave, so motion
        // reported while it changes size can only start hover from the pill row.
        let (header, _) = self.layout.parts(
            self.layout.feedback_frame(self.sample.frame, &self.content),
            self.size,
        );
        let pointer = window.mouse_position();
        // A peek card shrinking back is still the pointer's: let it re-peek from the card.
        let peek_exit = self.animation.as_ref().is_some_and(|(_, a, _)| a.peek_exit);
        if inside
            && !self.hovered
            && (self.animation.is_some() || self.content.stage() == Stage::Search)
            && !header.contains(&pointer)
            && !(peek_exit && self.input_region().iter().any(|r| r.contains(&pointer)))
        {
            return;
        }
        if self.hovered != inside {
            self.hovered = inside;
            self.refresh(window, cx);
        }
    }

    pub(super) fn audio(
        &self,
        audio: Option<AudioState>,
        light: Option<&(String, u8)>,
        cx: &Context<Self>,
    ) -> Div {
        let colors = self.colors;
        let mut row = card(colors).flex_row().items_center().gap_2();
        if let Some(audio) = audio {
            let value = self.volume_shown(audio.percent);
            row = row
                .child(
                    self.icon_button(
                        "mute",
                        if audio.muted { "Unmute" } else { "Mute" },
                        if audio.muted {
                            Icon::VolumeMuted
                        } else {
                            Icon::VolumeHigh
                        },
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let Some(permit) = super::super::action_permit(cx) else {
                            return;
                        };
                        this.volume_draft = None;
                        this.volume_drag = None;
                        queue_audio(&this.model, AudioMutation::ToggleMute, permit, cx);
                        cx.notify();
                    })),
                )
                .child(self.volume_slider(value, cx))
                .child(if audio.muted && self.volume_draft.is_none() {
                    "Muted".into()
                } else {
                    format!("{value}%")
                });
        } else {
            row = row.child(
                div()
                    .flex_1()
                    .text_color(colors.muted)
                    .child("Volume unavailable"),
            );
        }
        if let Some((device, percent)) = light {
            row = row.child(format!("Light {percent}%")).children(
                [("Dimmer", "5%-"), ("Brighter", "+5%")].map(|(label, change)| {
                    let device = device.clone();
                    button(label, label, colors).on_click(cx.listener(move |this, _, _, cx| {
                        this.adjust_brightness(&device, change, cx);
                    }))
                }),
            );
        }
        row
    }

    fn adjust_brightness(&mut self, device: &str, change: &'static str, cx: &mut Context<Self>) {
        let Some(permit) = super::super::action_permit(cx) else {
            return;
        };
        let Some(name) = Path::new(device).file_name().map(|s| s.to_owned()) else {
            return;
        };
        if self.setting_brightness {
            return;
        }
        self.setting_brightness = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if !permit.is_current() {
                        return Ok(None);
                    }
                    let status = Command::new("brightnessctl")
                        .arg("-d")
                        .arg(name)
                        .args(["set", change])
                        .output()
                        .context("run brightnessctl")?;
                    anyhow::ensure!(
                        status.status.success(),
                        "brightnessctl: {}",
                        String::from_utf8_lossy(&status.stderr)
                    );
                    system::query_brightness().map(Some)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.setting_brightness = false;
                match result {
                    Ok(Some(light)) => this.model.update(cx, |m, cx| {
                        m.system.brightness = light;
                        cx.notify();
                    }),
                    Ok(None) => {}
                    Err(e) => log::warn!("brightness: {e:#}"),
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn absolute_volume_accepts_only_finite_numeric_requests() {
        let set = |n| absolute_volume(Some(&ActionData::NumericValue(n)));
        assert_eq!(
            (set(-4.), set(37.5), set(120.)),
            (Some(0), Some(38), Some(100))
        );
        assert_eq!((set(f64::NAN), set(f64::INFINITY)), (None, None));
        assert_eq!(absolute_volume(Some(&ActionData::Value("50".into()))), None);
    }

    #[test]
    fn releasing_a_held_slider_does_not_send_the_already_debounced_value_again() {
        let mut drag = Drag {
            bounds: Bounds::new(point(px(10.), px(0.)), size(px(100.), px(20.))),
            value: 50,
        };
        assert_eq!(drag.moved(px(60.)), None);
        assert_eq!(drag.moved(px(90.)), Some(80));
        assert_eq!(drag.moved(px(90.)), None);
    }

    #[test]
    fn wheel_uses_the_dominant_axis_and_preserves_device_direction() {
        let step = |x, y| wheel_step(ScrollDelta::Lines(point(x, y)));
        assert_eq!(
            (step(3., -1.), step(-3., 1.), step(2., -2.), step(0., 0.)),
            (-1, 1, 1, 0)
        );
    }

    #[test]
    fn thumb_ignores_stale_echoes_until_settled() {
        let t = Instant::now();
        let mut hold = VolumeHold {
            value: 60,
            sent: None,
        };
        assert_eq!(
            hold.shown(30, t + Duration::from_secs(5)),
            60,
            "unsent drag"
        );
        hold.sent = Some(t);
        assert_eq!(
            hold.shown(45, t + Duration::from_millis(500)),
            60,
            "stale echo"
        );
        assert_eq!(hold.shown(45, t + SETTLE), 45, "settled");
        // A sent value may be set again mid-settle: a media key could have moved it since.
        assert!(!hold.is_pending(60), "sent value");
        hold.sent = None;
        assert!(hold.is_pending(60), "unsent value");
    }
}

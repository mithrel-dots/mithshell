//! Volume, brightness and workspace controls.

use std::{
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context as _, Result};
use rune::{El, Phase, WheelEvent};

use super::{
    panel::{button, card, row, text, tinted},
    *,
};
use crate::{
    state::{AudioState, BrightnessState},
    system::{self, AudioMutation},
    tarragon::ActionPermit,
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

fn volume_at(x: f32, width: f32) -> Option<u8> {
    (width > 0.).then(|| (100. * x / width).round().clamp(0., 100.) as u8)
}

/// The value a gesture moved to, unless it is still at `last`.
fn dragged(last: &mut f32, phase: Phase, x: f32, width: f32) -> Option<u8> {
    let value = volume_at(x, width)?;
    let previous = std::mem::replace(last, value.into());
    (phase == Phase::Down || previous != f32::from(value)).then_some(value)
}

// Rune's deltas describe content movement, as GPUI's do; Hyprland workspaces and GTK wheel
// events follow the wheel direction. Vertical wins ties on a diagonal swipe.
fn wheel_step(event: &WheelEvent) -> i8 {
    let major = if event.dy.abs() >= event.dx.abs() {
        event.dy
    } else {
        event.dx
    };
    if major < 0. {
        1
    } else if major > 0. {
        -1
    } else {
        0
    }
}

impl Island {
    pub(super) fn scroll_workspace(&mut self, event: &WheelEvent) {
        let model = ui::model();
        let state = model.read();
        let snapshot = &state.hyprland;
        let output =
            content::workspace_output(snapshot, &self.monitor, self.config.shell.workspace_monitor);
        if let Some(m) = snapshot.monitor(output) {
            let current = m.active_workspace.id;
            let next = current.saturating_add(wheel_step(event).into()).max(1);
            if current > 0 && next != current {
                switch_workspace(m.name.clone(), next, self.monitor.clone());
            }
        }
    }

    pub(super) fn scroll_volume(&mut self, event: &WheelEvent) {
        let audio = ui::model().read().system.audio;
        if let Some(audio) = audio {
            let previous = self.volume_shown(audio.percent);
            let next = (i16::from(previous) - i16::from(wheel_step(event)) * 5).clamp(0, 100) as u8;
            if next != previous {
                self.set_volume(next);
            }
        }
    }

    fn set_volume(&mut self, value: u8) {
        let Some(permit) = crate::rune_shell::action_permit() else {
            return;
        };
        if self
            .volume_draft
            .as_ref()
            .is_some_and(|(hold, _)| hold.is_pending(value))
        {
            return;
        }
        let send = self.me().after(DEBOUNCE, move |island, _| {
            queue_audio(AudioMutation::SetVolume(value), permit);
            let sent = Some(Instant::now());
            let settle = island
                .me()
                .after(SETTLE, |island, _| island.volume_draft = None);
            island.volume_draft = Some((VolumeHold { value, sent }, settle));
        });
        self.volume_draft = Some((VolumeHold { value, sent: None }, send));
    }

    fn volume_shown(&self, system: u8) -> u8 {
        self.volume_draft
            .as_ref()
            .map_or(system, |(hold, _)| hold.shown(system, Instant::now()))
    }

    fn step_volume(&mut self, steps: i32) {
        let audio = ui::model().read().system.audio;
        if let Some(audio) = audio {
            let value = i32::from(self.volume_shown(audio.percent)) + steps;
            self.set_volume(value.clamp(0, 100) as u8);
        }
    }

    fn volume_slider(&self, me: &Me<Self>, value: u8) -> El {
        let (colors, rem) = (self.colors, self.rem());
        rune::row()
            .key("volume")
            .role("slider")
            .label("Volume")
            .range_value(value.into(), 0., 100.)
            .range_step(1.)
            .focus_ring(1., 0., colors.primary.into())
            .cursor(rune::Cursor::Pointer)
            .grow(1.)
            .shrink()
            .h(rem * 1.8)
            .radius(rem * 0.375)
            .items_center()
            .on_drag(me.on_drag(|island, drag, tx| {
                let moved = dragged(&mut drag.data, drag.phase, drag.x, drag.w);
                match moved.filter(|_| !drag.cancelled) {
                    Some(value) => island.set_volume(value),
                    None => tx.live_only(),
                }
            }))
            .on_step(me.on_with(|island, steps: i32, _| island.step_volume(steps)))
            .on_step_limit(me.on_with(|island, end: bool, _| {
                island.set_volume(if end { 100 } else { 0 });
            }))
            .on_set_value(me.on_with(|island, next: f64, _| {
                let audio = ui::model().read().system.audio;
                let next = next.round() as u8;
                if matches!(island.content, Content::Dashboard(..))
                    && audio.is_some_and(|audio| island.volume_shown(audio.percent) != next)
                {
                    island.set_volume(next);
                }
            }))
            .child(kit::meter(
                f32::from(value) / 100.,
                colors,
                "box.island-panel-viewport box.dashboard-content scale.control-scale",
                "highlight",
                rem,
            ))
    }

    pub(super) fn audio(
        &self,
        me: &Me<Self>,
        audio: Option<AudioState>,
        light: Option<&(String, u8)>,
    ) -> El {
        let (colors, rem) = (self.colors, self.rem());
        let mut controls = card(row(rem), colors, rem).gap(rem * 0.5);
        if let Some(audio) = audio {
            let value = self.volume_shown(audio.percent);
            let (action, icon) = if audio.muted {
                ("Unmute", Icon::VolumeMuted)
            } else {
                ("Mute", Icon::VolumeHigh)
            };
            let shown = if audio.muted && self.volume_draft.is_none() {
                "Muted".to_owned()
            } else {
                format!("{value}%")
            };
            controls =
                controls
                    .child(self.icon_button(action, icon).key("mute").on_press(me.on(
                        |island, _| {
                            if let Some(permit) = crate::rune_shell::action_permit() {
                                island.volume_draft = None;
                                queue_audio(AudioMutation::ToggleMute, permit);
                            }
                        },
                    )))
                    .child(self.volume_slider(me, value))
                    .child(text(shown, colors, rem));
        } else {
            controls = controls.child(tinted("Volume unavailable", colors.muted, rem).grow(1.));
        }
        if let Some((device, percent)) = light {
            controls = controls
                .child(text(format!("Light {percent}%"), colors, rem))
                .children(
                    [("Dimmer", "5%-"), ("Brighter", "+5%")].map(|(label, change)| {
                        let device = device.clone();
                        button(label, label, colors, rem)
                            .on_press(move |_: &mut ui::State| adjust_brightness(&device, change))
                    }),
                );
        }
        controls
    }
}

fn queue_audio(mutation: AudioMutation, permit: ActionPermit) {
    if !permit.is_current() {
        return;
    }
    let model = ui::model();
    let state = model.read();
    if let Err(error) = state.audio_mutation.try_send((permit, mutation)) {
        log::warn!("could not queue audio mutation: {error}");
    } else if let AudioMutation::SetVolume(value) = mutation {
        state.pending_volume.requested(value);
    }
}

/// `change` is relative, so one press runs at a time.
fn adjust_brightness(device: &str, change: &'static str) {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    let Some(name) = Path::new(device).file_name().map(|s| s.to_owned()) else {
        return;
    };
    let Some(permit) = crate::rune_shell::action_permit() else {
        return;
    };
    if RUNNING.swap(true, Ordering::Relaxed) {
        return;
    }
    ui::work(move || {
        let adjust = || -> Result<Option<BrightnessState>> {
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
            system::query_brightness()
        };
        let result = permit.is_current().then(adjust);
        RUNNING.store(false, Ordering::Relaxed);
        match result {
            Some(Ok(light)) => ui::post(move |shell, _| shell.show_brightness(light)),
            Some(Err(error)) => log::warn!("brightness: {error:#}"),
            None => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_uses_the_laid_out_track_and_clamps_at_its_ends() {
        assert_eq!(volume_at(-78., 200.), Some(0));
        assert_eq!(volume_at(50., 200.), Some(25));
        assert_eq!(volume_at(210., 200.), Some(100));
        assert_eq!(volume_at(10., 0.), None);
    }

    #[test]
    fn releasing_a_held_slider_does_not_send_the_already_debounced_value_again() {
        let mut last = 0.;
        let mut drag = |phase, x| dragged(&mut last, phase, x, 100.);
        assert_eq!(drag(Phase::Down, 0.), Some(0), "the press itself counts");
        assert_eq!(drag(Phase::Move, 50.), Some(50));
        assert_eq!(drag(Phase::Move, 50.), None);
        assert_eq!(drag(Phase::Move, 80.), Some(80));
        assert_eq!(drag(Phase::Up, 80.), None);
        assert_eq!(drag(Phase::Up, 81.), Some(81));
    }

    #[test]
    fn wheel_uses_the_dominant_axis_and_preserves_device_direction() {
        let step = |dx, dy| {
            let mut event = WheelEvent::default();
            (event.dx, event.dy) = (dx, dy);
            wheel_step(&event)
        };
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

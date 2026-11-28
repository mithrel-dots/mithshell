use std::time::Duration;

use super::{
    geometry::Frame,
    motion::{Profile, Transition, duration::ISLAND_ENTER_FADE_DELAY, scale_duration},
};
use crate::config::ShellConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    Idle,
    Peek,
    Media,
    Dashboard,
    Weather,
    Osd,
    Notification,
    Search,
}

impl Stage {
    pub fn panel(self) -> bool {
        matches!(self, Self::Peek | Self::Dashboard | Self::Weather)
    }

    pub fn persistent(self) -> bool {
        matches!(self, Self::Idle | Self::Media) || self.panel()
    }

    pub fn tabs(self) -> bool {
        matches!(self, Self::Dashboard | Self::Weather)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Sample {
    pub frame: Frame,
    pub date: f32,
    pub tabs: f32,
    pub dashboard: f32,
    pub outgoing: f32,
    pub incoming: f32,
}

impl Sample {
    pub fn settled(frame: Frame, stage: Stage) -> Self {
        Self {
            frame,
            date: f32::from(stage.panel()),
            tabs: f32::from(stage.tabs()),
            dashboard: f32::from(stage == Stage::Dashboard),
            outgoing: 0.,
            incoming: 1.,
        }
    }
}

pub(super) struct Animation {
    start: Sample,
    pub target: Frame,
    pub stage: Stage,
    shape: Profile,
    enter: Profile,
    exit: Profile,
    enter_delay: Duration,
    exit_delay: Duration,
    pub duration: Duration,
    pub roll: bool,
    pub peek_exit: bool,
    replace: bool,
}

impl Animation {
    pub fn new(
        start: Sample,
        target: Frame,
        from: Stage,
        to: Stage,
        shell: &ShellConfig,
        enabled: bool,
    ) -> Self {
        let resolve = |t: Transition| t.resolve(shell.motion, enabled, shell.animation_ms);
        let transition = match (from, to) {
            (_, Stage::Search) if from != to => Transition::LauncherOpen,
            (Stage::Search, _) if from != to => Transition::LauncherClose,
            (Stage::Idle | Stage::Media, Stage::Peek) => Transition::PeekEnter,
            (Stage::Peek, Stage::Idle | Stage::Media) => Transition::PeekExit,
            (_, Stage::Dashboard) if from != to => Transition::IslandOpen,
            (Stage::Dashboard, _) if from != to => Transition::IslandClose,
            (_, Stage::Weather) if from.persistent() => Transition::IslandOpen,
            (Stage::Weather, _) if to.persistent() => Transition::IslandClose,
            _ if target.height < start.frame.height || target.width < start.frame.width => {
                Transition::ContainerCollapse
            }
            _ => Transition::ContainerExpand,
        };
        let shape = resolve(transition);
        let roll = from.persistent() && to.persistent();
        let replace = from != to;
        let (mut enter, mut exit) = if roll {
            (
                resolve(Transition::IslandFadeIn),
                resolve(Transition::IslandFadeOut),
            )
        } else {
            (
                resolve(Transition::ContentIn),
                resolve(Transition::ContentOut),
            )
        };
        let (enter_delay, exit_delay, duration) = if roll {
            enter.duration = enter.duration.min(shape.duration);
            exit.duration = exit.duration.min(shape.duration);
            let delay = scale_duration(
                ISLAND_ENTER_FADE_DELAY,
                shell.motion.map_or(1., |m| m.duration_scale),
            );
            (
                delay.min(shape.duration - enter.duration),
                shape.duration - exit.duration,
                shape.duration,
            )
        } else if replace {
            (
                exit.duration,
                Duration::ZERO,
                shape.duration.max(exit.duration + enter.duration),
            )
        } else {
            (Duration::ZERO, Duration::ZERO, shape.duration)
        };
        Self {
            start,
            target,
            stage: to,
            shape,
            enter,
            exit,
            enter_delay,
            exit_delay,
            duration,
            roll,
            peek_exit: matches!(transition, Transition::PeekExit),
            replace,
        }
    }

    pub fn sample(&self, elapsed: Duration) -> Sample {
        if elapsed >= self.duration {
            return Sample::settled(self.target, self.stage);
        }
        let progress = |profile: Profile, delay| {
            if elapsed < delay {
                0.
            } else {
                profile.progress(elapsed - delay) as f32
            }
        };
        let enter = progress(self.enter, self.enter_delay);
        let exit = progress(self.exit, self.exit_delay);
        let date_target = f32::from(self.stage.panel());
        let shape = self.shape.progress(elapsed) as f32;
        Sample {
            frame: self.start.frame.interpolate(self.target, shape),
            tabs: self.start.tabs + (f32::from(self.stage.tabs()) - self.start.tabs) * shape,
            dashboard: self.start.dashboard
                + (f32::from(self.stage == Stage::Dashboard) - self.start.dashboard) * shape,
            date: self.start.date
                + (date_target - self.start.date) * if self.stage.panel() { enter } else { exit },
            outgoing: if self.replace {
                self.start.incoming * (1. - exit)
            } else {
                0.
            },
            // Hardware rolls out behind the header already painted, even on
            // the first Peek frame. Its viewport supplies the reveal.
            incoming: if !self.replace || self.roll && self.stage == Stage::Peek {
                1.
            } else {
                enter
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MotionConfig, MotionOverride};
    use gpui::px;

    fn frame(width: f32, height: f32) -> Frame {
        Frame {
            width: px(width),
            height: px(height),
            y: px(0.),
            header: px(32.),
            radius: px(16.),
            panel_top_radius: px(0.),
            panel_bottom_radius: px(30.),
        }
    }

    #[test]
    fn dashboard_rows_fade_with_geometry_through_reversal() {
        let shell = ShellConfig::default();
        let peek = frame(550., 180.);
        let dashboard = frame(704., 400.);
        let collapse = Animation::new(
            Sample::settled(dashboard, Stage::Dashboard),
            peek,
            Stage::Dashboard,
            Stage::Peek,
            &shell,
            true,
        );
        let first = collapse.sample(Duration::from_millis(16));
        assert!(first.frame.width < dashboard.width && first.dashboard < 1.);
        let reverse = Animation::new(
            first,
            dashboard,
            Stage::Peek,
            Stage::Dashboard,
            &shell,
            true,
        );
        assert_eq!(reverse.sample(Duration::ZERO).dashboard, first.dashboard);
        assert!(reverse.sample(Duration::from_millis(16)).dashboard > first.dashboard);
    }

    #[test]
    fn reverse_from_the_last_painted_frame_and_honor_profile_overrides() {
        let shell = ShellConfig {
            motion: Some(MotionConfig {
                duration_scale: 2.,
                peek_enter: MotionOverride {
                    duration_ms: Some(120),
                    easing: None,
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let idle = frame(128., 32.);
        let peek = frame(500., 166.);
        let enter = Animation::new(
            Sample::settled(idle, Stage::Idle),
            peek,
            Stage::Idle,
            Stage::Peek,
            &shell,
            true,
        );
        assert_eq!(enter.duration, Duration::from_millis(240));
        let middle = enter.sample(enter.duration / 2);
        assert!(middle.frame.width > idle.width && middle.frame.width < peek.width);
        assert_eq!(middle.incoming, 1.);
        let reverse = Animation::new(middle, idle, Stage::Peek, Stage::Idle, &shell, true);
        assert_eq!(reverse.sample(Duration::ZERO).frame, middle.frame);
        assert_eq!(reverse.sample(reverse.duration).frame, idle);
        assert_eq!(reverse.sample(reverse.duration).date, 0.);
    }

    #[test]
    fn replacement_waits_for_exit_even_with_an_instant_incoming_track() {
        let shell = ShellConfig {
            motion: Some(MotionConfig {
                content_in: MotionOverride {
                    duration_ms: Some(0),
                    easing: None,
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let start = Sample::settled(frame(128., 32.), Stage::Idle);
        let target = frame(292., 36.);
        let anim = Animation::new(start, target, Stage::Idle, Stage::Osd, &shell, true);
        assert_eq!(anim.sample(Duration::from_millis(99)).incoming, 0.);
        assert_eq!(anim.sample(Duration::from_millis(100)).incoming, 1.);
        let off = Animation::new(start, target, Stage::Idle, Stage::Osd, &shell, false);
        assert_eq!(off.sample(Duration::ZERO).frame, target);
        assert_eq!(off.sample(Duration::ZERO).incoming, 1.);
    }
}

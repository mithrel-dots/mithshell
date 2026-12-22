use super::*;
use crate::{
    config::{OverviewAnimations, OverviewConfig, OverviewTiming},
    motion::sample_bezier,
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
    pub duration: Duration,
    curve: [f64; 4],
}
impl Timing {
    const OFF: Self = Self {
        duration: Duration::ZERO,
        curve: [0., 0., 1., 1.],
    };
    fn with_overrides(self, timing: OverviewTiming) -> Self {
        Self {
            duration: timing
                .duration_ms
                .map(|ms| Duration::from_millis(ms.min(2000).into()))
                .unwrap_or(self.duration),
            curve: timing.bezier.unwrap_or(self.curve),
        }
    }

    pub fn progress(self, elapsed: Duration) -> f64 {
        if elapsed >= self.duration {
            return 1.;
        }
        sample_bezier(
            elapsed.as_secs_f64() / self.duration.as_secs_f64(),
            self.curve,
        )
    }
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct Motion {
    pub open: Timing,
    pub close: Timing,
    pub slide: Timing,
    pub special_in: Timing,
    pub special_out: Timing,
}
impl Default for Motion {
    fn default() -> Self {
        let slide = Timing {
            duration: Duration::from_millis(220),
            curve: [0.3, 0., 0.2, 1.],
        };
        Self {
            open: Timing {
                duration: Duration::from_millis(330),
                curve: [1. / 3., 1., 2. / 3., 1.],
            },
            close: Timing {
                duration: Duration::from_millis(210),
                curve: [0.3, 0., 0.4, 1.],
            },
            slide,
            special_in: slide,
            special_out: slide,
        }
    }
}

#[derive(Deserialize)]
struct Leaf {
    name: String,
    overridden: bool,
    enabled: bool,
    speed: f64,
    bezier: String,
}
#[derive(Deserialize)]
struct Curve {
    name: String,
    #[serde(rename = "X0")]
    x0: f64,
    #[serde(rename = "Y0")]
    y0: f64,
    #[serde(rename = "X1")]
    x1: f64,
    #[serde(rename = "Y1")]
    y1: f64,
}
impl Motion {
    pub const OFF: Self = Self {
        open: Timing::OFF,
        close: Timing::OFF,
        slide: Timing::OFF,
        special_in: Timing::OFF,
        special_out: Timing::OFF,
    };
    pub fn load(mode: Option<OverviewAnimations>, settings: &OverviewConfig) -> Self {
        match mode.unwrap_or(settings.animations) {
            OverviewAnimations::Custom => {
                let base = Self::default();
                let custom = &settings.motion;
                let slide = base.slide.with_overrides(custom.slide);
                Self {
                    open: base.open.with_overrides(custom.open),
                    close: base.close.with_overrides(custom.close),
                    slide,
                    special_in: slide.with_overrides(custom.special_in),
                    special_out: slide.with_overrides(custom.special_out),
                }
            }
            OverviewAnimations::Builtin => Self::default(),
            OverviewAnimations::Off => Self::OFF,
            OverviewAnimations::Hyprland => Self::query().unwrap_or_else(|e| {
                log::warn!("Using built-in overview motion: {e:#}");
                Self::default()
            }),
        }
    }
    fn query() -> Result<Self> {
        let option: serde_json::Value = query_json("getoption animations:enabled")?;
        if option["bool"] == false || option["int"] == 0 {
            return Ok(Self::OFF);
        }
        let (leaves, curves): (Vec<Leaf>, Vec<Curve>) = query_json("animations")?;
        Ok(Self::resolve(&leaves, &curves))
    }
    fn resolve(leaves: &[Leaf], curves: &[Curve]) -> Self {
        let timing = |names: &[&str], fallback: Timing| {
            let Some(leaf) = names
                .iter()
                .find_map(|name| leaves.iter().find(|l| l.name == *name && l.overridden))
            else {
                return fallback;
            };
            if !leaf.enabled {
                return Timing::OFF;
            }
            // Hyprland expresses speed in deciseconds. Keep input responsive for long effects.
            let duration = Duration::from_secs_f64((leaf.speed / 10.).clamp(0., 2.));
            let curve = curves
                .iter()
                .find(|c| c.name == leaf.bezier)
                .filter(|c| (0.0..=1.0).contains(&c.x0) && (0.0..=1.0).contains(&c.x1))
                .map(|c| [c.x0, c.y0, c.x1, c.y1])
                .unwrap_or(fallback.curve);
            Timing { duration, curve }
        };
        let builtin = Self::default();
        Self {
            open: timing(&["workspacesIn", "workspaces", "global"], builtin.open),
            close: timing(&["workspacesOut", "workspaces", "global"], builtin.close),
            slide: timing(&["workspacesIn", "workspaces", "global"], builtin.slide),
            special_in: timing(
                &[
                    "specialWorkspaceIn",
                    "specialWorkspace",
                    "workspaces",
                    "global",
                ],
                builtin.special_in,
            ),
            special_out: timing(
                &[
                    "specialWorkspaceOut",
                    "specialWorkspace",
                    "workspaces",
                    "global",
                ],
                builtin.special_out,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn off_is_immediate() {
        let off = Motion::load(Some(OverviewAnimations::Off), &OverviewConfig::default());
        for timing in [
            off.open,
            off.slide,
            off.close,
            off.special_in,
            off.special_out,
        ] {
            assert_eq!(timing.progress(Duration::ZERO), 1.);
        }
    }
    #[test]
    fn custom_timing_survives_ipc_and_cli_takes_precedence() {
        let config: OverviewConfig = toml::from_str(
            r#"
            animations = "custom"
            [motion]
            open = {duration_ms = 0}
            slide = {duration_ms = 320, bezier = [0.0,0.0,1.0,1.0]}
            special_out = {duration_ms = 9000}
        "#,
        )
        .unwrap();
        let settings = serde_json::from_value(serde_json::to_value(config).unwrap()).unwrap();
        let motion = Motion::load(None, &settings);
        assert!(motion.open.duration.is_zero());
        assert_eq!(motion.close.duration, Motion::default().close.duration);
        assert_eq!(motion.special_in.duration, Duration::from_millis(320));
        assert_eq!(motion.special_out.duration, Duration::from_secs(2));
        assert_eq!(motion.special_out.curve, motion.slide.curve);
        assert!((motion.slide.progress(Duration::from_millis(80)) - 0.25).abs() < 1e-8);
        assert_eq!(
            Motion::load(Some(OverviewAnimations::Builtin), &settings)
                .open
                .duration,
            Motion::default().open.duration
        );
    }

    #[test]
    fn rejects_invalid_custom_curves() {
        for curve in ["[0.0,0.0,1.1,1.0]", "[0.1,nan,0.2,0.3]", "[0.5,0.2]"] {
            assert!(
                toml::from_str::<OverviewConfig>(&format!("motion.slide.bezier = {curve}"))
                    .is_err()
            );
        }
    }

    #[test]
    fn resolves_parent_curve_and_disabled_leaf() {
        let leaves = vec![
            Leaf {
                name: "workspaces".into(),
                overridden: true,
                enabled: true,
                speed: 1.,
                bezier: "custom".into(),
            },
            Leaf {
                name: "workspacesIn".into(),
                overridden: false,
                enabled: true,
                speed: 0.,
                bezier: String::new(),
            },
            Leaf {
                name: "workspacesOut".into(),
                overridden: true,
                enabled: false,
                speed: 1.,
                bezier: String::new(),
            },
        ];
        let motion = Motion::resolve(
            &leaves,
            &[Curve {
                name: "custom".into(),
                x0: 0.65,
                y0: 0.,
                x1: 0.35,
                y1: 1.,
            }],
        );
        let invalid = Curve {
            name: "custom".into(),
            x0: -0.1,
            y0: 0.,
            x1: 0.5,
            y1: 1.,
        };
        assert_eq!(
            Motion::resolve(&leaves, &[invalid]).slide.curve,
            Motion::default().slide.curve
        );
        assert_eq!(motion.open.duration, Duration::from_millis(100));
        assert!(motion.slide.progress(Duration::from_millis(25)) < 0.1);
        assert_eq!(motion.close.progress(Duration::ZERO), 1.);
    }
    #[test]
    #[ignore = "requires Hyprland animation IPC"]
    fn running_profile() -> Result<()> {
        eprintln!("{:?}", Motion::query()?);
        Ok(())
    }
}

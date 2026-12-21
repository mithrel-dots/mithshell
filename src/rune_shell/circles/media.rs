//! The player of the island's output: its cover inside a ring of playback progress, which unrolls
//! into a bar as the circle grows into a card with the title and transport controls.
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use rune::{Align, El, Pixels, PixelsWrap, Shape, WheelEvent};

use super::{SelectMedia, Settings, surface::border_width};
use crate::{
    media::{
        self,
        cover::load_cover,
        geometry::{ART_SCALE, MediaGeometry, PADDING, ProgressTrack},
        progress::{Progress, interpolated_position, interpolated_progress, time_readout},
    },
    motion::{
        Profile, Transition,
        duration::{MEDIA_SCROLL_COOLDOWN, MEDIA_SCROLL_IDLE},
    },
    rune_shell::{
        ShellState,
        icons::{self, Icon},
        kit::{self, Colors, Size},
        outputs,
        styles::{self, Rgba},
        ui::{self, Handle, Me, Task},
    },
    state::{MediaPlayer, PlaybackStatus},
};

const FONT: &str = "Adwaita Sans";
const TITLE_FONT: &str = "Noto Sans";

/// The selected player if it has something to show, and which of several sources it is.
pub(super) fn snapshot<'a>(
    state: &'a ShellState,
    selected: Option<&str>,
) -> (Option<&'a MediaPlayer>, Option<(usize, usize)>) {
    let Some(media) = &state.media else {
        return (None, None);
    };
    let track = media
        .player_for_service(selected)
        .filter(|m| !m.title.trim().is_empty() && !m.service.trim().is_empty());
    let position = track.filter(|_| media.players.len() > 1).and_then(|track| {
        media
            .players
            .iter()
            .position(|p| p.service == track.service)
            .map(|index| (index + 1, media.players.len()))
    });
    (track, position)
}

/// A cover prefiltered for the compact circle, and one for the card.
type Cover = [Pixels; 2];
/// Filled once by the worker that decodes a cover; `None` if it can't be shown.
type Loading = Arc<OnceLock<Option<Cover>>>;

fn load(url: &str, size: u32) -> Option<Cover> {
    let full = load_cover(url, size)?;
    let small = (f64::from(size) / ART_SCALE).round().max(1.) as u32;
    let filter = image::imageops::FilterType::Lanczos3;
    let compact = image::imageops::resize(&full, small, small, filter);
    Some([compact, full].map(|image| {
        let (width, height) = image.dimensions();
        Pixels::from_rgba(width, height, image.into_raw())
    }))
}

#[derive(Clone, PartialEq, Eq)]
struct CoverRequest {
    service: String,
    track_id: Option<String>,
    title: String,
    artist: Option<String>,
    album: Option<String>,
    url: Option<String>,
    size: u32,
}

#[derive(Default)]
struct Artwork {
    request: Option<CoverRequest>,
    loading: Option<Loading>,
    cover: Option<Cover>,
}

impl Artwork {
    /// Returns where to put the cover if a new one has to be loaded.
    fn change(&mut self, request: &CoverRequest, cached: bool) -> Option<Loading> {
        if self.request.as_ref() == Some(request) {
            return None;
        }
        // Some players rewrite one local file for every track.
        self.request = Some(request.clone());
        self.cover = None;
        self.loading = (!cached && request.url.is_some()).then(Loading::default);
        self.loading.clone()
    }

    /// Take a finished cover. Returns whether it is still loading.
    fn pending(&mut self) -> bool {
        if let Some(cover) = self.loading.as_ref().and_then(|loading| loading.get()) {
            self.cover = cover.clone();
            self.loading = None;
        }
        self.loading.is_some()
    }
}

struct Face {
    key: CoverRequest,
    icon: Option<String>,
    cover: Option<Cover>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Pose {
    offset: [f32; 2],
    opacity: f32,
}

impl Pose {
    const REST: Self = Self {
        offset: [0.; 2],
        opacity: 1.,
    };

    fn hidden(offset: [f32; 2]) -> Self {
        Self {
            offset,
            opacity: 0.,
        }
    }

    fn interpolate(self, to: Self, t: f32) -> Self {
        let mix = |a: f32, b: f32| a + (b - a) * t;
        Self {
            offset: std::array::from_fn(|i| mix(self.offset[i], to.offset[i])),
            opacity: mix(self.opacity, to.opacity),
        }
    }
}

struct Switch {
    from: [Pose; 2],
    to: [Pose; 2],
    start: Instant,
    profile: Profile,
    finishing: bool,
}

impl Switch {
    fn new(
        mut from: [Pose; 2],
        outgoing: usize,
        direction: [f32; 2],
        reverse: bool,
        start: Instant,
        profile: Profile,
    ) -> Self {
        if !reverse {
            from[1 - outgoing] = Pose::hidden(direction.map(|v| -v));
        }
        let mut to = [Pose::REST; 2];
        to[outgoing] = Pose::hidden(direction);
        Self {
            from,
            to,
            start,
            profile,
            finishing: false,
        }
    }

    fn sample(&self, now: Instant) -> ([Pose; 2], bool) {
        let elapsed = now - self.start;
        let t = self.profile.progress(elapsed) as f32;
        (
            std::array::from_fn(|i| self.from[i].interpolate(self.to[i], t)),
            self.profile.is_complete(elapsed),
        )
    }
}

#[derive(Default)]
struct ScrollGate {
    last_input: Option<Instant>,
    blocked_until: Option<Instant>,
    pending: [f32; 2],
}

/// How far a wheel or touchpad moved the content, in wheel notches.
fn notches(event: &WheelEvent) -> [f32; 2] {
    if event.ticks.is_none() && event.ticks_x.is_none() {
        [event.dx / 30., event.dy / 30.]
    } else {
        [event.ticks_x, event.ticks].map(Option::unwrap_or_default)
    }
}

impl ScrollGate {
    /// Returns the direction to switch in once a gesture amounts to a notch.
    fn step(&mut self, now: Instant, [x, y]: [f32; 2]) -> Option<[f32; 2]> {
        let (direction, amount) = if y.abs() >= x.abs() {
            ([0., -y.signum()], y.abs())
        } else {
            ([-x.signum(), 0.], x.abs())
        };
        if !amount.is_finite() || amount == 0. {
            return None;
        }

        let idle = self
            .last_input
            .replace(now)
            .is_none_or(|last| now - last >= MEDIA_SCROLL_IDLE);
        if self.blocked_until.is_some_and(|until| !idle || now < until) {
            return None;
        }
        self.blocked_until = None;
        if idle || self.pending[0] * direction[0] + self.pending[1] * direction[1] <= 0. {
            self.pending = [0.; 2];
        }
        for (pending, direction) in self.pending.iter_mut().zip(direction) {
            *pending += direction * amount;
        }
        if self.pending[0].abs().max(self.pending[1].abs()) < 1. {
            return None;
        }

        self.pending = [0.; 2];
        self.blocked_until = Some(now + MEDIA_SCROLL_COOLDOWN);
        Some(direction)
    }
}

/// When playback next moves the track by a quarter pixel, or the readout by a second.
fn next_tick(p: &Progress, now: Instant, track: f64, readout: bool) -> Option<Duration> {
    let position = interpolated_position(p, now);
    let length = p.length_us.filter(|length| *length > 0);
    if p.status != PlaybackStatus::Playing || length.is_some_and(|length| position >= length) {
        return None;
    }
    let step = length.map(|length| {
        let step = length as f64 / (track * 4.).max(1.);
        Duration::from_micros(step as u64).max(Duration::from_millis(50))
    });
    let second =
        readout.then(|| Duration::from_micros((1_000_000 - position % 1_000_000).unsigned_abs()));
    step.into_iter().chain(second).min()
}

/// The painted sizes at one shell scale.
#[derive(Clone, Copy)]
struct Metrics {
    border: f32,
    art: f32,
    expanded_art: f32,
}

impl Metrics {
    fn new(scale: f32) -> Self {
        let border = border_width(scale);
        let art = ((32. * scale).round() - 2. * border).max(1.);
        Self {
            border,
            art,
            expanded_art: art * ART_SCALE as f32,
        }
    }
}

pub(super) struct Media {
    track: Option<Box<MediaPlayer>>,
    source_position: Option<(usize, usize)>,
    observed_at: Instant,
    art: Artwork,
    faces: [Option<Face>; 2],
    poses: [Pose; 2],
    selected: usize,
    switching: Option<Switch>,
    scroll_target: Option<(String, [f32; 2])>,
    /// Exists only while playback changes what is drawn.
    tick: Option<Task>,
    wheel: ScrollGate,
}

impl Default for Media {
    fn default() -> Self {
        Self {
            track: None,
            source_position: None,
            observed_at: Instant::now(),
            art: Artwork::default(),
            faces: [None, None],
            poses: [Pose::REST; 2],
            selected: 0,
            switching: None,
            scroll_target: None,
            tick: None,
            wheel: ScrollGate::default(),
        }
    }
}

impl Media {
    pub(super) fn empty(&self) -> bool {
        self.track.is_none()
    }

    pub(super) fn refresh(&mut self, state: &ShellState, selected: Option<&str>) -> bool {
        let (track, source_position) = snapshot(state, selected);
        let changed = self.track.as_deref() != track
            || track.is_some_and(|track| {
                track.status == PlaybackStatus::Playing
                    && self.observed_at != state.media_observed_at
            });
        if changed {
            self.track = track.cloned().map(Box::new);
            // The next poll times the new position.
            self.tick = None;
        }
        self.observed_at = state.media_observed_at;
        let position_changed = self.source_position != source_position;
        self.source_position = source_position;
        changed || position_changed
    }

    fn progress(&self, track: &MediaPlayer) -> Progress {
        Progress {
            position_us: track.position_us,
            length_us: track.length_us,
            status: track.status,
            started_at: Some(self.observed_at),
        }
    }

    /// Load covers and advance clocks before `view`. Returns whether it still moves.
    pub(super) fn poll(
        &mut self,
        me: &Me<Self>,
        scale: f32,
        expansion: f32,
        settings: &Settings,
        visible: bool,
    ) -> bool {
        let Some(track) = self.track.take().filter(|_| visible) else {
            self.tick = None;
            return false;
        };
        let now = Instant::now();
        let metrics = Metrics::new(scale);
        self.update_faces(&track, metrics.expanded_art, settings, me.surface(), now);
        if self.tick.is_none() {
            let bar = f64::from(320. * scale - 2. * metrics.border);
            let ring = f64::from(metrics.art) * std::f64::consts::PI;
            let length = ring + (bar - ring) * f64::from(expansion);
            let length = length * f64::from(outputs::max_scale());
            let delay = next_tick(&self.progress(&track), now, length, expansion > 0.7);
            self.tick = delay.map(|delay| me.after(delay, |media, _| media.tick = None));
        }
        self.track = Some(track);
        self.switching.is_some()
    }

    fn update_faces(
        &mut self,
        track: &MediaPlayer,
        expanded_art: f32,
        settings: &Settings,
        surface: &Handle,
        now: Instant,
    ) {
        let key = CoverRequest {
            service: track.service.clone(),
            track_id: track.track_id.clone(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            url: track.art_url.clone(),
            size: (expanded_art * outputs::max_scale())
                .round()
                .clamp(1., 1024.) as u32,
        };
        let transition = if self.faces[self.selected]
            .as_ref()
            .is_some_and(|face| face.key.service != track.service)
        {
            Transition::MediaPlayerSwitch
        } else {
            Transition::MediaTrackSwitch
        };
        let profile =
            transition.resolve(settings.motion, !ui::reduce_motion(), settings.animation_ms);
        self.poses = [Pose::REST; 2];
        if let Some(switching) = &self.switching {
            let (sample, complete) = switching.sample(now);
            if complete || profile.duration.is_zero() {
                self.switching = None;
                self.faces[1 - self.selected] = None;
            } else {
                self.poses = sample;
            }
        }
        let current = self.selected;
        let other = 1 - current;
        let matches = |index: usize| {
            self.faces[index]
                .as_ref()
                .is_some_and(|face| face.key == key)
        };
        let (same, reverse) = (matches(current), matches(other));
        if let Some(loading) = self.art.change(&key, same || reverse) {
            let (url, size) = (key.url.clone().unwrap_or_default(), key.size);
            let surface = surface.clone();
            ui::work(move || {
                let _ = loading.set(load(&url, size));
                surface.update(|_, _| {});
            });
        }
        let pending = self.art.pending();
        if same {
            if let Some(face) = &mut self.faces[current] {
                face.icon.clone_from(&track.app_icon);
            }
        } else if reverse || !pending {
            let direction = self
                .scroll_target
                .as_ref()
                .filter(|(service, _)| *service == key.service)
                .map_or([0.; 2], |(_, direction)| *direction);
            let no_switch = self.faces[current].as_ref().is_none_or(|face| {
                CoverRequest {
                    size: key.size,
                    ..face.key.clone()
                } == key
            });
            let mut face = || {
                Some(Face {
                    key: key.clone(),
                    icon: track.app_icon.clone(),
                    cover: self.art.cover.take(),
                })
            };
            if profile.duration.is_zero() || no_switch {
                self.switching = None;
                self.poses = [Pose::REST; 2];
                self.faces[current] = face();
                self.faces[other] = None;
            } else if let Some(switching) = self.switching.as_mut().filter(|_| !reverse) {
                // Free one of the two layers quickly before revealing a third track.
                if !switching.finishing {
                    let remaining = switching
                        .profile
                        .duration
                        .saturating_sub(now - switching.start);
                    switching.profile.duration = (profile.duration / 4).min(remaining);
                    switching.from = self.poses;
                    switching.start = now;
                    switching.finishing = true;
                }
            } else {
                if !reverse {
                    self.faces[other] = face();
                }
                let switching = Switch::new(self.poses, current, direction, reverse, now, profile);
                if direction != [0.; 2] {
                    // A long profile or late cover decode can outlast the initial cooldown.
                    self.wheel.blocked_until = self
                        .wheel
                        .blocked_until
                        .map(|until| until.max(now + profile.duration));
                }
                self.poses = switching.from;
                self.switching = Some(switching);
                self.selected = other;
                self.scroll_target = None;
            }
        }
        let reached = |(service, _): &(String, _)| *service == track.service;
        let shown = self.faces[self.selected]
            .as_ref()
            .is_some_and(|face| face.key.service == track.service);
        // The previous track is still here until the island selected the scrolled one.
        if shown && !pending && self.scroll_target.as_ref().is_some_and(reached) {
            self.scroll_target = None;
        }
    }

    /// Switch to the neighbouring source. Returns whether there is one.
    fn scroll(&mut self, event: &WheelEvent, select: &SelectMedia) -> bool {
        let model = ui::model();
        let state = model.read();
        let players = state.media.as_ref().map_or(&[][..], |media| &media.players);
        let Some(track) = self.track.as_ref().filter(|_| players.len() >= 2) else {
            self.wheel = ScrollGate::default();
            return false;
        };
        if let Some(direction) = self.wheel.step(Instant::now(), notches(event)) {
            let from = players
                .iter()
                .position(|p| p.service == track.service)
                .unwrap_or(0);
            let step = (direction[0] + direction[1]) as isize;
            let next = (from as isize + step).rem_euclid(players.len() as isize) as usize;
            let service = players[next].service.clone();
            self.scroll_target = Some((service.clone(), direction));
            select(service);
        }
        true
    }

    /// Each face still in view, with its pose. The current track stands in before the first.
    fn layers<'a>(&'a self, track: &'a MediaPlayer) -> impl Iterator<Item = Layer<'a>> {
        let none = self.faces.iter().all(Option::is_none);
        self.faces
            .iter()
            .zip(self.poses)
            .filter_map(|(face, pose)| {
                face.as_ref().map(|face| Layer {
                    title: &face.key.title,
                    artist: face.key.artist.as_deref(),
                    icon: face.icon.as_deref(),
                    cover: face.cover.as_ref(),
                    pose,
                })
            })
            .chain(none.then(|| Layer {
                title: &track.title,
                artist: track.artist.as_deref(),
                icon: track.app_icon.as_deref(),
                cover: None,
                pose: Pose::REST,
            }))
    }

    #[allow(clippy::too_many_arguments)] // plain view plumbing; a params struct adds no clarity
    pub(super) fn view(
        &self,
        me: &Me<Self>,
        frame: Size,
        scale: f32,
        expansion: f32,
        colors: Colors,
        path: &str,
        select: &SelectMedia,
    ) -> El {
        let Some(track) = self.track.as_deref() else {
            return rune::el();
        };
        let metrics = Metrics::new(scale);
        let inner = kit::size(
            (frame.width - 2. * metrics.border).max(1.),
            (frame.height - 2. * metrics.border).max(1.),
        );
        let geo = MediaGeometry::new(
            inner.width.into(),
            inner.height.into(),
            metrics.art.into(),
            scale.into(),
            expansion.into(),
        );
        let progress = self.progress(track);
        let now = Instant::now();
        let mut root = rune::el()
            .key("media")
            .w_full()
            .h_full()
            .role("group")
            .label(format!("Media: {}", track.title))
            .on_wheel(me.on_with({
                let select = select.clone();
                move |media, event: WheelEvent, _| media.scroll(&event, &select)
            }));
        if let Some((index, total)) = self.source_position {
            root = root.description(format!(
                "Source {index} of {total}. Scroll to switch sources."
            ));
        }
        if geo.expansion > 0. {
            root = root.child(self.details(me, track, metrics, inner.width, scale, colors, path));
            let alpha = ((expansion - 0.7) / 0.3).clamp(0., 1.);
            if alpha > 0. {
                let time = time_readout(&progress, now);
                let time = match self.source_position {
                    Some((index, total)) => {
                        format!("{time}   ·   Source {index}/{total}   ·   Scroll to switch")
                    }
                    None => time,
                };
                let height = 12. * scale;
                root = root.child(
                    styles::label_in(
                        FONT,
                        1.2,
                        &format!("{path} overlay label.circle-scaled-text.media-circle-time"),
                        time,
                        (10. * scale).round(),
                        400.,
                        colors.muted,
                    )
                    .absolute(0., inner.height - (6. * scale).round() - height)
                    .size(inner.width, height)
                    .align(Align::Center)
                    .opacity(alpha),
                );
            }
        }
        root = root.children(self.artwork(track, metrics, geo, colors));
        if let Some((_, total)) = self.source_position
            && expansion < 0.7
        {
            let badge = styles::label_in(
                FONT,
                1.22,
                &format!("{path} overlay label"),
                format!("+{}", total - 1),
                9. * scale,
                700.,
                colors.text,
            );
            let (x, y, side) = (geo.art.x as f32, geo.art.y as f32, geo.art.size as f32);
            root = root.child(
                rune::row()
                    .absolute(x, y + side * 0.5)
                    .w(side)
                    .justify_center()
                    .opacity(1. - expansion / 0.7)
                    .child(
                        rune::row()
                            .radius(6. * scale)
                            .px(2. * scale)
                            .fill(colors.surface.into())
                            .child(badge),
                    ),
            );
        }
        let color = styles::foreground(
            &format!("{path} overlay widget.media-circle-progress"),
            colors.primary,
        );
        let fraction = interpolated_progress(&progress, now);
        root.child(ring(geo, fraction, color))
    }

    /// The title and controls beside the cover, `width` wide with it.
    #[allow(clippy::too_many_arguments)] // plain view plumbing; a params struct adds no clarity
    fn details(
        &self,
        me: &Me<Self>,
        track: &MediaPlayer,
        metrics: Metrics,
        width: f32,
        scale: f32,
        colors: Colors,
        path: &str,
    ) -> El {
        let path = format!("{path} overlay stack scrolledwindow viewport box.media-circle-hover");
        let pad = (PADDING as f32 * scale).round();
        let left = pad + metrics.expanded_art + (4. * scale).round();
        let width = (width - left - pad).max(0.);
        let title_size = ((if scale >= 1.6 { 13. } else { 14. }) * scale).round();
        let artist_size = ((if scale >= 1.6 { 11. } else { 12. }) * scale).round();
        let tooltip: Vec<_> = [
            Some(track.title.as_str()),
            track.artist.as_deref(),
            track.album.as_deref(),
            Some(track.player.as_str()),
        ]
        .into_iter()
        .flatten()
        .filter(|line| !line.trim().is_empty())
        .collect();
        let line = |family, class, text: &str, size, weight, color| {
            let path = format!("{path} box box label.circle-scaled-text{class}");
            styles::label_in(family, 1.2, &path, text, size, weight, color)
                .w(width)
                .truncate()
                .align(Align::Center)
        };
        let labels = self.layers(track).enumerate().map(|(i, layer)| {
            let [x, y] = layer.pose.offset.map(|v| v * 8. * scale);
            let artist = layer.artist.map(|artist| {
                let class = ".dim-label.media-circle-artist";
                let color = colors.muted.alpha(0.65);
                line(FONT, class, artist, artist_size, 400., color)
            });
            rune::col()
                .key(if i == 0 { "first" } else { "second" })
                .absolute(x, y)
                .opacity(layer.pose.opacity)
                .child(line(
                    TITLE_FONT,
                    ".media-circle-title",
                    layer.title,
                    title_size,
                    700.,
                    colors.text,
                ))
                .children(artist)
        });
        let labels = rune::el()
            .key("track-title")
            .size(width, (title_size + artist_size) * 1.2)
            .help(tooltip.join("\n"))
            .children(labels);
        let transport = rune::row()
            .items_center()
            .gap((4. * scale).round())
            .children(
                [Transport::Previous, Transport::Toggle, Transport::Next]
                    .map(|action| action.button(me, track, scale, colors, &path)),
            );
        let column = rune::col()
            .absolute(left, pad)
            .size(width, metrics.expanded_art)
            .center()
            .gap((8. * scale).round());
        styles::apply(&path, column).child(labels).child(transport)
    }

    fn artwork<'a>(
        &'a self,
        track: &'a MediaPlayer,
        metrics: Metrics,
        geo: MediaGeometry,
        colors: Colors,
    ) -> impl Iterator<Item = El> + use<'a> {
        let side = geo.art.size as f32;
        self.layers(track).map(move |layer| {
            let art = match layer.cover {
                Some(cover) => {
                    // Pan inside a fixed circular aperture, with enough overscan
                    // to keep the cropped image filling it throughout the slide.
                    let shift = layer.pose.offset.map(|v| side * 0.12 * v);
                    let margin = shift[0].abs().max(shift[1].abs());
                    let extent = side + 2. * margin;
                    let place = [shift[0] - margin, shift[1] - margin, extent, extent];
                    let cover = &cover[usize::from(side > metrics.art * 1.5)];
                    rune::el().size(side, side).radius(side / 2.).pixels_wrap(
                        cover,
                        place,
                        PixelsWrap::Extend,
                    )
                }
                None => icons::foreign(
                    layer.icon,
                    Icon::Executable,
                    metrics.expanded_art,
                    colors.text,
                )
                .in_circle(side)
                .el(),
            };
            art.absolute(geo.art.x as f32, geo.art.y as f32)
                .opacity(layer.pose.opacity)
                .a11y_hidden()
        })
    }
}

struct Layer<'a> {
    title: &'a str,
    artist: Option<&'a str>,
    icon: Option<&'a str>,
    cover: Option<&'a Cover>,
    pose: Pose,
}

/// The played part of the track, over the whole one once it is a bar.
fn ring(geo: MediaGeometry, fraction: f64, color: Rgba) -> El {
    rune::el()
        .key("progress")
        .absolute(0., 0.)
        .w_full()
        .h_full()
        .inert()
        .a11y_hidden()
        .shape_with(move |_, _| {
            let width = geo.stroke as f32;
            let mut shape = Shape::new();
            if geo.expansion > 0. {
                let whole = color.alpha(0.16 * geo.expansion as f32);
                shape = shape.stroke(points(geo.track, 1.), width, whole.into());
            }
            if fraction > 0. {
                shape = shape.stroke(points(geo.track, fraction), width, color.into());
            }
            shape
        })
}

fn points(track: ProgressTrack, fraction: f64) -> Vec<[f32; 2]> {
    let curved = track.radius * track.sweep > f64::EPSILON;
    let steps = if curved {
        (track.length() * fraction / 1.5).ceil().max(1.) as usize
    } else {
        1
    };
    (0..=steps)
        .map(|i| {
            let (x, y) = track.point(fraction * i as f64 / steps as f64);
            [x as f32, y as f32]
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Previous,
    Toggle,
    Next,
}

impl Transport {
    fn method(self, m: &MediaPlayer) -> Option<&'static str> {
        match self {
            Self::Previous => m.can_go_previous.then_some("Previous"),
            Self::Next => m.can_go_next.then_some("Next"),
            Self::Toggle if m.status == PlaybackStatus::Playing => {
                m.can_pause.then_some("PlayPause")
            }
            // MPRIS requires PlayPause to fail when CanPause is false, even for a stopped stream.
            Self::Toggle => m
                .can_play
                .then_some(if m.can_pause { "PlayPause" } else { "Play" }),
        }
    }

    fn button(
        self,
        me: &Me<Media>,
        track: &MediaPlayer,
        scale: f32,
        colors: Colors,
        path: &str,
    ) -> El {
        let (name, icon) = match self {
            Self::Previous => ("Previous", Icon::Previous),
            Self::Next => ("Next", Icon::Next),
            Self::Toggle if track.status == PlaybackStatus::Playing => ("Pause", Icon::Pause),
            Self::Toggle => ("Play", Icon::Play),
        };
        let toggle = self == Self::Toggle;
        let enabled = self.method(track).is_some();
        let class = if toggle { ".media-circle-play" } else { "" };
        let state = if enabled { "" } else { ":disabled" };
        let path = format!("{path} box box button.media-circle-control{class}{state}");
        let padding = (3. * scale).round();
        let width = ((if toggle { 24. } else { 20. }) * scale).round() + 2. * padding;
        let height = (24. * scale).round() + 2. * padding;
        let (fill, ink) = if toggle {
            (colors.primary, colors.on_primary)
        } else {
            (colors.text.alpha(0.08), colors.text)
        };
        let button = rune::row()
            // One control: the toggle keeps the focus as it changes between play and pause.
            .key(match self {
                Self::Previous => "previous",
                Self::Toggle => "toggle",
                Self::Next => "next",
            })
            .role("button")
            .label(name)
            .size(width, height)
            .center()
            .radius(height / 2.)
            .fill(fill.into());
        let icon = styles::chrome(icon, &path, "", (16. * scale).round(), ink).el();
        if !enabled {
            return styles::apply(&path, button)
                .disabled(true)
                .description("Unavailable")
                .child(icon);
        }
        let service = track.service.clone();
        styles::hover(&path, button)
            .cursor(rune::Cursor::Pointer)
            .focus_ring(1., 1., colors.primary.into())
            .on_press(me.on(move |media: &mut Media, _| {
                let track = media.track.as_deref().filter(|m| m.service == service);
                if let Some(method) = track.and_then(|m| self.method(m)) {
                    let target = service.clone();
                    kit::run(move |permit| {
                        media::control_if(&target, method, &|| permit.is_current())
                    });
                }
            }))
            .child(icon)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_waits_for_both_cooldown_and_idle_and_touchpad_accumulates() {
        let mut gate = ScrollGate::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let down = [0., 1.];
        let notch = [0., -1.];
        let flick = [0., -16. / 30.];

        assert_eq!(gate.step(at(0), notch), Some(down));
        assert_eq!(gate.step(at(59), notch), None);
        assert_eq!(gate.step(at(350), notch), Some(down));
        assert_eq!(gate.step(at(640), notch), None);
        assert_eq!(gate.step(at(700), notch), None, "gesture is still active");
        assert_eq!(
            gate.step(at(850), flick),
            None,
            "small flick is below threshold"
        );
        assert_eq!(
            gate.step(at(1010), flick),
            None,
            "idle resets a partial flick"
        );
        assert_eq!(gate.step(at(1040), flick), Some(down));
        assert_eq!(gate.step(at(1550), [4., 0.]), Some([-1., 0.]));
    }

    #[test]
    fn play_only_stream_starts_without_invoking_play_pause() {
        let mut stream = MediaPlayer {
            player: "radio".into(),
            service: "org.mpris.MediaPlayer2.radio".into(),
            track_id: None,
            lyrics_text: None,
            local_track_uri: None,
            title: "On air".into(),
            artist: None,
            primary_artist: None,
            album: None,
            app_icon: None,
            art_url: None,
            position_us: 0,
            position_reported: true,
            length_us: None,
            can_play: true,
            can_pause: false,
            can_go_next: false,
            can_go_previous: false,
            status: PlaybackStatus::Stopped,
        };
        assert_eq!(Transport::Toggle.method(&stream), Some("Play"));
        stream.status = PlaybackStatus::Playing;
        assert_eq!(Transport::Toggle.method(&stream), None);
        stream.can_pause = true;
        assert_eq!(Transport::Toggle.method(&stream), Some("PlayPause"));
        stream.status = PlaybackStatus::Paused;
        stream.can_play = false;
        assert_eq!(Transport::Toggle.method(&stream), None);
    }

    #[test]
    fn late_cover_cannot_replace_the_latest_request() {
        let mut art = Artwork::default();
        let cover = || Some([1, 1].map(|side| Pixels::from_rgba(side, side, vec![0; 4])));
        let mut key = CoverRequest {
            service: "player".into(),
            track_id: Some("/tracks/old".into()),
            title: "Old track".into(),
            artist: None,
            album: None,
            url: Some("file:///cover.png".into()),
            size: 90,
        };
        let first = art.change(&key, false).unwrap();
        key.track_id = Some("/tracks/new".into());
        let current = art.change(&key, false).unwrap();
        assert!(first.set(cover()).is_ok());
        assert!(art.pending());
        assert!(art.cover.is_none());
        assert!(current.set(cover()).is_ok());
        assert!(!art.pending());
        assert!(art.cover.is_some());
        assert!(art.change(&key, false).is_none(), "the same track again");
        assert!(art.cover.is_some());
        key.url = None;
        assert!(art.change(&key, false).is_none());
        assert!(!art.pending());
        assert!(art.cover.is_none());
    }

    #[test]
    fn directional_switch_reverses_from_both_painted_poses_and_settles() {
        let profile = Profile::CONTENT_IN;
        let start = Instant::now();
        let (down, up) = ([0., 1.], [0., -1.]);
        let forward = Switch::new([Pose::REST; 2], 0, down, false, start, profile);
        assert_eq!(forward.sample(start).0[0], Pose::REST);
        assert_eq!(forward.sample(start).0[1].offset[1], -1.);
        let middle = start + profile.duration / 2;
        let (poses, complete) = forward.sample(middle);
        assert!(!complete && poses[0].offset[1] > 0. && poses[1].offset[1] < 0.);
        let reverse = Switch::new(poses, 1, up, true, middle, profile);
        assert_eq!(reverse.sample(middle), (poses, false));
        assert_eq!(
            reverse.sample(middle + profile.duration),
            ([Pose::REST, Pose::hidden(up)], true)
        );
    }

    #[test]
    fn playback_ticks_only_as_often_as_it_shows() {
        let now = Instant::now();
        let mut p = Progress {
            position_us: 10_250_000,
            length_us: Some(200_000_000),
            status: PlaybackStatus::Playing,
            started_at: Some(now),
        };
        let ms = |ms| Some(Duration::from_millis(ms));
        assert_eq!(next_tick(&p, now, 100., false), ms(500));
        assert_eq!(next_tick(&p, now, 100., true), ms(500));
        assert_eq!(next_tick(&p, now, 10., true), ms(750), "the next second");
        assert_eq!(next_tick(&p, now, 1e6, false), ms(50));
        p.length_us = None;
        assert_eq!(next_tick(&p, now, 100., false), None);
        assert_eq!(next_tick(&p, now, 100., true), ms(750));
        p.length_us = Some(10_250_000);
        assert_eq!(next_tick(&p, now, 100., true), None, "the track ended");
        p.length_us = Some(200_000_000);
        p.status = PlaybackStatus::Paused;
        assert_eq!(next_tick(&p, now, 100., true), None);
    }
}

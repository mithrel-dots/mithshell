//! The host supplies the current circle frame, including its border. Art, controls and
//! playback use the same selection as the dashboard on this output.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, App, Bounds, Context, Entity, FontWeight, LineCap, PathBuilder, PathStyle, Pixels,
    Point, Render, RenderImage, Rgba, Role, ScrollDelta, Size, StrokeOptions, Window, WindowHandle,
    canvas, div, point, prelude::*, px, size,
};

use crate::{
    gpui_shell::{
        Shell, ShellState,
        icons::{self, Icon},
        island::{
            Colors, Island,
            motion::{Profile, Transition},
            run,
        },
        styles,
    },
    media::{
        self,
        cover::load_cover,
        geometry::{ART_SCALE, MediaGeometry, PADDING, ProgressTrack},
        progress::{Progress, interpolated_progress, time_readout},
    },
    motion::duration::{MEDIA_SCROLL_COOLDOWN, MEDIA_SCROLL_IDLE},
    state::{MediaPlayer, PlaybackStatus},
    theme::Generation,
};

use super::Settings;

pub(super) struct Media {
    model: Entity<ShellState>,
    track: Option<Box<MediaPlayer>>,
    source_position: Option<(usize, usize)>,
    observed_at: Instant,
}

impl Media {
    pub(super) fn new(model: &Entity<ShellState>, selected: Option<&str>, cx: &App) -> Self {
        let state = model.read(cx);
        let (track, source_position) = Self::snapshot(state, selected);
        Self {
            model: model.clone(),
            track: track.cloned().map(Box::new),
            source_position,
            observed_at: state.media_observed_at,
        }
    }

    pub(super) fn empty(&self) -> bool {
        self.track.is_none()
    }

    fn snapshot<'a>(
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

    pub(super) fn refresh(&mut self, state: &ShellState, selected: Option<&str>) -> bool {
        let (track, source_position) = Self::snapshot(state, selected);
        let changed = self.track.as_deref() != track
            || track.is_some_and(|track| {
                track.status == PlaybackStatus::Playing
                    && self.observed_at != state.media_observed_at
            });
        if changed {
            self.track = track.cloned().map(Box::new);
        }
        self.observed_at = state.media_observed_at;
        let position_changed = self.source_position != source_position;
        self.source_position = source_position;
        changed || position_changed
    }
}

#[derive(Default)]
struct Artwork {
    request: Option<CoverRequest>,
    generation: Generation,
    pending: bool,
    texture: Option<Arc<RenderImage>>,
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

impl Artwork {
    fn change(&mut self, request: &CoverRequest) -> Option<u64> {
        if self.request.as_ref() == Some(request) {
            return None;
        }
        // Some players rewrite one local file for every track.
        self.request = Some(request.clone());
        self.pending = request.url.is_some();
        self.texture = None;
        Some(self.generation.next())
    }

    fn finish(&mut self, generation: u64, image: Option<Arc<RenderImage>>) -> bool {
        if !self.generation.accepts(generation) {
            return false;
        }
        self.pending = false;
        self.texture = image;
        true
    }
}

struct Face {
    key: CoverRequest,
    icon: Option<String>,
    image: Option<Arc<RenderImage>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Pose {
    offset: Point<f32>,
    opacity: f32,
}

impl Pose {
    const REST: Self = Self {
        offset: Point { x: 0., y: 0. },
        opacity: 1.,
    };

    fn hidden(offset: Point<f32>) -> Self {
        Self {
            offset,
            opacity: 0.,
        }
    }

    fn interpolate(self, to: Self, t: f32) -> Self {
        Self {
            offset: self.offset + (to.offset - self.offset) * t,
            opacity: self.opacity + (to.opacity - self.opacity) * t,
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
        direction: Point<f32>,
        reverse: bool,
        start: Instant,
        profile: Profile,
    ) -> Self {
        if !reverse {
            from[1 - outgoing] = Pose::hidden(direction * -1.);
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
    pending: Point<f32>,
}

impl ScrollGate {
    fn step(&mut self, now: Instant, delta: ScrollDelta) -> Option<Point<f32>> {
        // GPUI's Wayland backend reports a wheel detent as three lines.
        let axis = match delta {
            ScrollDelta::Pixels(p) => point(f32::from(p.x) / 30., f32::from(p.y) / 30.),
            ScrollDelta::Lines(p) => point(p.x / 3., p.y / 3.),
        };
        let (direction, amount) = if axis.y.abs() >= axis.x.abs() {
            (point(0., -axis.y.signum()), axis.y.abs())
        } else {
            (point(-axis.x.signum(), 0.), axis.x.abs())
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
        if idle || self.pending.x * direction.x + self.pending.y * direction.y <= 0. {
            self.pending = Point::default();
        }
        self.pending += direction * amount;
        if self.pending.x.abs().max(self.pending.y.abs()) < 1. {
            return None;
        }

        self.pending = Point::default();
        self.blocked_until = Some(now + MEDIA_SCROLL_COOLDOWN);
        Some(direction)
    }
}

#[derive(Default)]
struct MediaView {
    art: Artwork,
    loading: Option<gpui::Task<()>>,
    faces: [Option<Face>; 2],
    selected: usize,
    switching: Option<Switch>,
    scroll_target: Option<(String, Point<f32>)>,
    tick_pending: bool,
    wheel: ScrollGate,
}

impl MediaView {
    fn update_art(&mut self, key: &CoverRequest, cached: bool, cx: &mut Context<Self>) {
        let Some(generation) = self.art.change(key) else {
            return;
        };
        self.loading.take();
        if cached {
            self.art.finish(generation, None);
            return;
        }
        if let Some(url) = key.url.clone() {
            let size = key.size;
            let worker = cx.background_executor().spawn(async move {
                let mut pixels = load_cover(&url, size)?;
                // GPUI's sprite atlas consumes BGRA, image decoders return RGBA.
                for pixel in pixels.pixels_mut() {
                    pixel.0.swap(0, 2);
                }
                // The atlas has no mipmaps. Prefilter the small face so fine cover details don't alias.
                let small = (f64::from(size) / ART_SCALE).round().max(1.) as u32;
                let compact = image::imageops::resize(
                    &pixels,
                    small,
                    small,
                    image::imageops::FilterType::Lanczos3,
                );
                Some(Arc::new(RenderImage::new(vec![
                    image::Frame::new(compact),
                    image::Frame::new(pixels),
                ])))
            });
            self.loading = Some(cx.spawn(async move |this, cx| {
                let image = worker.await;
                let _ = this.update(cx, |view, cx| {
                    if view.art.finish(generation, image) {
                        cx.notify();
                    }
                });
            }));
        }
    }

    fn drop_face(&mut self, index: usize, window: Option<&mut Window>, cx: &mut App) {
        if let Some(image) = self.faces[index].take().and_then(|face| face.image) {
            cx.drop_image(image, window);
        }
    }

    fn update_faces(
        &mut self,
        track: &MediaPlayer,
        size: u32,
        now: Instant,
        profile: impl Fn(Transition) -> Profile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> [Pose; 2] {
        let key = CoverRequest {
            service: track.service.clone(),
            track_id: track.track_id.clone(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            url: track.art_url.clone(),
            size,
        };
        let profile = profile(
            if self.faces[self.selected]
                .as_ref()
                .is_some_and(|face| face.key.service != track.service)
            {
                Transition::MediaPlayerSwitch
            } else {
                Transition::MediaTrackSwitch
            },
        );
        let mut poses = [Pose::REST; 2];
        if let Some(switching) = &self.switching {
            let (sample, complete) = switching.sample(now);
            if complete || profile.duration.is_zero() {
                self.switching = None;
                self.drop_face(1 - self.selected, Some(window), cx);
            } else {
                poses = sample;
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
        self.update_art(&key, same || reverse, cx);
        if same {
            self.faces[current]
                .as_mut()
                .unwrap()
                .icon
                .clone_from(&track.app_icon);
        } else if reverse || !self.art.pending {
            let direction = self
                .scroll_target
                .as_ref()
                .filter(|(service, _)| service == &key.service)
                .map_or_else(Point::default, |(_, direction)| *direction);
            let no_switch = self.faces[current].as_ref().is_none_or(|face| {
                CoverRequest {
                    size,
                    ..face.key.clone()
                } == key
            });
            if profile.duration.is_zero() || no_switch {
                self.drop_face(current, Some(window), cx);
                self.drop_face(other, Some(window), cx);
                self.switching = None;
                poses = [Pose::REST; 2];
                self.faces[current] = Some(Face {
                    key,
                    icon: track.app_icon.clone(),
                    image: self.art.texture.take(),
                });
            } else if let Some(switching) = self.switching.as_mut().filter(|_| !reverse) {
                // Free one of the two layers quickly before revealing a third track.
                if !switching.finishing {
                    let remaining = switching
                        .profile
                        .duration
                        .saturating_sub(now - switching.start);
                    switching.profile.duration = (profile.duration / 4).min(remaining);
                    switching.from = poses;
                    switching.start = now;
                    switching.finishing = true;
                }
            } else {
                if !reverse {
                    self.faces[other] = Some(Face {
                        key,
                        icon: track.app_icon.clone(),
                        image: self.art.texture.take(),
                    });
                }
                let switching = Switch::new(poses, current, direction, reverse, now, profile);
                if direction != Point::default() {
                    // A long profile or late cover decode can outlast the initial cooldown.
                    self.wheel.blocked_until = self
                        .wheel
                        .blocked_until
                        .map(|until| until.max(now + profile.duration));
                }
                poses = switching.from;
                self.switching = Some(switching);
                self.selected = other;
                self.scroll_target = None;
            }
        }
        if self.faces[self.selected]
            .as_ref()
            .is_some_and(|face| face.key.service == track.service && !self.art.pending)
        {
            self.scroll_target = None;
        }
        if self.switching.is_some() && window.is_visible() {
            window.request_animation_frame();
        }
        poses
    }

    fn schedule_tick(&mut self, delay: Duration, window: &Window, cx: &mut Context<Self>) {
        if self.tick_pending || !window.is_visible() {
            return;
        }
        self.tick_pending = true;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update_in(cx, |view, w, cx| {
                view.tick_pending = false;
                if w.is_visible() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn scroll(
        &mut self,
        delta: ScrollDelta,
        model: &Entity<ShellState>,
        island: MediaHost,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(media) = model
            .read(cx)
            .media
            .as_ref()
            .filter(|m| m.players.len() >= 2)
        else {
            self.wheel = ScrollGate::default();
            return false;
        };
        if let Some(direction) = self.wheel.step(Instant::now(), delta) {
            let selected = island.selected(cx);
            let Some(current) = media.player_for_service(selected) else {
                return false;
            };
            let from = media
                .players
                .iter()
                .position(|p| p.service == current.service)
                .unwrap_or(0);
            let step = (direction.x + direction.y) as isize;
            let next = (from as isize + step).rem_euclid(media.players.len() as isize) as usize;
            let service = media.players[next].service.clone();
            self.scroll_target = Some((service.clone(), direction));
            match island {
                MediaHost::Embedded(root) => root.update(cx, |view, cx| {
                    view.select_media_service(&service, window, cx)
                }),
                MediaHost::Desktop(handle) => {
                    let _ =
                        handle.update(cx, |view, w, cx| view.select_media_service(&service, w, cx));
                }
            }
        }
        true
    }
}

#[allow(clippy::too_many_arguments)] // circle render plumbing
pub(super) fn render(
    media: &Media,
    frame: Size<Pixels>,
    scale: f32,
    expansion: f32,
    surface: &str,
    settings: &Settings,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    // Read the snapshot supplied by Circles::refresh to avoid subscribing to the
    // island's decorative frames or unrelated shell model updates.
    let Some(track) = media.track.as_deref() else {
        return div().into_any_element();
    };
    let model = &media.model;
    let p = Progress {
        position_us: track.position_us,
        length_us: track.length_us,
        status: track.status,
        started_at: Some(media.observed_at),
    };
    let now = Instant::now();
    let fraction = interpolated_progress(&p, now);
    let colors = Colors::from(styles::palette(cx));
    let Colors {
        text,
        muted,
        primary,
        ..
    } = colors;
    let hover = format!("{surface} overlay stack scrolledwindow viewport box.media-circle-hover");
    let progress = styles::foreground(
        cx,
        &format!("{surface} overlay widget.media-circle-progress"),
        primary,
    );
    let border = f32::from(super::surface::border_width(scale));
    let diameter = ((32. * scale).round() - 2. * border).max(1.);
    let expanded_art = diameter * ART_SCALE as f32;
    let geo = MediaGeometry::new(
        (f64::from(frame.width) - 2. * f64::from(border)).max(1.),
        (f64::from(frame.height) - 2. * f64::from(border)).max(1.),
        diameter.into(),
        scale.into(),
        expansion.into(),
    );
    let art_px = px(geo.art.size as f32);
    let art_origin = point(px(geo.art.x as f32), px(geo.art.y as f32));
    let tex_size = (expanded_art * window.scale_factor())
        .round()
        .clamp(1., 1024.) as u32;
    let view = window.use_keyed_state(
        "media-circle-state",
        cx,
        |window, cx: &mut Context<MediaView>| {
            cx.observe_window_visibility(window, |_, _, window, cx| {
                if window.is_visible() {
                    cx.notify();
                }
            })
            .detach();
            cx.on_release(|view, cx| {
                view.drop_face(0, None, cx);
                view.drop_face(1, None, cx);
            })
            .detach();
            MediaView::default()
        },
    );
    let enabled = window.is_visible() && !cx.reduce_motion();
    let profile = |transition: Transition| {
        transition.resolve(settings.motion, enabled, settings.animation_ms)
    };
    let poses = view.update(cx, |this, cx| {
        let poses = this.update_faces(track, tex_size, now, profile, window, cx);
        if p.status == PlaybackStatus::Playing {
            if p.length_us.is_some_and(|n| n > 0) && fraction < 1. {
                this.schedule_tick(Duration::from_millis(50), window, cx);
            } else if p.length_us.is_none_or(|n| n <= 0) && expansion > 0.7 {
                this.schedule_tick(Duration::from_secs(1), window, cx);
            }
        }
        poses
    });
    let faces = &view.read(cx).faces;
    let mut images = [None, None];
    let layers = std::array::from_fn::<_, 2, _>(|i| {
        faces[i].as_ref().map(|face| {
            images[i] = face.image.clone();
            (
                face.key.title.clone(),
                face.key.artist.clone(),
                face.icon.clone(),
            )
        })
    });
    let mut root = div()
        .id("media-circle-content")
        .relative()
        .size_full()
        .overflow_hidden()
        .role(Role::Group)
        .aria_label(format!("Media: {}", track.title))
        .when_some(media.source_position, |s, (index, total)| {
            s.aria_description(format!(
                "Source {index} of {total}. Scroll to switch sources."
            ))
        })
        .font_family("Adwaita Sans")
        .text_color(text);
    if geo.expansion > 0. {
        let pad = (PADDING as f32 * scale).round();
        let title_size = ((if scale >= 1.6 { 13. } else { 14. }) * scale).round();
        let artist_size = ((if scale >= 1.6 { 11. } else { 12. }) * scale).round();
        let lines = [
            Some(track.title.as_str()),
            track.artist.as_deref(),
            track.album.as_deref(),
            Some(track.player.as_str()),
        ]
        .into_iter()
        .flatten()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
        let tooltip =
            move |_: &mut Window, cx: &mut App| cx.new(|_| TrackTooltip(lines.clone())).into();
        let mut labels = div()
            .id("track-title")
            .w_full()
            .relative()
            .h(px((title_size + artist_size) * 1.2))
            .tooltip(tooltip);
        for (i, face) in layers.iter().enumerate() {
            let (title, artist) = match face {
                Some((title, artist, _)) => (title, artist),
                None if i == 0 && layers[1].is_none() => (&track.title, &track.artist),
                None => continue,
            };
            let Pose { offset, opacity } = poses[i];
            labels = labels.child(
                div()
                    .absolute()
                    .left(px(offset.x * 8. * scale))
                    .top(px(offset.y * 8. * scale))
                    .w_full()
                    .opacity(opacity)
                    .text_center()
                    .child(
                        div()
                            .truncate()
                            .font_family("Noto Sans")
                            .font_weight(FontWeight::BOLD)
                            .text_size(px(title_size))
                            .line_height(px(title_size * 1.2))
                            .map(|d| styles::apply(cx, &format!("{hover} box box label.circle-scaled-text.media-circle-title"), d))
                            .child(title.clone()),
                    )
                    .when_some(artist.clone(), |s, artist| {
                        s.child(
                            div()
                                .truncate()
                                .text_size(px(artist_size))
                                .line_height(px(artist_size * 1.2))
                                .text_color(muted.opacity(0.65))
                                .map(|d| styles::apply(cx, &format!("{hover} box box label.circle-scaled-text.dim-label.media-circle-artist"), d))
                                .child(artist),
                        )
                    }),
            );
        }
        let mut transport = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px((4. * scale).round()));
        for action in [Transport::Previous, Transport::Toggle, Transport::Next] {
            transport = transport.child(action.button(model, track, scale, colors, &hover, cx));
        }
        root = root.child(
            div()
                .absolute()
                .top(px(pad))
                .left(px(pad + expanded_art + (4. * scale).round()))
                .right(px(pad))
                .h(px(expanded_art))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px((8. * scale).round()))
                .map(|d| styles::apply(cx, &hover, d))
                .child(labels)
                .child(transport),
        );
        let alpha = ((expansion - 0.7) / 0.3).clamp(0., 1.);
        if alpha > 0. {
            root = root.child(
                div()
                    .absolute()
                    .bottom(px((6. * scale).round()))
                    .left_0()
                    .right_0()
                    .text_center()
                    .opacity(alpha)
                    .text_color(muted)
                    .text_size(px((10. * scale).round()))
                    .line_height(px(12. * scale))
                    .map(|d| {
                        styles::apply(
                            cx,
                            &format!(
                                "{surface} overlay label.circle-scaled-text.media-circle-time"
                            ),
                            d,
                        )
                    })
                    .child(match media.source_position {
                        Some((index, total)) => format!(
                            "{}   ·   Source {index}/{total}   ·   Scroll to switch",
                            time_readout(&p, now)
                        ),
                        None => time_readout(&p, now),
                    }),
            );
        }
    }
    for (i, face) in layers.iter().enumerate() {
        let icon = match face {
            Some((_, _, icon)) => icon,
            None if i == 0 && layers[1].is_none() => &track.app_icon,
            None => continue,
        };
        let Pose { offset, opacity } = poses[i];
        let shift = offset.map(|v| art_px * 0.12 * v);
        root = root.child(
            div()
                .absolute()
                .left(art_origin.x)
                .top(art_origin.y)
                .size(art_px)
                .opacity(opacity)
                .child(if let Some(image) = images[i].take() {
                    canvas(
                        |_, _, _| {},
                        move |art, _, window, _| {
                            // Pan inside a fixed circular aperture, with enough overscan
                            // to keep the cropped image filling it throughout the slide.
                            let margin = shift.x.abs().max(shift.y.abs());
                            let shifted = Bounds::new(
                                art.origin + shift - point(margin, margin),
                                art.size + size(margin * 2., margin * 2.),
                            );
                            let level = usize::from(art_px > px(diameter * 1.5));
                            if let Err(error) = window.paint_image(
                                art,
                                shifted,
                                (art_px / 2.).into(),
                                image,
                                level,
                                false,
                            ) {
                                log::debug!("cannot paint media artwork: {error}");
                            }
                        },
                    )
                    .size_full()
                    .into_any_element()
                } else {
                    icons::foreign(icon.as_deref(), Icon::Executable, px(expanded_art), text)
                        .in_circle(art_px)
                        .into_any_element()
                }),
        );
    }
    if let Some((_, total)) = media.source_position
        && expansion < 0.7
    {
        root = root.child(
            div()
                .absolute()
                .left(art_origin.x)
                .top(art_origin.y + art_px * 0.50)
                .w(art_px)
                .flex()
                .justify_center()
                .opacity(1. - expansion / 0.7)
                .child(
                    div()
                        .rounded_full()
                        .px(px(2. * scale))
                        .bg(colors.surface)
                        .text_color(text)
                        .font_weight(FontWeight::BOLD)
                        .text_size(px(9. * scale))
                        .line_height(px(11. * scale))
                        .child(format!("+{}", total - 1)),
                ),
        );
    }
    let model = model.clone();
    root.child(
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let mut stroke = |fraction, color| {
                    paint_track(
                        geo.track,
                        geo.stroke as f32,
                        fraction,
                        bounds.origin,
                        color,
                        window,
                    )
                };
                if geo.expansion > 0. {
                    stroke(1., progress.opacity(0.16 * geo.expansion as f32));
                }
                if fraction > 0. {
                    stroke(fraction, progress);
                }
            },
        )
        .absolute()
        .size_full(),
    )
    .on_scroll(move |event, window, cx| {
        if let Some(island) = output_island(window, cx)
            && view.update(cx, |this, cx| {
                this.scroll(event.delta, &model, island, window, cx)
            })
        {
            cx.stop_propagation();
        }
    })
    .into_any_element()
}

// A standalone circle controls the desktop island. Within the overview the
// controller is the current window's root, which GPUI already has borrowed.
enum MediaHost {
    Embedded(Entity<Island>),
    Desktop(WindowHandle<Island>),
}
impl MediaHost {
    fn selected<'a>(&self, cx: &'a App) -> Option<&'a str> {
        match self {
            Self::Embedded(root) => root.read(cx),
            Self::Desktop(handle) => handle.read(cx).ok()?,
        }
        .selected_media_service()
    }
}
fn output_island(window: &Window, cx: &App) -> Option<MediaHost> {
    if let Some(root) = window.root::<Island>().flatten() {
        return Some(MediaHost::Embedded(root));
    }
    let display = window.display(cx)?.id();
    cx.try_global::<Shell>()?
        .islands
        .values()
        .find(|(id, _)| *id == display)
        .map(|(_, handle)| MediaHost::Desktop(handle.get()))
}

fn selected_player<'a>(
    model: &Entity<ShellState>,
    window: &Window,
    cx: &'a App,
) -> Option<&'a MediaPlayer> {
    let selected = output_island(window, cx).and_then(|host| host.selected(cx));
    model.read(cx).media.as_ref()?.player_for_service(selected)
}

fn paint_track(
    track: ProgressTrack,
    width: f32,
    fraction: f64,
    origin: Point<Pixels>,
    color: Rgba,
    window: &mut Window,
) {
    let length = track.length();
    if length <= 0. {
        return;
    }
    let at = |f| {
        let (x, y) = track.point(f);
        origin + point(px(x as f32), px(y as f32))
    };
    let mut path = PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width,
        line_cap: LineCap::Round,
        ..Default::default()
    }));
    path.move_to(at(0.));
    let curl = track.radius * track.sweep / 2. / length;
    let radius = point(px(track.radius as f32), px(track.radius as f32));
    if curl > 0. {
        path.arc_to(radius, px(0.), false, false, at(fraction.min(curl)));
    }
    if fraction > curl && track.straight > 0. {
        path.line_to(at(fraction.min(1. - curl)));
    }
    if curl > 0. && fraction > 1. - curl {
        path.arc_to(radius, px(0.), false, false, at(fraction));
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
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
        model: &Entity<ShellState>,
        track: &MediaPlayer,
        scale: f32,
        colors: Colors,
        hover: &str,
        cx: &mut App,
    ) -> gpui::Stateful<gpui::Div> {
        let Colors {
            text,
            primary,
            on_primary,
            ..
        } = colors;
        let (name, icon) = match self {
            Self::Previous => ("Previous", Icon::Previous),
            Self::Next => ("Next", Icon::Next),
            Self::Toggle if track.status == PlaybackStatus::Playing => ("Pause", Icon::Pause),
            Self::Toggle => ("Play", Icon::Play),
        };
        let toggle = self == Self::Toggle;
        let padding = (3. * scale).round();
        let enabled = self.method(track).is_some();
        let play_class = if toggle { ".media-circle-play" } else { "" };
        let disabled = if enabled { "" } else { ":disabled" };
        let path = format!("{hover} box box button.media-circle-control{play_class}{disabled}");
        let model = model.clone();
        let service = track.service.clone();
        div()
            .id(name)
            .aria_label(name)
            .role(Role::Button)
            .w(px(
                ((if toggle { 24. } else { 20. }) * scale).round() + 2. * padding
            ))
            .h(px((24. * scale).round() + 2. * padding))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(if toggle { primary } else { text.opacity(0.08) })
            .when(!enabled, |s| s.opacity(0.4).aria_description("Unavailable"))
            .map(|d| styles::apply(cx, &path, d))
            .child(styles::chrome(
                cx,
                icon,
                &path,
                "",
                px((16. * scale).round()),
                if toggle { on_primary } else { text },
            ))
            .when(enabled, |s| {
                s.focusable()
                    .tab_stop(true)
                    .cursor_pointer()
                    .hover(|s| {
                        styles::apply(
                            cx,
                            &format!("{path}:hover"),
                            s.bg(if toggle {
                                primary.blend(gpui::rgba(0xffffff20))
                            } else {
                                primary.opacity(0.22)
                            }),
                        )
                    })
                    .active(|s| {
                        styles::apply(
                            cx,
                            &format!("{path}:hover:active"),
                            s.bg(if toggle {
                                primary.blend(gpui::rgba(0x00000019))
                            } else {
                                primary.opacity(0.32)
                            }),
                        )
                    })
                    .focus_visible(|s| {
                        styles::apply(
                            cx,
                            &format!("{path}:focus:focus-visible"),
                            s.border_1().border_color(primary),
                        )
                    })
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        if let Some(method) = selected_player(&model, window, cx)
                            .filter(|m| m.service == service)
                            .and_then(|m| self.method(m))
                        {
                            let target = service.clone();
                            run(cx, move |permit| {
                                media::control_if(&target, method, &|| permit.is_current())
                            });
                        }
                    })
            })
    }
}

struct TrackTooltip(Vec<String>);
impl Render for TrackTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .rounded_md()
            .p_2()
            .bg(gpui::rgba(0x161619f5))
            .text_color(gpui::white())
            .text_size(px(14.))
            .max_w(px(420.))
            .children(
                self.0
                    .iter()
                    .cloned()
                    .map(|line| div().truncate().child(line)),
            )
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
        let down = point(0., 1.);
        let notch = ScrollDelta::Lines(point(0., -3.));
        let flick = ScrollDelta::Pixels(point(px(0.), px(-16.)));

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
        assert_eq!(
            gate.step(at(1550), ScrollDelta::Lines(point(12., 0.))),
            Some(point(-1., 0.))
        );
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
        let texture = Arc::new(RenderImage::new([image::Frame::new(
            image::RgbaImage::new(1, 1),
        )]));
        let mut key = CoverRequest {
            service: "player".into(),
            track_id: Some("/tracks/old".into()),
            title: "Old track".into(),
            artist: None,
            album: None,
            url: Some("file:///cover.png".into()),
            size: 90,
        };
        let first = art.change(&key).unwrap();
        assert!(art.finish(first, Some(texture.clone())));
        key.track_id = Some("/tracks/new".into());
        let current = art.change(&key).unwrap();
        assert!(art.pending);
        assert!(!art.finish(first, Some(texture)));
        assert!(art.finish(current, None));
        assert!(!art.pending);
        assert!(art.texture.is_none());
        assert!(art.change(&key).is_none());
        key.url = None;
        assert!(art.change(&key).is_some());
        assert!(!art.finish(current, None));
    }

    #[test]
    fn directional_switch_reverses_from_both_painted_poses_and_settles() {
        let profile = Profile::CONTENT_IN;
        let start = Instant::now();
        let down = point(0., 1.);
        let forward = Switch::new([Pose::REST; 2], 0, down, false, start, profile);
        assert_eq!(
            forward.sample(start),
            ([Pose::REST, Pose::hidden(down * -1.)], false)
        );
        let middle = start + profile.duration / 2;
        let (poses, complete) = forward.sample(middle);
        assert!(!complete && poses[0].offset.y > 0. && poses[1].offset.y < 0.);
        let reverse = Switch::new(poses, 1, down * -1., true, middle, profile);
        assert_eq!(reverse.sample(middle), (poses, false));
        assert_eq!(
            reverse.sample(middle + profile.duration),
            ([Pose::REST, Pose::hidden(down * -1.)], true)
        );
    }
}

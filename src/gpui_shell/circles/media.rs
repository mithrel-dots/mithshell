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
        island::{Colors, Island, run},
        styles,
    },
    media::{
        self,
        cover::load_cover,
        geometry::{ART_SCALE, MediaGeometry, PADDING, ProgressTrack},
        progress::{Progress, interpolated_progress, time_readout},
    },
    state::{MediaPlayer, PlaybackStatus},
    theme::Generation,
};

#[derive(Default)]
struct Artwork {
    request: Option<CoverRequest>,
    generation: Generation,
    texture: Option<Arc<RenderImage>>,
}

struct CoverRequest {
    service: String,
    title: String,
    url: String,
    size: u32,
}

impl Artwork {
    fn change(
        &mut self,
        service: &str,
        title: &str,
        url: Option<&str>,
        size: u32,
    ) -> Option<(u64, Option<Arc<RenderImage>>)> {
        let old = self
            .request
            .as_ref()
            .map(|r| (r.service.as_str(), r.title.as_str(), r.url.as_str(), r.size));
        if old == url.map(|u| (service, title, u, size)) {
            return None;
        }
        // Some players rewrite one local file for every track.
        self.request = url.map(|u| CoverRequest {
            service: service.to_owned(),
            title: title.to_owned(),
            url: u.to_owned(),
            size,
        });
        Some((self.generation.next(), self.texture.take()))
    }

    fn finish(&mut self, generation: u64, image: Option<Arc<RenderImage>>) -> bool {
        if !self.generation.accepts(generation) {
            return false;
        }
        self.texture = image;
        true
    }
}

#[derive(Default)]
struct MediaView {
    art: Artwork,
    loading: Option<gpui::Task<()>>,
    tick_pending: bool,
    wheel: f32,
}

impl MediaView {
    fn update_art(
        &mut self,
        service: &str,
        title: &str,
        url: Option<&str>,
        size: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((generation, old)) = self.art.change(service, title, url, size) else {
            return;
        };
        self.loading.take();
        if let Some(old) = old {
            cx.drop_image(old, Some(window));
        }
        if let Some(request) = self.art.request.as_ref() {
            let url = request.url.clone();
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
        island: WindowHandle<Island>,
        cx: &mut App,
    ) -> bool {
        let Some(media) = model
            .read(cx)
            .media
            .as_ref()
            .filter(|m| m.players.len() >= 2)
        else {
            self.wheel = 0.;
            return false;
        };
        // The pinned Wayland backend emits three lines or 30 logical pixels per wheel detent.
        let axis = match delta {
            ScrollDelta::Pixels(p) => point(f32::from(p.x) / 30., f32::from(p.y) / 30.),
            ScrollDelta::Lines(p) => point(p.x / 3., p.y / 3.),
        };
        let delta = if axis.y.abs() >= axis.x.abs() {
            -axis.y
        } else {
            -axis.x
        };
        if !delta.is_finite() || delta == 0. {
            return false;
        }
        if delta.signum() != self.wheel.signum() {
            self.wheel = 0.;
        }
        self.wheel += delta;
        let steps = self.wheel.trunc().clamp(-32., 32.) as isize;
        self.wheel = self.wheel.fract();
        if steps != 0 {
            let selected = island
                .read(cx)
                .ok()
                .and_then(Island::selected_media_service);
            let Some(current) = media.player_for_service(selected) else {
                return false;
            };
            let from = media
                .players
                .iter()
                .position(|p| p.service == current.service)
                .unwrap_or(0);
            let next = (from as isize + steps).rem_euclid(media.players.len() as isize) as usize;
            let service = media.players[next].service.clone();
            let _ = island.update(cx, |island, window, cx| {
                island.select_media_service(&service, window, cx);
            });
        }
        true
    }
}

pub(in crate::gpui_shell) fn render(
    model: &Entity<ShellState>,
    frame: Size<Pixels>,
    scale: f32,
    expansion: f32,
    surface: &str,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let state = model.read(cx);
    let Some(track) = selected_player(model, window, cx)
        .filter(|m| !m.title.trim().is_empty() && !m.service.trim().is_empty())
        .cloned()
    else {
        return div().into_any_element();
    };
    let p = Progress {
        position_us: track.position_us,
        length_us: track.length_us,
        status: track.status,
        started_at: Some(state.media_observed_at),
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
    let service = track.service.clone();
    let track_name = track.title.clone();
    let url = track.art_url.clone();
    let icon = track.app_icon.clone();
    let mut root = div()
        .id("media-circle-content")
        .relative()
        .size_full()
        .overflow_hidden()
        .role(Role::Group)
        .aria_label(format!("Media: {}", track.title))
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
        let title = div()
            .id("track-title")
            .w_full()
            .truncate()
            .text_center()
            .font_family("Noto Sans")
            .font_weight(FontWeight::BOLD)
            .text_size(px(title_size))
            .line_height(px(title_size * 1.2))
            .map(|d| {
                styles::apply(
                    cx,
                    &format!("{hover} box box label.circle-scaled-text.media-circle-title"),
                    d,
                )
            })
            .tooltip(tooltip)
            .child(track.title.clone());
        let labels = div()
            .w_full()
            .child(title)
            .when_some(track.artist.clone(), |s, artist| {
                s.child(
                    div()
                        .w_full()
                        .truncate()
                        .text_center()
                        .text_size(px(artist_size))
                        .line_height(px(artist_size * 1.2))
                        .text_color(muted.opacity(0.65))
                        .map(|d| styles::apply(cx, &format!("{hover} box box label.circle-scaled-text.dim-label.media-circle-artist"), d))
                        .child(artist),
                )
            });
        let mut transport = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px((4. * scale).round()));
        for action in [Transport::Previous, Transport::Toggle, Transport::Next] {
            transport = transport.child(action.button(model, &track, scale, colors, &hover, cx));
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
                    .child(time_readout(&p, now)),
            );
        }
    }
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
                if let Some(image) = view.art.texture.take() {
                    cx.drop_image(image, None);
                }
            })
            .detach();
            MediaView::default()
        },
    );
    let image = view.update(cx, |this, cx| {
        this.update_art(&service, &track_name, url.as_deref(), tex_size, window, cx);
        if p.status == PlaybackStatus::Playing {
            if p.length_us.is_some_and(|n| n > 0) && fraction < 1. {
                this.schedule_tick(Duration::from_millis(50), window, cx);
            } else if p.length_us.is_none_or(|n| n <= 0) && expansion > 0.7 {
                this.schedule_tick(Duration::from_secs(1), window, cx);
            }
        }
        this.art.texture.clone()
    });
    let art_origin = point(px(geo.art.x as f32), px(geo.art.y as f32));
    if image.is_none() {
        root = root.child(
            div()
                .absolute()
                .left(art_origin.x)
                .top(art_origin.y)
                .size(art_px)
                .child(
                    icons::foreign(icon.as_deref(), Icon::Executable, px(expanded_art), text)
                        .in_circle(art_px),
                ),
        );
    }
    let model = model.clone();
    root.child(
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                if let Some(image) = image {
                    let art = Bounds::new(bounds.origin + art_origin, size(art_px, art_px));
                    let level = usize::from(art_px > px(diameter * 1.5));
                    if let Err(error) =
                        window.paint_image(art, art, (art_px / 2.).into(), image, level, false)
                    {
                        log::debug!("cannot paint media artwork: {error}");
                    }
                }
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
            && view.update(cx, |this, cx| this.scroll(event.delta, &model, island, cx))
        {
            cx.stop_propagation();
        }
    })
    .into_any_element()
}

fn output_island(window: &Window, cx: &App) -> Option<WindowHandle<Island>> {
    let display = window.display(cx)?.id();
    cx.try_global::<Shell>()?
        .islands
        .values()
        .find(|(id, _)| *id == display)
        .map(|(_, handle)| handle.get())
}

fn selected_player<'a>(
    model: &Entity<ShellState>,
    window: &Window,
    cx: &'a App,
) -> Option<&'a MediaPlayer> {
    let selected = output_island(window, cx)
        .and_then(|handle| handle.read(cx).ok())
        .and_then(Island::selected_media_service);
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
    fn play_only_stream_starts_without_invoking_play_pause() {
        let mut stream = MediaPlayer {
            player: "radio".into(),
            service: "org.mpris.MediaPlayer2.radio".into(),
            title: "On air".into(),
            artist: None,
            album: None,
            app_icon: None,
            art_url: None,
            position_us: 0,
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
    fn late_cover_and_failed_new_cover_leave_only_the_current_fallback() {
        let mut art = Artwork::default();
        let texture = Arc::new(RenderImage::new([image::Frame::new(
            image::RgbaImage::new(1, 1),
        )]));
        let (first, _) = art
            .change("player", "Old track", Some("file:///cover.png"), 90)
            .unwrap();
        assert!(art.finish(first, Some(texture.clone())));
        let (current, released) = art
            .change("player", "New track", Some("file:///cover.png"), 90)
            .unwrap();
        assert_eq!(released.unwrap().id, texture.id);
        assert!(
            art.texture.is_none(),
            "fall back while the new cover is loading"
        );
        assert!(!art.finish(first, Some(texture)));
        assert!(art.finish(current, None));
        assert!(art.texture.is_none());
        assert!(
            art.change("player", "New track", Some("file:///cover.png"), 90)
                .is_none()
        );
        assert!(art.change("player", "New track", None, 90).is_some());
        assert!(!art.finish(current, None));
    }
}

//! Shared widget data and a transparent, output-pinned Bottom layer per monitor.

mod github;
mod local;
mod lyrics;
mod notes;

use std::{
    collections::HashMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    App, AppContext, Bounds, Context, DisplayId, Entity, IntoElement, Pixels, Render, RenderImage,
    Size, Task, Window, WindowHandle, div,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    px,
};

use super::{ShellState, action_permit, desktop_widgets, island, layers};
use crate::{
    config::{AppConfig, DesktopWidgetsConfig, ShellConfig, expand_home},
    media::{
        self,
        cover::load_cover,
        progress::{Progress, interpolated_position},
    },
    motion::{Profile, Transition},
    state::{
        HardwareSnapshot, MediaPlayer, MediaState, PlaybackStatus, SystemInfoState, WeatherState,
    },
};

use desktop_widgets::{
    DesktopData, DesktopHost, DesktopTask, GinkgoNotes, GitHubSnapshot, LyricsFrame, MediaAction,
    Shown,
};
use local::LocalData;

#[derive(Default)]
pub(super) struct Hosts {
    visibility: Visibility,
    runtime: Option<Entity<Runtime>>,
    windows: HashMap<String, (DisplayId, Size<Pixels>, WindowHandle<Desktop>)>,
}

#[derive(Clone, Copy, Default)]
struct Visibility {
    hidden: bool,
    fade: Option<(Instant, f32, Profile)>,
}

impl Visibility {
    fn sample(self, now: Instant) -> (f32, bool) {
        let target = f32::from(!self.hidden);
        let Some((start, from, profile)) = self.fade else {
            return (target, false);
        };
        let elapsed = now.duration_since(start);
        if profile.is_complete(elapsed) {
            return (target, false);
        }
        let progress = profile.progress(elapsed) as f32;
        (from + (target - from) * progress, true)
    }

    fn toggle(&mut self, now: Instant, shell: &ShellConfig, animate: bool) {
        let (from, _) = self.sample(now);
        self.hidden = !self.hidden;
        let transition = if self.hidden {
            Transition::ContentOut
        } else {
            Transition::ContentIn
        };
        let mut profile = transition.resolve(shell.motion, animate, shell.animation_ms);
        let distance = (f32::from(!self.hidden) - from).abs();
        profile.duration = profile.duration.mul_f32(distance);
        self.fade = (!profile.duration.is_zero()).then_some((now, from, profile));
    }
}

impl Hosts {
    pub fn toggle(&mut self, shell: &ShellConfig, cx: &mut App) -> &'static str {
        self.visibility
            .toggle(Instant::now(), shell, !cx.reduce_motion());
        if let Some(runtime) = &self.runtime {
            runtime.update(cx, |runtime, cx| {
                runtime.visibility = self.visibility;
                cx.notify();
            });
        }
        if self.visibility.hidden {
            "desktop widgets hidden"
        } else {
            "desktop widgets shown"
        }
    }

    pub fn reconcile(
        &mut self,
        app_config: &AppConfig,
        config_path: &Path,
        available: &HashMap<String, (DisplayId, Size<Pixels>)>,
        model: &Entity<ShellState>,
        cx: &mut App,
    ) {
        let config = &app_config.desktop_widgets;
        let config = (config.enabled() && !available.is_empty()).then(|| {
            let mut config = config.clone();
            for path in [
                &mut config.tasks_file,
                &mut config.agenda_file,
                &mut config.disk_path,
            ]
            .into_iter()
            .flatten()
            .chain(config.disks.iter_mut().map(|disk| &mut disk.mount_point))
            {
                *path = expand_home(std::mem::take(path));
                if path.is_relative() {
                    *path = config_path.parent().unwrap_or(Path::new(".")).join(&*path);
                }
            }
            config
        });
        if config.as_ref()
            != self
                .runtime
                .as_ref()
                .map(|runtime| &runtime.read(cx).config)
        {
            if let Some(runtime) = &self.runtime {
                runtime.update(cx, |runtime, _| {
                    runtime.lyrics_request = None;
                    runtime.lyrics_tick = None;
                });
            }
            for (_, _, handle) in self.windows.drain().map(|(_, window)| window) {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            self.runtime = config.map(|config| {
                cx.new(|cx| Runtime::new(config, model.clone(), self.visibility, cx))
            });
        }
        let Some(runtime) = &self.runtime else {
            return;
        };
        self.windows.retain(|name, (display, size, handle)| {
            if let Some(&(live_display, live_size)) = available.get(name)
                && live_display == *display
            {
                return handle
                    .update(cx, |view, window, cx| {
                        let inset = island::desktop_top_inset(app_config, name, live_size);
                        if replace_if_changed(&mut view.reserved_top, &inset) {
                            cx.notify();
                        }
                        if *size != live_size {
                            *size = live_size;
                            window.resize(live_size);
                        }
                    })
                    .is_ok();
            }
            let _ = handle.update(cx, |_, window, _| window.remove_window());
            false
        });
        for (name, &(display, size)) in available {
            if self.windows.contains_key(name) {
                continue;
            }
            match Desktop::open(
                display,
                size,
                island::desktop_top_inset(app_config, name, size),
                runtime.clone(),
                cx,
            ) {
                Ok(window) => {
                    self.windows.insert(name.clone(), (display, size, window));
                }
                Err(error) => log::error!("cannot open desktop widgets on {name}: {error:#}"),
            }
        }
    }
}

pub(super) struct Desktop {
    runtime: Entity<Runtime>,
    reserved_top: Pixels,
    displayed_service: Option<String>,
    displayed_tasks: Vec<DesktopTask>,
}

impl Desktop {
    fn open(
        output: DisplayId,
        size: Size<Pixels>,
        reserved_top: Pixels,
        runtime: Entity<Runtime>,
        cx: &mut App,
    ) -> anyhow::Result<WindowHandle<Self>> {
        let layer = LayerShellOptions {
            namespace: "mithshell-desktop-widgets".into(),
            layer: Layer::Bottom,
            anchor: Anchor::TOP | Anchor::RIGHT | Anchor::BOTTOM | Anchor::LEFT,
            exclusive_zone: Some(px(-1.)),
            keyboard_interactivity: KeyboardInteractivity::None,
            ..Default::default()
        };
        cx.open_window(layers::options(output, size, layer, cx)?, |window, cx| {
            window.set_input_region(Some(&[]));
            cx.new(|cx: &mut Context<Self>| {
                cx.observe(&runtime, |_, _, cx| cx.notify()).detach();
                Self {
                    runtime,
                    reserved_top,
                    displayed_service: None,
                    displayed_tasks: Vec::new(),
                }
            })
        })
    }
}

impl DesktopHost for Desktop {
    fn data<'a>(&self, cx: &'a App) -> DesktopData<'a> {
        let runtime = self.runtime.read(cx);
        let media = runtime.media.as_ref();
        let media_position_us = runtime.media_position();
        DesktopData {
            shown: Shown {
                clock: runtime.config.clock,
                weather: runtime.config.weather,
                tasks: runtime.config.tasks || runtime.config.ginkgo_notes,
                agenda: runtime.config.agenda,
                system: runtime.config.system,
                now_playing: runtime.config.now_playing,
                lyrics: runtime.config.lyrics,
                github: runtime.config.github,
            },
            now: &runtime.now,
            reserved_top: self.reserved_top,
            weather: runtime.weather.as_ref(),
            weather_failed: runtime.weather_failed,
            tasks: &runtime.local.tasks,
            notes: runtime.config.ginkgo_notes.then_some(&runtime.notes),
            agenda: &runtime.local.agenda,
            hardware: &runtime.hardware,
            system_info: runtime.system_info.as_ref(),
            disk_percent: runtime.local.disk_percent,
            disks: &runtime.local.disks,
            media,
            media_position_us,
            lyrics: runtime.lyrics_frame(media_position_us),
            art: runtime.art.clone(),
            github: runtime.github.as_ref(),
        }
    }

    fn set_input_regions(window: &mut Window, regions: Vec<Bounds<Pixels>>) {
        window.set_input_region_for_next_frame(regions);
    }

    fn toggle_task(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.runtime.read(cx).visibility.hidden
            && let Some(permit) = action_permit(cx)
            && let Some(task) = self.displayed_tasks.iter().find(|task| task.index == index)
        {
            self.runtime.update(cx, |runtime, cx| {
                runtime.toggle(task.clone(), permit, cx);
            });
        }
    }

    fn media_action(&mut self, action: MediaAction, cx: &mut Context<Self>) {
        let runtime = self.runtime.read(cx);
        if runtime.visibility.hidden {
            return;
        }
        let Some(media) = runtime
            .model
            .read(cx)
            .media
            .as_ref()
            .filter(|media| self.displayed_service.as_deref() == Some(media.service.as_str()))
        else {
            return;
        };
        let method = match action {
            MediaAction::Previous if media.can_go_previous => "Previous",
            MediaAction::Next if media.can_go_next => "Next",
            MediaAction::PlayPause
                if media.status == PlaybackStatus::Playing && media.can_pause =>
            {
                "Pause"
            }
            MediaAction::PlayPause if media.status != PlaybackStatus::Playing && media.can_play => {
                "Play"
            }
            _ => return,
        };
        let service = media.service.clone();
        island::run(cx, move |permit| {
            media::control_if(&service, method, &|| permit.is_current())
        });
    }
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let runtime = self.runtime.read(cx);
        let visibility = runtime.visibility;
        let (opacity, animating) = visibility.sample(Instant::now());
        if !runtime.locked && animating {
            window.request_animation_frame();
        }
        if runtime.locked || opacity <= 0. {
            Self::set_input_regions(window, Vec::new());
            return div().into_any_element();
        }
        self.displayed_service = runtime.media.as_ref().map(|media| media.service.clone());
        self.displayed_tasks.clone_from(&runtime.local.tasks);
        desktop_widgets::render(self, opacity, !visibility.hidden, window, cx).into_any_element()
    }
}

struct Runtime {
    visibility: Visibility,
    config: DesktopWidgetsConfig,
    model: Entity<ShellState>,
    locked: bool,
    now: glib::DateTime,
    local: LocalData,
    local_revision: u64,
    task_write: Option<Task<()>>,
    local_poll: Option<Task<()>>,
    github_poll: Option<Task<()>>,
    notes: GinkgoNotes,
    notes_poll: Option<Task<()>>,
    weather: Option<WeatherState>,
    weather_failed: bool,
    hardware: HardwareSnapshot,
    system_info: Option<SystemInfoState>,
    media: Option<MediaState>,
    media_observed_at: Instant,
    art: Option<Arc<RenderImage>>,
    art_load: Option<Task<()>>,
    lyrics_request: Option<lyrics::Request>,
    lyrics_document: Option<Arc<lyrics::Document>>,
    lyrics_cache: lyrics::Cache,
    lyrics_load: Option<Task<()>>,
    lyrics_tick: Option<Task<()>>,
    github: Option<GitHubSnapshot>,
}

impl Runtime {
    fn new(
        config: DesktopWidgetsConfig,
        model: Entity<ShellState>,
        visibility: Visibility,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut runtime = Self {
            visibility,
            config,
            model,
            locked: false,
            now: glib::DateTime::now_local()
                .or_else(|_| glib::DateTime::now_utc())
                .expect("system clock in GLib date range"),
            local: LocalData::default(),
            local_revision: 0,
            task_write: None,
            local_poll: None,
            github_poll: None,
            notes: GinkgoNotes::Loading,
            notes_poll: None,
            weather: None,
            weather_failed: false,
            hardware: HardwareSnapshot::default(),
            system_info: None,
            media: None,
            media_observed_at: Instant::now(),
            art: None,
            art_load: None,
            lyrics_request: None,
            lyrics_document: None,
            lyrics_cache: lyrics::Cache::default(),
            lyrics_load: None,
            lyrics_tick: None,
            github: None,
        };
        runtime.refresh(cx);
        cx.observe(&runtime.model, |runtime, _, cx| runtime.refresh(cx))
            .detach();
        if shows_minute_labels(&runtime.config)
            || runtime.config.tasks
            || runtime.config.system
            || runtime.config.now_playing
            || runtime.config.lyrics
        {
            runtime.start_local(cx);
        }
        if runtime.config.github
            && let Some(login) = runtime
                .config
                .github_user
                .clone()
                .filter(|name| !name.trim().is_empty())
        {
            runtime.github_poll = Some(Self::start_github(login, cx));
        }
        if runtime.config.ginkgo_notes {
            runtime.notes_poll = Some(Self::start_notes(cx));
        }
        runtime
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let state = self.model.read(cx);
        let locked = state.locked.get();
        let lock_changed = self.locked != locked;
        let mut changed = lock_changed;
        self.locked = locked;
        if self.config.weather {
            changed |= replace_if_changed(&mut self.weather, &state.weather);
            changed |= replace_if_changed(&mut self.weather_failed, &state.weather_failed);
        }
        if self.config.system {
            changed |= replace_if_changed(&mut self.hardware, &state.system.hardware);
            changed |= replace_if_changed(&mut self.system_info, &state.system.info);
        }
        if self.config.now_playing || self.config.lyrics {
            let media = state
                .media
                .as_ref()
                .filter(|media| !media.title.trim().is_empty());
            let art_changed = self.config.now_playing && !same_cover(self.media.as_ref(), media);
            let playback_changed = self.media.as_ref() != media
                || (media.is_some() && self.media_observed_at != state.media_observed_at);
            if playback_changed {
                self.media = media.cloned();
                self.media_observed_at = state.media_observed_at;
                changed = true;
            }
            if art_changed {
                self.load_art(cx);
            }
            if self.config.lyrics && (playback_changed || lock_changed) {
                self.refresh_lyrics(cx);
                self.schedule_lyrics_tick(cx);
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn active_player(&self) -> Option<&MediaPlayer> {
        let media = self.media.as_ref()?;
        media.player_for_service(Some(&media.service))
    }

    fn media_position(&self) -> Option<i64> {
        let media = self.media.as_ref()?;
        Some(interpolated_position(
            &Progress {
                position_us: media.position_us,
                length_us: media.length_us,
                status: media.status,
                started_at: Some(self.media_observed_at),
            },
            Instant::now(),
        ))
    }

    fn lyrics_frame(&self, position: Option<i64>) -> Option<LyricsFrame<'_>> {
        if self.locked || !self.config.lyrics {
            return None;
        }
        self.lyrics_request.as_ref()?;
        let position =
            position.filter(|_| self.active_player().is_some_and(|p| p.position_reported));
        Some(
            self.lyrics_document
                .as_ref()
                .map_or(LyricsFrame::Loading, |doc| doc.frame(position)),
        )
    }

    fn refresh_lyrics(&mut self, cx: &Context<Self>) {
        let track = self
            .active_player()
            .filter(|player| !self.locked && player.status != PlaybackStatus::Stopped)
            .map(lyrics::Track::from);
        if self.lyrics_request.as_ref().map(|request| &request.track) == track.as_ref() {
            return;
        }
        // Replacing the request invalidates pending I/O, even after an A → B → A switch.
        self.lyrics_request = track.map(lyrics::Request::new);
        self.lyrics_document = self
            .lyrics_request
            .as_ref()
            .and_then(|request| self.lyrics_cache.get(&request.track));
        self.load_lyrics(cx);
    }

    fn load_lyrics(&mut self, cx: &Context<Self>) {
        if self.lyrics_load.is_some() || self.lyrics_document.is_some() {
            return;
        }
        let Some(request) = self.lyrics_request.as_ref() else {
            return;
        };
        let track = request.track.clone();
        let token = request.token();
        let remote = self.config.lyrics_remote;
        self.lyrics_load = Some(cx.spawn(async move |this, cx| {
            // Debounce rapidly changing streaming metadata before starting network I/O.
            if remote {
                cx.background_executor()
                    .timer(Duration::from_millis(350))
                    .await;
            }
            let live = token.clone();
            let result = cx
                .background_spawn(async move { lyrics::load(&track, remote, &live) })
                .await;
            let _ = this.update(cx, |runtime, cx| {
                runtime.lyrics_load = None;
                if token.load(std::sync::atomic::Ordering::Acquire)
                    && let Some(request) = runtime.lyrics_request.as_ref()
                {
                    let document = Arc::new(result);
                    runtime
                        .lyrics_cache
                        .insert(request.track.clone(), document.clone());
                    runtime.lyrics_document = Some(document);
                    runtime.schedule_lyrics_tick(cx);
                    cx.notify();
                } else {
                    runtime.load_lyrics(cx);
                }
            });
        }));
    }

    fn schedule_lyrics_tick(&mut self, cx: &Context<Self>) {
        self.lyrics_tick = None;
        let Some(player) = self.active_player().filter(|player| {
            player.position_reported && player.status == PlaybackStatus::Playing && !self.locked
        }) else {
            return;
        };
        let Some(position) = self.media_position() else {
            return;
        };
        let Some(cue) = self
            .lyrics_document
            .as_ref()
            .and_then(|doc| doc.next_cue(position))
            .filter(|cue| {
                player
                    .length_us
                    .is_none_or(|length| length <= 0 || *cue <= length)
            })
        else {
            return;
        };
        let delay = Duration::from_micros((cue - position).max(1_000) as u64);
        self.lyrics_tick = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |runtime, cx| {
                runtime.schedule_lyrics_tick(cx);
                cx.notify();
            });
        }));
    }

    fn start_local(&mut self, cx: &Context<Self>) {
        let config = self.config.clone();
        let poll_files = config.tasks_file.is_some() && config.tasks
            || config.agenda_file.is_some() && config.agenda
            || config.system;
        self.local_poll = Some(cx.spawn(async move |this, cx| {
            loop {
                let revision = match this.update(cx, |runtime, cx| {
                    let clock_changed = glib::DateTime::now_local().is_ok_and(|now| {
                        let changed = minute_key(&runtime.now) != minute_key(&now);
                        runtime.now = now;
                        changed
                    });
                    if (clock_changed && shows_minute_labels(&runtime.config))
                        || (runtime.config.now_playing
                            || matches!(
                                runtime.lyrics_document.as_deref(),
                                Some(lyrics::Document::Plain(_))
                            ))
                            && runtime
                                .media
                                .as_ref()
                                .is_some_and(|media| media.status == PlaybackStatus::Playing)
                    {
                        cx.notify();
                    }
                    runtime.local_revision
                }) {
                    Ok(revision) => revision,
                    Err(_) => break,
                };
                if poll_files {
                    let settings = config.clone();
                    let data = cx
                        .background_spawn(async move { LocalData::read(&settings) })
                        .await;
                    if this
                        .update(cx, |runtime, cx| {
                            if runtime.local_revision == revision && runtime.local != data {
                                runtime.local = data;
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
        }));
    }

    fn start_github(login: String, cx: &Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let poll_interval = Duration::from_secs(15 * 60);
            let mut retry_delay = Duration::from_secs(60);
            loop {
                let login = login.clone();
                let result = cx
                    .background_spawn(async move { github::fetch(&login) })
                    .await;
                let delay = if result.as_ref().is_ok_and(github::Refresh::complete) {
                    retry_delay = Duration::from_secs(60);
                    poll_interval
                } else {
                    let delay = retry_delay;
                    retry_delay = (retry_delay * 2).min(poll_interval);
                    delay
                };
                if this
                    .update(cx, |runtime, cx| match result {
                        Ok(refresh) => {
                            runtime.github = Some(refresh.apply(runtime.github.take()));
                            cx.notify();
                        }
                        Err(error) => log::debug!("desktop GitHub: {error:#}"),
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(delay).await;
            }
        })
    }

    fn start_notes(cx: &Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                // Never read notes while the session is locked.
                let Ok(locked) = this.update(cx, |runtime, _| runtime.locked) else {
                    break;
                };
                if !locked {
                    let result = cx.background_spawn(async { notes::fetch() }).await;
                    let notes = match result {
                        Ok(notes) => GinkgoNotes::Ready(notes),
                        Err(error) => {
                            log::debug!("desktop GinkGo notes: {error:#}");
                            GinkgoNotes::Unavailable
                        }
                    };
                    if this
                        .update(cx, |runtime, cx| {
                            if replace_if_changed(&mut runtime.notes, &notes) {
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                cx.background_executor().timer(NOTES_INTERVAL).await;
            }
        })
    }

    fn toggle(
        &mut self,
        task: DesktopTask,
        permit: crate::tarragon::ActionPermit,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self
            .config
            .tasks_file
            .clone()
            .filter(|_| self.task_write.is_none())
        else {
            return;
        };
        let job = cx
            .background_executor()
            .spawn(async move { local::toggle_task(&path, &task, || permit.is_current()) });
        self.task_write = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |runtime, cx| {
                runtime.task_write = None;
                match result {
                    Ok(tasks) => {
                        runtime.local_revision = runtime.local_revision.wrapping_add(1);
                        runtime.local.tasks = tasks;
                        cx.notify();
                    }
                    Err(error) => log::warn!("desktop checklist: {error:#}"),
                }
            });
        }));
    }

    fn load_art(&mut self, cx: &mut Context<Self>) {
        self.art_load = None;
        if let Some(old) = self.art.take() {
            cx.drop_image(old, None);
        }
        let Some(url) = self.media.as_ref().and_then(|media| media.art_url.clone()) else {
            return;
        };
        let job = cx.background_executor().spawn(async move {
            let mut pixels = load_cover(&url, 256)?;
            // The GPUI atlas expects BGRA.
            for pixel in pixels.pixels_mut() {
                pixel.0.swap(0, 2);
            }
            Some(Arc::new(RenderImage::new([image::Frame::new(pixels)])))
        });
        self.art_load = Some(cx.spawn(async move |this, cx| {
            let image = job.await;
            let _ = this.update(cx, |runtime, cx| {
                runtime.art = image;
                cx.notify();
            });
        }));
    }
}

const NOTES_INTERVAL: Duration = Duration::from_secs(60);

fn replace_if_changed<T: Clone + PartialEq>(current: &mut T, new: &T) -> bool {
    if current == new {
        return false;
    }
    current.clone_from(new);
    true
}

fn minute_key(now: &glib::DateTime) -> (i32, i32, i32, i32) {
    (now.year(), now.day_of_year(), now.hour(), now.minute())
}

fn shows_minute_labels(config: &DesktopWidgetsConfig) -> bool {
    config.clock || config.agenda || config.github
}

fn same_cover(old: Option<&MediaState>, new: Option<&MediaState>) -> bool {
    fn identity(media: &MediaState) -> Option<&str> {
        media
            .player_for_service(Some(&media.service))
            .and_then(|player| player.track_id.as_deref())
    }
    match (old, new) {
        (Some(old), Some(new)) => {
            old.service == new.service
                && old.art_url == new.art_url
                && old.title == new.title
                && old.artist == new.artist
                && old.album == new.album
                && identity(old) == identity(new)
        }
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggling_mid_fade_reverses_from_the_current_opacity() {
        let start = Instant::now();
        let shell = ShellConfig::default();
        let mut visibility = Visibility::default();
        assert_eq!(visibility.sample(start), (1., false));
        visibility.toggle(start, &shell, true);
        let midway = start + Profile::CONTENT_OUT.duration / 2;
        let (opacity, animating) = visibility.sample(midway);
        assert!(animating && opacity > 0. && opacity < 1.);
        visibility.toggle(midway, &shell, true);
        assert_eq!(visibility.sample(midway), (opacity, true));
        assert_eq!(
            visibility.sample(midway + Profile::CONTENT_IN.duration),
            (1., false)
        );
        visibility.toggle(midway + Profile::CONTENT_IN.duration, &shell, false);
        assert_eq!(
            visibility.sample(midway + Profile::CONTENT_IN.duration),
            (0., false)
        );
    }

    #[test]
    fn github_alone_needs_minute_updates_for_activity_ages() {
        let config = DesktopWidgetsConfig {
            github: true,
            ..Default::default()
        };
        assert!(shows_minute_labels(&config));
        assert!(!shows_minute_labels(&DesktopWidgetsConfig::default()));
    }
}

//! Shared widget data and a transparent, output-pinned Bottom layer per monitor.

mod github;
mod local;
mod lyrics;
mod notes;

use std::{
    cell::RefCell,
    collections::HashMap,
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rune::{Cx, El, OverlayPlacement, Pixels, Spring, TextEdit, Tx, WakeKey, WaylandLayer};

use super::{
    action_permit, desktop_widgets, island, kit, layers,
    outputs::Output,
    ui::{self, Frame, Me, State, Subscription, Surface, Task, View},
};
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
    DesktopData, DesktopTask, GinkgoNotes, GitHubSnapshot, LyricsFrame, MediaAction, Shown,
    TimedLine,
};
use local::LocalData;

#[derive(Default)]
pub(super) struct Hosts {
    visibility: Visibility,
    runtime: Option<(Rc<RefCell<Runtime>>, Subscription)>,
    /// Tells a runtime's late results from those of the one that replaced it.
    generation: u64,
    windows: HashMap<String, (Output, Surface<Desktop>)>,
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
    pub fn toggle(&mut self, shell: &ShellConfig) -> &'static str {
        self.visibility
            .toggle(Instant::now(), shell, !ui::reduce_motion());
        if let Some((runtime, _)) = &self.runtime {
            let mut runtime = runtime.borrow_mut();
            runtime.visibility = self.visibility;
            runtime.sync_polls();
            runtime.redraw();
        }
        if self.visibility.hidden {
            "desktop widgets hidden"
        } else {
            "desktop widgets shown"
        }
    }

    /// The outputs that get widgets; the others lose theirs.
    pub fn reconcile(
        &mut self,
        app_config: &AppConfig,
        config_path: &Path,
        available: &HashMap<String, Output>,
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
        let Some(config) = config else {
            self.windows.clear();
            self.runtime = None;
            return;
        };
        let runtime = match &self.runtime {
            Some((runtime, _)) if runtime.borrow().config == config => runtime.clone(),
            _ => {
                self.generation += 1;
                let runtime = Runtime::new(config, self.generation, self.visibility);
                let runtime = Rc::new(RefCell::new(runtime));
                let observer = Rc::downgrade(&runtime);
                let subscription = ui::model().observe(move || {
                    if let Some(runtime) = observer.upgrade() {
                        runtime.borrow_mut().refresh();
                    }
                });
                self.runtime = Some((runtime.clone(), subscription));
                runtime
            }
        };
        self.windows
            .retain(|name, (output, _)| available.get(name).is_some_and(|d| d.id == output.id));
        for (name, output) in available {
            let desktop = Desktop {
                runtime: runtime.clone(),
                reserved_top: island::desktop_top_inset(app_config, name, output.size.into()),
                moment: Moment::default(),
                fading: false,
            };
            if let Some((_, window)) = self.windows.get(name) {
                window.update(|current| *current = desktop);
            } else {
                // The compositor keeps the layer at the output's size.
                let spec = layers::spec(
                    "mithshell-desktop-widgets",
                    &output.id,
                    OverlayPlacement::FullScreen,
                    output.size,
                )
                .wayland_layer(WaylandLayer::Bottom);
                let window = Surface::open(spec, desktop);
                self.windows.insert(name.clone(), (output.clone(), window));
            }
        }
        let mut runtime = runtime.borrow_mut();
        let shell = &app_config.shell;
        let profile = Transition::ContainerExpand.resolve(shell.motion, true, shell.animation_ms);
        runtime.lyric_motion = Spring::try_new(profile.duration.as_secs_f32(), 0.);
        runtime.surfaces = self
            .windows
            .values()
            .map(|(_, window)| window.handle().clone())
            .collect();
    }
}

const MINUTE: WakeKey = WakeKey::new(1);
const PLAYBACK: WakeKey = WakeKey::new(2);

pub(super) struct Desktop {
    runtime: Rc<RefCell<Runtime>>,
    reserved_top: f32,
    moment: Moment,
    fading: bool,
}

/// What the widgets show of the passing time.
#[derive(Default, PartialEq)]
struct Moment {
    minute: Option<u64>,
    /// Second of the track, for its progress bar and unsynced lyrics.
    second: Option<i64>,
    /// The song's synced lines and how many of them have begun.
    cue: Option<(*const TimedLine, usize)>,
}

impl Moment {
    /// Whether the lyrics moved on by one line. After a seek or in another song they start over.
    fn next_line(&self, before: &Self) -> bool {
        self.cue
            .zip(before.cue)
            .is_some_and(|((song, now), (old, then))| song == old && now.abs_diff(then) == 1)
    }
}

impl Desktop {
    pub(super) fn toggle_task(&self, task: &DesktopTask) {
        let mut runtime = self.runtime.borrow_mut();
        if !runtime.visibility.hidden {
            runtime.toggle(task.clone());
        }
    }

    /// `service` is the player the button was drawn for.
    pub(super) fn media_action(&self, action: MediaAction, service: &str) {
        if self.runtime.borrow().visibility.hidden {
            return;
        }
        let model = ui::model();
        let state = model.read();
        let Some(media) = state.media.as_ref().filter(|m| m.service == service) else {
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
        kit::run(move |permit| media::control_if(&service, method, &|| permit.is_current()));
    }
}

impl View for Desktop {
    fn view(&self, me: &Me<Self>, _: &TextEdit, cx: &mut Cx<State>) -> El {
        let runtime = self.runtime.borrow();
        let (opacity, _) = runtime.visibility.sample(Instant::now());
        if runtime.locked || opacity <= 0. {
            return rune::el();
        }
        let now = glib::DateTime::now_local()
            .or_else(|_| glib::DateTime::now_utc())
            .expect("system clock in GLib date range");
        let data = runtime.data(&now, self.reserved_top);
        let accept_input = !runtime.visibility.hidden;
        desktop_widgets::render(me, &data, runtime.lyric_motion, accept_input, cx).opacity(opacity)
    }

    fn poll(&mut self, tx: &mut Tx) -> Frame {
        let runtime = self.runtime.borrow();
        let awake = runtime.awake();
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(now) if awake && shows_minute_labels(&runtime.config) => {
                let next = Duration::from_secs((now.as_secs() / 60 + 1) * 60);
                tx.wake_at_wall_time_key(MINUTE, UNIX_EPOCH + next);
            }
            _ => tx.cancel_wake(MINUTE),
        }
        match runtime.next_playback_change() {
            Some(delay) if awake => tx.wake_after_key(PLAYBACK, delay),
            _ => tx.cancel_wake(PLAYBACK),
        }
        let (_, fading) = runtime.visibility.sample(Instant::now());
        let fading = fading && !runtime.locked;
        let faded = std::mem::replace(&mut self.fading, fading) && !fading;
        let moment = if awake {
            runtime.moment()
        } else {
            Moment::default()
        };
        let passed = awake && moment != self.moment;
        if moment.next_line(&self.moment) {
            // Without input, Rune would swap lyric lines at once.
            tx.animated();
        } else if moment.cue != self.moment.cue {
            tx.instant();
        }
        self.moment = moment;
        if fading {
            Frame::Moving
        } else if faded || passed {
            Frame::Changed
        } else {
            Frame::Idle
        }
    }
}

struct Runtime {
    id: u64,
    visibility: Visibility,
    config: DesktopWidgetsConfig,
    surfaces: Vec<ui::Handle>,
    /// `None` when animations are off.
    lyric_motion: Option<Spring>,
    locked: bool,
    local: Arc<LocalData>,
    /// Counts the checklist's own writes, so an older read can't undo one on screen.
    local_revision: Arc<AtomicU64>,
    writing_task: bool,
    local_poll: Option<Task>,
    _github_poll: Option<Task>,
    notes: GinkgoNotes,
    notes_poll: Option<Task>,
    weather: Option<WeatherState>,
    weather_failed: bool,
    hardware: HardwareSnapshot,
    system_info: Option<SystemInfoState>,
    media: Option<MediaState>,
    media_observed_at: Instant,
    art: Option<Pixels>,
    art_load: Option<Task>,
    lyrics_request: Option<lyrics::Request>,
    lyrics_document: Option<Arc<lyrics::Document>>,
    lyrics_cache: lyrics::Cache,
    lyrics_load: Option<Task>,
    github: Option<GitHubSnapshot>,
}

/// Hand a result to the runtime `id`, unless a new configuration replaced it.
fn deliver(id: u64, f: impl FnOnce(&mut Runtime) + Send + 'static) {
    ui::post(move |shell, _| {
        if let Some((runtime, _)) = &shell.desktop.runtime
            && runtime.borrow().id == id
        {
            f(&mut runtime.borrow_mut());
        }
    });
}

impl Runtime {
    fn new(config: DesktopWidgetsConfig, id: u64, visibility: Visibility) -> Self {
        let github_login = config
            .github_user
            .clone()
            .filter(|name| config.github && !name.trim().is_empty());
        let mut runtime = Self {
            id,
            visibility,
            config,
            surfaces: Vec::new(),
            lyric_motion: None,
            locked: false,
            local: Arc::default(),
            local_revision: Arc::default(),
            writing_task: false,
            local_poll: None,
            _github_poll: github_login.map(|login| poll_github(login, id)),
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
            github: None,
        };
        runtime.refresh();
        runtime.sync_polls();
        runtime
    }

    fn awake(&self) -> bool {
        !self.locked && !self.visibility.hidden
    }

    fn redraw(&self) {
        for surface in &self.surfaces {
            surface.update(|_, _| {});
        }
    }

    fn refresh(&mut self) {
        let model = ui::model();
        let state = model.read();
        let lock_changed = self.locked != state.locked;
        let mut changed = false;
        self.locked = state.locked;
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
                self.load_art();
            }
            if self.config.lyrics && (playback_changed || lock_changed) {
                self.refresh_lyrics();
            }
        }
        if lock_changed {
            self.sync_polls();
        }
        if lock_changed || changed && self.awake() {
            self.redraw();
        }
    }

    fn data<'a>(&'a self, now: &'a glib::DateTime, reserved_top: f32) -> DesktopData<'a> {
        let media_position_us = self.media_position();
        DesktopData {
            shown: Shown {
                clock: self.config.clock,
                weather: self.config.weather,
                tasks: self.config.tasks || self.config.ginkgo_notes,
                agenda: self.config.agenda,
                system: self.config.system,
                now_playing: self.config.now_playing,
                lyrics: self.config.lyrics,
                github: self.config.github,
            },
            now,
            reserved_top,
            weather: self.weather.as_ref(),
            weather_failed: self.weather_failed,
            tasks: &self.local.tasks,
            notes: self.config.ginkgo_notes.then_some(&self.notes),
            agenda: &self.local.agenda,
            hardware: &self.hardware,
            system_info: self.system_info.as_ref(),
            disk_percent: self.local.disk_percent,
            disks: &self.local.disks,
            media: self.media.as_ref(),
            media_position_us,
            lyrics: self.lyrics_frame(),
            art: self.art.as_ref(),
            github: self.github.as_ref(),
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

    /// The position to follow synced lyrics with, if the player reports one.
    fn lyrics_position(&self) -> Option<i64> {
        self.media_position()
            .filter(|_| self.active_player().is_some_and(|p| p.position_reported))
    }

    fn lyrics_frame(&self) -> Option<LyricsFrame<'_>> {
        if self.locked || !self.config.lyrics {
            return None;
        }
        self.lyrics_request.as_ref()?;
        Some(
            self.lyrics_document
                .as_ref()
                .map_or(LyricsFrame::Loading, |doc| {
                    doc.frame(self.lyrics_position())
                }),
        )
    }

    fn moment(&self) -> Moment {
        let minute = SystemTime::now().duration_since(UNIX_EPOCH);
        Moment {
            minute: minute
                .ok()
                .filter(|_| shows_minute_labels(&self.config))
                .map(|now| now.as_secs() / 60),
            second: self
                .media_position()
                .filter(|_| self.follows_seconds())
                .map(|position| position.div_euclid(1_000_000)),
            cue: match self.lyrics_frame() {
                Some(LyricsFrame::Synced { lines, active }) => {
                    Some((lines.as_ptr(), active.map_or(0, |index| index + 1)))
                }
                _ => None,
            },
        }
    }

    fn follows_seconds(&self) -> bool {
        self.config.now_playing
            || matches!(
                self.lyrics_document.as_deref(),
                Some(lyrics::Document::Plain(_))
            )
    }

    /// Time until playback alone changes what the widgets show.
    fn next_playback_change(&self) -> Option<Duration> {
        let media = self.media.as_ref()?;
        if media.status != PlaybackStatus::Playing {
            return None;
        }
        let position = self.media_position()?;
        let length = media.length_us.filter(|length| *length > 0);
        // Without a length there is no progress to draw, and at the end it stands still.
        let second = length
            .filter(|length| position < *length && self.follows_seconds())
            .map(|_| (position.div_euclid(1_000_000) + 1) * 1_000_000);
        let cue = self
            .lyrics_position()
            .and_then(|position| self.lyrics_document.as_ref()?.next_cue(position))
            .filter(|cue| length.is_none_or(|length| *cue <= length));
        let next = second.into_iter().chain(cue).min()?;
        Some(Duration::from_micros((next - position).max(1_000) as u64))
    }

    fn refresh_lyrics(&mut self) {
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
        self.load_lyrics();
    }

    fn load_lyrics(&mut self) {
        if self.lyrics_load.is_some() || self.lyrics_document.is_some() {
            return;
        }
        let Some(request) = self.lyrics_request.as_ref() else {
            return;
        };
        let track = request.track.clone();
        let token = request.token();
        let remote = self.config.lyrics_remote;
        let id = self.id;
        self.lyrics_load = Some(ui::spawn(async move {
            // Debounce rapidly changing streaming metadata before starting network I/O.
            if remote {
                tokio::time::sleep(Duration::from_millis(350)).await;
            }
            let live = token.clone();
            let document = ui::background(move || lyrics::load(&track, remote, &live)).await;
            let document = document.unwrap_or(lyrics::Document::Missing);
            deliver(id, move |runtime| runtime.lyrics_loaded(&token, document));
        }));
    }

    fn lyrics_loaded(&mut self, token: &AtomicBool, document: lyrics::Document) {
        self.lyrics_load = None;
        if token.load(Ordering::Acquire)
            && let Some(request) = &self.lyrics_request
        {
            let document = Arc::new(document);
            self.lyrics_cache
                .insert(request.track.clone(), document.clone());
            self.lyrics_document = Some(document);
            self.redraw();
        } else {
            self.load_lyrics();
        }
    }

    /// Read files and notes only while the widgets can be seen.
    fn sync_polls(&mut self) {
        if !self.awake() {
            self.local_poll = None;
            self.notes_poll = None;
            return;
        }
        if self.local_poll.is_none() {
            self.local_poll = self.poll_local();
        }
        if self.config.ginkgo_notes && self.notes_poll.is_none() {
            self.notes_poll = Some(poll_notes(self.id));
        }
    }

    fn poll_local(&self) -> Option<Task> {
        let config = self.config.clone();
        let interval = if config.tasks_file.is_some() && config.tasks && !config.ginkgo_notes
            || config.agenda_file.is_some() && config.agenda
        {
            Duration::from_secs(1)
        } else if config.system {
            Duration::from_secs(10)
        } else {
            return None;
        };
        let id = self.id;
        let revision = self.local_revision.clone();
        Some(ui::spawn(async move {
            let mut last = None;
            loop {
                let settings = config.clone();
                let read_at = revision.load(Ordering::Acquire);
                let data = ui::background(move || LocalData::read(&settings)).await;
                let read = data.map(|data| (read_at, Arc::new(data)));
                if let Some((_, data)) = read.clone().filter(|_| read != last) {
                    last = read;
                    deliver(id, move |runtime| {
                        if runtime.local_revision.load(Ordering::Acquire) == read_at
                            && runtime.local != data
                        {
                            runtime.local = data;
                            runtime.redraw();
                        }
                    });
                }
                tokio::time::sleep(interval).await;
            }
        }))
    }

    fn toggle(&mut self, task: DesktopTask) {
        let Some(path) = self
            .config
            .tasks_file
            .clone()
            .filter(|_| !self.writing_task)
        else {
            return;
        };
        let Some(permit) = action_permit() else {
            return;
        };
        self.writing_task = true;
        let id = self.id;
        ui::work(move || {
            let result = local::toggle_task(&path, &task, || permit.is_current());
            deliver(id, move |runtime| {
                runtime.writing_task = false;
                match result {
                    Ok(tasks) => {
                        runtime.local_revision.fetch_add(1, Ordering::Release);
                        Arc::make_mut(&mut runtime.local).tasks = tasks;
                        runtime.redraw();
                    }
                    Err(error) => log::warn!("desktop checklist: {error:#}"),
                }
            });
        });
    }

    fn load_art(&mut self) {
        self.art_load = None;
        self.art = None;
        let Some(url) = self.media.as_ref().and_then(|media| media.art_url.clone()) else {
            return;
        };
        let id = self.id;
        self.art_load = Some(ui::spawn(async move {
            let source = url.clone();
            let art = ui::background(move || {
                let image = load_cover(&source, 256)?;
                let pixels = Pixels::new();
                pixels.set(image.width(), image.height(), image.into_raw());
                Some(pixels)
            })
            .await
            .flatten();
            deliver(id, move |runtime| {
                // A cancelled load may already have queued its result.
                if runtime.media.as_ref().and_then(|m| m.art_url.as_ref()) == Some(&url) {
                    runtime.art = art;
                    runtime.redraw();
                }
            });
        }));
    }
}

fn poll_github(login: String, id: u64) -> Task {
    ui::spawn(async move {
        let poll_interval = Duration::from_secs(15 * 60);
        let mut retry_delay = Duration::from_secs(60);
        loop {
            let login = login.clone();
            let Some(result) = ui::background(move || github::fetch(&login)).await else {
                return;
            };
            let delay = if result.as_ref().is_ok_and(github::Refresh::complete) {
                retry_delay = Duration::from_secs(60);
                poll_interval
            } else {
                let delay = retry_delay;
                retry_delay = (retry_delay * 2).min(poll_interval);
                delay
            };
            match result {
                Ok(refresh) => deliver(id, |runtime| {
                    runtime.github = Some(refresh.apply(runtime.github.take()));
                    runtime.redraw();
                }),
                Err(error) => log::debug!("desktop GitHub: {error:#}"),
            }
            tokio::time::sleep(delay).await;
        }
    })
}

/// Runs only while the session is unlocked.
fn poll_notes(id: u64) -> Task {
    ui::spawn(async move {
        loop {
            let notes = match ui::background(notes::fetch).await {
                Some(Ok(notes)) => GinkgoNotes::Ready(notes),
                Some(Err(error)) => {
                    log::debug!("desktop GinkGo notes: {error:#}");
                    GinkgoNotes::Unavailable
                }
                None => return,
            };
            deliver(id, move |runtime| {
                if replace_if_changed(&mut runtime.notes, &notes) {
                    runtime.redraw();
                }
            });
            tokio::time::sleep(NOTES_INTERVAL).await;
        }
    })
}

const NOTES_INTERVAL: Duration = Duration::from_secs(60);

fn replace_if_changed<T: Clone + PartialEq>(current: &mut T, new: &T) -> bool {
    if current == new {
        return false;
    }
    current.clone_from(new);
    true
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
    fn lyrics_travel_to_the_next_line_only() {
        let songs = [0, 1].map(|text| TimedLine {
            position_us: 0,
            text: text.to_string(),
        });
        let at = |song: usize, begun| Moment {
            cue: Some((&raw const songs[song], begun)),
            ..Moment::default()
        };
        assert!(at(0, 4).next_line(&at(0, 3)));
        assert!(at(0, 3).next_line(&at(0, 4)));
        assert!(!at(0, 3).next_line(&at(0, 3)));
        assert!(!at(0, 9).next_line(&at(0, 3)));
        assert!(!at(1, 4).next_line(&at(0, 3)));
        assert!(!at(0, 1).next_line(&Moment::default()));
    }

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

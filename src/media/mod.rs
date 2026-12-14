pub(crate) mod cover;
pub(crate) mod geometry;
pub(crate) mod progress;
mod visualizer;

pub use visualizer::{VISUALIZER_BARS, VisualizerLevels, start_visualizer};

use std::{cell::RefCell, collections::HashMap, rc::Rc, thread};

use anyhow::{Context, Result};
use async_channel::Sender;
use glib::variant::ToVariant;
use log::warn;

use crate::state::{MediaPlayer, MediaState, PlaybackStatus};

pub(crate) const MAX_LYRICS_BYTES: usize = 64 * 1024;
const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const PLAYER_PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT_INTERFACE: &str = "org.mpris.MediaPlayer2";
const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
pub fn start_listener(sender: Sender<Option<MediaState>>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let context = glib::MainContext::new();
        if let Err(error) = context.with_thread_default(|| run_mpris_listener(&context, sender)) {
            warn!("failed to create the MPRIS event context: {error}");
        }
    })
}

fn run_mpris_listener(
    context: &glib::MainContext,
    sender: Sender<Option<MediaState>>,
) -> Result<()> {
    let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
        .context("failed to connect to the session D-Bus")?;
    let latest = Rc::new(RefCell::new(None));
    let main_loop = glib::MainLoop::new(Some(context), false);

    let name_sender = sender.clone();
    let name_latest = latest.clone();
    let name_loop = main_loop.clone();
    let names = connection.subscribe_to_signal(
        Some("org.freedesktop.DBus"),
        Some("org.freedesktop.DBus"),
        Some("NameOwnerChanged"),
        Some("/org/freedesktop/DBus"),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some((name, _, _)) = signal.parameters.get::<(String, String, String)>() else {
                return;
            };
            if is_mpris_service(&name)
                && !publish(signal.connection, &name_sender, &name_latest, false)
            {
                name_loop.quit();
            }
        },
    );

    let property_sender = sender.clone();
    let property_latest = latest.clone();
    let property_loop = main_loop.clone();
    let properties = connection.subscribe_to_signal(
        None,
        Some(PROPERTIES_INTERFACE),
        Some("PropertiesChanged"),
        Some(PLAYER_PATH),
        Some(PLAYER_INTERFACE),
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if relevant_property_change(signal.parameters)
                && !publish(signal.connection, &property_sender, &property_latest, false)
            {
                property_loop.quit();
            }
        },
    );

    let seek_sender = sender.clone();
    let seek_latest = latest.clone();
    let seek_loop = main_loop.clone();
    let seeked = connection.subscribe_to_signal(
        None,
        Some(PLAYER_INTERFACE),
        Some("Seeked"),
        Some(PLAYER_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if !handle_seeked(signal.parameters, || {
                // Re-query all players so a background player's seek cannot set
                // the active player's position. Force delivery even if the seek
                // returns to the last captured position: the UI must rebase its
                // interpolation clock in that case too.
                publish(signal.connection, &seek_sender, &seek_latest, true)
            }) {
                seek_loop.quit();
            }
        },
    );

    if publish(&connection, &sender, &latest, false) {
        main_loop.run();
    }
    drop([names, properties, seeked]);
    Ok(())
}

fn publish(
    connection: &gio::DBusConnection,
    sender: &Sender<Option<MediaState>>,
    latest: &RefCell<Option<MediaState>>,
    force: bool,
) -> bool {
    let state = match query_active_media(connection) {
        Ok(state) => state,
        Err(error) => {
            warn!("failed to query MPRIS players: {error:#}");
            return !sender.is_closed();
        }
    };
    publish_state(sender, latest, state, force)
}

fn publish_state(
    sender: &Sender<Option<MediaState>>,
    latest: &RefCell<Option<MediaState>>,
    state: Option<MediaState>,
    force: bool,
) -> bool {
    if !force && *latest.borrow() == state {
        return !sender.is_closed();
    }
    *latest.borrow_mut() = state.clone();
    sender.try_send(state).is_ok()
}

fn handle_seeked(parameters: &glib::Variant, refresh: impl FnOnce() -> bool) -> bool {
    if parameters.get::<(i64,)>().is_some() {
        refresh()
    } else {
        true
    }
}

fn query_active_media(connection: &gio::DBusConnection) -> Result<Option<MediaState>> {
    let reply = connection.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "ListNames",
        None,
        None,
        gio::DBusCallFlags::NONE,
        1_000,
        None::<&gio::Cancellable>,
    )?;
    let (mut names,) = reply
        .get::<(Vec<String>,)>()
        .context("invalid ListNames response")?;
    names.retain(|name| is_mpris_service(name));
    names.sort();

    let mut players = Vec::new();
    for name in names {
        let Some(player_properties) = query_properties(connection, &name, PLAYER_INTERFACE) else {
            continue;
        };
        let root_properties = query_properties(connection, &name, ROOT_INTERFACE);
        let app_icon = root_properties
            .as_ref()
            .and_then(|properties| properties.get("DesktopEntry"))
            .and_then(|value| value.get::<String>())
            .map(|value| value.trim_end_matches(".desktop").to_owned());
        if let Some(player) = media_player_from_properties(&name, &player_properties, app_icon) {
            players.push(player);
        }
    }
    deduplicate_spotify_players(&mut players, |service| connection_pid(connection, service));
    let Some(active) = players
        .iter()
        .find(|player| player.status == PlaybackStatus::Playing)
        .or_else(|| players.first())
        .cloned()
    else {
        return Ok(None);
    };
    Ok(Some(MediaState::from_player(active, players)))
}

fn deduplicate_spotify_players(
    players: &mut Vec<MediaPlayer>,
    mut owner_pid: impl FnMut(&str) -> Option<u32>,
) {
    let Some(spotify) = players
        .iter()
        .find(|player| player.player == "spotify")
        .cloned()
    else {
        return;
    };
    let mut spotify_pid = None;
    players.retain(|player| {
        // The native Spotify client can also publish this track through its
        // embedded Chromium. Never hide a separate browser's media session.
        if !player.player.starts_with("chromium.instance")
            || !is_spotify_track_alias(&spotify, player)
        {
            return true;
        }
        !spotify_pid
            .get_or_insert_with(|| owner_pid(&spotify.service))
            .is_some_and(|pid| owner_pid(&player.service) == Some(pid))
    });
}

fn is_spotify_track_alias(spotify: &MediaPlayer, chromium: &MediaPlayer) -> bool {
    let (Some(native_length), Some(browser_length)) = (spotify.length_us, chromium.length_us)
    else {
        return false;
    };
    if native_length <= 0
        || browser_length <= 0
        || native_length.abs_diff(browser_length) > 1_000_000
    {
        return false;
    }

    let title = spotify.title.trim();
    let browser_title = chromium.title.trim();
    let artist = spotify.artist.as_deref().map(str::trim);
    if let Some(browser_artist) = chromium.artist.as_deref().map(str::trim)
        && !browser_artist.is_empty()
        && artist != Some(browser_artist)
    {
        return false;
    }
    browser_title == title
        || browser_title
            .rsplit_once('•')
            .is_some_and(|(name, credit)| name.trim() == title && Some(credit.trim()) == artist)
}

fn connection_pid(connection: &gio::DBusConnection, service: &str) -> Option<u32> {
    connection
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixProcessID",
            Some(&(service,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            1_000,
            None::<&gio::Cancellable>,
        )
        .ok()?
        .get::<(u32,)>()
        .map(|(pid,)| pid)
        .filter(|&pid| pid != 0)
}

fn query_properties(
    connection: &gio::DBusConnection,
    service: &str,
    interface: &str,
) -> Option<HashMap<String, glib::Variant>> {
    let reply = connection
        .call_sync(
            Some(service),
            PLAYER_PATH,
            PROPERTIES_INTERFACE,
            "GetAll",
            Some(&(interface,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            700,
            None::<&gio::Cancellable>,
        )
        .ok()?;
    reply
        .get::<(HashMap<String, glib::Variant>,)>()
        .map(|(properties,)| properties)
}

fn relevant_property_change(parameters: &glib::Variant) -> bool {
    let Some((interface, changed, invalidated)) =
        parameters.get::<(String, HashMap<String, glib::Variant>, Vec<String>)>()
    else {
        return false;
    };
    interface == PLAYER_INTERFACE
        && [
            "PlaybackStatus",
            "Metadata",
            "Position",
            "CanPlay",
            "CanPause",
            "CanControl",
            "CanGoNext",
            "CanGoPrevious",
        ]
        .iter()
        .any(|property| {
            changed.contains_key(*property) || invalidated.iter().any(|value| value == property)
        })
}

fn is_mpris_service(name: &str) -> bool {
    name.strip_prefix(MPRIS_PREFIX)
        .is_some_and(|player| !player.is_empty() && player != "playerctld")
}

fn media_player_from_properties(
    service: &str,
    properties: &HashMap<String, glib::Variant>,
    app_icon: Option<String>,
) -> Option<MediaPlayer> {
    let status = match properties.get("PlaybackStatus")?.get::<String>()?.as_str() {
        "Playing" => PlaybackStatus::Playing,
        "Paused" => PlaybackStatus::Paused,
        "Stopped" => PlaybackStatus::Stopped,
        _ => return None,
    };
    let metadata = properties
        .get("Metadata")?
        .get::<HashMap<String, glib::Variant>>()?;
    let title = metadata.get("xesam:title")?.get::<String>()?;
    if title.trim().is_empty() {
        return None;
    }
    let player = service.strip_prefix(MPRIS_PREFIX)?.to_owned();
    let app_icon = app_icon.or_else(|| {
        player
            .split(".instance")
            .next()
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    });
    let artists = metadata
        .get("xesam:artist")
        .and_then(|value| value.get::<Vec<String>>())
        .unwrap_or_default();
    let primary_artist = artists
        .iter()
        .map(|name| name.trim())
        .find(|name| !name.is_empty())
        .map(str::to_owned);
    let artist = Some(artists.join(", ")).filter(|value| !value.is_empty());
    let album = metadata
        .get("xesam:album")
        .and_then(|value| value.get::<String>())
        .filter(|value| !value.is_empty());
    let track_id = metadata
        .get("mpris:trackid")
        .and_then(|value| value.get::<glib::variant::ObjectPath>())
        .map(|path| path.as_str().to_owned());
    let lyrics_text = metadata
        .get("xesam:asText")
        .and_then(glib::Variant::str)
        .filter(|text| text.len() <= MAX_LYRICS_BYTES)
        .filter(|text| !text.trim().is_empty())
        .map(std::sync::Arc::from);
    let local_track_uri = metadata
        .get("xesam:url")
        .and_then(glib::Variant::str)
        .filter(|uri| uri.len() <= 16_384 && uri.starts_with("file://"))
        .map(str::to_owned);
    let art_url = metadata
        .get("mpris:artUrl")
        .and_then(|value| value.get::<String>())
        .map(|value| value.trim().to_owned())
        .filter(|value| {
            !value.is_empty() && (value.starts_with("file://") || value.starts_with("https://"))
        });
    let length_us = metadata.get("mpris:length").and_then(|value| {
        // Spotify exposes this as uint64 rather than MPRIS' signed int64.
        value.get::<i64>().or_else(|| {
            value
                .get::<u64>()
                .and_then(|length| i64::try_from(length).ok())
        })
    });
    let position_us = properties
        .get("Position")
        .and_then(|value| value.get::<i64>());
    // Keep controls usable for players that omit capability properties.
    let can = |name: &str| {
        properties
            .get(name)
            .and_then(|value| value.get::<bool>())
            .unwrap_or(true)
    };
    let controllable = can("CanControl");
    Some(MediaPlayer {
        player,
        service: service.to_owned(),
        track_id,
        lyrics_text,
        local_track_uri,
        title,
        artist,
        primary_artist,
        album,
        app_icon,
        art_url,
        position_us: position_us.unwrap_or(0),
        position_reported: position_us.is_some_and(|position| position >= 0),
        length_us,
        can_play: controllable && can("CanPlay"),
        can_pause: controllable && can("CanPause"),
        can_go_next: controllable && can("CanGoNext"),
        can_go_previous: controllable && can("CanGoPrevious"),
        status,
    })
}

pub(crate) fn control(service: &str, method: &'static str) -> Result<()> {
    control_if(service, method, &|| true)
}

pub(crate) fn control_if(
    service: &str,
    method: &'static str,
    allowed: &dyn Fn() -> bool,
) -> Result<()> {
    let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
        .context("failed to connect to the session D-Bus")?;
    if !allowed() {
        return Ok(());
    }
    connection
        .call_sync(
            Some(service),
            PLAYER_PATH,
            PLAYER_INTERFACE,
            method,
            None,
            None,
            gio::DBusCallFlags::NONE,
            1_000,
            None::<&gio::Cancellable>,
        )
        .with_context(|| format!("{method} failed for {service}"))?;
    Ok(())
}

/// Toggles play/pause on an MPRIS player, addressed by its full D-Bus
/// service name (e.g. `org.mpris.MediaPlayer2.spotify`).
pub fn play_pause(service: &str) -> Result<()> {
    control(service, "PlayPause")
}

/// Skips to the next track on an MPRIS player.
pub fn next(service: &str) -> Result<()> {
    control(service, "Next")
}

/// Skips to the previous track on an MPRIS player.
pub fn previous(service: &str) -> Result<()> {
    control(service, "Previous")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn properties(status: &str, title: &str) -> HashMap<String, glib::Variant> {
        let metadata = HashMap::from([("xesam:title".to_owned(), title.to_variant())]);
        HashMap::from([
            ("PlaybackStatus".to_owned(), status.to_variant()),
            ("Metadata".to_owned(), metadata.to_variant()),
        ])
    }

    fn spotify_endpoints() -> (MediaPlayer, MediaPlayer) {
        let player = |name, title| {
            let mut player = media_player_from_properties(
                &format!("{MPRIS_PREFIX}{name}"),
                &properties("Playing", title),
                None,
            )
            .unwrap();
            player.length_us = Some(293_201_000);
            player
        };
        let mut spotify = player("spotify", "ACES");
        spotify.artist = Some("Fall Out Boy".into());
        spotify.art_url = Some("https://i.scdn.co/image/cover".into());
        let chromium = player("chromium.instance11645", "ACES • Fall Out Boy");
        (spotify, chromium)
    }

    #[test]
    fn filters_only_spotifys_own_matching_chromium_endpoint() {
        let (spotify, chromium) = spotify_endpoints();
        let mut browser = chromium.clone();
        browser.service = format!("{MPRIS_PREFIX}chromium.instance900");
        browser.player = "chromium.instance900".into();
        let mut players = vec![chromium, browser.clone(), spotify.clone()];
        deduplicate_spotify_players(&mut players, |service| {
            Some(if service == browser.service {
                900
            } else {
                11645
            })
        });
        assert_eq!(players, [browser, spotify]);
    }

    #[test]
    fn keeps_chromium_when_owner_or_track_cannot_be_matched() {
        let (spotify, chromium) = spotify_endpoints();
        let mut players = vec![chromium.clone(), spotify.clone()];
        deduplicate_spotify_players(&mut players, |_| None);
        assert_eq!(players, [chromium.clone(), spotify.clone()]);

        let mut wrong_artist = chromium.clone();
        wrong_artist.title = "ACES • Other Artist".into();
        let mut wrong_length = chromium;
        wrong_length.length_us = Some(212_000_000);
        let mut players = vec![wrong_artist.clone(), wrong_length.clone(), spotify.clone()];
        deduplicate_spotify_players(&mut players, |_| Some(11645));
        assert_eq!(players, [wrong_artist, wrong_length, spotify]);
    }

    #[test]
    fn readonly_player_can_be_selected_without_enabling_its_controls() {
        let playing = media_player_from_properties(
            "org.mpris.MediaPlayer2.one",
            &properties("Playing", "One"),
            None,
        )
        .unwrap();
        let mut readonly = properties("Stopped", "Two");
        readonly.insert("CanControl".into(), false.to_variant());
        let stopped =
            media_player_from_properties("org.mpris.MediaPlayer2.two", &readonly, None).unwrap();
        let snapshot =
            MediaState::from_player(playing.clone(), vec![playing.clone(), stopped.clone()]);
        let selected = snapshot.player_for_service(Some(&stopped.service)).unwrap();
        assert_eq!(selected.status, PlaybackStatus::Stopped);
        assert!(
            !selected.can_play
                && !selected.can_pause
                && !selected.can_go_next
                && !selected.can_go_previous
        );
        assert_eq!(snapshot.player_for_service(Some("missing")), Some(&playing));
        assert_eq!(snapshot.status, PlaybackStatus::Playing);
    }

    #[test]
    fn seeked_refreshes_the_snapshot_and_rebases_even_an_unchanged_position() {
        let active = media_player_from_properties(
            "org.mpris.MediaPlayer2.spotify",
            &properties("Playing", "Active track"),
            None,
        )
        .unwrap();
        let mut background = media_player_from_properties(
            "org.mpris.MediaPlayer2.vlc",
            &properties("Paused", "Background track"),
            None,
        )
        .unwrap();
        let initial =
            MediaState::from_player(active.clone(), vec![active.clone(), background.clone()]);
        let latest = RefCell::new(Some(initial.clone()));
        let (sender, receiver) = async_channel::unbounded();

        // Exercise the same handler and publication path as the subscription,
        // replacing only the D-Bus query with a deterministic fresh snapshot.
        assert!(handle_seeked(&(0_i64,).to_variant(), || {
            publish_state(&sender, &latest, Some(initial.clone()), true)
        }));
        assert_eq!(receiver.try_recv().unwrap(), Some(initial.clone()));
        assert!(publish_state(&sender, &latest, Some(initial), false));
        assert!(
            receiver.try_recv().is_err(),
            "ordinary refreshes still deduplicate"
        );

        background.position_us = 90_000_000;
        let refreshed = MediaState::from_player(active.clone(), vec![active, background]);
        assert!(handle_seeked(&(90_000_000_i64,).to_variant(), || {
            publish_state(&sender, &latest, Some(refreshed.clone()), true)
        }));
        let received = receiver.try_recv().unwrap().unwrap();
        assert_eq!(received.service, "org.mpris.MediaPlayer2.spotify");
        assert_eq!(received.position_us, 0, "do not seek the wrong player");
        assert_eq!(received.players[1].position_us, 90_000_000);

        let mut moved = refreshed.players[0].clone();
        moved.position_us = 30_000_000;
        let refreshed = MediaState::from_player(moved.clone(), vec![moved]);
        assert!(handle_seeked(&(30_000_000_i64,).to_variant(), || {
            publish_state(&sender, &latest, Some(refreshed), true)
        }));
        assert_eq!(
            receiver.try_recv().unwrap().unwrap().position_us,
            30_000_000
        );

        for malformed in [
            ().to_variant(),
            ("bad",).to_variant(),
            (1_u64,).to_variant(),
        ] {
            assert!(handle_seeked(&malformed, || panic!("must not refresh")));
        }
        drop(receiver);
        assert!(
            !handle_seeked(&(0_i64,).to_variant(), || {
                publish_state(&sender, &latest, None, true)
            }),
            "a closed receiver stops the listener"
        );
    }

    #[test]
    fn refreshes_changed_and_invalidated_player_properties() {
        for property in [
            "PlaybackStatus",
            "Metadata",
            "Position",
            "CanPlay",
            "CanPause",
            "CanControl",
            "CanGoNext",
            "CanGoPrevious",
        ] {
            let changed = HashMap::from([(property.to_owned(), false.to_variant())]);
            assert!(relevant_property_change(
                &(PLAYER_INTERFACE, changed.clone(), Vec::<String>::new()).to_variant()
            ));
            assert!(relevant_property_change(
                &(
                    PLAYER_INTERFACE,
                    HashMap::<String, glib::Variant>::new(),
                    vec![property]
                )
                    .to_variant()
            ));
            assert!(!relevant_property_change(
                &(ROOT_INTERFACE, changed, Vec::<String>::new()).to_variant()
            ));
        }
        assert!(!relevant_property_change(&().to_variant()));
        assert!(!relevant_property_change(
            &(
                PLAYER_INTERFACE,
                HashMap::from([("Volume", 1.0_f64.to_variant())]),
                Vec::<String>::new()
            )
                .to_variant()
        ));
    }

    #[test]
    fn recognizes_mpris_services_and_ignores_playerctld() {
        assert!(is_mpris_service("org.mpris.MediaPlayer2.spotify"));
        assert!(is_mpris_service(
            "org.mpris.MediaPlayer2.firefox.instance_1_77"
        ));
        assert!(!is_mpris_service("org.mpris.MediaPlayer2.playerctld"));
        assert!(!is_mpris_service("org.freedesktop.DBus"));
    }

    #[test]
    fn extracts_playing_and_paused_media_with_a_title_and_icon() {
        let playing = media_player_from_properties(
            "org.mpris.MediaPlayer2.spotify",
            &properties("Playing", "A long song title"),
            Some("spotify-client".to_owned()),
        )
        .unwrap();
        assert_eq!(playing.player, "spotify");
        assert_eq!(playing.title, "A long song title");
        assert_eq!(playing.app_icon.as_deref(), Some("spotify-client"));
        let paused = media_player_from_properties(
            "org.mpris.MediaPlayer2.spotify",
            &properties("Paused", "A long song title"),
            None,
        )
        .unwrap();
        assert_eq!(paused.status, PlaybackStatus::Paused);
    }

    #[test]
    fn extracts_artist_album_progress_and_capabilities() {
        let metadata = HashMap::from([
            ("xesam:title".to_owned(), "A long song title".to_variant()),
            (
                "xesam:artist".to_owned(),
                vec!["First Artist".to_owned(), "Second Artist".to_owned()].to_variant(),
            ),
            ("xesam:album".to_owned(), "An Album".to_owned().to_variant()),
            ("mpris:length".to_owned(), 245_000_000_i64.to_variant()),
        ]);
        let properties = HashMap::from([
            ("PlaybackStatus".to_owned(), "Playing".to_variant()),
            ("Metadata".to_owned(), metadata.to_variant()),
            ("Position".to_owned(), 12_000_000_i64.to_variant()),
            ("CanGoNext".to_owned(), false.to_variant()),
            ("CanGoPrevious".to_owned(), true.to_variant()),
        ]);
        let state =
            media_player_from_properties("org.mpris.MediaPlayer2.spotify", &properties, None)
                .unwrap();
        assert_eq!(state.service, "org.mpris.MediaPlayer2.spotify");
        assert_eq!(state.artist.as_deref(), Some("First Artist, Second Artist"));
        assert_eq!(state.primary_artist.as_deref(), Some("First Artist"));
        assert_eq!(state.album.as_deref(), Some("An Album"));
        assert_eq!(state.length_us, Some(245_000_000));
        assert_eq!(state.position_us, 12_000_000);
        assert!(state.position_reported);
        assert!(!state.can_go_next);
        assert!(state.can_go_previous);
        // Absent capability properties default to supported.
        assert!(state.can_play);
        assert!(state.can_pause);
    }

    #[test]
    fn keeps_bounded_lyric_metadata_out_of_ipc() {
        let service = "org.mpris.MediaPlayer2.local";
        let mut properties = properties("Paused", "Track");
        let mut metadata = properties["Metadata"]
            .get::<HashMap<String, glib::Variant>>()
            .unwrap();
        metadata.insert("xesam:asText".into(), "[00:04] Rain taps".to_variant());
        metadata.insert(
            "xesam:url".into(),
            "file:///music/Night%20Transit.flac".to_variant(),
        );
        properties.insert("Metadata".into(), metadata.to_variant());
        let player = media_player_from_properties(service, &properties, None).unwrap();
        assert!(!player.position_reported);
        assert_eq!(player.lyrics_text.as_deref(), Some("[00:04] Rain taps"));
        assert_eq!(
            player.local_track_uri.as_deref(),
            Some("file:///music/Night%20Transit.flac")
        );
        let serialized = serde_json::to_string(&player).unwrap();
        assert!(!serialized.contains("Rain taps") && !serialized.contains("file:///"));
        metadata.insert(
            "xesam:asText".into(),
            "x".repeat(MAX_LYRICS_BYTES + 1).to_variant(),
        );
        properties.insert("Metadata".into(), metadata.to_variant());
        assert!(
            media_player_from_properties(service, &properties, None)
                .unwrap()
                .lyrics_text
                .is_none()
        );
    }

    #[test]
    fn accepts_spotify_unsigned_duration_without_overflowing() {
        for (length, expected) in [(125_831_000_u64, Some(125_831_000_i64)), (u64::MAX, None)] {
            let mut properties = properties("Playing", "Track");
            let metadata = HashMap::from([
                ("xesam:title".to_owned(), "Track".to_variant()),
                ("mpris:length".to_owned(), length.to_variant()),
            ]);
            properties.insert("Metadata".to_owned(), metadata.to_variant());
            properties.insert("Position".to_owned(), 16_493_000_i64.to_variant());
            let player =
                media_player_from_properties("org.mpris.MediaPlayer2.spotify", &properties, None)
                    .unwrap();
            assert_eq!(player.length_us, expected);
            assert_eq!(player.position_us, 16_493_000);
            assert_eq!(player.status, PlaybackStatus::Playing);
        }
    }

    #[test]
    fn extracts_only_supported_nonblank_mpris_art_urls_and_tracks_active_player() {
        let mut spotify = properties("Playing", "First track");
        let mut metadata = spotify["Metadata"]
            .get::<HashMap<String, glib::Variant>>()
            .unwrap();
        metadata.insert(
            "mpris:artUrl".to_owned(),
            "https://cdn.example/cover.jpg".to_variant(),
        );
        metadata.insert(
            "mpris:trackid".to_owned(),
            glib::variant::ObjectPath::try_from("/tracks/1")
                .unwrap()
                .to_variant(),
        );
        spotify.insert("Metadata".to_owned(), metadata.to_variant());
        let first = media_player_from_properties(
            "org.mpris.MediaPlayer2.spotify",
            &spotify,
            Some("spotify".into()),
        )
        .unwrap();
        assert_eq!(first.track_id.as_deref(), Some("/tracks/1"));
        assert_eq!(
            first.art_url.as_deref(),
            Some("https://cdn.example/cover.jpg")
        );

        let mut local = properties("Paused", "Second track");
        let mut metadata = local["Metadata"]
            .get::<HashMap<String, glib::Variant>>()
            .unwrap();
        metadata.insert(
            "mpris:artUrl".to_owned(),
            "file:///tmp/cover.png".to_variant(),
        );
        local.insert("Metadata".to_owned(), metadata.to_variant());
        let second =
            media_player_from_properties("org.mpris.MediaPlayer2.vlc", &local, None).unwrap();
        assert_eq!(second.art_url.as_deref(), Some("file:///tmp/cover.png"));

        let switched = MediaState::from_player(second.clone(), vec![first.clone(), second]);
        assert_eq!(switched.player, "vlc");
        assert_eq!(switched.art_url.as_deref(), Some("file:///tmp/cover.png"));

        for url in [
            "",
            "  ",
            "http://example.com/cover.jpg",
            "javascript:alert(1)",
        ] {
            let mut props = properties("Playing", "Track");
            let mut metadata = props["Metadata"]
                .get::<HashMap<String, glib::Variant>>()
                .unwrap();
            metadata.insert("mpris:artUrl".to_owned(), url.to_variant());
            props.insert("Metadata".to_owned(), metadata.to_variant());
            let parsed =
                media_player_from_properties("org.mpris.MediaPlayer2.test", &props, None).unwrap();
            assert_eq!(parsed.art_url, None, "unexpected accepted art URL {url:?}");
        }
        let absent = media_player_from_properties(
            "org.mpris.MediaPlayer2.test",
            &properties("Playing", "Track"),
            None,
        )
        .unwrap();
        assert_eq!(absent.art_url, None);
    }
}

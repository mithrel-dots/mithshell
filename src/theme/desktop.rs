//! Desktop motion preference (GSettings, the settings portal, settings.ini) and
//! the gtk.css watcher. Palette colours are parsed in `theme`, not here.
use std::collections::HashMap;

use async_channel::Sender;
use gio::prelude::*;
use notify::{EventKind, RecursiveMode, Watcher};

const INTERFACE: &str = "org.gnome.desktop.interface";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const SETTINGS: &str = "org.freedesktop.portal.Settings";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const ENABLE_ANIMATIONS: &str = "enable-animations";

fn interface() -> Option<gio::Settings> {
    let schema = gio::SettingsSchemaSource::default()?.lookup(INTERFACE, true)?;
    Some(gio::Settings::new_full(
        &schema,
        gio::SettingsBackend::NONE,
        None,
    ))
}

fn settings_files() -> impl Iterator<Item = glib::KeyFile> {
    std::iter::once(glib::user_config_dir())
        .chain(glib::system_config_dirs())
        .filter_map(|dir| {
            let ini = glib::KeyFile::new();
            ini.load_from_file(dir.join("gtk-4.0/settings.ini"), glib::KeyFileFlags::NONE)
                .ok()?;
            Some(ini)
        })
}

fn portal_settings(namespaces: &[&str]) -> Option<HashMap<String, HashMap<String, glib::Variant>>> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
    // ReadAll is supported by both versions of the portal (ReadOne needs v2).
    let reply = bus
        .call_sync(
            Some(PORTAL),
            PORTAL_PATH,
            SETTINGS,
            "ReadAll",
            Some(&(namespaces,).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            250,
            gio::Cancellable::NONE,
        )
        .ok()?;
    let (values,) = reply.get::<(HashMap<String, HashMap<String, glib::Variant>>,)>()?;
    Some(values)
}

pub(crate) fn reduce_motion() -> bool {
    let enabled = settings_files()
        .find_map(|ini| ini.boolean("Settings", "gtk-enable-animations").ok())
        .or_else(|| {
            portal_settings(&[INTERFACE])?
                .get(INTERFACE)?
                .get(ENABLE_ANIMATIONS)?
                .get()
        })
        .or_else(|| {
            let settings = interface()?;
            settings
                .settings_schema()?
                .has_key(ENABLE_ANIMATIONS)
                .then(|| settings.boolean(ENABLE_ANIMATIONS))
        });
    enabled == Some(false)
}

/// Whether a change to `path` should refresh the palette or motion preference.
fn is_watched_file(path: &std::path::Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("gtk.css" | "settings.ini")
    )
}

/// Watches the gtk-4.0 directory so matugen's write-temp-then-rename is seen, for
/// gtk.css (palette) and settings.ini (gtk-enable-animations).
/// Reads and metadata changes are ignored: regenerating the palette reads the file.
fn watch_gtk_css(changes: Sender<()>) -> Option<notify::RecommendedWatcher> {
    let css = crate::config::gtk_user_css_path().ok()?;
    let directory = css.parent()?.to_owned();
    if let Err(e) = std::fs::create_dir_all(&directory) {
        log::warn!("cannot create {}: {e}", directory.display());
        return None;
    }
    let watched = directory.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(event) = event else { return };
        if matches!(event.kind, EventKind::Remove(_)) && event.paths.contains(&watched) {
            log::warn!(
                "{} was removed; gtk.css/settings.ini live reload stopped until restart",
                watched.display()
            );
        }
        if !matches!(event.kind, EventKind::Access(_) | EventKind::Other)
            && !matches!(
                event.kind,
                EventKind::Modify(notify::event::ModifyKind::Metadata(_))
            )
            && event
                .paths
                .iter()
                .any(|p| p.parent() == Some(watched.as_path()) && is_watched_file(p))
        {
            let _ = changes.try_send(());
        }
    })
    .inspect_err(|e| log::warn!("failed to create gtk-4.0 watcher: {e}"))
    .ok()?;
    if let Err(e) = watcher.watch(&directory, RecursiveMode::NonRecursive) {
        log::warn!("failed to watch {}: {e}", directory.display());
        return None;
    }
    Some(watcher)
}

/// Reports the initial preference, then signals every later change. No polling
/// loop is needed; the portal may start after us.
pub(crate) fn watch_settings(sender: Sender<()>, initial_motion: Sender<bool>) {
    let context = glib::MainContext::new();
    let _ = context.with_thread_default(|| {
        // Some GSettings backends bind their file monitors to this first context.
        let settings = interface();
        if let Some(settings) = &settings {
            let changes = sender.clone();
            settings.connect_changed(None, move |_, key| {
                if key == ENABLE_ANIMATIONS {
                    let _ = changes.try_send(());
                }
            });
            // GSettings only emits 'changed' for keys read with a listener attached.
            if let Some(schema) = settings.settings_schema()
                && schema.has_key(ENABLE_ANIMATIONS)
            {
                let _ = settings.value(ENABLE_ANIMATIONS);
            }
        }
        let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok();
        let _owner = bus.as_ref().map(|bus| {
            let changes = sender.clone();
            bus.subscribe_to_signal(
                Some("org.freedesktop.DBus"),
                Some("org.freedesktop.DBus"),
                Some("NameOwnerChanged"),
                Some("/org/freedesktop/DBus"),
                Some(PORTAL),
                gio::DBusSignalFlags::NONE,
                move |_| {
                    let _ = changes.try_send(());
                },
            )
        });
        let _subscription = bus.as_ref().map(|bus| {
            bus.subscribe_to_signal(
                Some(PORTAL),
                Some(SETTINGS),
                Some("SettingChanged"),
                Some(PORTAL_PATH),
                None,
                gio::DBusSignalFlags::NONE,
                {
                    let changes = sender.clone();
                    move |signal| {
                        if let Some((ns, key, _)) =
                            signal.parameters.get::<(String, String, glib::Variant)>()
                            && ns == INTERFACE
                            && key == ENABLE_ANIMATIONS
                        {
                            let _ = changes.try_send(());
                        }
                    }
                },
            )
        });
        let _css = watch_gtk_css(sender.clone());
        let _ = initial_motion.try_send(reduce_motion());
        glib::MainLoop::new(Some(&context), false).run();
    });
}

#[cfg(test)]
mod tests {
    use super::is_watched_file;
    use std::path::Path;

    #[test]
    fn watches_gtk_css_and_settings_ini_only() {
        assert!(is_watched_file(Path::new("/c/gtk-4.0/gtk.css")));
        assert!(is_watched_file(Path::new("/c/gtk-4.0/settings.ini")));
        assert!(!is_watched_file(Path::new("/c/gtk-4.0/gtk.css.tmp")));
    }
}

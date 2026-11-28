//! Freedesktop icon lookup. GPUI doesn't depend on GtkIconTheme or a display.
use std::{
    collections::HashSet,
    fs::File,
    path::{Component, Path, PathBuf},
};

use gio::prelude::*;
use glib::{KeyFile, KeyFileFlags};
use rustix::fs::{Mode, OFlags, ResolveFlags, open, openat2};

// A sender-supplied IconThemePath can supply both the index and its parents.
const MAX_THEMES: usize = 32;
const MAX_DIRECTORIES_PER_LIST: usize = 512;

pub(super) struct Theme {
    pub name: String,
    pub roots: Vec<PathBuf>,
    pub pixmaps: Vec<PathBuf>,
}

struct Root<'a> {
    path: &'a Path,
    confined: Option<File>,
}

impl Root<'_> {
    fn open(&self, relative: &Path) -> Option<(PathBuf, File)> {
        let path = self.path.join(relative);
        let file = if let Some(dir) = &self.confined {
            // Resolve and open together: the sender can replace symlinks.
            let fd = openat2(
                dir,
                relative,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
            )
            .ok()?;
            let file = File::from(fd);
            file.metadata().ok()?.is_file().then_some(file)?
        } else {
            super::open_regular(&path)?
        };
        Some((path, file))
    }
}

impl Theme {
    pub fn system() -> Self {
        let data = glib::system_data_dirs();
        let roots = [
            glib::home_dir().join(".icons"),
            glib::user_data_dir().join("icons"),
        ]
        .into_iter()
        .chain(data.iter().map(|dir| dir.join("icons")))
        .collect();
        let settings = std::iter::once(glib::user_config_dir())
            .chain(glib::system_config_dirs())
            .find_map(|dir| {
                let file = key_file(super::open_regular(&dir.join("gtk-4.0/settings.ini"))?)?;
                file.string("Settings", "gtk-icon-theme-name")
                    .ok()
                    .map(String::from)
            });
        let name = settings
            .or_else(|| {
                let schema = gio::SettingsSchemaSource::default()?
                    .lookup("org.gnome.desktop.interface", true)?;
                schema.has_key("icon-theme").then(|| {
                    gio::Settings::new_full(&schema, None::<&gio::SettingsBackend>, None)
                        .string("icon-theme")
                        .to_string()
                })
            })
            .unwrap_or_else(|| "Adwaita".into());
        Self {
            name,
            roots,
            pixmaps: data.iter().map(|p| p.join("pixmaps")).collect(),
        }
    }

    pub fn lookup(&self, name: &str, hint: Option<&Path>, size: i32) -> Option<(PathBuf, File)> {
        let name = name.trim();
        if !simple_name(name) {
            return None;
        }
        let mut roots = Vec::new();
        if let Some(path) = hint.filter(|p| p.is_absolute())
            && let Ok(dir) = open(
                path,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
        {
            let hint = Root {
                path,
                confined: Some(dir.into()),
            };
            let here = Path::new("");
            if let Some(path) = file_in(&hint, here, name) {
                return Some(path);
            }
            // Indicators may export the theme itself or its parent search directory.
            if let Some(index) = hint
                .open(Path::new("index.theme"))
                .and_then(|(_, file)| key_file(file))
                && let Some(path) = in_theme(std::slice::from_ref(&hint), here, &index, name, size)
            {
                return Some(path);
            }
            roots.push(hint);
        }
        let hint_count = roots.len();
        roots.extend(self.roots.iter().map(|path| Root {
            path,
            confined: None,
        }));
        let mut visited = HashSet::new();
        let mut pending = vec![
            "hicolor".to_owned(),
            "Adwaita".to_owned(),
            self.name.clone(),
        ];
        while visited.len() < MAX_THEMES
            && let Some(theme) = pending.pop()
        {
            if !simple_name(&theme) || !visited.insert(theme.clone()) {
                continue;
            }
            let base = Path::new(&theme);
            let index_path = base.join("index.theme");
            let (hint, installed) = roots.split_at(hint_count);
            let start = pending.len();
            // A foreign index may describe only its own directories. Installed
            // indexes can still locate artwork split across the normal roots.
            for (index_roots, artwork_roots) in [(hint, hint), (installed, roots.as_slice())] {
                let Some(index) = index_roots
                    .iter()
                    .find_map(|root| root.open(&index_path).and_then(|(_, file)| key_file(file)))
                else {
                    continue;
                };
                if let Some(path) = in_theme(artwork_roots, base, &index, name, size) {
                    return Some(path);
                }
                if let Ok(parents) = index.string("Icon Theme", "Inherits") {
                    pending.extend(
                        parents
                            .split(',')
                            .take(MAX_THEMES)
                            .map(str::trim)
                            .filter(|s| simple_name(s))
                            .map(str::to_owned),
                    );
                }
            }
            pending[start..].reverse();
        }
        roots
            .into_iter()
            .chain(self.pixmaps.iter().map(|path| Root {
                path,
                confined: None,
            }))
            .find_map(|root| file_in(&root, Path::new(""), name))
    }
}

fn key_file(file: File) -> Option<KeyFile> {
    let index = KeyFile::new();
    let data = super::read_bytes(file, 1024 * 1024)?;
    index
        .load_from_bytes(&glib::Bytes::from_owned(data), KeyFileFlags::NONE)
        .ok()?;
    Some(index)
}

fn simple_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= libc::NAME_MAX as usize
        && !name.contains('/')
        && matches!(
            Path::new(name).components().next(),
            Some(Component::Normal(_))
        )
}

fn file_in(root: &Root<'_>, dir: &Path, name: &str) -> Option<(PathBuf, File)> {
    // `.symbolic.png` is the pre-rasterized form of a GTK symbolic icon.
    ["png", "svg", "symbolic.png", "xpm"]
        .iter()
        .map(|ext| dir.join(format!("{name}.{ext}")))
        .chain(std::iter::once_with(|| dir.join(name)))
        .find_map(|path| root.open(&path))
}

fn in_theme(
    roots: &[Root<'_>],
    base: &Path,
    index: &KeyFile,
    name: &str,
    requested: i32,
) -> Option<(PathBuf, File)> {
    let mut dirs = Vec::new();
    for key in ["Directories", "ScaledDirectories"] {
        let Ok(value) = index.string("Icon Theme", key) else {
            continue;
        };
        for dir in value
            .split(',')
            .take(MAX_DIRECTORIES_PER_LIST)
            .map(str::trim)
        {
            if dir.is_empty()
                || dir.len() >= libc::PATH_MAX as usize
                || !Path::new(dir)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
            {
                continue;
            }
            let Ok(size) = index.integer(dir, "Size") else {
                continue;
            };
            let scale = index.integer(dir, "Scale").unwrap_or(1).max(1);
            let (min, max) = match index.string(dir, "Type").ok().as_deref() {
                Some("Scalable") => (
                    index.integer(dir, "MinSize").unwrap_or(size),
                    index.integer(dir, "MaxSize").unwrap_or(size),
                ),
                Some("Fixed") => (size, size),
                _ => {
                    let threshold = index.integer(dir, "Threshold").unwrap_or(2).max(0);
                    (
                        size.saturating_sub(threshold),
                        size.saturating_add(threshold),
                    )
                }
            };
            let min = min.saturating_mul(scale);
            let max = max.saturating_mul(scale).max(min);
            dirs.push((
                requested.abs_diff(requested.clamp(min, max)),
                dir.to_owned(),
            ));
        }
    }
    dirs.sort_by_key(|(distance, _)| *distance);
    dirs.into_iter().find_map(|(_, dir)| {
        let dir = base.join(dir);
        roots.iter().find_map(|root| file_in(root, &dir, name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn item_theme_opens_only_files_beneath_its_root() {
        let root = glib::mkdtemp(std::env::temp_dir().join("mithshell-theme-root-XXXXXX")).unwrap();
        let hint = root.join("hint");
        fs::create_dir(&hint).unwrap();
        fs::write(root.join("outside.svg"), "outside fixture").unwrap();
        fs::write(hint.join("inside.svg"), "inside fixture").unwrap();
        symlink("inside.svg", hint.join("alias.svg")).unwrap();
        symlink("../outside.svg", hint.join("outside.svg")).unwrap();
        let theme = Theme {
            name: "hicolor".into(),
            roots: vec![],
            pixmaps: vec![],
        };
        let (_, file) = theme.lookup("alias", Some(&hint), 16).unwrap();
        assert_eq!(
            super::super::read_bytes(file, 32).unwrap(),
            b"inside fixture"
        );
        assert!(theme.lookup("outside", Some(&hint), 16).is_none());
        assert!(theme.lookup("../outside", Some(&hint), 16).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inherited_search_stops_at_the_theme_budget_and_keeps_loose_icons() {
        let root = glib::mkdtemp(std::env::temp_dir().join("mithshell-themes-XXXXXX")).unwrap();
        for i in 0..=MAX_THEMES {
            let base = root.join(format!("theme-{i}"));
            fs::create_dir(&base).unwrap();
            fs::write(
                base.join("index.theme"),
                format!(
                    "[Icon Theme]\nDirectories=apps\nInherits=theme-{}\n[apps]\nSize=16\n",
                    i + 1
                ),
            )
            .unwrap();
        }
        let last = root.join(format!("theme-{MAX_THEMES}/apps"));
        fs::create_dir(&last).unwrap();
        fs::write(last.join("fixture.svg"), "").unwrap();
        let loose = root.join("fixture.svg");
        fs::write(&loose, "").unwrap();
        let theme = Theme {
            name: "theme-0".into(),
            roots: vec![root.clone()],
            pixmaps: vec![],
        };
        assert_eq!(
            theme.lookup("fixture", None, 16).map(|(p, _)| p),
            Some(loose)
        );
        fs::remove_dir_all(root).unwrap();
    }
}

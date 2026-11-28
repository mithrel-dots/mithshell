use super::Sheet;
use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MAX_BYTES: u64 = 1024 * 1024;
const MAX_FILES: usize = 64;
const MAX_DEPTH: usize = 16;

impl Sheet {
    /// GTK loads colors.css from a string; only a file-backed import has a base URI.
    pub(crate) fn load_user(path: &Path) -> io::Result<Self> {
        let mut entry = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let absolute = std::path::absolute(path)?;
        let root_path = absolute.parent().expect("absolute stylesheet has a parent");
        let root = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open(root_path)?;
        let mut loader = Imports {
            root_path,
            root,
            bytes_left: MAX_BYTES,
            files_left: MAX_FILES,
            active: Vec::new(),
        };
        let mut sheet = Sheet::default();
        loader.read(&mut sheet, &mut entry, None)?;
        Ok(sheet)
    }
}

struct Imports<'a> {
    root_path: &'a Path,
    root: File,
    bytes_left: u64,
    files_left: usize,
    active: Vec<(u64, u64)>,
}

impl Imports<'_> {
    fn read(&mut self, sheet: &mut Sheet, file: &mut File, path: Option<&Path>) -> io::Result<()> {
        let metadata = file.metadata()?;
        let identity = (metadata.dev(), metadata.ino());
        if !metadata.is_file() {
            return Err(io::Error::other("stylesheet is not a regular file"));
        }
        if self.active.contains(&identity) {
            return Err(io::Error::other("stylesheet import cycle"));
        }
        if metadata.len() > self.bytes_left {
            return Err(io::Error::other("stylesheet byte limit exceeded"));
        }
        let mut bytes = Vec::new();
        file.take(self.bytes_left + 1).read_to_end(&mut bytes)?;
        let Some(remaining) = self.bytes_left.checked_sub(bytes.len() as u64) else {
            self.bytes_left = 0;
            return Err(io::Error::other("stylesheet byte limit exceeded"));
        };
        self.bytes_left = remaining;
        let css = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
        self.active.push(identity);
        sheet.parse_into(css, true, |sheet, source| {
            if let Some(path) = import_path(source, self.root_path, path)
                && let Err(err) = self.include(sheet, &path)
            {
                log::debug!("ignoring user stylesheet import {}: {err}", path.display());
            }
        });
        self.active.pop();
        Ok(())
    }

    fn include(&mut self, sheet: &mut Sheet, path: &Path) -> io::Result<()> {
        if self.files_left == 0 || self.bytes_left == 0 || self.active.len() >= MAX_DEPTH {
            return Ok(());
        }
        self.files_left -= 1;
        let mut file = open_local(&self.root, path)?;
        self.read(sheet, &mut file, Some(path))
    }
}

fn import_path(source: &str, root: &Path, parent: Option<&Path>) -> Option<PathBuf> {
    let mut name = source.strip_prefix("@import")?.strip_suffix(';')?.trim();
    if let Some(url) = name.strip_prefix("url(") {
        name = url.strip_suffix(')')?.trim();
    } else if !name.starts_with(['"', '\'']) {
        return None;
    }
    if let Some(quote) = name.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        name = name.strip_prefix(quote)?.strip_suffix(quote)?;
    } else if name.contains(char::is_whitespace) {
        return None;
    }
    if name.is_empty() || name.contains(['\\', '\'', '"', '(', ')', '#', '?']) {
        return None;
    }
    if name.starts_with("file:///") {
        let (path, host) = glib::filename_from_uri(name).ok()?;
        if host.is_some() {
            return None;
        }
        return path.strip_prefix(root).ok().map(Path::to_owned);
    }
    if name.contains(':') || name.starts_with('/') {
        return None;
    }
    let relative = glib::uri_unescape_string(name, Some("/"))?;
    Some(parent?.parent()?.join(relative.as_str()))
}

fn open_local(root: &File, path: &Path) -> io::Result<File> {
    // Resolve and open in one kernel operation so renames cannot turn a checked path into an escape.
    Ok(openat2(
        root,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn imports_apply_in_order_with_bounded_local_file_resolution() -> io::Result<()> {
        let dir = glib::mkdtemp(std::env::temp_dir().join("mithshell-css-XXXXXX")).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        let root = dir.join("config");
        let parts = root.join("parts");
        fs::create_dir_all(&parts)?;
        let entry = root.join("colors.css");
        let sheet = parts.join("colors.css");
        let leaf = root.join("ink space.css");
        let outside = dir.join("outside.css");
        fs::write(&outside, "@define-color escaped red;")?;
        symlink(&outside, parts.join("link.css"))?;
        fs::write(parts.join("large.css"), vec![b'a'; MAX_BYTES as usize])?;
        fs::write(&leaf, "@define-color ink blue; .imported { color: @ink; }")?;
        let url = |path: &Path| glib::filename_to_uri(path, None).unwrap();
        fs::write(
            &entry,
            format!(
                "@import 'ink space.css'; @define-color ink red; \
                 @import url('{}'); @import '{}'; \
                 .local {{ color: black; }}",
                url(&sheet),
                url(&outside)
            ),
        )?;
        fs::write(
            &sheet,
            format!(
                "@import '../ink%20space.css'; @import '{}'; @import '../../outside.css'; \
                 @import 'link.css'; @import 'large.css'; @import 'https://invalid.example/ignored.css'; \
                 .included {{ color: @ink; }}",
                url(&entry),
            ),
        )?;

        let loaded = Sheet::load_user(&entry)?;
        assert_eq!(loaded.names["ink"], "blue");
        assert!(!loaded.names.contains_key("escaped"));
        assert_eq!(
            loaded
                .rules
                .iter()
                .map(|(names, _)| names[0].as_str())
                .collect::<Vec<_>>(),
            [".imported", ".included", ".local"]
        );
        fs::write(&leaf, "@define-color ink green;")?;
        assert_eq!(Sheet::load_user(&entry)?.names["ink"], "green");

        let chain = |n| parts.join(format!("{n}.css"));
        fs::write(&entry, format!("@import '{}';", url(&chain(0))))?;
        for n in 0..MAX_DEPTH {
            fs::write(
                chain(n),
                format!("@import '{}.css'; @define-color level{n} red;", n + 1),
            )?;
        }
        let loaded = Sheet::load_user(&entry)?;
        assert_eq!(loaded.names.len(), MAX_DEPTH - 1);

        fs::write(&leaf, ".repeated { color: red; }")?;
        fs::write(
            &entry,
            format!("@import '{}';", url(&leaf)).repeat(MAX_FILES + 1),
        )?;
        assert_eq!(Sheet::load_user(&entry)?.rules.len(), MAX_FILES);
        Ok(())
    }
}

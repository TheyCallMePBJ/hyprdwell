//! Readable app names from desktop entries (`.desktop` files).
//!
//! On Wayland an app's class (its app id) is usually its desktop file id:
//! `org.gnome.Nautilus` → `org.gnome.Nautilus.desktop` → `Name=Files`. Some
//! apps set `StartupWMClass` in their entry instead. Steam games are named from
//! their Steam manifests (see [`crate::steam`]). Other classes with no
//! matching entry are shown as they are.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::{env, fs};

use crate::steam::{self, Game};

/// What hyprdwell needs from one desktop entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopEntry {
    pub name: String,
    pub wm_class: Option<String>,
}

/// Maps window classes to app names.
#[derive(Debug, Default)]
pub struct AppNames {
    /// Desktop file id → name; `None` for hidden (deleted) entries, which
    /// still shadow lower-precedence ones.
    ids: HashMap<String, Option<String>>,
    /// Lowercase id → name, for apps whose class differs only in case.
    ids_lower: HashMap<String, String>,
    /// Lowercase `StartupWMClass` → name.
    wm_classes: HashMap<String, String>,
    /// Steam data directories.
    steam_roots: Vec<PathBuf>,
    /// Steam games by app id, read on first need: libraries can be on slow or
    /// sleeping disks.
    steam_games: OnceCell<HashMap<u32, Game>>,
    /// Native Steam games' names by executable, also read on first need.
    steam_natives: OnceCell<HashMap<String, String>>,
}

impl AppNames {
    /// Loads desktop entries from the XDG data directories, and names Steam
    /// games from the local Steam install.
    #[must_use]
    pub fn load() -> Self {
        Self::from_dirs(&application_dirs()).with_steam_roots(steam::roots())
    }

    /// Also names Steam games installed under these Steam data directories.
    #[must_use]
    pub fn with_steam_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.steam_roots = roots;
        self.steam_games = OnceCell::new();
        self.steam_natives = OnceCell::new();
        self
    }

    /// Loads desktop entries from `dirs`, highest precedence first.
    #[must_use]
    pub fn from_dirs(dirs: &[PathBuf]) -> Self {
        let mut names = Self::default();
        for dir in dirs {
            let mut files = Vec::new();
            collect_desktop_files(dir, dir, &mut files);
            for (id, path) in files {
                if names.ids.contains_key(&id) {
                    continue; // shadowed by a higher-precedence directory
                }
                let entry = fs::read_to_string(&path)
                    .ok()
                    .as_deref()
                    .and_then(parse_desktop_entry);
                if let Some(entry) = &entry {
                    names
                        .ids_lower
                        .entry(id.to_lowercase())
                        .or_insert_with(|| entry.name.clone());
                    if let Some(wm_class) = &entry.wm_class {
                        names
                            .wm_classes
                            .entry(wm_class.to_lowercase())
                            .or_insert_with(|| entry.name.clone());
                    }
                }
                names.ids.insert(id, entry.map(|e| e.name));
            }
        }
        names
    }

    /// The app's name, or `class` itself when neither a desktop entry nor an
    /// installed Steam game matches.
    #[must_use]
    pub fn name<'a>(&'a self, class: &'a str) -> &'a str {
        if let Some(found) = self.ids.get(class) {
            return found.as_deref().unwrap_or(class);
        }
        let lower = class.to_lowercase();
        if let Some(name) = self
            .wm_classes
            .get(&lower)
            .or_else(|| self.ids_lower.get(&lower))
        {
            return name;
        }
        if let Some(id) = steam::app_id(class) {
            return self.steam_games().get(&id).map_or(class, |g| &g.name);
        }
        self.steam_natives
            .get_or_init(|| steam::native_names(self.steam_games().values()))
            .get(class)
            .map_or(class, String::as_str)
    }

    fn steam_games(&self) -> &HashMap<u32, Game> {
        self.steam_games
            .get_or_init(|| steam::games(&self.steam_roots))
    }
}

/// `$XDG_DATA_HOME/applications`, then each of `$XDG_DATA_DIRS`, with the
/// spec's defaults.
fn application_dirs() -> Vec<PathBuf> {
    let home = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")));
    let system = env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    home.into_iter()
        .chain(
            system
                .split(':')
                .filter(|d| d.starts_with('/'))
                .map(PathBuf::from),
        )
        .map(|d| d.join("applications"))
        .collect()
}

/// Finds `.desktop` files under `dir`. Their id is the path relative to
/// `root` with `/` replaced by `-` (`kde4/foo.desktop` → `kde4-foo`).
fn collect_desktop_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_desktop_files(root, &path, out);
        } else if path.extension().is_some_and(|e| e == "desktop")
            && let Ok(relative) = path.with_extension("").strip_prefix(root)
        {
            let id = relative.to_string_lossy().replace('/', "-");
            out.push((id, path));
        }
    }
}

/// Reads the `[Desktop Entry]` group of a desktop file. Returns `None` for
/// entries without a name or marked `Hidden=true` (the spec's "deleted").
#[must_use]
pub fn parse_desktop_entry(text: &str) -> Option<DesktopEntry> {
    let mut in_main_group = false;
    let (mut name, mut wm_class) = (None, None);
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_main_group = line == "[Desktop Entry]";
            continue;
        }
        if !in_main_group {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Name" if !value.is_empty() => name = Some(value.to_owned()),
            "StartupWMClass" if !value.is_empty() => wm_class = Some(value.to_owned()),
            "Hidden" if value == "true" => return None,
            _ => {}
        }
    }
    Some(DesktopEntry {
        name: name?,
        wm_class,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_main_group_only() {
        let entry = parse_desktop_entry(
            "# comment\n\
             [Desktop Entry]\n\
             Type=Application\n\
             Name=Files\n\
             Name[de]=Dateien\n\
             StartupWMClass=org.gnome.Nautilus\n\
             \n\
             [Desktop Action new-window]\n\
             Name=New Window\n",
        );
        assert_eq!(
            entry,
            Some(DesktopEntry {
                name: "Files".into(),
                wm_class: Some("org.gnome.Nautilus".into()),
            })
        );
    }

    #[test]
    fn skips_hidden_and_nameless_entries() {
        assert_eq!(
            parse_desktop_entry("[Desktop Entry]\nName=X\nHidden=true\n"),
            None
        );
        assert_eq!(
            parse_desktop_entry("[Desktop Entry]\nType=Application\n"),
            None
        );
        assert_eq!(parse_desktop_entry("Name=Not in a group\n"), None);
    }

    fn write(dir: &Path, rel: &str, body: &str) {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("[Desktop Entry]\n{body}")).unwrap();
    }

    #[test]
    fn resolves_classes_to_names() {
        let tmp = tempfile::tempdir().unwrap();
        let (user, system) = (tmp.path().join("user"), tmp.path().join("system"));
        write(&system, "org.gnome.Nautilus.desktop", "Name=Files\n");
        write(
            &system,
            "tauon.desktop",
            "Name=Tauon\nStartupWMClass=tauonmb\n",
        );
        write(&system, "signal.desktop", "Name=Signal\n");
        write(&system, "kde4/okular.desktop", "Name=Okular\n");
        // The user's own entries take precedence, including hiding one.
        write(&system, "mpv.desktop", "Name=mpv Media Player\n");
        write(&user, "mpv.desktop", "Name=mpv\n");
        write(&system, "junk.desktop", "Name=Junk\n");
        write(&user, "junk.desktop", "Name=Junk\nHidden=true\n");

        let names = AppNames::from_dirs(&[user, system]);
        assert_eq!(names.name("org.gnome.Nautilus"), "Files");
        assert_eq!(names.name("tauonmb"), "Tauon"); // via StartupWMClass
        assert_eq!(names.name("Signal"), "Signal"); // id, ignoring case
        assert_eq!(names.name("kde4-okular"), "Okular");
        assert_eq!(names.name("mpv"), "mpv");
        assert_eq!(names.name("junk"), "junk");
        assert_eq!(names.name("unknown.app"), "unknown.app");
    }

    #[test]
    fn names_steam_games_from_their_manifests() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("applications");
        let steam = tmp.path().join("Steam");
        write(
            &steam,
            "steamapps/appmanifest_774361.acf",
            "\"AppState\"\n{\n\t\"name\"\t\t\"Blasphemous\"\n}\n",
        );
        // A desktop entry that claims the class still wins.
        write(
            &apps,
            "rally.desktop",
            "Name=art of rally\nStartupWMClass=steam_app_550320\n",
        );

        let names = AppNames::from_dirs(&[apps]).with_steam_roots(vec![steam]);
        assert_eq!(names.name("steam_app_774361"), "Blasphemous");
        assert_eq!(names.name("steam_app_550320"), "art of rally");
        // Uninstalled games keep their class.
        assert_eq!(names.name("steam_app_1"), "steam_app_1");
    }
}

//! Names for Steam games.
//!
//! Proton gives every game window the class `steam_app_<appid>`, which no
//! desktop entry knows. Each installed game has an `appmanifest_<appid>.acf`
//! in its Steam library that does, and `libraryfolders.vdf` lists the
//! libraries.
//!
//! Native Linux games choose their own class, by default the file name of
//! their executable (`artofrally.x64`). That is looked up in the folders of
//! the installed games. Games that have been uninstalled keep their raw class.

use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

/// An installed game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game {
    pub name: String,
    /// Where it's installed, if the manifest says so.
    pub dir: Option<PathBuf>,
}

/// The app id in a Proton window class, `steam_app_<appid>`.
#[must_use]
pub fn app_id(class: &str) -> Option<u32> {
    class.strip_prefix("steam_app_")?.parse().ok()
}

/// Whether Proton gives this class to any game it has no app id for, such as
/// one started outside Steam. Only their titles tell such games apart.
#[must_use]
pub fn is_shared_class(class: &str) -> bool {
    matches!(class, "steam_proton" | "steam_app_0" | "steam_app_default")
}

/// Steam's data directories that exist: the native install, then the
/// Flatpak. `~/.steam/steam` is usually a link to the first, so duplicates
/// are dropped.
#[must_use]
pub fn roots() -> Vec<PathBuf> {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let data_home = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"));
    let mut roots: Vec<PathBuf> = Vec::new();
    for candidate in [
        data_home.join("Steam"),
        home.join(".steam/steam"),
        home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
    ] {
        if let Ok(root) = candidate.canonicalize()
            && !roots.contains(&root)
        {
            roots.push(root);
        }
    }
    roots
}

/// Installed games by app id, from every library of every root.
#[must_use]
pub fn games(roots: &[PathBuf]) -> HashMap<u32, Game> {
    let mut games = HashMap::new();
    for library in roots.iter().flat_map(|root| libraries(root)) {
        let steamapps = library.join("steamapps");
        let Ok(entries) = fs::read_dir(&steamapps) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(id) = file_name
                .to_str()
                .and_then(|n| n.strip_prefix("appmanifest_")?.strip_suffix(".acf"))
                .and_then(|id| id.parse().ok())
            else {
                continue;
            };
            let Ok(text) = fs::read_to_string(entry.path()) else {
                continue;
            };
            if let Some(name) = manifest_value(&text, "name") {
                let dir = manifest_value(&text, "installdir")
                    .filter(|dir| is_file_name(dir))
                    .map(|dir| steamapps.join("common").join(dir));
                games.entry(id).or_insert(Game { name, dir });
            }
        }
    }
    games
}

/// Game names by the file name of the native executables directly in their
/// folders. File names found in several games are left out.
#[must_use]
pub fn native_names<'a>(games: impl IntoIterator<Item = &'a Game>) -> HashMap<String, String> {
    let mut found: HashMap<String, Option<String>> = HashMap::new();
    for game in games {
        let Some(entries) = game.dir.as_ref().and_then(|dir| fs::read_dir(dir).ok()) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(file_name) = entry.file_name().into_string()
                && is_native_executable(&entry.path())
            {
                found
                    .entry(file_name)
                    .and_modify(|name| *name = None)
                    .or_insert_with(|| Some(game.name.clone()));
            }
        }
    }
    found
        .into_iter()
        .filter_map(|(file_name, name)| Some((file_name, name?)))
        .collect()
}

/// Whether `path` is an executable ELF file. Windows games' files are often
/// marked executable too.
fn is_native_executable(path: &Path) -> bool {
    let is_executable =
        fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let mut magic = [0; 4];
    is_executable
        && File::open(path)
            .and_then(|mut f| f.read_exact(&mut magic))
            .is_ok()
        && magic == *b"\x7fELF"
}

/// Whether `name` is one plain path component, so not `..` or absolute.
fn is_file_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

/// `root` and the library folders `root/steamapps/libraryfolders.vdf` lists.
fn libraries(root: &Path) -> Vec<PathBuf> {
    let mut libraries = vec![root.to_owned()];
    if let Ok(text) = fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) {
        // "libraryfolders" { "0" { "path" "…" } }
        for (depth, key, value) in pairs(&text) {
            if depth != 2 || key != "path" {
                continue;
            }
            let path = PathBuf::from(value);
            if path.is_absolute() && !libraries.contains(&path) {
                libraries.push(path);
            }
        }
    }
    libraries
}

/// A value in an app manifest: `"AppState" { "<key>" "…" }`.
fn manifest_value(text: &str, key: &str) -> Option<String> {
    pairs(text)
        .find(|(depth, k, _)| *depth == 1 && k == key)
        .map(|(_, _, value)| value)
        .filter(|value| !value.trim().is_empty())
}

/// The `"key" "value"` pairs of a text VDF file with their nesting depth, as
/// Steam writes it: one pair, key or brace per line.
fn pairs(text: &str) -> impl Iterator<Item = (usize, String, String)> + '_ {
    let mut depth = 0_usize;
    text.lines().filter_map(move |line| {
        match line.trim() {
            "{" => depth += 1,
            "}" => depth = depth.saturating_sub(1),
            line => {
                if let [key, value] = &strings(line)[..] {
                    return Some((depth, key.clone(), value.clone()));
                }
            }
        }
        None
    })
}

/// The quoted strings on a line, with `\\` and `\"` unescaped.
fn strings(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = line.chars();
    while chars.by_ref().any(|c| c == '"') {
        let mut s = String::new();
        while let Some(c) = chars.next() {
            match c {
                '"' => break,
                '\\' => s.extend(chars.next()),
                c => s.push(c),
            }
        }
        out.push(s);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn manifest(id: u32, name: &str) -> String {
        format!(
            "\"AppState\"\n{{\n\t\"appid\"\t\t\"{id}\"\n\t\"name\"\t\t\"{name}\"\n\
             \t\"UserConfig\"\n\t{{\n\t\t\"name\"\t\t\"wrong\"\n\t}}\n}}\n"
        )
    }

    #[test]
    fn app_ids_come_from_proton_classes_only() {
        assert_eq!(app_id("steam_app_870780"), Some(870_780));
        assert_eq!(app_id("steam_app_"), None);
        assert_eq!(app_id("steam_app_x"), None);
        assert_eq!(app_id("steam"), None);
    }

    #[test]
    fn names_games_in_every_library() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Steam");
        let other = tmp.path().join("games \"ssd\"");
        write(
            &root.join("steamapps/libraryfolders.vdf"),
            &format!(
                "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\
                 \t\t\"apps\"\n\t\t{{\n\t\t\t\"228980\"\t\t\"1\"\n\t\t}}\n\t}}\n\
                 \t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n",
                root.display(),
                other.display().to_string().replace('"', "\\\""),
            ),
        );
        write(
            &root.join("steamapps/appmanifest_774361.acf"),
            &manifest(774_361, "Blasphemous"),
        );
        write(
            &other.join("steamapps/appmanifest_870780.acf"),
            &manifest(870_780, "Control Ultimate Edition"),
        );
        write(&other.join("steamapps/appmanifest_1.acf"), "garbage");
        write(&other.join("steamapps/notes.txt"), "");

        let games = games(&[root]);
        assert_eq!(games.len(), 2, "{games:?}");
        assert_eq!(games[&774_361].name, "Blasphemous");
        assert_eq!(games[&870_780].name, "Control Ultimate Edition");
    }

    #[test]
    fn finds_the_install_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let steamapps = tmp.path().join("steamapps");
        for (id, dir) in [(1, "artofrally"), (2, "../.."), (3, "/usr/bin"), (4, "")] {
            write(
                &steamapps.join(format!("appmanifest_{id}.acf")),
                &format!("\"AppState\"\n{{\n\"name\" \"x\"\n\"installdir\" \"{dir}\"\n}}\n"),
            );
        }
        let games = games(&[tmp.path().to_owned()]);
        assert_eq!(games[&1].dir, Some(steamapps.join("common/artofrally")));
        for id in [2, 3, 4] {
            assert_eq!(games[&id].dir, None, "{id}");
        }
    }

    #[test]
    fn native_games_are_known_by_their_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let add = |path: &str, content: &str, mode: u32| {
            let path = tmp.path().join(path);
            write(&path, content);
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        };
        add("rally/artofrally.x64", "\x7fELF…", 0o755);
        add("rally/runner", "\x7fELF…", 0o755);
        add("rally/libsteam.so", "\x7fELF…", 0o644);
        add("rally/data/helper", "\x7fELF…", 0o755);
        add("other/runner", "\x7fELF…", 0o755);
        add("other/launcher.exe", "MZ…", 0o755);
        add("other/empty", "", 0o755);
        let game = |name: &str, dir: Option<&str>| Game {
            name: name.into(),
            dir: dir.map(|d| tmp.path().join(d)),
        };
        let names = native_names(&[
            game("art of rally", Some("rally")),
            game("Other", Some("other")),
            game("Gone", Some("gone")),
            game("Nowhere", None),
        ]);
        // `runner` could be either game.
        assert_eq!(
            names,
            HashMap::from([("artofrally.x64".into(), "art of rally".into())])
        );
    }

    #[test]
    fn unescapes_strings() {
        assert_eq!(
            strings(r#"	"path"		"C:\\Games \"x\""  "#),
            ["path", r#"C:\Games "x""#]
        );
        assert_eq!(strings("{"), Vec::<String>::new());
    }
}

//! Names for Steam games.
//!
//! Proton gives every game window the class `steam_app_<appid>`, which no
//! desktop entry knows. Each installed game has an `appmanifest_<appid>.acf`
//! in its Steam library that does, and `libraryfolders.vdf` lists the
//! libraries. Games that have been uninstalled keep their raw class.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// The app id in a Proton window class, `steam_app_<appid>`.
#[must_use]
pub fn app_id(class: &str) -> Option<u32> {
    class.strip_prefix("steam_app_")?.parse().ok()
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

/// Installed games' names by app id, from every library of every root.
#[must_use]
pub fn game_names(roots: &[PathBuf]) -> HashMap<u32, String> {
    let mut names = HashMap::new();
    for library in roots.iter().flat_map(|root| libraries(root)) {
        let Ok(entries) = fs::read_dir(library.join("steamapps")) else {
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
            if let Some(name) = fs::read_to_string(entry.path())
                .ok()
                .and_then(|text| manifest_name(&text))
            {
                names.entry(id).or_insert(name);
            }
        }
    }
    names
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

/// The game's name in an app manifest: `"AppState" { "name" "…" }`.
fn manifest_name(text: &str) -> Option<String> {
    pairs(text)
        .find(|(depth, key, _)| *depth == 1 && key == "name")
        .map(|(_, _, value)| value)
        .filter(|name| !name.trim().is_empty())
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

        let names = game_names(&[root]);
        assert_eq!(names.len(), 2, "{names:?}");
        assert_eq!(names[&774_361], "Blasphemous");
        assert_eq!(names[&870_780], "Control Ultimate Edition");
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

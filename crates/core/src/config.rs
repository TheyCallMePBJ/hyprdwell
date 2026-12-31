//! The user's settings, from `config.toml`.
//!
//! Every setting is optional. Anything unknown or out of range is an error
//! rather than ignored: a misspelt `store_titles` must not quietly keep
//! storing titles.

use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Longest accepted idle timeout. Catches timeouts given in milliseconds.
const MAX_IDLE_TIMEOUT_SECS: u32 = 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Seconds without input before the user counts as away.
    pub idle_timeout_secs: u32,
    /// Whether to store window titles. Private browser windows never have
    /// theirs stored.
    pub store_titles: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            idle_timeout_secs: 180,
            store_titles: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("can't determine the home directory")]
    NoConfigDir,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("{0}")]
    Parse(#[from] toml::de::Error),
    #[error(
        "idle_timeout_secs is {0}, but must be between 1 and {MAX_IDLE_TIMEOUT_SECS} seconds (1 day)"
    )]
    IdleTimeout(u32),
}

impl Settings {
    /// Reads the file at `path`; the defaults if there is none.
    pub fn load(path: &Path) -> Result<Self, Error> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn parse(text: &str) -> Result<Self, Error> {
        let settings: Self = toml::from_str(text)?;
        if !(1..=MAX_IDLE_TIMEOUT_SECS).contains(&settings.idle_timeout_secs) {
            return Err(Error::IdleTimeout(settings.idle_timeout_secs));
        }
        Ok(settings)
    }
}

/// `$XDG_CONFIG_HOME/hyprdwell/config.toml`, usually
/// `~/.config/hyprdwell/config.toml`.
pub fn default_path() -> Result<PathBuf, Error> {
    directories::ProjectDirs::from("", "", "hyprdwell")
        .map(|dirs| dirs.config_dir().join("config.toml"))
        .ok_or(Error::NoConfigDir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_is_optional() {
        assert_eq!(Settings::parse("").unwrap(), Settings::default());
        assert_eq!(
            Settings::parse("store_titles = false").unwrap(),
            Settings {
                store_titles: false,
                ..Settings::default()
            }
        );
        assert_eq!(
            Settings::parse("idle_timeout_secs = 600 # ten minutes\nstore_titles = true").unwrap(),
            Settings {
                idle_timeout_secs: 600,
                ..Settings::default()
            }
        );
    }

    #[test]
    fn mistakes_are_errors() {
        for (text, expected) in [
            ("store_title = false", "unknown field `store_title`"),
            ("store_titles = \"no\"", "expected a boolean"),
            ("store_titles = ", "line 1"),
            ("idle_timeout_secs = 0", "between 1 and 86400"),
            ("idle_timeout_secs = 180000", "between 1 and 86400"),
            ("idle_timeout_secs = -5", "idle_timeout_secs"),
        ] {
            let error = Settings::parse(text).unwrap_err().to_string();
            assert!(error.contains(expected), "{text}: {error}");
        }
    }

    #[test]
    fn a_missing_file_means_defaults_but_an_unreadable_one_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = Settings::load(&tmp.path().join("config.toml")).unwrap();
        assert_eq!(settings, Settings::default());
        assert!(matches!(Settings::load(tmp.path()), Err(Error::Io(_))));
    }
}

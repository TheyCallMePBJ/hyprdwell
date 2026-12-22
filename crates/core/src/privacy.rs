//! Built-in privacy rule: private and incognito browser windows never have
//! their titles stored. User-configurable rules come in milestone 4.

/// Lowercase title markers browsers put on private windows.
///
/// - `private browsing`: Firefox, Zen and other Firefox forks
///   (`… — Zen Browser Private Browsing`)
/// - `(incognito)`, `(private)`, `inprivate`: Chromium-family conventions
///
/// A false positive only hides a title, which is the safe direction.
///
/// Keep in sync with the cleanup in the database's migration 2.
pub const PRIVATE_TITLE_MARKERS: &[&str] =
    &["private browsing", "(incognito)", "(private)", "inprivate"];

/// Whether `title` belongs to a private browser window.
#[must_use]
pub fn is_private_title(title: &str) -> bool {
    let title = title.to_lowercase();
    PRIVATE_TITLE_MARKERS.iter().any(|m| title.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_private_windows() {
        for title in [
            "Portia de Rossi - IMDb — Zen Browser Private Browsing",
            "Zen Browser Private Browsing",
            "Mozilla Firefox Private Browsing",
            "New Tab - Google Chrome (Incognito)",
            "Vivaldi (Private)",
            "Bing - [InPrivate] - Microsoft Edge",
        ] {
            assert!(is_private_title(title), "{title}");
        }
    }

    #[test]
    fn leaves_normal_titles_alone() {
        for title in ["tmux", "Private equity - Wikipedia — Zen Browser", ""] {
            assert!(!is_private_title(title), "{title}");
        }
    }
}

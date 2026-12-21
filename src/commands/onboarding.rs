//! Small first-run touches for people at a terminal: they never fire for
//! scripts, CI or pipes, and each says its piece once.

use std::fs;
use std::io::{self, IsTerminal};
use std::path::PathBuf;

/// A person is at the keyboard: stdin and stderr are terminals and `CI` is unset.
pub(crate) fn interactive() -> bool {
    let ci = std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "0");
    !ci && io::stdin().is_terminal() && io::stderr().is_terminal()
}

/// Print `message` to stderr the first time `key` comes up for this user, and
/// never again. A marker file under `$XDG_CACHE_HOME/logos-scaffold/` records
/// it; when it cannot be written, nothing is printed rather than nagging.
pub(crate) fn say_once(key: &str, message: &str) {
    if let Some(dir) = cache_dir() {
        if first_time(&dir, key) {
            eprintln!("{message}");
        }
    }
}

/// Record `key` under `dir`; true only the first time, and only when the
/// marker could be written (so an unwritable cache never nags).
fn first_time(dir: &std::path::Path, key: &str) -> bool {
    let marker = dir.join(format!("{key}-shown"));
    !marker.exists() && fs::create_dir_all(dir).is_ok() && fs::write(&marker, b"").is_ok()
}

fn cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("logos-scaffold"))
}

/// Run as `logos-scaffold`: point out, once, the short name every doc and
/// hint uses.
/// Silent under `-q` / `LOGOS_SCAFFOLD_QUIET` (the tip then waits for a
/// non-quiet run).
pub(crate) fn alias_tip(bin_name: &str, quiet: bool) {
    let quiet = quiet || !crate::process::command_echo_enabled();
    if bin_name == "logos-scaffold" && !quiet && interactive() {
        say_once(
            "lgs-tip",
            "tip: `lgs` is the short name for `logos-scaffold` (same command, installed \
             alongside it): `lgs run`, `lgs doctor`, …",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_time_is_true_once_per_key() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("logos-scaffold");
        assert!(first_time(&cache, "lgs-tip"));
        assert!(cache.join("lgs-tip-shown").is_file());
        assert!(!first_time(&cache, "lgs-tip"), "a second time stays silent");
        assert!(
            first_time(&cache, "completions-hint"),
            "keys are independent"
        );
    }

    #[test]
    fn first_time_is_false_when_the_marker_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the cache directory should be: nothing can be recorded,
        // so nothing is said (it would otherwise repeat on every run).
        let blocked = dir.path().join("logos-scaffold");
        fs::write(&blocked, b"").unwrap();
        assert!(!first_time(&blocked, "lgs-tip"));
    }
}

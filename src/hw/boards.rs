//! Fan header and temperature names per motherboard, extracted from LibreHardwareMonitor by
//! `scripts/lhm_boards.py` (asset under MPL-2.0).
//!
//! Display names only: they never decide whether a header can be driven, counts as a pump or
//! how it is calibrated. Names checked on real hardware (in the drivers) win over these.
//!
//! The list in the build is the fallback. A weekly workflow regenerates it for review; once a
//! change is on `main`, [`refresh`] downloads it, so new boards arrive between releases. It
//! takes effect at the next start.

use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Layout {
    board: String,
    chips: Vec<String>,
    fans: Vec<Option<String>>,
    /// Temperature names by Hush's sensor key ("systin", "temp1", …).
    #[serde(default)]
    temps: BTreeMap<String, String>,
}

/// What a board calls its fan headers (by index) and temperatures (by sensor key).
#[derive(Default)]
pub struct Names {
    pub fans: Vec<Option<String>>,
    pub temps: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Table {
    /// When LibreHardwareMonitor made the commit the list comes from (RFC 3339, UTC).
    #[serde(default)]
    updated: String,
    boards: Vec<Layout>,
}

const BUILT_IN: &str = include_str!("../../assets/boards/lhm.json");
const URL: &str = "https://raw.githubusercontent.com/visiuun/hush/main/assets/boards/lhm.json";

fn cache_path() -> std::path::PathBuf {
    let base = std::env::var_os("ProgramData").map(std::path::PathBuf::from).unwrap_or_else(|| ".".into());
    base.join("Hush").join("boards.json")
}

/// A usable list: parses, isn't empty, every layout has a board and a controller.
fn parse(text: &str) -> Option<Table> {
    let t: Table = serde_json::from_str(text).ok()?;
    let sane = !t.boards.is_empty() && t.boards.iter().all(|b| !b.board.trim().is_empty() && !b.chips.is_empty() && b.fans.len() <= 16);
    sane.then_some(t)
}

/// The downloaded list when it is newer than the built-in one, else the built-in one.
fn table() -> Option<Table> {
    let built_in = parse(BUILT_IN);
    let cached = std::fs::read_to_string(cache_path()).ok().and_then(|s| parse(&s));
    match (built_in, cached) {
        (Some(b), Some(c)) if c.updated > b.updated => Some(c),
        (b, c) => b.or(c),
    }
}

/// Header and temperature names for `board` with the controller `chip` ("Nuvoton NCT6798D @ 0x290").
pub fn names(board: &str, chip: &str) -> Option<Names> {
    let chip = chip.split_whitespace().nth(1)?.replace('-', "");
    table()?.boards.into_iter().find(|b| b.board.eq_ignore_ascii_case(board.trim()) && b.chips.contains(&chip)).map(|b| Names { fans: b.fans, temps: b.temps })
}

/// Downloads the reviewed list from `main` in the background, at most once a day, and keeps it
/// when it is newer than the one in use.
pub fn refresh() {
    let path = cache_path();
    let fresh = std::fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e.as_secs() < 86_400));
    if fresh {
        return;
    }
    let _ = std::thread::Builder::new().name("hush-boards".into()).spawn(move || {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("curl.exe")
            .args(["-fsSL", "--max-time", "30", "--max-filesize", "4000000", URL])
            .creation_flags(crate::winutil::CREATE_NO_WINDOW)
            .output();
        let Ok(out) = out else { return };
        let text = String::from_utf8_lossy(&out.stdout);
        let current = table().map(|t| t.updated).unwrap_or_default();
        match parse(&text) {
            Some(t) if out.status.success() && t.updated > current => {
                let _ = std::fs::create_dir_all(path.parent().unwrap_or(&path));
                if std::fs::write(&path, text.as_bytes()).is_ok() {
                    crate::log(format!("board names updated to LibreHardwareMonitor {} (used from the next start)", t.updated));
                }
            }
            // Nothing newer: touch the cache so the next check waits a day.
            _ if path.exists() => {
                let _ = std::fs::File::options().append(true).open(&path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_need_the_exact_board_and_controller() {
        let n = names("b550 aorus master", "ITE IT8688E @ 0xa40").unwrap();
        assert_eq!(n.temps["temp5"], "VRM MOS");
        assert_eq!(n.fans[0].as_deref(), Some("CPU Fan"));
        let n = names("B550 AORUS MASTER", "ITE IT8792E @ 0xa60").unwrap();
        assert_eq!(n.fans[0].as_deref(), Some("System Fan 5 / Pump"));
        assert!(names("B550 AORUS", "ITE IT8688E @ 0xa40").is_none());
        assert!(names("B550 AORUS MASTER", "Nuvoton NCT6798D @ 0x290").is_none());
        assert!(names("", "CHUWI AuBox").is_none());
    }

    /// The four sensors DejikoRU checked on the board (issue #3) are what the import must give.
    #[test]
    fn imported_temperatures_match_the_verified_board() {
        let n = names("ROG STRIX B850-A GAMING WIFI", "Nuvoton NCT6701D @ 0x290").unwrap();
        for (key, name) in [("systin", "Motherboard"), ("vrm", "VRM"), ("cpu_package", "CPU Package"), ("cpu_board", "CPU (Board)")] {
            assert_eq!(n.temps[key], name);
        }
    }

    #[test]
    fn broken_or_empty_lists_are_rejected() {
        assert!(parse(BUILT_IN).is_some_and(|t| !t.updated.is_empty()));
        assert!(parse("{\"boards\": []}").is_none());
        assert!(parse("<html>404</html>").is_none());
        assert!(parse("{\"boards\": [{\"board\": \"\", \"chips\": [\"IT8688E\"], \"fans\": []}]}").is_none());
    }
}

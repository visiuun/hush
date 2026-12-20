//! Fan header names per motherboard, extracted from LibreHardwareMonitor by
//! `scripts/lhm_boards.py` (asset under MPL-2.0).
//!
//! Display names only: they never decide whether a header can be driven, counts as a pump or
//! how it is calibrated. Names checked on real hardware (in the drivers) win over these.

use serde::Deserialize;

#[derive(Deserialize)]
struct Layout {
    board: String,
    chips: Vec<String>,
    fans: Vec<Option<String>>,
}

#[derive(Deserialize)]
struct Table {
    boards: Vec<Layout>,
}

/// Header names by fan index for `board` with the controller `chip` ("Nuvoton NCT6798D @ 0x290").
pub fn names(board: &str, chip: &str) -> Option<Vec<Option<String>>> {
    let chip = chip.split_whitespace().nth(1)?.replace('-', "");
    let t: Table = serde_json::from_str(include_str!("../../assets/boards/lhm.json")).ok()?;
    t.boards.into_iter().find(|b| b.board.eq_ignore_ascii_case(board.trim()) && b.chips.contains(&chip)).map(|b| b.fans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_need_the_exact_board_and_controller() {
        let n = names("b550 aorus master", "ITE IT8688E @ 0xa40").unwrap();
        assert_eq!(n[0].as_deref(), Some("CPU Fan"));
        let n = names("B550 AORUS MASTER", "ITE IT8792E @ 0xa60").unwrap();
        assert_eq!(n[0].as_deref(), Some("System Fan 5 / Pump"));
        assert!(names("B550 AORUS", "ITE IT8688E @ 0xa40").is_none());
        assert!(names("B550 AORUS MASTER", "Nuvoton NCT6798D @ 0x290").is_none());
        assert!(names("", "CHUWI AuBox").is_none());
    }
}

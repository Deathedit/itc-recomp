//! Rival achievements from the game's save. The save (`TXR360:\TXR_DATA_1`,
//! 0x1F978 bytes) is the game data block (*826C5B58) as it is in memory,
//! and the game's own rule for the 15 rival achievements (ids 2-16) reads
//! it: sub_82290788's switch names the rivals each one needs, and
//! sub_82290698 counts a rival as beaten when the halfword at
//! `0x199FA + rival * 0xC` isn't 0. The game sends nothing for them when a
//! save loads, so a save from before (or from a console) showed none.
//! Time attacks (17-24) are judged on the race just run, and Xbox Live
//! wins (25-28) are online: neither is in the save.

/// The save file's size (one read or write of all of it).
pub const SAVE_LEN: usize = 0x1F978;

/// Rival `n` is beaten when the halfword here is non-zero.
const RIVAL_BEATEN: usize = 0x199FA;
const RIVAL_STRIDE: usize = 0xC;

/// (achievement id, the rivals it needs, all of them).
const RIVALS: &[(u16, &[u16])] = &[
    (2, &[0x178]),
    (3, &[0x179]),
    (4, &[0x17A]),
    (5, &[0x17D]),
    (6, &[0x17B]),
    (7, &[0x17C]),
    (8, &[0x17E]),
    (9, &[0x17F, 0x180, 0x181, 0x182, 0x183, 0x184, 0x185, 0x186, 0x187]),
    (10, &[0x187]),
    (11, &[0x18C]),
    (12, &[0x188]),
    (13, &[0x189, 0x18A, 0x18B]),
    (14, &[0x18D]),
    (15, &[0x18E]),
    (16, &[0x18F]),
];

/// The rival achievements a save has earned.
pub fn earned(save: &[u8]) -> Vec<u16> {
    if save.len() != SAVE_LEN {
        return Vec::new();
    }
    let beaten = |n: u16| {
        let o = RIVAL_BEATEN + n as usize * RIVAL_STRIDE;
        save[o] != 0 || save[o + 1] != 0
    };
    RIVALS.iter().filter(|(_, rivals)| rivals.iter().all(|&n| beaten(n))).map(|&(id, _)| id).collect()
}

/// A whole read or write of a file (`kernel::file`): for the save, unlocks
/// what it has earned. Quietly when it's loaded (earned before); with a
/// toast when the game saves one that has more.
pub fn on_file_io(guest_path: &str, data: &[u8], write: bool) {
    if data.len() != SAVE_LEN || !guest_path.to_ascii_uppercase().ends_with("\\TXR_DATA_1") {
        return;
    }
    let ids = earned(data);
    tracing::info!("[game] save {}: rival achievements earned {ids:?}", if write { "written" } else { "loaded" });
    for id in ids {
        crate::overlay::unlock_achievement_from(id, write);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn save_with(rivals: &[u16]) -> Vec<u8> {
        let mut s = vec![0u8; SAVE_LEN];
        for &n in rivals {
            s[RIVAL_BEATEN + n as usize * RIVAL_STRIDE + 1] = 1;
        }
        s
    }

    #[test]
    fn rivals_from_a_save() {
        assert!(earned(&save_with(&[])).is_empty());
        // The first seven rivals and one of the nine 9 needs.
        assert_eq!(earned(&save_with(&[0x178, 0x179, 0x17A, 0x17B, 0x17C, 0x17D, 0x17E, 0x186])), vec![2, 3, 4, 5, 6, 7, 8]);
        // 9 needs all nine, 0x187 included, which is 10 by itself too.
        let nine: Vec<u16> = (0x17F..=0x187).collect();
        assert_eq!(earned(&save_with(&nine)), vec![9, 10]);
        assert_eq!(earned(&save_with(&[0x189, 0x18A])), Vec::<u16>::new());
        assert_eq!(earned(&save_with(&[0x189, 0x18A, 0x18B, 0x18F])), vec![13, 16]);
        // Not a save.
        assert!(earned(&[1u8; 100]).is_empty());
    }
}

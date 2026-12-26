//! Settings › Plugins: optional extras, each for one music source, off until switched on.

use std::path::Path;

/// Offered in Settings. Off until the user switches it on; `false` would grey it out and ignore the saved value.
pub const SPOTIFY_ADBLOCK_READY: bool = true;

/// Spotify's ad block, applied by the Spotify player (`crate::spotify_player`).
pub fn spotify_adblock(data_dir: &Path) -> bool {
    matches!(std::fs::read_to_string(data_dir.join("plugin_spotify_adblock")).unwrap_or_default().trim(), "1" | "true")
}

pub fn save_spotify_adblock(data_dir: &Path, on: bool) -> std::io::Result<()> {
    std::fs::write(data_dir.join("plugin_spotify_adblock"), if on { "1" } else { "0" })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Integrity guard for the PROTECTED ad block. Fails if any byte of `spotify_adblock.rs`
    // changes, so an unapproved edit (by any AI, tool or human) is caught. Do not update this
    // hash to make an edit pass; only the user approves a change to that file.
    #[test]
    fn spotify_adblock_file_is_unchanged() {
        use sha2::{Digest, Sha256};
        let src = include_str!("spotify_adblock.rs");
        assert_eq!(
            format!("{:x}", Sha256::digest(src.as_bytes())),
            "127ad4b31878e8bedc7bf4d6650c15e384c9acbebd8bfe08bed6bb258bf9f4ee",
            "spotify_adblock.rs is PROTECTED and changed without approval"
        );
    }

    #[test]
    fn spotify_adblock_is_off_until_switched_on() {
        let dir = std::env::temp_dir().join(format!("tide-rust-plugins-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(!spotify_adblock(&dir));
        save_spotify_adblock(&dir, true).unwrap();
        assert!(spotify_adblock(&dir));
        save_spotify_adblock(&dir, false).unwrap();
        assert!(!spotify_adblock(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

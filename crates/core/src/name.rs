//! File names: what is allowed, what collides, what is ignored (docs/protocol.md §6.4, §9).

use unicode_normalization::UnicodeNormalization;

pub const MAX_NAME: usize = 255;
pub const MAX_DEPTH: usize = 128;
pub const TROVE_DIR: &str = ".trove";
pub const TEMP_PREFIX: &str = ".trove-move-";

pub fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && !name.chars().any(|c| c == '/' || c == '\\' || c.is_control())
}

/// Two live siblings may not share this.
pub fn key(name: &str) -> String {
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    caseless::default_case_fold_str(&name.nfc().collect::<String>()).nfc().collect()
}

/// Names that are never synced, without an issue.
pub fn ignored(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(n.as_str(), TROVE_DIR | ".ds_store" | "thumbs.db" | "desktop.ini" | ".nextcloudsync.log")
        || (n.starts_with(".sync_") && n.contains(".db"))
        || (n.starts_with("._sync_") && n.contains(".db"))
}

/// `report.pdf` → `report (conflict copy).pdf`, then `report (conflict copy 2).pdf`, …
pub fn conflict(name: &str, n: usize, is_dir: bool) -> String {
    let suffix = if n <= 1 { " (conflict copy)".into() } else { format!(" (conflict copy {n})") };
    let dot = match name.rfind('.') {
        Some(i) if i > 0 && !is_dir => i,
        _ => name.len(),
    };
    let (mut stem, mut ext) = name.split_at(dot);
    if ext.len() + suffix.len() >= MAX_NAME {
        (stem, ext) = (name, "");
    }
    let mut end = stem.len().min(MAX_NAME - suffix.len() - ext.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}{ext}", &stem[..end])
}

/// The first conflict name for which `taken` is false.
pub fn free_conflict<E>(
    name: &str,
    is_dir: bool,
    mut taken: impl FnMut(&str) -> Result<bool, E>,
) -> Result<String, E> {
    let mut n = 1;
    loop {
        let c = conflict(name, n, is_dir);
        if !taken(&c)? {
            return Ok(c);
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules() {
        for ok in ["a", ".hidden", "a:b", "ünï", "...", &"x".repeat(255)] {
            assert!(valid(ok), "{ok}");
        }
        for bad in ["", ".", "..", "a/b", "a\\b", "a\0", "a\nb", "\u{85}", &"x".repeat(256)] {
            assert!(!valid(bad), "{bad:?}");
        }
    }

    #[test]
    fn keys_collide_as_on_windows_and_mac() {
        assert_eq!(key("Readme"), key("README"));
        assert_eq!(key("é"), key("e\u{301}"));
        assert_eq!(key("É"), key("e\u{301}"));
        assert_eq!(key("Straße"), key("STRASSE"));
        assert_ne!(key("a"), key("b"));
    }

    #[test]
    fn conflict_names() {
        assert_eq!(conflict("report.pdf", 1, false), "report (conflict copy).pdf");
        assert_eq!(conflict("report.pdf", 2, false), "report (conflict copy 2).pdf");
        assert_eq!(conflict(".bashrc", 1, false), ".bashrc (conflict copy)");
        assert_eq!(conflict("v1.2", 1, true), "v1.2 (conflict copy)");
        for n in [format!("{}.txt", "é".repeat(125)), format!("a.{}", "b".repeat(253)), "x".repeat(255)] {
            let c = conflict(&n, 12, false);
            assert!(valid(&c) && c.contains("(conflict copy 12)"), "{c}");
        }
    }
}

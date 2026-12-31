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
    suffixed(name, &suffix, is_dir)
}

/// What `conflict` was given, if the name looks like something it makes.
pub fn conflict_of(name: &str) -> Option<String> {
    conflict_parts(name).map(|(original, _)| original)
}

/// Whether `copy` is a name that `conflict` makes for `original`. Unlike `conflict_of`, this also
/// knows the copies of long names, which are cut short to make room.
pub fn is_conflict_of(copy: &str, original: &str, is_dir: bool) -> bool {
    conflict_parts(copy).is_some_and(|(_, n)| conflict(original, n, is_dir) == copy)
}

/// Whether the name is so long that `conflict` may have cut it.
pub fn maybe_cut(name: &str) -> bool {
    // A character has up to 4 bytes, and is cut as a whole.
    name.len() > MAX_NAME - 4
}

fn conflict_parts(name: &str) -> Option<(String, usize)> {
    let at = name.rfind(" (conflict copy")?;
    let (number, ext) = name[at + " (conflict copy".len()..].split_once(')')?;
    let n = if number.is_empty() { 1 } else { number.strip_prefix(' ')?.parse::<u32>().ok()? as usize };
    let right = ext.is_empty() || (ext.starts_with('.') && ext.rfind('.') == Some(0));
    (right && at > 0).then(|| (format!("{}{ext}", &name[..at]), n))
}

/// `report.pdf` → `report (2).pdf`, for two files that both stay.
pub fn numbered(name: &str, n: usize, is_dir: bool) -> String {
    suffixed(name, &format!(" ({n})"), is_dir)
}

/// Whether programs on Windows can use an item of this name.
pub fn windows_ok(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.chars().any(|c| c < ' ' || r#"<>:"/\|?*"#.contains(c))
        || name.encode_utf16().count() > 255
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = |p: &str| {
        stem.strip_prefix(p)
            .is_some_and(|n| matches!(n, "¹" | "²" | "³") || matches!(n.as_bytes(), [b'1'..=b'9']))
    };
    !(matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || numbered("COM")
        || numbered("LPT"))
}

/// The nearest name that every kind of computer can store.
pub fn tidy(name: &str) -> String {
    let odd = |c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c);
    let clean: String = name.chars().map(|c| if odd(c) { '-' } else { c }).collect();
    let clean = suffixed(clean.trim_end_matches(['.', ' ']), "", false);
    if windows_ok(&clean) {
        return clean;
    }
    // One of the names that Windows keeps for devices.
    let (stem, ext) = clean.split_once('.').map_or((&*clean, String::new()), |(s, e)| (s, format!(".{e}")));
    let stem = stem.trim_end();
    if stem.is_empty() { "Unnamed".into() } else { format!("{stem}_{ext}") }
}

/// Puts something before the ending, and shortens the name if that makes it too long.
pub fn suffixed(name: &str, suffix: &str, is_dir: bool) -> String {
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
    fn conflicts_are_recognised() {
        for (n, dir) in
            [("report.pdf", false), (".bashrc", false), ("v1.2", true), ("a.tar.gz", false), ("x", false)]
        {
            for i in [1, 2, 40] {
                assert_eq!(conflict_of(&conflict(n, i, dir)).as_deref(), Some(n));
            }
        }
        for n in [
            "report.pdf",
            "a (conflict copy",
            "a (conflict copy x).pdf",
            "a (conflict copy) b.pdf",
            " (conflict copy).pdf",
        ] {
            assert_eq!(conflict_of(n), None, "{n}");
        }
        assert_eq!(numbered("report.pdf", 2, false), "report (2).pdf");
        for n in
            ["é".repeat(125) + ".pdf", "😀".repeat(63), "x".repeat(255), format!("a.{}", "b".repeat(250))]
        {
            for i in [1, 2, 40] {
                let copy = conflict(&n, i, false);
                assert!(is_conflict_of(&copy, &n, false) && maybe_cut(&copy), "{copy}");
                assert!(!is_conflict_of(&copy, "other.pdf", false));
            }
        }
    }

    #[test]
    fn tidy_names() {
        for (bad, good) in [
            ("a:b?.txt", "a-b-.txt"),
            ("aux.txt", "aux_.txt"),
            ("CON", "CON_"),
            ("note. ", "note"),
            ("...", "Unnamed"),
            ("fine.txt", "fine.txt"),
            ("a\nb", "a-b"),
        ] {
            assert_eq!(tidy(bad), good);
        }
        for n in ["é".repeat(300) + ".txt", "?".repeat(500), "nul .c".into(), "Com1.a.b".into()] {
            assert!(windows_ok(&tidy(&n)) && valid(&tidy(&n)), "{n}");
        }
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

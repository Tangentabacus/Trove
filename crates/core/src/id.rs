//! Prefixed ULIDs (docs/README.md, Conventions).

use std::cell::Cell;

pub type EntryId = String;

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

thread_local! {
    static FIXED: Cell<Option<u128>> = const { Cell::new(None) };
}

/// Makes the IDs created on this thread repeatable, so that a failing simulation can be run again.
pub fn fix_random_for_tests(seed: u64) {
    FIXED.set(Some((seed as u128) << 40));
}

/// A new ID such as `ent_01J…`.
pub fn new(prefix: &str, now_ms: i64) -> String {
    let mut r = [0u8; 10];
    match FIXED.get() {
        None => getrandom::fill(&mut r).expect("the operating system has a random source"),
        Some(n) => {
            FIXED.set(Some(n + 1));
            r.copy_from_slice(&n.to_be_bytes()[6..]);
        }
    }
    from_parts(prefix, now_ms, r)
}

pub fn from_parts(prefix: &str, now_ms: i64, random: [u8; 10]) -> String {
    let mut v = (now_ms as u128 & 0xffff_ffff_ffff) << 80;
    v |= random.iter().fold(0u128, |a, b| a << 8 | *b as u128);
    let mut s = String::with_capacity(prefix.len() + 26);
    s.push_str(prefix);
    s.extend((0..26).rev().map(|i| ALPHABET[(v >> (i * 5)) as usize & 31] as char));
    s
}

/// The time built into a bare ULID, or `None` if it is not one.
pub fn ulid_time(s: &str) -> Option<i64> {
    if s.len() != 26 || s.as_bytes()[0] > b'7' {
        return None;
    }
    let mut v = 0u128;
    for c in s.bytes() {
        v = v << 5 | ALPHABET.iter().position(|a| *a == c.to_ascii_uppercase())? as u128;
    }
    Some((v >> 80) as i64)
}

/// Whether `s` is `prefix` followed by a ULID in canonical form.
pub fn valid(prefix: &str, s: &str) -> bool {
    s.strip_prefix(prefix)
        .is_some_and(|u| ulid_time(u).is_some() && !u.bytes().any(|c| c.is_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let id = new("ent_", 1_798_534_065_120);
        assert!(valid("ent_", &id) && !valid("key_", &id));
        assert_eq!(ulid_time(&id[4..]), Some(1_798_534_065_120));
        assert!(!valid("ent_", &id.to_lowercase()) && !valid("ent_", "ent_../../etc"));
    }
}

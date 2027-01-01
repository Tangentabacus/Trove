//! What a computer's security chip signs to prove which computer it is (docs/keys.md §10).

use crate::{hash::Hash, secret};

/// The signed message. `token` is the stored hash of the computer's token, so that an answer is good for this
/// computer on this server only.
pub fn message(token: &Hash, challenge: &str) -> Vec<u8> {
    let mut m = b"Trove computer 1\n".to_vec();
    m.extend_from_slice(token.as_bytes());
    m.extend_from_slice(challenge.as_bytes());
    m
}

/// The same, from the token itself.
pub fn message_for(token: &str, challenge: &str) -> Vec<u8> {
    message(&secret::stored(token), challenge)
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.is_ascii() || s.len() % 2 != 0 || s.len() > 1000 {
        return None;
    }
    let digit = |b: u8| (b as char).to_digit(16);
    s.as_bytes().as_chunks::<2>().0.iter().map(|[a, b]| Some((digit(*a)? * 16 + digit(*b)?) as u8)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hexadecimal() {
        assert_eq!(hex(&[0, 0xab, 0xff]), "00abff");
        assert_eq!(unhex("00aBff"), Some(vec![0, 0xab, 0xff]));
        for bad in ["0", "zz", "é", "+1"] {
            assert_eq!(unhex(bad), None, "{bad}");
        }
    }
}

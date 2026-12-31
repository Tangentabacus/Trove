//! Secrets: form, checksum and stored hash (docs/keys.md §1).

use crate::hash::Hash;

pub const KEY: &str = "trv_";
pub const DEVICE: &str = "trd_";
pub const HANDOFF: &str = "trh_";
/// Adds computers to one key, and does nothing else. For setting up many of them.
pub const DEPLOY: &str = "tre_";
pub const LINK: &str = "trl_";
pub const REQUEST: &str = "trq_";
/// What a computer gets for an hour after it has proven itself with its security chip.
pub const SESSION: &str = "trs_";

/// Kept by a browser that has shown a code from its owner's phone, so that it is not asked at every sign-in.
pub const BROWSER: &str = "trb_";

const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

pub fn new(prefix: &str) -> String {
    let mut b = [0u8; 20];
    getrandom::fill(&mut b).expect("the operating system has a random source");
    from_bytes(prefix, &b)
}

pub fn from_bytes(prefix: &str, bytes: &[u8; 20]) -> String {
    let mut s = String::from(prefix);
    for five in bytes.as_chunks::<5>().0 {
        let v = five.iter().fold(0u64, |a, b| a << 8 | *b as u64);
        s.extend((0..8).rev().map(|i| ALPHABET[(v >> (i * 5)) as usize & 31] as char));
    }
    let c = checksum(&s);
    s + &c
}

fn checksum(body: &str) -> String {
    let h = blake3::hash(body.as_bytes());
    let h = h.as_bytes();
    let v = (h[0] as u32) << 16 | (h[1] as u32) << 8 | h[2] as u32;
    (1..5).map(|i| ALPHABET[(v >> (24 - i * 5)) as usize & 31] as char).collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Bad {
    Form,
    Checksum,
}

/// Read what a person typed or pasted. Returns the canonical form.
pub fn parse(input: &str) -> Result<String, Bad> {
    let s: String =
        input.chars().filter(|c| !c.is_whitespace() && *c != '-').map(|c| c.to_ascii_lowercase()).collect();
    let (prefix, rest) = s.split_once('_').ok_or(Bad::Form)?;
    if !["trv", "trd", "trh", "tre", "trl", "trq", "trs", "trb"].contains(&prefix) || rest.len() != 36 {
        return Err(Bad::Form);
    }
    let rest: String = rest
        .chars()
        .map(|c| match c {
            'i' | 'l' => '1',
            'o' => '0',
            c => c,
        })
        .collect();
    if !rest.bytes().all(|c| ALPHABET.contains(&c)) {
        return Err(Bad::Form);
    }
    let body = format!("{prefix}_{}", &rest[..32]);
    if checksum(&body) != rest[32..] {
        return Err(Bad::Checksum);
    }
    Ok(body + &rest[32..])
}

/// What the server stores and looks up.
pub fn stored(canonical: &str) -> Hash {
    Hash(*blake3::hash(canonical.as_bytes()).as_bytes())
}

/// A short code typed by hand, such as the setup code.
pub fn short_code() -> String {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("the operating system has a random source");
    b.iter().map(|b| ALPHABET[*b as usize & 31] as char).collect()
}

/// Something to sign that nobody could have foreseen.
pub fn challenge() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("the operating system has a random source");
    crate::chip::hex(&b)
}

/// Six digits that one person reads to another.
pub fn digits() -> String {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("the operating system has a random source");
    format!("{:06}", u64::from_le_bytes(b) % 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_vectors() {
        let a = from_bytes(KEY, &std::array::from_fn(|i| i as u8));
        assert_eq!(a, "trv_000g40r40m30e209185gr38e1w8124gk8rr8");
        assert_eq!(
            stored(&a).to_string(),
            "0d45cf1ed969487eb207fe479b7a0e9224ea65e0a9a71e40ff3970f3b56e1d58"
        );
        let b = from_bytes(DEVICE, &[0xff; 20]);
        assert_eq!(b, "trd_zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzat0z");
        assert_eq!(
            stored(&b).to_string(),
            "2cbeefc33060472614db7775ea2ada21df88aaefbd90084cbde54de29f89a4f6"
        );
    }

    #[test]
    fn forgiving_input() {
        let s = "trv_000g40r40m30e209185gr38e1w8124gk8rr8";
        assert_eq!(parse(" TRV_OOOG-40r40m30e209-i85gr38elw8124gk8rr8\n").as_deref(), Ok(s));
        assert_eq!(parse("trv_000g40r40m30e209185gr38e1w8124gk8rr9"), Err(Bad::Checksum));
        assert_eq!(parse("trv_"), Err(Bad::Form));
        assert_eq!(parse("trv_é00g40r40m30e209185gr38e1w8124gk8rr"), Err(Bad::Form));
        let n = new(LINK);
        assert_eq!(parse(&n), Ok(n));
    }
}

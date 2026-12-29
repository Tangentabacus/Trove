//! Framing of `upload_blocks` requests and `fetch_contents` responses (docs/protocol.md §4).

use crate::hash::{BLOCK_SIZE, Hash};

pub const HEADER: usize = 40;
pub const UNAVAILABLE: u32 = 0xffff_ffff;

#[derive(Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub content: Hash,
    pub position: u32,
    /// `None` when the content is unavailable.
    pub data: Option<&'a [u8]>,
}

pub fn header(content: &Hash, position: u32, len: u32) -> [u8; HEADER] {
    let mut h = [0; HEADER];
    h[..32].copy_from_slice(&content.0);
    h[32..36].copy_from_slice(&position.to_le_bytes());
    h[36..].copy_from_slice(&len.to_le_bytes());
    h
}

pub fn write(out: &mut Vec<u8>, content: &Hash, position: u32, data: Option<&[u8]>) {
    let len = data.map_or(UNAVAILABLE, |d| d.len() as u32);
    out.extend_from_slice(&header(content, position, len));
    out.extend_from_slice(data.unwrap_or_default());
}

/// Splits a complete body into frames. Every byte must belong to one.
pub fn parse(mut body: &[u8]) -> Result<Vec<Frame<'_>>, &'static str> {
    let mut frames = Vec::new();
    while !body.is_empty() {
        let (h, rest) = body.split_at_checked(HEADER).ok_or("a frame header is cut short")?;
        let word = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().expect("4 bytes"));
        let (position, len) = (word(32), word(36));
        let content = Hash::from_slice(&h[..32]).expect("32 bytes");
        let data = if len == UNAVAILABLE {
            body = rest;
            None
        } else if len as usize > BLOCK_SIZE {
            return Err("a frame is longer than a block");
        } else {
            let (d, rest) = rest.split_at_checked(len as usize).ok_or("a frame is cut short")?;
            body = rest;
            Some(d)
        };
        frames.push(Frame { content, position, data });
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::block_hash;

    #[test]
    fn round_trip_and_garbage() {
        let (a, b) = (block_hash(b"a"), block_hash(b"b"));
        let mut buf = Vec::new();
        write(&mut buf, &a, 7, Some(b"data"));
        write(&mut buf, &b, 0, None);
        write(&mut buf, &b, 0, Some(b""));
        let f = parse(&buf).unwrap();
        assert_eq!(f[0], Frame { content: a, position: 7, data: Some(b"data") });
        assert_eq!((f[1].data, f[2].data), (None, Some(&b""[..])));
        for cut in 1..buf.len() {
            // Every prefix either fails or ends exactly between frames.
            if let Ok(f) = parse(&buf[..cut]) {
                assert!(f.len() < 3);
            }
        }
        // A cheap fuzz: random bytes must never panic.
        let mut x = 1u64;
        for _ in 0..2000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let mut junk = buf.clone();
            let i = (x >> 33) as usize % junk.len();
            junk[i] ^= (x >> 24) as u8;
            let _ = parse(&junk);
        }
    }
}

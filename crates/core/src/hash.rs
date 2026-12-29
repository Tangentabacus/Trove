//! Block and content hashes (docs/protocol.md §3).

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use std::{fmt, io, str::FromStr};

pub const BLOCK_SIZE: usize = 4 * 1024 * 1024;
/// 2 TiB.
pub const MAX_FILE_SIZE: u64 = 1 << 41;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hash(pub [u8; 32]);

impl Hash {
    pub fn from_slice(b: &[u8]) -> Option<Hash> {
        Some(Hash(b.try_into().ok()?))
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl FromStr for Hash {
    type Err = &'static str;
    /// Exactly 64 lowercase hex characters.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.as_bytes();
        if s.len() != 64 {
            return Err("a hash is 64 lowercase hex characters");
        }
        let nibble = |c: u8| match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            _ => Err("a hash is 64 lowercase hex characters"),
        };
        let mut out = [0; 32];
        for (i, pair) in s.as_chunks::<2>().0.iter().enumerate() {
            out[i] = nibble(pair[0])? << 4 | nibble(pair[1])?;
        }
        Ok(Hash(out))
    }
}

impl Serialize for Hash {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Hash {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(D::Error::custom)
    }
}

/// A file's bytes, described.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Content {
    pub hash: Hash,
    pub size: u64,
    pub blocks: Vec<Hash>,
}

impl Content {
    /// `None` when the number of blocks does not fit the size.
    pub fn new(size: u64, blocks: Vec<Hash>) -> Option<Content> {
        (blocks.len() as u64 == block_count(size)).then(|| Content {
            hash: content_hash(size, &blocks),
            size,
            blocks,
        })
    }

    pub fn of(data: &[u8]) -> Content {
        let blocks = data.chunks(BLOCK_SIZE).map(block_hash).collect();
        Content::new(data.len() as u64, blocks).expect("chunks match the size")
    }

    pub fn read(mut r: impl io::Read) -> io::Result<Content> {
        let mut buf = vec![0; BLOCK_SIZE];
        let (mut size, mut blocks) = (0, Vec::new());
        loop {
            let mut n = 0;
            while n < buf.len() {
                match r.read(&mut buf[n..]) {
                    Ok(0) => break,
                    Ok(k) => n += k,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            if n > 0 {
                blocks.push(block_hash(&buf[..n]));
                size += n as u64;
            }
            if n < buf.len() {
                return Ok(Content::new(size, blocks).expect("whole blocks were read"));
            }
        }
    }
}

pub fn block_count(size: u64) -> u64 {
    size.div_ceil(BLOCK_SIZE as u64)
}

/// The length of the block at `position` in a file of `size` bytes.
pub fn block_len(size: u64, position: u64) -> usize {
    size.saturating_sub(position * BLOCK_SIZE as u64).min(BLOCK_SIZE as u64) as usize
}

pub fn block_hash(data: &[u8]) -> Hash {
    Hash(*blake3::hash(data).as_bytes())
}

pub fn content_hash(size: u64, blocks: &[Hash]) -> Hash {
    let mut h = blake3::Hasher::new();
    h.update(&size.to_le_bytes());
    for b in blocks {
        h.update(&b.0);
    }
    Hash(*h.finalize().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_vectors() {
        let zeros = vec![0u8; BLOCK_SIZE + 1];
        for (data, want) in [
            (&b""[..], "71e0a99173564931c0b8acc52d2685a8e39c64dc52e3d02390fdac2a12b155cb"),
            (b"hello\n", "d99226fe01b10345f8f813927166fdfb0616e220b18af1277ed52fec4f7dcb14"),
            (&zeros[..BLOCK_SIZE], "ac5b22c7c6e5557eb2a0cac37888fe53c899714f0b37c67e829e79337e0e3180"),
            (&zeros, "1b38a1127902d752bc52be0f04629584ab2381482fcdd5b6c4335097049694ab"),
        ] {
            assert_eq!(Content::of(data).hash.to_string(), want);
            assert_eq!(Content::read(data).unwrap(), Content::of(data));
        }
    }

    #[test]
    fn hex_is_strict() {
        let h = block_hash(b"x").to_string();
        assert_eq!(h.parse::<Hash>().unwrap().to_string(), h);
        assert!(h.to_uppercase().parse::<Hash>().is_err());
        assert!(h[1..].parse::<Hash>().is_err());
    }

    #[test]
    fn block_lengths() {
        let b = BLOCK_SIZE as u64;
        assert_eq!((block_count(0), block_count(b), block_count(b + 1)), (0, 1, 2));
        assert_eq!((block_len(b + 1, 0), block_len(b + 1, 1), block_len(b + 1, 2)), (BLOCK_SIZE, 1, 0));
    }
}

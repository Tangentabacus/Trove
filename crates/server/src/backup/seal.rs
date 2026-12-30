//! Encryption of a backup (docs/storage.md §8). It covers what the files hold and what they are called.
//!
//! A random key encrypts everything. The password only encrypts that key, so it can be changed without
//! copying everything again.

use super::place::failed;
use argon2::{Algorithm, Argon2, Params, Version};
use ring::{
    aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    hmac,
};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    io::{self, Read},
};
use unicode_normalization::UnicodeNormalization;

pub const SHORTEST: usize = 12;
const MAGIC: &[u8; 8] = b"trove-e1";
const SALT: usize = 32;
const HEAD: usize = MAGIC.len() + SALT;
/// Files are encrypted in pieces of this size, so that nothing unchecked is ever passed on.
const PIECE: usize = 64 << 10;
const TAG: usize = 16;

fn damaged() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "A file in the backup is damaged or was changed")
}
fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut out = [0; N];
    getrandom::fill(&mut out).map_err(|e| failed(format!("The system gives no random numbers: {e}")))?;
    Ok(out)
}
fn aead(key: &[u8]) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).expect("a key of 32 bytes"))
}
fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}
fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.is_ascii() || s.len() % 2 == 1 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

/// The key of a backup, encrypted with the password. It lies beside the backup, in `backup.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lock {
    /// Always `argon2id`.
    kdf: String,
    memory_kib: u32,
    passes: u32,
    salt: String,
    key: String,
}

impl Lock {
    fn password_key(&self, password: &str) -> io::Result<LessSafeKey> {
        let odd = || failed("This backup was encrypted by a newer version of Trove");
        // Somebody else may have written this. It must not take all memory or run for ever.
        if self.kdf != "argon2id" || self.memory_kib > 1 << 18 || self.passes > 20 {
            return Err(odd());
        }
        let salt = unhex(&self.salt).ok_or_else(odd)?;
        let params = Params::new(self.memory_kib, self.passes, 1, Some(32)).map_err(|_| odd())?;
        // The same password can be typed in more than one form, and is often pasted with a space.
        let password: String = password.trim().nfc().collect();
        let mut key = [0; 32];
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(password.as_bytes(), &salt, &mut key)
            .map_err(|e| failed(format!("The password cannot be used: {e}")))?;
        Ok(aead(&key))
    }
}

/// The key as the server keeps it, in `/data/backup-key`.
#[derive(Clone, Serialize, Deserialize)]
pub struct Held {
    pub backup_id: String,
    key: String,
    pub lock: Lock,
}

/// The key of a password is used once, because its salt is new each time.
const ONCE: [u8; NONCE_LEN] = [0; NONCE_LEN];

impl Held {
    pub fn new(backup_id: &str, password: &str) -> io::Result<Held> {
        Held::with(backup_id, &random::<32>()?, password)
    }

    fn with(backup_id: &str, key: &[u8], password: &str) -> io::Result<Held> {
        if password.trim().chars().count() < SHORTEST {
            return Err(failed(format!("The password needs at least {SHORTEST} characters")));
        }
        let mut lock = Lock {
            kdf: "argon2id".into(),
            memory_kib: 64 << 10,
            passes: 3,
            salt: hex(&random::<16>()?),
            key: String::new(),
        };
        let mut sealed = key.to_vec();
        lock.password_key(password)?
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(ONCE),
                Aad::from(backup_id.as_bytes()),
                &mut sealed,
            )
            .map_err(|_| failed("The key cannot be encrypted"))?;
        lock.key = hex(&sealed);
        Ok(Held { backup_id: backup_id.into(), key: hex(key), lock })
    }

    /// The same key under another password.
    pub fn change(&self, password: &str) -> io::Result<Held> {
        Held::with(&self.backup_id, &self.bytes()?, password)
    }

    /// Opens a backup with its password.
    pub fn open(backup_id: &str, lock: &Lock, password: &str) -> io::Result<Held> {
        let mut key = unhex(&lock.key).unwrap_or_default();
        let key = lock
            .password_key(password)?
            .open_in_place(Nonce::assume_unique_for_key(ONCE), Aad::from(backup_id.as_bytes()), &mut key)
            .map_err(|_| failed("This is not the password of the backup"))?;
        Ok(Held { backup_id: backup_id.into(), key: hex(key), lock: lock.clone() })
    }

    fn bytes(&self) -> io::Result<Vec<u8>> {
        unhex(&self.key)
            .filter(|k| k.len() == 32)
            .ok_or_else(|| failed("The key of the backup on this server is damaged"))
    }

    pub fn seal(&self) -> io::Result<Seal> {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.bytes()?);
        let part = |what: &str| hmac::sign(&key, what.as_bytes());
        Ok(Seal {
            files: hmac::Key::new(hmac::HMAC_SHA256, part("trove backup files").as_ref()),
            names: aead(part("trove backup names").as_ref()),
            nonces: hmac::Key::new(hmac::HMAC_SHA256, part("trove backup name nonces").as_ref()),
        })
    }
}

impl fmt::Debug for Held {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Held({})", self.backup_id)
    }
}

/// Encrypts and decrypts the files of one backup, and their names.
pub struct Seal {
    files: hmac::Key,
    names: LessSafeKey,
    nonces: hmac::Key,
}

/// Small letters and digits, because some disks take `A` and `a` for the same.
const LETTERS: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
/// The longest part of an encrypted path. Some network shares take no more than 143 bytes.
const PART: usize = 120;

fn letters(b: &[u8]) -> String {
    let (mut out, mut bits, mut n) = (String::new(), 0u32, 0);
    for b in b {
        bits = bits << 8 | u32::from(*b);
        n += 8;
        while n >= 5 {
            n -= 5;
            out.push(LETTERS[(bits >> n) as usize & 31] as char);
        }
        bits &= (1 << n) - 1;
    }
    if n > 0 {
        out.push(LETTERS[(bits << (5 - n)) as usize & 31] as char);
    }
    out
}
fn unletters(s: &str) -> Option<Vec<u8>> {
    let (mut out, mut bits, mut n) = (Vec::new(), 0u32, 0);
    for c in s.bytes() {
        bits = bits << 5 | LETTERS.iter().position(|l| *l == c)? as u32;
        n += 5;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
        }
        bits &= (1 << n) - 1;
    }
    Some(out)
}

impl Seal {
    /// Encrypts a path. The same path always gives the same, so that a file is found again.
    pub fn name(&self, path: &str) -> String {
        let nonce: [u8; NONCE_LEN] =
            hmac::sign(&self.nonces, path.as_bytes()).as_ref()[..NONCE_LEN].try_into().expect("12 bytes");
        let mut text = path.as_bytes().to_vec();
        self.names
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut text)
            .expect("a path is short");
        let all = letters(&[&nonce[..], &text].concat());
        let parts: Vec<&str> =
            all.as_bytes().chunks(PART).map(|p| std::str::from_utf8(p).expect("only letters")).collect();
        parts.join("/")
    }

    /// `None` if this backup has no such name.
    pub fn path(&self, name: &str) -> Option<String> {
        let mut all = unletters(&name.replace('/', ""))?;
        let text = all.split_at_mut_checked(NONCE_LEN)?;
        let nonce = Nonce::try_assume_unique_for_key(text.0).ok()?;
        let path = self.names.open_in_place(nonce, Aad::empty(), text.1).ok()?;
        String::from_utf8(path.to_vec()).ok()
    }

    /// The key of one file. Files of the server itself have to be the ones that they are named as. Otherwise
    /// a file that somebody synced could be put in the place of the database.
    fn file(&self, salt: &[u8], at: &str) -> LessSafeKey {
        let mut h = hmac::Context::with_key(&self.files);
        h.update(salt);
        h.update(if at.starts_with("Server/") { at } else { "file" }.as_bytes());
        aead(h.sign().as_ref())
    }

    pub fn encrypt<'a>(&self, at: &str, from: &'a mut dyn Read) -> io::Result<impl Read + use<'a>> {
        let salt = random::<SALT>()?;
        Ok(Pieces {
            key: self.file(&salt, at),
            from: Chunks { from, size: PIECE, next: None },
            n: 0,
            out: [&MAGIC[..], &salt].concat(),
            pos: 0,
            ended: false,
            work: |key, nonce, mut b| {
                key.seal_in_place_append_tag(nonce, Aad::empty(), &mut b)
                    .map_err(|_| failed("A file cannot be encrypted"))?;
                Ok(b)
            },
        })
    }

    pub fn decrypt<'a>(&'a self, at: &str, from: Box<dyn Read + Send + 'a>) -> impl Read + Send + 'a {
        Decrypt { seal: self, at: at.into(), from: Some(from), pieces: None }
    }
}

/// How large a file of `size` bytes becomes.
pub fn sealed_size(size: u64) -> u64 {
    HEAD as u64 + size + TAG as u64 * size.div_ceil(PIECE as u64).max(1)
}
/// The other way round. `None` if no file becomes that large.
pub fn plain_size(sealed: u64) -> Option<u64> {
    let body = sealed.checked_sub(HEAD as u64)?;
    let size = body.checked_sub(TAG as u64 * body.div_ceil((PIECE + TAG) as u64))?;
    (sealed_size(size) == sealed).then_some(size)
}

/// Splits what it reads, and knows which piece is the last.
struct Chunks<R> {
    from: R,
    size: usize,
    next: Option<Vec<u8>>,
}

impl<R: Read> Chunks<R> {
    fn read(&mut self) -> io::Result<Vec<u8>> {
        let mut b = Vec::with_capacity(self.size + TAG);
        (&mut self.from).take(self.size as u64).read_to_end(&mut b)?;
        Ok(b)
    }
    fn next(&mut self) -> io::Result<(Vec<u8>, bool)> {
        let this = match self.next.take() {
            Some(b) => b,
            None => self.read()?,
        };
        // Read to its end in any case, because some sources check themselves only there.
        let next = self.read()?;
        let last = next.is_empty();
        self.next = Some(next);
        Ok((this, last))
    }
}

type Work = fn(&LessSafeKey, Nonce, Vec<u8>) -> io::Result<Vec<u8>>;

/// Passes a file on, encrypted or decrypted piece by piece.
struct Pieces<R> {
    key: LessSafeKey,
    from: Chunks<R>,
    n: u64,
    out: Vec<u8>,
    pos: usize,
    ended: bool,
    work: Work,
}

impl<R: Read> Read for Pieces<R> {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.out.len() && !self.ended {
            let (piece, last) = self.from.next()?;
            // The number keeps pieces in their order, and the mark of the last one shows if some are missing.
            let mut nonce = [0; NONCE_LEN];
            nonce[..8].copy_from_slice(&self.n.to_be_bytes());
            nonce[NONCE_LEN - 1] = last.into();
            self.out = (self.work)(&self.key, Nonce::assume_unique_for_key(nonce), piece)?;
            self.pos = 0;
            self.n += 1;
            self.ended = last;
        }
        let n = to.len().min(self.out.len() - self.pos);
        to[..n].copy_from_slice(&self.out[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

struct Decrypt<'a> {
    seal: &'a Seal,
    at: String,
    from: Option<Box<dyn Read + Send + 'a>>,
    pieces: Option<Pieces<Box<dyn Read + Send + 'a>>>,
}

impl Read for Decrypt<'_> {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        if self.pieces.is_none() {
            let mut from = self.from.take().ok_or_else(damaged)?;
            let mut head = Vec::new();
            (&mut from).take(HEAD as u64).read_to_end(&mut head)?;
            if head.len() < HEAD || !head.starts_with(MAGIC) {
                return Err(damaged());
            }
            self.pieces = Some(Pieces {
                key: self.seal.file(&head[MAGIC.len()..], &self.at),
                from: Chunks { from, size: PIECE + TAG, next: None },
                n: 0,
                out: vec![],
                pos: 0,
                ended: false,
                work: |key, nonce, mut b| {
                    let n = key.open_in_place(nonce, Aad::empty(), &mut b).map_err(|_| damaged())?.len();
                    b.truncate(n);
                    Ok(b)
                },
            });
        }
        self.pieces.as_mut().ok_or_else(damaged)?.read(to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWORD: &str = "correct horse battery";

    fn encrypt(s: &Seal, at: &str, mut data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        s.encrypt(at, &mut data).unwrap().read_to_end(&mut out).unwrap();
        out
    }
    fn decrypt(s: &Seal, at: &str, data: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        s.decrypt(at, Box::new(data)).read_to_end(&mut out).map(|_| out)
    }

    #[test]
    fn files_come_back_or_fail() {
        let s = Held::new("bak_1", PASSWORD).unwrap().seal().unwrap();
        for n in [0, 1, PIECE - 1, PIECE, PIECE + 1, 3 * PIECE, 3 * PIECE + 5] {
            let data: Vec<u8> = (0..n).map(|n| (n % 251) as u8).collect();
            let e = encrypt(&s, "Files/a", &data);
            assert_eq!((e.len() as u64, plain_size(e.len() as u64)), (sealed_size(n as u64), Some(n as u64)));
            assert_eq!(decrypt(&s, "Older/x/b", &e).unwrap(), data, "a file can be moved");
            assert_ne!(e, encrypt(&s, "Files/a", &data), "never the same twice");
            for at in [0, 9, HEAD, e.len() - 1] {
                let mut bad = e.clone();
                bad[at] ^= 1;
                assert_eq!(decrypt(&s, "Files/a", &bad).unwrap_err().kind(), io::ErrorKind::InvalidData);
            }
            // Cut off, also exactly between two pieces, and with something added.
            for cut in [0, HEAD, HEAD + PIECE + TAG, e.len() - 1].into_iter().filter(|c| *c < e.len()) {
                assert!(decrypt(&s, "Files/a", &e[..cut]).is_err(), "{n} {cut}");
            }
            assert!(decrypt(&s, "Files/a", &[&e[..], b"x"].concat()).is_err());
        }
        // Pieces in another order.
        let e = encrypt(&s, "Files/a", &vec![7; 3 * PIECE]);
        let (a, b) = (HEAD, HEAD + PIECE + TAG);
        let swapped = [&e[..a], &e[b..b + PIECE + TAG], &e[a..b], &e[b + PIECE + TAG..]].concat();
        assert!(decrypt(&s, "Files/a", &swapped).is_err());
        // A synced file is not taken for the database, and no part of the server for another.
        let e = encrypt(&s, "Files/a", b"evil");
        assert!(decrypt(&s, "Server/trove.db", &e).is_err());
        let e = encrypt(&s, "Server/places.db", b"list");
        assert!(decrypt(&s, "Server/trove.db", &e).is_err());
        assert_eq!(decrypt(&s, "Server/places.db", &e).unwrap(), b"list");
        assert!((0..HEAD + TAG).all(|n| plain_size(n as u64).is_none()));
    }

    #[test]
    fn names_come_back() {
        let s = Held::new("bak_1", PASSWORD).unwrap().seal().unwrap();
        for p in ["a", "Family/Taxes/2026.pdf", "Bücher/日本.txt", &"long name/".repeat(50)] {
            let n = s.name(p);
            assert_eq!(n, s.name(p));
            assert!(n.split('/').all(|p| p.len() <= PART && !p.is_empty()), "{n}");
            assert!(n.bytes().all(|b| b == b'/' || LETTERS.contains(&b)));
            assert_eq!(s.path(&n).as_deref(), Some(p));
        }
        let other = Held::new("bak_1", PASSWORD).unwrap().seal().unwrap();
        assert_eq!(other.path(&s.name("a")), None);
        assert!(["", "a", "notes.txt", "ä"].iter().all(|n| s.path(n).is_none()));
    }

    #[test]
    fn passwords() {
        let h = Held::new("bak_1", "  Pässwort 12345 ").unwrap();
        let name = h.seal().unwrap().name("a");
        // Typed on a Mac, where the dots of the ä can be a letter of their own.
        let same = Held::open("bak_1", &h.lock, "Pa\u{308}sswort 12345").unwrap();
        assert_eq!(same.seal().unwrap().name("a"), name);
        assert!(Held::open("bak_1", &h.lock, PASSWORD).is_err());
        assert!(Held::open("bak_2", &h.lock, "Pässwort 12345").is_err());
        assert!(Held::new("bak_1", " short pass ").is_err());
        let new = h.change(PASSWORD).unwrap();
        assert!(Held::open("bak_1", &new.lock, "Pässwort 12345").is_err());
        assert_eq!(Held::open("bak_1", &new.lock, PASSWORD).unwrap().seal().unwrap().name("a"), name);
        let mut greedy = h.lock.clone();
        greedy.memory_kib = u32::MAX;
        assert!(Held::open("bak_1", &greedy, "Pässwort 12345").is_err());
        assert!(!format!("{h:?}").contains(&h.key));
    }
}

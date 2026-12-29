//! The little that is needed of X.509 to recognise a server by its key (docs/keys.md §7).

pub fn base64url(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = c.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - c.len()));
        for i in 0..=c.len() {
            out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// One DER value: tag, whole encoding, contents and what follows.
#[allow(clippy::type_complexity)]
fn der(b: &[u8]) -> Option<(u8, &[u8], &[u8], &[u8])> {
    let (tag, first) = (*b.first()?, *b.get(1)? as usize);
    let (len, head) = if first < 0x80 {
        (first, 2)
    } else {
        let n = first & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        (b.get(2..2 + n)?.iter().fold(0, |l, b| l << 8 | *b as usize), 2 + n)
    };
    let end = head.checked_add(len)?;
    Some((tag, b.get(..end)?, b.get(head..end)?, b.get(end..)?))
}

/// The SubjectPublicKeyInfo of a certificate.
pub fn public_key(cert: &[u8]) -> Option<&[u8]> {
    let (_, _, cert, _) = der(cert)?;
    let (_, _, mut rest, _) = der(cert)?;
    if der(rest)?.0 == 0xa0 {
        rest = der(rest)?.3; // version
    }
    // serial, signature algorithm, issuer, validity, subject
    for _ in 0..5 {
        rest = der(rest)?.3;
    }
    der(rest).map(|d| d.1)
}

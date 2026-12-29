//! Pairing links (docs/keys.md §7).

use crate::trust::Trust;
use trove_core::secret;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// Host and port.
    pub address: String,
    pub trust: Trust,
    /// A key secret, or a code that works once.
    pub secret: String,
}

/// Reads `trove://host:port/#pin=…&key=…`. The errors are for the person who pasted it.
pub fn parse(text: &str) -> Result<Link, String> {
    let text = text.trim();
    if text.starts_with("trv_") || text.starts_with("trh_") {
        return Err("This is only the key. Paste the whole pairing link, which starts with trove://".into());
    }
    let rest = text.strip_prefix("trove://").ok_or("A pairing link starts with trove://")?;
    let (address, tail) = rest.split_once('#').ok_or("The link is cut short. Copy all of it")?;
    let address = address.trim_end_matches('/').to_lowercase();
    let odd = |c: char| c.is_whitespace() || "/\\@?#".contains(c);
    if address.is_empty() || address.contains(odd) {
        return Err("The address in the link is not valid".into());
    }
    let (mut pin, mut key) = (None, None);
    for part in tail.split('&') {
        match part.split_once('=') {
            Some(("pin", v)) => pin = Some(v.to_string()),
            Some(("key", v)) => key = Some(v),
            _ => {}
        }
    }
    let secret = secret::parse(key.ok_or("The link is cut short. Copy all of it")?).map_err(|e| match e {
        secret::Bad::Checksum => "There is a typing error in the key, or part of it is missing",
        secret::Bad::Form => "The link is cut short. Copy all of it",
    })?;
    let port = address.rsplit_once(':').is_some_and(|(h, p)| !h.ends_with(':') && p.parse::<u16>().is_ok());
    let address = if port { address } else { format!("{address}:443") };
    Ok(Link { address, trust: pin.map_or(Trust::Public, Trust::Pin), secret })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links() {
        let k = "trv_000g40r40m30e209185gr38e1w8124gk8rr8";
        let l = parse(&format!("  trove://NAS.local:8443/#pin=abc-_&key={k}\n")).unwrap();
        assert_eq!(l.address, "nas.local:8443");
        assert_eq!((l.trust, l.secret.as_str()), (Trust::Pin("abc-_".into()), k));
        let l = parse(&format!("trove://files.example.org/#key={k}")).unwrap();
        assert_eq!((l.address.as_str(), l.trust), ("files.example.org:443", Trust::Public));
        assert_eq!(parse(&format!("trove://[fd00::1]:8443/#key={k}")).unwrap().address, "[fd00::1]:8443");
        assert_eq!(parse(&format!("trove://[fd00::1]/#key={k}")).unwrap().address, "[fd00::1]:443");
        for bad in
            ["", k, "https://nas", "trove://nas:8443/", "trove:///#key=x", &format!("trove://a b/#key={k}")]
        {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(
            parse(&format!("trove://nas/#key={}", k.replace("8rr8", "8rr9"))).unwrap_err().contains("typing")
        );
    }
}

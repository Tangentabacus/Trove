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

/// Where the browser goes to connect this computer, from the address as somebody typed or copied it.
/// Returns host and port, and the page.
pub fn page(typed: &str, computer: &str) -> Result<(String, String), String> {
    let typed = typed.trim();
    if typed.starts_with("trv_") {
        return Err("This is your key. It is asked for in the browser, in the next step. Here goes the address of your server".into());
    }
    let (secure, rest) = match typed.split_once("://") {
        Some((s, rest)) if s.eq_ignore_ascii_case("https") => (true, rest),
        Some((s, rest)) if s.eq_ignore_ascii_case("http") => (false, rest),
        Some(_) => return Err("This is not the address of a Trove server".into()),
        None => (false, typed),
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").to_lowercase();
    if host.is_empty() {
        return Err("Enter the address of your server, such as 192.168.1.20:8443".into());
    }
    if !host.chars().all(|c| c.is_alphanumeric() || ".-_:[]".contains(c)) {
        return Err("This address is not valid. It looks like 192.168.1.20:8443 or nas.local:8443".into());
    }
    let host =
        if !host.starts_with('[') && host.matches(':').count() > 1 { format!("[{host}]") } else { host };
    let port = host.rsplit_once(':').is_some_and(|(h, p)| !h.ends_with(':') && p.parse::<u16>().is_ok());
    let address = match (port, secure) {
        (true, _) => host,
        // Somebody who copied https:// from a browser that showed no port means the usual one.
        (false, true) => format!("{host}:443"),
        (false, false) => format!("{host}:8443"),
    };
    let mut name = String::new();
    for b in computer.trim().bytes() {
        if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
            name.push(b as char);
        } else {
            name.push_str(&format!("%{b:02X}"));
        }
    }
    let url = format!("https://{address}/#/connect/{name}");
    Ok((address, url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages() {
        for (typed, address) in [
            ("192.168.1.20", "192.168.1.20:8443"),
            (" NAS.local:9000 ", "nas.local:9000"),
            ("https://nas.local:8443/#/files/x", "nas.local:8443"),
            ("https://files.example.org/", "files.example.org:443"),
            ("http://nas", "nas:8443"),
            ("fd00::1", "[fd00::1]:8443"),
            ("[fd00::1]:9000", "[fd00::1]:9000"),
        ] {
            let (a, url) = page(typed, "Sam's PC").unwrap();
            assert_eq!(a, address);
            assert_eq!(url, format!("https://{address}/#/connect/Sam%27s%20PC"));
            // The link that comes back names the server in the same way.
            let k = "trv_000g40r40m30e209185gr38e1w8124gk8rr8";
            assert_eq!(parse(&format!("trove://{a}/#key={k}")).unwrap().address, a);
        }
        for bad in ["", "https://", "trv_x", "file://c:/x", "a b", "nas\"&calc", "me@nas"] {
            assert!(page(bad, "x").is_err(), "{bad}");
        }
    }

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

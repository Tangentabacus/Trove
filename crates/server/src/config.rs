//! Settings (docs/api.md §7). Kept as JSON values in the `config` table; a missing row means the default.

use crate::error::{ApiError, Result};
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use std::net::IpAddr;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub server_name: String,
    /// What other computers use to reach the server: a host, with a port if it is not the usual one.
    pub address: String,
    pub retention_days: i64,
    pub event_retention_days: Option<i64>,
    /// `None` means the default, which depends on the disk.
    pub min_free_bytes: Option<u64>,
    pub scrub_interval_days: i64,
    pub silent_after_days: i64,
    pub tls_names: Vec<String>,
    pub trusted_proxies: Vec<IpAddr>,
    pub mdns: bool,
    pub chip_check: ChipCheck,
}

/// Whether computers have to prove with their security chip which one they are (docs/keys.md §10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipCheck {
    /// The token is enough for all of them.
    Off,
    /// Those that have a chip.
    On,
    /// All of them, so that one without a chip is refused.
    Required,
}
impl ChipCheck {
    pub const ALL: [ChipCheck; 3] = [ChipCheck::Off, ChipCheck::On, ChipCheck::Required];
    pub const NAMES: &[&str] = &["off", "on", "required"];
    pub fn as_str(self) -> &'static str {
        ChipCheck::NAMES[self as usize]
    }
}

pub const DAY: i64 = 86_400_000;

/// 10 GiB, or 5% of a disk under 200 GiB.
pub fn default_min_free(disk: u64) -> u64 {
    (disk / 20).min(10_000_000_000)
}

impl Default for Config {
    fn default() -> Config {
        Config {
            server_name: "Trove".into(),
            address: String::new(),
            retention_days: 30,
            event_retention_days: None,
            min_free_bytes: None,
            scrub_interval_days: 30,
            silent_after_days: 3,
            tls_names: vec![],
            trusted_proxies: vec![],
            mdns: true,
            chip_check: ChipCheck::On,
        }
    }
}

fn whole(name: &str, v: &Value, min: i64, max: i64) -> Result<i64> {
    v.as_i64()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| ApiError::invalid(format!("{name} must be a whole number from {min} to {max}")))
}

fn strings(name: &str, v: &Value) -> Result<Vec<String>> {
    let list =
        v.as_array().and_then(|a| a.iter().map(|s| s.as_str().map(|s| s.trim().to_string())).collect());
    list.ok_or_else(|| ApiError::invalid(format!("{name} must be a list of texts")))
}

impl Config {
    pub fn load(c: &Connection) -> Result<Config> {
        let mut out = Config::default();
        let mut q = c.prepare_cached("SELECT name, value FROM config")?;
        let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (name, value) = row?;
            // A value that a newer version wrote is not worth refusing to start for.
            let _ = serde_json::from_str(&value).map(|v| out.set(&name, &v));
        }
        Ok(out)
    }

    pub fn set(&mut self, name: &str, v: &Value) -> Result<()> {
        match name {
            "server_name" => {
                let s = v
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 100 && !s.contains(char::is_control));
                self.server_name = s
                    .ok_or_else(|| ApiError::invalid("server_name must be a text of 1 to 100 characters"))?
                    .into();
            }
            "address" => {
                let s = v.as_str().map(str::trim).filter(|s| s.is_empty() || split_address(s).is_some());
                let s = s.ok_or_else(|| {
                    ApiError::invalid("address must be a host name or address, with a port if needed")
                })?;
                self.address = s.into();
            }
            "retention_days" => self.retention_days = whole(name, v, 1, 3650)?,
            "event_retention_days" if v.is_null() => self.event_retention_days = None,
            "event_retention_days" => self.event_retention_days = Some(whole(name, v, 30, 36_500)?),
            "min_free_bytes" if v.is_null() => self.min_free_bytes = None,
            "min_free_bytes" => self.min_free_bytes = Some(whole(name, v, 0, 1 << 50)? as u64),
            "scrub_interval_days" => self.scrub_interval_days = whole(name, v, 1, 3650)?,
            "silent_after_days" => self.silent_after_days = whole(name, v, 1, 3650)?,
            "tls_names" => {
                let list = strings(name, v)?;
                if let Some(bad) = list.iter().find(|n| !valid_host(n)) {
                    return Err(ApiError::invalid(format!(
                        "{bad:?} in tls_names is not a host name or address"
                    )));
                }
                self.tls_names = list;
            }
            "trusted_proxies" => {
                self.trusted_proxies = strings(name, v)?
                    .iter()
                    .map(|s| {
                        s.parse().map_err(|_| {
                            ApiError::invalid(format!("{s:?} in trusted_proxies is not an IP address"))
                        })
                    })
                    .collect::<Result<_>>()?;
            }
            "mdns" => {
                self.mdns = v.as_bool().ok_or_else(|| ApiError::invalid("mdns must be true or false"))?
            }
            "chip_check" => {
                self.chip_check = *ChipCheck::ALL
                    .iter()
                    .find(|c| v.as_str() == Some(c.as_str()))
                    .ok_or_else(|| ApiError::invalid("chip_check must be off, on or required"))?;
            }
            _ => return Err(ApiError::invalid(format!("There is no setting {name:?}"))),
        }
        Ok(())
    }

    pub fn json(&self) -> Value {
        json!({
            "server_name": self.server_name,
            "address": self.address,
            "retention_days": self.retention_days,
            "event_retention_days": self.event_retention_days,
            "min_free_bytes": self.min_free_bytes,
            "scrub_interval_days": self.scrub_interval_days,
            "silent_after_days": self.silent_after_days,
            "tls_names": self.tls_names,
            "trusted_proxies": self.trusted_proxies.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "mdns": self.mdns,
            "chip_check": self.chip_check.as_str(),
        })
    }

    pub fn min_free(&self, disk: u64) -> u64 {
        self.min_free_bytes.unwrap_or_else(|| default_min_free(disk))
    }

    /// Checks and stores the given settings. Returns those that changed, before and after.
    pub fn update(
        c: &Connection,
        changes: &Map<String, Value>,
    ) -> Result<(Map<String, Value>, Map<String, Value>)> {
        let old = Config::load(c)?;
        let mut new = old.clone();
        for (name, v) in changes {
            new.set(name, v)?;
        }
        let (a, b) = (old.json(), new.json());
        let (mut before, mut after) = (Map::new(), Map::new());
        for name in changes.keys().filter(|n| a[n.as_str()] != b[n.as_str()]) {
            c.execute(
                "INSERT INTO config VALUES (?1,?2) ON CONFLICT DO UPDATE SET value=?2",
                params![name, b[name].to_string()],
            )?;
            before.insert(name.clone(), a[name].clone());
            after.insert(name.clone(), b[name].clone());
        }
        Ok((before, after))
    }
}

/// A host name or an IP address, without a port.
pub fn valid_host(s: &str) -> bool {
    s.parse::<IpAddr>().is_ok()
        || (!s.is_empty()
            && s.len() <= 253
            && s.split('.').all(|l| {
                !l.is_empty()
                    && l.len() <= 63
                    && !l.starts_with('-')
                    && !l.ends_with('-')
                    && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            }))
}

/// `nas.local:8443` → `nas.local` and `8443`. An IPv6 address with a port has brackets.
pub fn split_address(s: &str) -> Option<(&str, Option<u16>)> {
    if valid_host(s) {
        return Some((s, None));
    }
    let (host, port) = match s.strip_prefix('[') {
        Some(rest) => {
            let (host, tail) = rest.split_once(']')?;
            (host, tail.strip_prefix(':').or_else(|| tail.is_empty().then_some(""))?)
        }
        None => s.rsplit_once(':')?,
    };
    let port = if port.is_empty() { None } else { Some(port.parse().ok()?) };
    valid_host(host).then_some((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        for ok in ["nas", "nas.local", "192.168.1.2", "::1", "my-nas_2.lan"] {
            assert!(valid_host(ok), "{ok}");
        }
        for bad in ["", "https://nas", "nas:8443", "a b", "-x", "a..b"] {
            assert!(!valid_host(bad), "{bad}");
        }
        assert_eq!(split_address("nas:8443"), Some(("nas", Some(8443))));
        assert_eq!(split_address("::1"), Some(("::1", None)));
        assert_eq!(split_address("[::1]:9"), Some(("::1", Some(9))));
        assert_eq!(split_address("[::1]"), Some(("::1", None)));
        assert_eq!(split_address("https://nas"), None);
    }
}

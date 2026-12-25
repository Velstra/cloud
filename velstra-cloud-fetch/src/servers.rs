//! The servers an operator allows without a public address.

use std::{fmt, str::FromStr};

/// A server as the operator names it: `images.internal`, `images.internal:8443`,
/// `10.0.0.5` or `[fd00::5]:8080`.
///
/// It is compared with what a URL names, not with an address: allowing one name
/// says nothing about others that lead to the same machine. Without a port, those
/// of http and https are meant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InternalServer {
    host: String,
    port: Option<u16>,
}

impl InternalServer {
    /// Whether a URL with this host, without brackets, and this port names it.
    pub(crate) fn is(&self, host: &str, port: u16) -> bool {
        let is_its_port = match self.port {
            Some(its) => its == port,
            None => port == 80 || port == 443,
        };
        is_its_port && self.host == plain(host)
    }
}

/// One spelling for each server.
fn plain(host: &str) -> String {
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) => host.trim_end_matches('.').to_ascii_lowercase(),
    }
}

impl FromStr for InternalServer {
    type Err = String;

    fn from_str(named: &str) -> Result<Self, String> {
        let named = named.trim();
        let wrong = || format!("{named:?} is not a server: give a name or an address, and a port");
        let (host, port) = if let Some(rest) = named.strip_prefix('[') {
            let (host, port) = rest.split_once(']').ok_or_else(wrong)?;
            host.parse::<std::net::Ipv6Addr>().map_err(|_| wrong())?;
            (
                host,
                port.strip_prefix(':').or(port.is_empty().then_some("")),
            )
        } else if named.parse::<std::net::Ipv6Addr>().is_ok() {
            (named, Some(""))
        } else {
            let (host, port) = named.split_once(':').unwrap_or((named, ""));
            (host, (!named.ends_with(':')).then_some(port))
        };
        let port = match port.ok_or_else(wrong)? {
            "" => None,
            port => Some(port.parse().map_err(|_| wrong())?),
        };
        let is_a_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
        let is_v6 = host.contains(':');
        if host.is_empty() || !(is_v6 || host.chars().all(is_a_name)) {
            return Err(wrong());
        }
        let host = plain(host);
        Ok(Self { host, port })
    }
}

/// What an operator gave as a list, which may be an empty one.
pub fn internal_servers(named: &[String]) -> Result<Vec<InternalServer>, String> {
    let named = named.iter().map(|one| one.trim());
    named
        .filter(|one| !one.is_empty())
        .map(str::parse)
        .collect()
}

impl fmt::Display for InternalServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.host.contains(':'), self.port) {
            (true, Some(port)) => write!(f, "[{}]:{port}", self.host),
            (false, Some(port)) => write!(f, "{}:{port}", self.host),
            (_, None) => f.write_str(&self.host),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_is_the_one_that_was_named() {
        let server = |s: &str| s.parse::<InternalServer>().unwrap();
        let named = server("Images.Internal.");
        for (host, port, is) in [
            ("images.internal", 443, true),
            ("IMAGES.internal.", 80, true),
            ("images.internal", 2379, false),
            ("other.internal", 443, false),
            ("images.internal.example.com", 443, false),
        ] {
            assert_eq!(named.is(host, port), is, "{host}:{port}");
        }
        assert!(server("images.internal:8443").is("images.internal", 8443));
        assert!(!server("images.internal:8443").is("images.internal", 443));
        assert!(server("[fd00:0::5]:8080").is("fd00::5", 8080));
        assert!(server("fd00::5").is("fd00::5", 443));
        for named in ["10.0.0.5", "[fd00::5]:8080", "images.internal:8443"] {
            assert_eq!(server(named).to_string(), named);
        }
        for wrong in [
            "",
            "https://images.internal",
            "images.internal/x",
            "images.internal:",
            "images.internal:http",
            "10.0.0.0/8",
            "[fd00::5",
            "[fd00::5]8080",
            "*.internal",
            "a b",
        ] {
            assert!(wrong.parse::<InternalServer>().is_err(), "{wrong:?}");
        }
    }
}

//! Rules for the OAuth redirect address, shared by the settings and the sign-in.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use url::{Host, Url};

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redirect {
    /// Crate listens on these addresses, all on this computer, and catches the reply.
    Loopback(Vec<SocketAddr>),
    /// Something Crate cannot listen on, such as an https address. The user copies the
    /// final address from the browser instead.
    Manual,
}

pub fn check(raw: &str) -> Result<Redirect> {
    let bad = || {
        Error::invalid(
            "The redirect address must be http://127.0.0.1:<port>/… or http://localhost:<port>/…, or an https:// address.",
        )
    };
    if raw.len() > 512 || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(bad());
    }
    let url = Url::parse(raw).map_err(|_| bad())?;
    if url.query().is_some() || url.fragment().is_some() || !url.username().is_empty() || url.password().is_some() {
        return Err(bad());
    }
    let (v4, v6) = (IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST));
    let loopback = match url.host() {
        // Browsers may use either one for this name.
        Some(Host::Domain("localhost")) => vec![v4, v6],
        Some(Host::Ipv4(ip)) if ip == v4 => vec![v4],
        Some(Host::Ipv6(ip)) if ip == v6 => vec![v6],
        Some(_) => Vec::new(),
        None => return Err(bad()),
    };
    match (url.scheme(), !loopback.is_empty()) {
        ("http", true) => match url.port() {
            Some(port) if port >= 1024 => {
                Ok(Redirect::Loopback(loopback.into_iter().map(|ip| SocketAddr::new(ip, port)).collect()))
            }
            _ => Err(Error::invalid("The redirect address needs a port of 1024 or higher, for example :8765.")),
        },
        ("https", _) => Ok(Redirect::Manual),
        _ => Err(bad()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_or_https() {
        let on = |addresses: &[&str]| Redirect::Loopback(addresses.iter().map(|a| a.parse().unwrap()).collect());
        assert_eq!(check("http://127.0.0.1:8765/callback").unwrap(), on(&["127.0.0.1:8765"]));
        assert_eq!(check("http://localhost:3000/").unwrap(), on(&["127.0.0.1:3000", "[::1]:3000"]));
        assert_eq!(check("http://[::1]:3000/").unwrap(), on(&["[::1]:3000"]));
        assert_eq!(check("https://localhost/cb").unwrap(), Redirect::Manual);
        for bad in [
            "http://example.com:8765/cb",
            "http://127.0.0.1/cb",
            "http://127.0.0.1:80/cb",
            "http://127.0.0.2:8765/cb",
            "http://0.0.0.0:8765/cb",
            "http://127.0.0.1.evil.example:8765/",
            "javascript:alert(1)",
            "http://u:p@127.0.0.1:8765/",
            "http://127.0.0.1:8765/?x=1",
            "",
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
    }
}

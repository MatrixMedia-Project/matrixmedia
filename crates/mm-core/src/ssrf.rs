//! The address policy for outbound requests whose target an outsider chooses.
//!
//! One function for every such client -- mm-fleet's provider endpoints,
//! mm-matrix's federation discovery and mm-payment's Lightning wallets -- so a
//! gap closed for one is closed for all. With it, the parts such a client needs
//! around it: a resolver that applies the policy to the addresses the request
//! really connects to, and a body reader that stops at a limit.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use async_trait::async_trait;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

fn v4_is_forbidden(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        // 0.0.0.0/8, "this network": 0.0.0.0 reaches this machine.
        || o[0] == 0
        || ip.is_private()
        // 169.254/16, which includes the 169.254.169.254 metadata address.
        || ip.is_link_local()
        // 224.0.0.0/4.
        || ip.is_multicast()
        // 240.0.0.0/4, reserved; it includes the broadcast address.
        || o[0] >= 240
        // CGNAT 100.64.0.0/10.
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
}

/// The IPv4 address an IPv6 address merely carries, if it is one of the forms that route
/// to it: NAT64 `64:ff9b::/96` (RFC 6052, the last 32 bits) and 6to4 `2002::/16` (RFC 3056,
/// the 32 bits after the prefix). IPv4-mapped and compatible forms are handled by the caller.
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = ip.segments();
    let pair =
        |hi: u16, lo: u16| Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8);
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2..6].iter().all(|&x| x == 0) {
        return Some(pair(s[6], s[7]));
    }
    if s[0] == 0x2002 {
        return Some(pair(s[1], s[2]));
    }
    None
}

fn v6_is_forbidden(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() {
        return true;
    }
    let [s0, s1, s2, ..] = ip.segments();
    // ULA fc00::/7, link-local fe80::/10 and multicast ff00::/8.
    if (s0 & 0xfe00) == 0xfc00 || (s0 & 0xffc0) == 0xfe80 || ip.is_multicast() {
        return true;
    }
    // NAT64 with a prefix of the network's own, 64:ff9b:1::/48 (RFC 8215), and Teredo
    // 2001::/32 (RFC 4380) lead to an IPv4 address too. Where the first one carries it is up
    // to that network, and no server is reached through either: refused whatever they carry.
    if (s0, s1, s2) == (0x0064, 0xff9b, 1) || (s0, s1) == (0x2001, 0) {
        return true;
    }
    // `::ffff:a.b.c.d` (mapped) and `::a.b.c.d` (compatible) are the IPv4 address in
    // disguise, as are NAT64 and 6to4 forms: judge them as that address.
    ip.to_ipv4()
        .or_else(|| embedded_v4(ip))
        .is_some_and(v4_is_forbidden)
}

/// True for an address an outbound request must never connect to: loopback,
/// private, link-local (cloud metadata), CGNAT, 0.0.0.0/8, multicast, reserved
/// (240.0.0.0/4, broadcast included), IPv6 unspecified/unique-local/link-local,
/// any IPv6 form that carries one of those IPv4 addresses (mapped, compatible,
/// NAT64, 6to4), and all of 64:ff9b:1::/48 (local NAT64) and 2001::/32 (Teredo).
pub fn ip_is_forbidden(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4_is_forbidden(v4),
        IpAddr::V6(v6) => v6_is_forbidden(v6),
    }
}

/// Looks a host name up. A trait so tests can answer from a table.
#[async_trait]
pub trait Lookup: Send + Sync {
    async fn lookup(&self, host: &str) -> std::io::Result<Vec<IpAddr>>;
}

/// The system's own resolver.
pub struct SystemLookup;

#[async_trait]
impl Lookup for SystemLookup {
    async fn lookup(&self, host: &str) -> std::io::Result<Vec<IpAddr>> {
        Ok(tokio::net::lookup_host((host, 0))
            .await?
            .map(|sa| sa.ip())
            .collect())
    }
}

/// Resolver for a `reqwest` client: a name resolves to its public addresses only, and not at
/// all when it has none. The client connects to exactly these addresses, so there is no second
/// lookup that could answer differently.
///
/// It covers names and nothing else. An address written in the URL never reaches a resolver:
/// the caller checks it with [`ip_is_forbidden`]. A proxy resolves by itself: the client must
/// be built with `no_proxy()`.
pub struct PublicResolver {
    lookup: Arc<dyn Lookup>,
    exempt: fn(&str) -> bool,
}

impl PublicResolver {
    /// `exempt` names the hosts whose addresses are not checked.
    pub fn new(lookup: Arc<dyn Lookup>, exempt: fn(&str) -> bool) -> Self {
        Self { lookup, exempt }
    }
}

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let (lookup, exempt) = (Arc::clone(&self.lookup), (self.exempt)(name.as_str()));
        Box::pin(async move {
            let mut ips = lookup
                .lookup(name.as_str())
                .await
                .map_err(|e| format!("the host does not resolve: {e}"))?;
            if !exempt {
                ips.retain(|ip| !ip_is_forbidden(*ip));
            }
            if ips.is_empty() {
                return Err("the host has no public address".into());
            }
            // Port 0: the connector substitutes the URL's port.
            Ok(Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0))) as Addrs)
        })
    }
}

/// Read a response body, refusing one larger than `cap` bytes.
pub async fn read_capped(mut resp: reqwest::Response, cap: usize) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| error_chain(&e))? {
        if body.len() + chunk.len() > cap {
            return Err(format!("response body exceeds {cap} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// `reqwest::Error`'s Display omits its causes -- which is where a refused address or a TLS
/// failure is spelled out.
pub fn error_chain(e: &dyn std::error::Error) -> String {
    let mut message = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Table(&'static [(&'static str, &'static [&'static str])]);

    #[async_trait]
    impl Lookup for Table {
        async fn lookup(&self, host: &str) -> std::io::Result<Vec<IpAddr>> {
            match self.0.iter().find(|(name, _)| *name == host) {
                Some((_, ips)) => Ok(ips.iter().map(|ip| ip.parse().unwrap()).collect()),
                None => Err(std::io::Error::other("no such name")),
            }
        }
    }

    async fn resolve(host: &str) -> Result<Vec<String>, String> {
        let table = Table(&[
            ("public.example", &["203.0.113.7", "2606:4700::1111"]),
            ("private.example", &["10.0.0.5", "::1"]),
            (
                "both.example",
                &["192.168.1.1", "203.0.113.7", "::ffff:127.0.0.1"],
            ),
            ("empty.example", &[]),
            ("wallet.test", &["172.18.0.4"]),
        ]);
        PublicResolver::new(Arc::new(table), |host| host == "wallet.test")
            .resolve(host.parse().unwrap())
            .await
            .map(|addrs| addrs.map(|sa| sa.ip().to_string()).collect())
            .map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn a_name_resolves_to_its_public_addresses_only() {
        assert_eq!(
            resolve("public.example").await.unwrap(),
            ["203.0.113.7", "2606:4700::1111"]
        );
        assert_eq!(resolve("both.example").await.unwrap(), ["203.0.113.7"]);
        for host in ["private.example", "empty.example"] {
            assert_eq!(
                resolve(host).await.unwrap_err(),
                "the host has no public address",
                "{host}"
            );
        }
        assert!(
            resolve("unknown.example")
                .await
                .unwrap_err()
                .contains("no such name")
        );
        assert_eq!(
            resolve("wallet.test").await.unwrap(),
            ["172.18.0.4"],
            "exempt"
        );
    }

    fn forbidden(ip: &str) -> bool {
        ip_is_forbidden(ip.parse().unwrap())
    }

    #[test]
    fn addresses_that_are_no_single_public_host_are_forbidden() {
        for ip in [
            "0.0.0.1", // "this network": Linux connects to itself
            "0.255.255.255",
            "224.0.0.1", // multicast
            "239.255.255.250",
            "240.0.0.1", // reserved
            "255.255.255.254",
            "ff02::1",
            "ff0e::1",
            "::ffff:224.0.0.1", // the same inside IPv6
            "64:ff9b::f000:1",
            "64:ff9b:1::", // NAT64 with a network's own prefix, whatever it carries
            "64:ff9b:1::808:808",
            "64:ff9b:1:ffff:ffff:ffff:ffff:ffff",
            "2001::1", // Teredo
            "2001:0:4136:e378:8000:63bf:f7f7:f7f7",
            "2001:0:ffff:ffff:ffff:ffff:ffff:ffff",
        ] {
            assert!(forbidden(ip), "{ip}");
        }
        for ip in [
            "1.0.0.0",
            "223.255.255.255",
            "2606:4700::1111",
            "::ffff:223.255.255.255",
            "64:ff9b::808:808", // 8.8.8.8
            "64:ff9b:2::1",
            "2001:1::1",
            "2001:4860:4860::8888",
        ] {
            assert!(!forbidden(ip), "{ip}");
        }
    }
}

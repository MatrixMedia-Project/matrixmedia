//! Federation trust model for cross-server MM access.

use std::net::{IpAddr, Ipv6Addr};

/// Decision about whether a foreign homeserver should be trusted.
#[derive(Debug, Clone, PartialEq)]
pub enum FederationDecision {
    /// Server is explicitly allowed
    Allowed,
    /// Server is explicitly denied
    Denied(String),
    /// Federation is disabled
    Disabled,
}

/// Validate a Matrix server name format.
///
/// Per Matrix spec, server names are `hostname[:port]` where hostname is a
/// DNS name, IPv4, or [IPv6] address. We do basic syntactic validation.
pub fn is_valid_server_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    // Basic checks: no whitespace, no path components, no schemes
    if name.contains(char::is_whitespace) || name.contains('/') || name.contains("://") {
        return false;
    }
    // Must have at least one dot or be localhost (for dev)
    // (IPv4/IPv6 will contain dots/colons)
    true
}

/// The host a server name stands for, the same for every way to write it: without the port, in
/// lower case, without the dot that may end a DNS name, an IP address in its canonical form.
fn host_of(server_name: &str) -> String {
    let host = match server_name.strip_prefix('[') {
        // "[::1]:8448": the port starts after the bracket.
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        // A list may name an IPv6 address without brackets, and then without a port.
        None if server_name.parse::<Ipv6Addr>().is_ok() => server_name,
        None => server_name.split(':').next().unwrap_or(server_name),
    };
    let host = host.trim_end_matches('.');
    match host.parse::<IpAddr>() {
        Ok(ip) => ip.to_canonical().to_string(),
        Err(_) => host.to_ascii_lowercase(),
    }
}

/// Whether `server_name` is on the deny list. An entry blocks the whole host: on every port,
/// and however either name is written.
pub fn is_deny_listed(server_name: &str, deny_list: &[String]) -> bool {
    let host = host_of(server_name);
    deny_list.iter().any(|entry| host_of(entry) == host)
}

/// Whether `server_name` is on the allow list. Capital letters make no difference. A port does:
/// an entry trusts exactly the server it names.
pub fn is_allow_listed(server_name: &str, allow_list: &[String]) -> bool {
    allow_list
        .iter()
        .any(|entry| entry.eq_ignore_ascii_case(server_name))
}

/// Check if a foreign server is trusted for federation.
pub fn check_federation(
    server_name: &str,
    enabled: bool,
    allow_list: &[String],
    deny_list: &[String],
) -> FederationDecision {
    if !enabled {
        return FederationDecision::Disabled;
    }

    if !is_valid_server_name(server_name) {
        return FederationDecision::Denied(format!("invalid server name: {server_name}"));
    }

    // Denylist takes precedence
    if is_deny_listed(server_name, deny_list) {
        return FederationDecision::Denied(format!("server {server_name} is denylisted"));
    }

    // Empty allowlist = allow all (not in denylist)
    if allow_list.is_empty() {
        return FederationDecision::Allowed;
    }

    // Allowlist present: must match
    if is_allow_listed(server_name, allow_list) {
        FederationDecision::Allowed
    } else {
        FederationDecision::Denied(format!("server {server_name} not in allowlist"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_server_names() {
        assert!(is_valid_server_name("matrix.org"));
        assert!(is_valid_server_name("example.com:8448"));
        assert!(is_valid_server_name("localhost"));
        assert!(is_valid_server_name("127.0.0.1:8008"));
        assert!(is_valid_server_name("[::1]:8008"));
    }

    #[test]
    fn test_invalid_server_names() {
        assert!(!is_valid_server_name(""));
        assert!(!is_valid_server_name("has spaces"));
        assert!(!is_valid_server_name("has/path"));
        assert!(!is_valid_server_name("https://matrix.org"));
        assert!(!is_valid_server_name(&"x".repeat(256)));
    }

    #[test]
    fn test_federation_disabled() {
        let decision = check_federation("matrix.org", false, &[], &[]);
        assert_eq!(decision, FederationDecision::Disabled);
    }

    #[test]
    fn test_federation_allow_all() {
        let decision = check_federation("matrix.org", true, &[], &[]);
        assert_eq!(decision, FederationDecision::Allowed);
    }

    #[test]
    fn test_federation_denylist() {
        let decision = check_federation(
            "evil.example.com",
            true,
            &[],
            &["evil.example.com".to_string()],
        );
        assert!(matches!(decision, FederationDecision::Denied(_)));
    }

    #[test]
    fn test_federation_allowlist() {
        let allow = vec!["matrix.org".to_string(), "element.io".to_string()];
        assert_eq!(
            check_federation("matrix.org", true, &allow, &[]),
            FederationDecision::Allowed
        );
        assert!(matches!(
            check_federation("randomserver.com", true, &allow, &[]),
            FederationDecision::Denied(_)
        ));
    }

    #[test]
    fn test_denylist_wins_over_allowlist() {
        let allow = vec!["matrix.org".to_string()];
        let deny = vec!["matrix.org".to_string()];
        assert!(matches!(
            check_federation("matrix.org", true, &allow, &deny),
            FederationDecision::Denied(_)
        ));
    }

    #[test]
    fn a_denied_server_is_denied_however_its_name_is_written() {
        let denied = |name: &str, entry: &str| {
            matches!(
                check_federation(name, true, &[], &[entry.to_string()]),
                FederationDecision::Denied(_)
            )
        };
        for (name, entry) in [
            ("Evil.Example.COM", "evil.example.com"),
            ("evil.example.com", "Evil.Example.com"),
            ("evil.example.com:8448", "evil.example.com"),
            ("evil.example.com", "evil.example.com:8448"),
            ("evil.example.com:1234", "evil.example.com:8448"),
            ("evil.example.com.", "evil.example.com"),
            ("evil.example.com.:443", "evil.example.com"),
            ("192.0.2.1:8448", "192.0.2.1"),
            ("[2001:db8::1]:8448", "[2001:db8::1]"),
            ("[2001:DB8:0:0::1]", "[2001:db8::1]:8448"),
            ("[2001:db8::1]:8448", "2001:db8::1"),
            ("[::ffff:192.0.2.1]", "192.0.2.1"),
        ] {
            assert!(denied(name, entry), "{name} with {entry} on the list");
        }
        for (name, entry) in [
            ("example.com", "evil.example.com"),
            ("evil.example.com", "example.com"),
            ("evil.example.com.org", "evil.example.com"),
            ("[2001:db8::2]:8448", "[2001:db8::1]:8448"),
            ("[2001:db8::1]", "[2001:db8::2]"),
            ("192.0.2.10", "192.0.2.1"),
        ] {
            assert!(!denied(name, entry), "{name} with {entry} on the list");
        }
    }

    /// A port is another server for the allow list: leaving it out must not trust more.
    #[test]
    fn the_allow_list_ignores_capitals_but_not_the_port() {
        let allowed = |name: &str, entry: &str| {
            check_federation(name, true, &[entry.to_string()], &[]) == FederationDecision::Allowed
        };
        assert!(allowed("Matrix.ORG", "matrix.org"));
        assert!(allowed("matrix.org:8448", "Matrix.org:8448"));
        for (name, entry) in [
            ("matrix.org:8448", "matrix.org"),
            ("matrix.org", "matrix.org:8448"),
            ("matrix.org:1234", "matrix.org:8448"),
            ("matrix.org.", "matrix.org"),
        ] {
            assert!(!allowed(name, entry), "{name} with {entry} on the list");
        }
    }

    #[test]
    fn test_invalid_name_denied() {
        let decision = check_federation("has spaces", true, &[], &[]);
        assert!(matches!(decision, FederationDecision::Denied(_)));
    }
}

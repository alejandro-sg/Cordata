//! H-09: the egress rule grammar and matcher (harness RFC R0b). Allow-only, one deciding rule, ties rejected at load.
//!
//! A rule is a hostname with an optional port: `api.example.com`, `api.example.com:443`, `*.example.com`,
//! `*.example.com:8443`. `*.` matches any subdomain but not the apex. No port means any port. IP literals, a bare
//! `*`, a wildcard anywhere but the first label, an empty or malformed name and a bad port are all errors: a rule set
//! that does not load grants nothing (fail closed). The deciding rule is the most specific match (exact before
//! wildcard, longer suffix before shorter, a port before no port); two rules with the same pattern and port are a
//! tie and are rejected at load. Whatever the rules say, [`blocked_ip`] ranges are never reachable.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Why a rule set did not load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressRuleError {
    Empty(String),
    IpLiteral(String),
    BadHost(String),
    BadPort(String),
    Duplicate(String),
}

impl std::fmt::Display for EgressRuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty(r) => write!(f, "empty egress rule {r:?}"),
            Self::IpLiteral(r) => write!(f, "egress rule {r:?} is an IP literal; rules are hostnames"),
            Self::BadHost(r) => write!(f, "egress rule {r:?} has an invalid hostname"),
            Self::BadPort(r) => write!(f, "egress rule {r:?} has an invalid port"),
            Self::Duplicate(r) => write!(f, "egress rule {r:?} ties with an earlier rule (same host and port)"),
        }
    }
}

impl std::error::Error for EgressRuleError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressRule {
    /// Lowercase hostname without the `*.`.
    host: String,
    wildcard: bool,
    port: Option<u16>,
    text: String,
}

impl EgressRule {
    pub fn parse(text: &str) -> Result<Self, EgressRuleError> {
        let raw = text.trim();
        if raw.is_empty() {
            return Err(EgressRuleError::Empty(text.to_string()));
        }
        let lower = raw.to_ascii_lowercase();
        if lower.starts_with('[') || lower.parse::<IpAddr>().is_ok() {
            return Err(EgressRuleError::IpLiteral(text.to_string()));
        }
        let (host_part, port) = match lower.rsplit_once(':') {
            Some((h, p)) => {
                if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(EgressRuleError::BadPort(text.to_string()));
                }
                match p.parse::<u16>() {
                    Ok(n) if n != 0 => (h, Some(n)),
                    _ => return Err(EgressRuleError::BadPort(text.to_string())),
                }
            }
            None => (lower.as_str(), None),
        };
        let (wildcard, host) = match host_part.strip_prefix("*.") {
            Some(rest) => (true, rest),
            None => (false, host_part),
        };
        if host.parse::<IpAddr>().is_ok() || (host.bytes().all(|b| b.is_ascii_digit() || b == b'.') && host.contains('.')) {
            return Err(EgressRuleError::IpLiteral(text.to_string()));
        }
        if !valid_hostname(host) {
            return Err(EgressRuleError::BadHost(text.to_string()));
        }
        Ok(Self { host: host.to_string(), wildcard, port, text: raw.to_string() })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    fn matches(&self, host: &str, port: u16) -> bool {
        if self.port.is_some_and(|p| p != port) {
            return false;
        }
        if self.wildcard {
            host.len() > self.host.len() + 1 && host.ends_with(&self.host) && host.as_bytes()[host.len() - self.host.len() - 1] == b'.'
        } else {
            host == self.host
        }
    }

    /// Larger is more specific.
    fn specificity(&self) -> (bool, usize, bool) {
        (!self.wildcard, self.host.len(), self.port.is_some())
    }

    fn key(&self) -> (&str, bool, Option<u16>) {
        (&self.host, self.wildcard, self.port)
    }
}

fn valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    host.split('.').all(|l| {
        !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// What the matcher says about one `host:port`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressDecision {
    /// Allowed; the deciding rule.
    Allow(String),
    /// Refused; why.
    Deny(String),
}

impl EgressDecision {
    pub fn is_allow(&self) -> bool {
        matches!(self, Self::Allow(_))
    }
}

/// A loaded rule set. The empty set denies everything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EgressPolicy {
    rules: Vec<EgressRule>,
}

impl EgressPolicy {
    /// Parse every rule or none: the first bad rule or tie is the error.
    pub fn parse<S: AsRef<str>>(rules: &[S]) -> Result<Self, EgressRuleError> {
        let mut out: Vec<EgressRule> = Vec::new();
        for text in rules {
            let rule = EgressRule::parse(text.as_ref())?;
            if out.iter().any(|r| r.key() == rule.key()) {
                return Err(EgressRuleError::Duplicate(text.as_ref().to_string()));
            }
            out.push(rule);
        }
        Ok(Self { rules: out })
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Decide a hostname target. An IP literal never matches a hostname rule and is refused (blocked range or not).
    pub fn decide(&self, host: &str, port: u16) -> EgressDecision {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = bare.parse::<IpAddr>() {
            return EgressDecision::Deny(match blocked_ip(ip) {
                Some(why) => format!("{ip} is {why}"),
                None => format!("{ip} is an IP literal; only hostnames are allowed"),
            });
        }
        if !valid_hostname(&host) || port == 0 {
            return EgressDecision::Deny(format!("invalid target {host}:{port}"));
        }
        match self.rules.iter().filter(|r| r.matches(&host, port)).max_by_key(|r| r.specificity()) {
            Some(rule) => EgressDecision::Allow(rule.text.clone()),
            None => EgressDecision::Deny(format!("{host}:{port} matches no allow rule")),
        }
    }
}

/// Why a resolved address may never be connected to: loopback, link-local, private, unspecified, the cloud metadata
/// addresses, and (so a rule cannot reach them either) shared, multicast and broadcast space. `None` when reachable.
pub fn blocked_ip(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return blocked_v4(v4);
            }
            if v6 == "fd00:ec2::254".parse::<Ipv6Addr>().expect("literal") {
                return Some("the cloud metadata address");
            }
            let s = v6.segments();
            if v6.is_unspecified() {
                Some("unspecified")
            } else if v6.is_loopback() {
                Some("loopback")
            } else if s[0] & 0xffc0 == 0xfe80 {
                Some("link-local")
            } else if s[0] & 0xfe00 == 0xfc00 {
                Some("private (unique local)")
            } else if v6.is_multicast() {
                Some("multicast")
            } else if s[0] == 0x64 && s[1] == 0xff9b {
                // NAT64 would carry an IPv4 target the v4 rules never see.
                Some("NAT64")
            } else {
                None
            }
        }
    }
}

fn blocked_v4(v4: Ipv4Addr) -> Option<&'static str> {
    let o = v4.octets();
    if v4 == Ipv4Addr::new(169, 254, 169, 254) {
        Some("the cloud metadata address")
    } else if v4.is_unspecified() || o[0] == 0 {
        Some("unspecified")
    } else if v4.is_loopback() {
        Some("loopback")
    } else if v4.is_link_local() {
        Some("link-local")
    } else if v4.is_private() {
        Some("private")
    } else if o[0] == 100 && (o[1] & 0xc0) == 64 {
        Some("shared address space")
    } else if v4.is_multicast() || v4.is_broadcast() || o[0] >= 240 {
        Some("multicast or reserved")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(rules: &[&str]) -> EgressPolicy {
        EgressPolicy::parse(rules).unwrap()
    }

    #[test]
    fn exact_wildcard_and_port_rules_decide() {
        let pol = p(&["api.example.com:443", "*.cloud.example.org", "Plain.Example.net"]);
        assert!(pol.decide("api.example.com", 443).is_allow());
        assert!(!pol.decide("api.example.com", 80).is_allow());
        assert!(pol.decide("a.b.cloud.example.org", 8080).is_allow());
        assert!(!pol.decide("cloud.example.org", 443).is_allow(), "wildcard is not the apex");
        assert!(!pol.decide("evilcloud.example.org", 443).is_allow(), "suffix needs a dot boundary");
        assert!(pol.decide("PLAIN.example.net.", 1).is_allow());
        assert!(!EgressPolicy::default().decide("x.com", 443).is_allow());
    }

    #[test]
    fn most_specific_rule_is_the_deciding_one() {
        let pol = p(&["*.example.com", "*.a.example.com", "x.a.example.com:443"]);
        assert_eq!(pol.decide("x.a.example.com", 443), EgressDecision::Allow("x.a.example.com:443".into()));
        assert_eq!(pol.decide("y.a.example.com", 443), EgressDecision::Allow("*.a.example.com".into()));
        assert_eq!(pol.decide("z.example.com", 443), EgressDecision::Allow("*.example.com".into()));
    }

    #[test]
    fn bad_rules_and_ties_fail_the_whole_load() {
        for bad in ["", "  ", "*", "*.com.*", "a.*.com", "1.2.3.4", "::1", "[::1]:443", "ex ample.com", "-a.com", "a..com", "a.com:0", "a.com:99999", "a.com:", "a.com:x", "*.", "10.0.0", "http://a.com"] {
            assert!(EgressPolicy::parse(&["ok.example.com", bad]).is_err(), "{bad:?} must not load");
        }
        assert!(matches!(EgressPolicy::parse(&["a.com", "A.com"]), Err(EgressRuleError::Duplicate(_))));
        assert!(matches!(EgressPolicy::parse(&["*.a.com:443", "*.a.com:443"]), Err(EgressRuleError::Duplicate(_))));
        assert!(EgressPolicy::parse(&["a.com", "a.com:443", "*.a.com"]).is_ok());
    }

    #[test]
    fn ip_literals_are_always_refused() {
        let pol = p(&["example.com"]);
        for host in ["127.0.0.1", "169.254.169.254", "[fd00:ec2::254]", "::1", "10.1.2.3", "1.1.1.1", "0.0.0.0"] {
            assert!(!pol.decide(host, 443).is_allow(), "{host}");
        }
    }

    #[test]
    fn blocked_ranges() {
        for ip in ["127.0.0.1", "127.9.9.9", "169.254.1.1", "169.254.169.254", "10.0.0.1", "172.16.0.1", "172.31.255.255", "192.168.1.1", "0.0.0.0", "100.64.0.1", "224.0.0.1", "255.255.255.255", "::", "::1", "fe80::1", "fd00:ec2::254", "fc00::1", "::ffff:127.0.0.1", "::ffff:169.254.169.254", "64:ff9b::7f00:1"] {
            assert!(blocked_ip(ip.parse().unwrap()).is_some(), "{ip}");
        }
        for ip in ["1.1.1.1", "8.8.8.8", "172.32.0.1", "2606:4700::1111"] {
            assert!(blocked_ip(ip.parse().unwrap()).is_none(), "{ip}");
        }
    }
}

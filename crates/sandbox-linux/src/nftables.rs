//! Pure-Rust nftables ruleset builder (invariants R-03 and R-07).
//!
//! Blocks the AWS EC2 instance metadata addresses (`169.254.169.254` and IPv6 `fd00:ec2::254`, plus link-local ranges)
//! unconditionally for all agent uids, drops all non-loopback output from `cordata-w`, and confines `cordata-claude`
//! and `cordata-agy` to the local CONNECT egress proxy (`127.0.0.1:3128`) and loopback.

/// AWS EC2 IMDSv1/v2 IPv4 metadata endpoint (R-07).
pub const IMDS_IPV4: &str = "169.254.169.254";
/// AWS EC2 IMDSv2 IPv6 metadata endpoint (R-07).
pub const IMDS_IPV6: &str = "fd00:ec2::254";

/// Configuration for rendering the Cordata host `nftables` egress policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NftablesConfig {
    pub table_name: String,
    pub worker_uid: String,
    pub claude_uid: String,
    pub agy_uid: Option<String>,
    pub egress_uid: String,
    pub proxy_addr: String,
    pub proxy_port: u16,
    pub metadata_ipv4: String,
    pub metadata_ipv6: String,
    pub block_link_local: bool,
}

impl Default for NftablesConfig {
    fn default() -> Self {
        Self {
            table_name: "cordata_egress".to_owned(),
            worker_uid: "cordata-w".to_owned(),
            claude_uid: "cordata-claude".to_owned(),
            agy_uid: Some("cordata-agy".to_owned()),
            egress_uid: "cordata-egress".to_owned(),
            proxy_addr: "127.0.0.1".to_owned(),
            proxy_port: 3128,
            metadata_ipv4: IMDS_IPV4.to_owned(),
            metadata_ipv6: IMDS_IPV6.to_owned(),
            block_link_local: true,
        }
    }
}

/// Renders a deterministic `nft -f` ruleset enforcing R-03 and R-07.
pub fn render_ruleset(cfg: &NftablesConfig) -> String {
    let mut agent_uids = vec![cfg.worker_uid.as_str(), cfg.claude_uid.as_str()];
    if let Some(agy) = &cfg.agy_uid {
        agent_uids.push(agy.as_str());
    }

    let mut all_uids = agent_uids.clone();
    all_uids.push(cfg.egress_uid.as_str());

    let fmt_set = |uids: &[&str]| -> String {
        uids.iter().map(|u| format!("\"{u}\"")).collect::<Vec<_>>().join(", ")
    };

    let mut lines = vec![
        format!("table inet {} {{", cfg.table_name),
        "  chain output {".to_owned(),
        "    type filter hook output priority 0; policy accept;".to_owned(),
        String::new(),
        "    # R-07: Instance metadata (IPv4 + IPv6) is unreachable from agent uids and the egress proxy.".to_owned(),
        format!("    meta skuid {{ {} }} ip daddr {} counter drop", fmt_set(&all_uids), cfg.metadata_ipv4),
        format!("    meta skuid {{ {} }} ip6 daddr {} counter drop", fmt_set(&all_uids), cfg.metadata_ipv6),
    ];

    if cfg.block_link_local {
        lines.push(format!(
            "    meta skuid {{ {} }} ip daddr 169.254.0.0/16 counter drop",
            fmt_set(&agent_uids)
        ));
        lines.push(format!(
            "    meta skuid {{ {} }} ip6 daddr fe80::/10 counter drop",
            fmt_set(&agent_uids)
        ));
    }

    lines.push(String::new());
    lines.push("    # R-03: Native workers run in netns + UDS bridge; drop all non-loopback host output.".to_owned());
    lines.push(format!("    meta skuid \"{}\" ip daddr != 127.0.0.0/8 counter drop", cfg.worker_uid));
    lines.push(format!("    meta skuid \"{}\" ip6 daddr != ::1 counter drop", cfg.worker_uid));

    let mut proxy_uids = vec![cfg.claude_uid.as_str()];
    if let Some(agy) = &cfg.agy_uid {
        proxy_uids.push(agy.as_str());
    }
    for uid in proxy_uids {
        lines.push(String::new());
        lines.push(format!(
            "    # C-3: {uid} may only talk to the CONNECT proxy ({}:{}) and loopback.",
            cfg.proxy_addr, cfg.proxy_port
        ));
        lines.push(format!(
            "    meta skuid \"{uid}\" ip daddr {} tcp dport {} counter accept",
            cfg.proxy_addr, cfg.proxy_port
        ));
        lines.push(format!("    meta skuid \"{uid}\" ip daddr 127.0.0.0/8 counter accept"));
        lines.push(format!("    meta skuid \"{uid}\" ip6 daddr ::1 counter accept"));
        lines.push(format!("    meta skuid \"{uid}\" counter drop"));
    }

    lines.push("  }".to_owned());
    lines.push("}".to_owned());
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_drop_precedes_loopback_and_proxy_accepts() {
        let rules = render_ruleset(&NftablesConfig::default());
        let imds4 = rules.find(IMDS_IPV4).unwrap();
        let imds6 = rules.find(IMDS_IPV6).unwrap();
        let claude_accept = rules.find("tcp dport 3128 counter accept").unwrap();
        assert!(imds4 < claude_accept);
        assert!(imds6 < claude_accept);
        assert!(rules.contains("169.254.0.0/16 counter drop"));
        assert!(rules.contains("meta skuid \"cordata-w\" ip daddr != 127.0.0.0/8 counter drop"));
    }
}

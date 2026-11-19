//! Network postures for a sandbox, mapped onto MXC's WSLC network policy.
//!
//! WSLC supports three shapes:
//! * [`NetworkPreset::Isolated`]: no network at all.
//! * [`NetworkPreset::Bridged`]: unrestricted networking (egress, ingress and host loopback).
//! * [`NetworkPreset::Filtered`]: egress goes through MXC's filtering proxy container, which
//!   enforces IPv4 CIDR + TCP port rules (deny wins over allow). DNS is forwarded when any
//!   allow rule exists. Rules are by IP address, not domain name.

use mxc_sdk::v1::{
    NetworkAction, NetworkEgressPolicy, NetworkIngressPolicy, NetworkPeerPolicy, NetworkPolicy,
    NetworkPortPolicy, NetworkProtocol, NetworkRulePolicy,
};

/// IPv4 ranges that are never "the public internet": RFC 1918 private networks, loopback,
/// link-local (including cloud metadata endpoints), CGNAT, multicast and reserved space.
pub const NON_PUBLIC_IPV4: &[&str] = &[
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "224.0.0.0/4",
    "240.0.0.0/4",
];

/// How a sandbox may use the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkPreset {
    /// No network access.
    Isolated,
    /// Unrestricted network access, including the Windows host's loopback.
    Bridged,
    /// Outbound connections only, filtered by [`EgressRules`].
    Filtered(EgressRules),
}

impl Default for NetworkPreset {
    /// Public HTTPS only. See [`EgressRules::https_public_only`].
    fn default() -> Self {
        NetworkPreset::Filtered(EgressRules::https_public_only())
    }
}

/// Outbound allow/deny rules for [`NetworkPreset::Filtered`].
///
/// A connection is allowed when it matches an allowed TCP port on an allowed destination
/// and does not fall in any denied range.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EgressRules {
    tcp_ports: Vec<(u16, u16)>,
    allow_cidrs: Vec<String>,
    deny_cidrs: Vec<String>,
}

impl EgressRules {
    /// No rules yet: add ports/ranges with the builder methods. An empty rule set
    /// allows all TCP ports to all IPv4 destinations.
    pub fn new() -> Self {
        Self::default()
    }

    /// TCP 443 to public IPv4 addresses only; every range in [`NON_PUBLIC_IPV4`] is denied,
    /// so the container can't reach the LAN, the Windows host, or metadata services.
    pub fn https_public_only() -> Self {
        let mut rules = Self::new().allow_tcp_port(443);
        rules.deny_cidrs = NON_PUBLIC_IPV4.iter().map(|s| s.to_string()).collect();
        rules
    }

    /// Allow outbound TCP to `port`.
    pub fn allow_tcp_port(self, port: u16) -> Self {
        self.allow_tcp_ports(port, port)
    }

    /// Allow outbound TCP to the inclusive port range `first..=last`.
    pub fn allow_tcp_ports(mut self, first: u16, last: u16) -> Self {
        self.tcp_ports.push((first.min(last), first.max(last)));
        self
    }

    /// Restrict allowed destinations to `cidr` (may be called repeatedly). With no
    /// destinations, any IPv4 address is allowed (subject to deny rules).
    pub fn allow_cidr(mut self, cidr: impl Into<String>) -> Self {
        self.allow_cidrs.push(cidr.into());
        self
    }

    /// Deny all traffic to `cidr`, even if an allow rule matches.
    pub fn deny_cidr(mut self, cidr: impl Into<String>) -> Self {
        self.deny_cidrs.push(cidr.into());
        self
    }

    pub fn tcp_ports(&self) -> &[(u16, u16)] {
        &self.tcp_ports
    }

    pub fn allowed_cidrs(&self) -> &[String] {
        &self.allow_cidrs
    }

    pub fn denied_cidrs(&self) -> &[String] {
        &self.deny_cidrs
    }
}

impl NetworkPreset {
    /// The MXC network policy for this preset.
    pub fn to_policy(&self) -> NetworkPolicy {
        match self {
            NetworkPreset::Isolated => uniform(NetworkAction::Deny),
            NetworkPreset::Bridged => uniform(NetworkAction::Allow),
            NetworkPreset::Filtered(rules) => filtered(rules),
        }
    }

    /// Whether MXC needs its egress proxy (`mxc-wslc-gateway.tar`) for this preset.
    pub fn needs_gateway(&self) -> bool {
        matches!(self, NetworkPreset::Filtered(_))
    }
}

fn uniform(action: NetworkAction) -> NetworkPolicy {
    NetworkPolicy {
        egress: Some(NetworkEgressPolicy { default: Some(action), allow: None, deny: None }),
        ingress: Some(NetworkIngressPolicy { default: Some(action), host_loopback: Some(action) }),
        runtime_config: None,
    }
}

fn filtered(rules: &EgressRules) -> NetworkPolicy {
    let ports = if rules.tcp_ports.is_empty() {
        vec![NetworkPortPolicy { protocol: Some(NetworkProtocol::Tcp), port: None, end_port: None }]
    } else {
        rules
            .tcp_ports
            .iter()
            .map(|&(first, last)| NetworkPortPolicy {
                protocol: Some(NetworkProtocol::Tcp),
                port: Some(first),
                end_port: (last != first).then_some(last),
            })
            .collect()
    };
    let peers = |cidrs: &[String]| cidrs.iter().map(NetworkPeerPolicy::new).collect::<Vec<_>>();
    let allow = NetworkRulePolicy {
        to: (!rules.allow_cidrs.is_empty()).then(|| peers(&rules.allow_cidrs)),
        ports: Some(ports),
    };
    let deny = (!rules.deny_cidrs.is_empty())
        .then(|| vec![NetworkRulePolicy { to: Some(peers(&rules.deny_cidrs)), ports: None }]);
    NetworkPolicy {
        egress: Some(NetworkEgressPolicy {
            default: Some(NetworkAction::Deny),
            allow: Some(vec![allow]),
            deny,
        }),
        ingress: Some(NetworkIngressPolicy {
            default: Some(NetworkAction::Deny),
            host_loopback: Some(NetworkAction::Deny),
        }),
        runtime_config: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_public_only_allows_443_and_denies_private_ranges() {
        let policy = NetworkPreset::default().to_policy();
        let egress = policy.egress.unwrap();
        assert_eq!(egress.default, Some(NetworkAction::Deny));

        let allow = egress.allow.unwrap();
        assert_eq!(allow.len(), 1);
        assert_eq!(allow[0].to, None);
        assert_eq!(
            allow[0].ports.as_deref(),
            Some(&[NetworkPortPolicy { protocol: Some(NetworkProtocol::Tcp), port: Some(443), end_port: None }][..])
        );

        let denied: Vec<_> = egress.deny.unwrap()[0].to.as_ref().unwrap().iter().map(|p| p.cidr.clone()).collect();
        for cidr in ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16", "127.0.0.0/8"] {
            assert!(denied.iter().any(|d| d == cidr), "{cidr} should be denied");
        }

        let ingress = policy.ingress.unwrap();
        assert_eq!(ingress.default, Some(NetworkAction::Deny));
        assert_eq!(ingress.host_loopback, Some(NetworkAction::Deny));
    }

    #[test]
    fn port_ranges_and_destinations_are_mapped() {
        let rules = EgressRules::new().allow_tcp_ports(9000, 8000).allow_cidr("203.0.113.0/24");
        let egress = NetworkPreset::Filtered(rules).to_policy().egress.unwrap();
        let allow = &egress.allow.unwrap()[0];
        assert_eq!(allow.to.as_ref().unwrap()[0].cidr, "203.0.113.0/24");
        let port = &allow.ports.as_ref().unwrap()[0];
        assert_eq!((port.port, port.end_port), (Some(8000), Some(9000)));
        assert_eq!(egress.deny, None);
    }

    #[test]
    fn isolated_and_bridged_are_uniform() {
        for (preset, action) in [(NetworkPreset::Isolated, NetworkAction::Deny), (NetworkPreset::Bridged, NetworkAction::Allow)] {
            let p = preset.to_policy();
            assert_eq!(p.egress.unwrap().default, Some(action));
            let ingress = p.ingress.unwrap();
            assert_eq!((ingress.default, ingress.host_loopback), (Some(action), Some(action)));
            assert!(!preset.needs_gateway());
        }
    }
}

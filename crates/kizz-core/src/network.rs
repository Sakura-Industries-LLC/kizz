// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Per-step network policy (`run(..., network=...)`).
//!
//! `network=False` (the default) maps to [`NetworkPolicy::Deny`],
//! `network=True` maps to [`NetworkPolicy::AllowAll`], and a list of rule
//! strings maps to [`NetworkPolicy::Rules`]. Each rule has the form
//! `[PROTO:]HOST[:PORT]` (see "Network policy of commands" in `architecture.md`):
//!
//! * `PROTO` is `TCP`, `UDP`, or `ANY` (case-insensitive; defaults to `ANY`).
//! * `HOST` is an IPv4 address, an IPv6 address, a CIDR block (`140.82.112.0/20`,
//!   `2a0a:a440::/29`), or a hostname. IPv6 addresses and blocks with a port must be
//!   bracketed (`[2001:db8::1]:22`, `[2a0a:a440::/29]:22`); bare IPv6 literals cannot
//!   include a port.
//! * `PORT` is `1..=65535` (defaults to `443`).
//!
//! Hostnames are lower-cased with any trailing dot stripped; wildcards such as
//! `*.example.com` are rejected. CIDR prefix lengths must be `0..=32` (IPv4) or
//! `0..=128` (IPv6) with host bits cleared, and IPv4-mapped IPv6 ranges are
//! rejected. [`NetworkRule::parse`] reports invalid rules via [`RuleError`].
//!
//! Network policy is excluded from step keys and is never persisted.

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Arc,
};

use kizz_resolve::HostName;
use kizz_trace::{
    AllowEntry, AllowList, AllowedProtocol, LiveAllowList, full_prefix, network_address,
};

use crate::names::NameCache;

/// Default port when a network rule omits `:PORT`.
pub const DEFAULT_PORT: u16 = 443;

/// The longest host name, without a trailing dot, in characters.
const MAX_NAME_LENGTH: usize = 253;

/// The longest label of a host name, in characters.
const MAX_LABEL_LENGTH: usize = 63;

/// Which network calls the command of a step may make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkPolicy {
    /// `network=False`: no IPv4 or IPv6 network call.
    Deny,
    /// `network=True`: any network call, only recorded.
    AllowAll,
    /// `network=[...]`: only the destinations of the rules, in the order written.
    Rules(Vec<NetworkRule>),
}

impl NetworkPolicy {
    /// The policy as a denial names it: `network=False`, `network=True`, or
    /// `network=[...]` with each rule in its full form, such as
    /// `network=["TCP:example.com:443"]`.
    #[must_use]
    pub fn rules_text(&self) -> String {
        match self {
            Self::Deny => "network=False".to_owned(),
            Self::AllowAll => "network=True".to_owned(),
            Self::Rules(rules) => {
                let rules: Vec<String> = rules.iter().map(|rule| format!("\"{rule}\"")).collect();
                format!("network=[{}]", rules.join(", "))
            },
        }
    }

    /// The live allow-list of this step alone, from the shared name `cache`: an IP
    /// rule gives its address and a block rule its block, as fixed entries, and a
    /// name rule a grant, with the name, for every address that the cache holds for
    /// the name and that has not expired, the union of all its unexpired answers;
    /// each has its rule's protocol and port. A block is never looked up. The cache
    /// is read once, now; grants may be added to the list later, while its command
    /// runs, and nothing is ever removed.
    /// A list of rules also gets UDP and TCP port 53 of each of `nameservers`, the
    /// nameservers of the system's `resolv.conf`, and nothing more: no other port and
    /// no other DNS server, which only a rule allows.
    /// `network=False` and `network=True` give the empty list. The cache grants
    /// nothing by itself: only the names of this step's rules are read.
    ///
    /// # Errors
    ///
    /// The names of the rules that have no unexpired address in the cache, in order
    /// and once each, such as a name whose addresses all expired after it was warmed.
    pub fn activate(
        &self,
        cache: &NameCache,
        nameservers: &[IpAddr],
    ) -> Result<Arc<LiveAllowList>, Vec<HostName>> {
        let Self::Rules(rules) = self else {
            return Ok(Arc::new(LiveAllowList::default()));
        };
        let mut entries = Vec::new();
        let mut grants = Vec::new();
        let mut missing: Vec<HostName> = Vec::new();
        for rule in rules {
            let protocol = rule.protocol.allowed();
            let port = rule.port;
            let (address, prefix) = match &rule.host {
                RuleHost::Ip(address) => (*address, full_prefix(*address)),
                RuleHost::Block { address, prefix } => (*address, *prefix),
                RuleHost::Name(name) => {
                    let Ok(name) = HostName::new(name) else {
                        continue;
                    };
                    if let Some(addresses) = cache.addresses(&name) {
                        grants.extend(
                            addresses
                                .into_iter()
                                .map(|address| (address, protocol, port, name.clone())),
                        );
                    } else if !missing.contains(&name) {
                        missing.push(name);
                    }
                    continue;
                },
            };
            entries.push(AllowEntry {
                address,
                prefix,
                port,
                protocol,
            });
        }
        if !missing.is_empty() {
            return Err(missing);
        }
        let dns = nameservers.iter().flat_map(|&address| {
            [AllowedProtocol::Udp, AllowedProtocol::Tcp]
                .map(|protocol| AllowEntry::host(address, DNS_PORT, protocol))
        });
        let list = LiveAllowList::new(AllowList::new(entries.into_iter().chain(dns)));
        for (address, protocol, port, name) in grants {
            list.allow(address, protocol, port, name.as_str());
        }
        Ok(Arc::new(list))
    }

    /// Gives `list`, the live list of this step that [`Self::activate`] made, a
    /// miss hook ([`LiveAllowList::set_miss`]) that re-reads the shared name
    /// `cache` for the names of this step's rules, the fallback through the warm
    /// cache: when a check finds nothing, every address that the cache holds for
    /// one of these names and that has not expired is granted, with its rule's
    /// protocol and port and the name, so an address that another step's lookup
    /// put into the cache after the command started is allowed. The hook looks
    /// nothing up and waits for no lookup, and it grants nothing for a name that
    /// this step does not list. A step without a name rule gets no hook.
    pub fn follow_cache(
        &self,
        cache: Arc<NameCache>,
        list: &LiveAllowList,
    ) {
        let names = self.name_rules();
        if names.is_empty() {
            return;
        }
        list.set_miss(Box::new(move |list: &LiveAllowList| {
            for (name, protocol, port) in &names {
                for address in cache.addresses(name).into_iter().flatten() {
                    list.allow(address, *protocol, *port, name.as_str());
                }
            }
        }));
    }

    /// The name rules of a list of rules, each name with its rule's protocol and
    /// port, in order and once each; none for `network=False` or `network=True`.
    fn name_rules(&self) -> Vec<(HostName, AllowedProtocol, u16)> {
        let Self::Rules(rules) = self else {
            return Vec::new();
        };
        let mut names = Vec::new();
        for rule in rules {
            if let RuleHost::Name(name) = &rule.host
                && let Ok(name) = HostName::new(name)
            {
                let grant = (name, rule.protocol.allowed(), rule.port);
                if !names.contains(&grant) {
                    names.push(grant);
                }
            }
        }
        names
    }
}

/// The port of DNS, which a list of rules allows on the system's nameservers.
pub const DNS_PORT: u16 = 53;

/// The nameservers of the system's `resolv.conf`, which every list of rules allows
/// on UDP and TCP port 53 ("Network policy of commands" in `architecture.md`).
/// The engine asks for them the first time a step with a list of rules runs, and
/// once only.
pub trait SystemNameservers: Sync {
    /// The nameservers, none when the file is missing, unreadable or names none.
    fn nameservers(&self) -> Vec<IpAddr>;
}

/// A fixed set of nameservers, as tests give them.
impl SystemNameservers for Vec<IpAddr> {
    fn nameservers(&self) -> Vec<IpAddr> {
        self.clone()
    }
}

/// The protocol of a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuleProtocol {
    /// TCP only, MPTCP included.
    Tcp,
    /// UDP only.
    Udp,
    /// Any protocol.
    Any,
}

impl fmt::Display for RuleProtocol {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
            Self::Any => "ANY",
        })
    }
}

impl RuleProtocol {
    /// The protocol that `text` names, in any case, if any.
    fn from_name(text: &str) -> Option<Self> {
        [Self::Tcp, Self::Udp, Self::Any]
            .into_iter()
            .find(|protocol| text.eq_ignore_ascii_case(&protocol.to_string()))
    }

    /// The protocols that an allow-list entry of this rule allows.
    #[must_use]
    pub const fn allowed(self) -> AllowedProtocol {
        match self {
            Self::Tcp => AllowedProtocol::Tcp,
            Self::Udp => AllowedProtocol::Udp,
            Self::Any => AllowedProtocol::Any,
        }
    }
}

/// The host of a rule.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuleHost {
    /// An IPv4 or IPv6 address.
    Ip(IpAddr),
    /// A block of addresses in CIDR form: its network address, whose bits after
    /// the prefix are clear, and the prefix length, 0 to 32 or 0 to 128.
    Block {
        /// The network address of the block.
        address: IpAddr,
        /// The prefix length.
        prefix: u8,
    },
    /// A host name, lower-cased and without a trailing dot.
    Name(String),
}

impl fmt::Display for RuleHost {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::Ip(IpAddr::V4(address)) => write!(f, "{address}"),
            Self::Ip(IpAddr::V6(address)) => write!(f, "[{address}]"),
            Self::Block {
                address: IpAddr::V4(address),
                prefix,
            } => write!(f, "{address}/{prefix}"),
            Self::Block {
                address: IpAddr::V6(address),
                prefix,
            } => write!(f, "[{address}/{prefix}]"),
            Self::Name(name) => f.write_str(name),
        }
    }
}

/// One rule of a `network` list: a protocol, a host and a port.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NetworkRule {
    /// The protocol.
    pub protocol: RuleProtocol,
    /// The host.
    pub host: RuleHost,
    /// The port, 1 to 65535.
    pub port: u16,
}

/// The rule in its full form, `PROTO:HOST:PORT`, with an IPv6 address or block in
/// brackets.
impl fmt::Display for NetworkRule {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(f, "{}:{}:{}", self.protocol, self.host, self.port)
    }
}

/// What is wrong with a rule.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuleProblem {
    /// The rule is the empty string.
    #[error("the rule is empty")]
    Empty,
    /// The rule names no host.
    #[error("the rule names no host")]
    MissingHost,
    /// The rule starts with a protocol that is not `TCP`, `UDP` or `ANY`.
    #[error("unknown protocol \"{0}\"; the protocols are TCP, UDP and ANY")]
    UnknownProtocol(String),
    /// The host is a wildcard domain.
    #[error("the host \"{0}\" is a wildcard, which a rule cannot name")]
    Wildcard(String),
    /// The host is neither an IP address nor a valid host name.
    #[error("the host \"{0}\" is not an IP address or a valid host name")]
    InvalidHost(String),
    /// The text in brackets is not an IPv6 address.
    #[error("\"{0}\" in brackets is not an IPv6 address")]
    InvalidIpv6(String),
    /// An IPv6 address or block with a port but without brackets.
    #[error("an IPv6 address with a port needs brackets, such as \"[{address}]:{port}\"")]
    UnbracketedIpv6 {
        /// The address or block, as written.
        address: String,
        /// The port.
        port: String,
    },
    /// The prefix of a block is not a number from 0 to the full length.
    #[error("the prefix \"{prefix}\" is not a number from 0 to {max}")]
    InvalidPrefix {
        /// The prefix, as written.
        prefix: String,
        /// The full length of the address family, 32 or 128.
        max: u8,
    },
    /// A block whose address has bits set after the prefix.
    #[error("the block \"{block}\" has host bits set; the block of that prefix is \"{network}\"")]
    HostBitsSet {
        /// The block, as written.
        block: String,
        /// The block with the bits after the prefix cleared.
        network: String,
    },
    /// A prefix on a host name.
    #[error("the host name \"{0}\" takes no prefix; only an IP address starts a block")]
    PrefixOnName(String),
    /// A block of IPv4-mapped IPv6 addresses.
    #[error(
        "the block \"{block}\" holds IPv4-mapped IPv6 addresses; write the IPv4 block \"{ipv4}\""
    )]
    MappedBlock {
        /// The block, as written.
        block: String,
        /// The IPv4 block that it maps.
        ipv4: String,
    },
    /// The port is 0.
    #[error("the port is 0; a port is 1 to 65535")]
    PortZero,
    /// The port is not a number from 1 to 65535.
    #[error("the port \"{0}\" is not a number from 1 to 65535")]
    InvalidPort(String),
    /// Text follows the closing bracket of an IPv6 address.
    #[error("unexpected text \"{0}\" after the IPv6 address")]
    TrailingText(String),
}

/// An invalid rule of a `network` list.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("network rule \"{rule}\": {problem}")]
pub struct RuleError {
    /// The rule, as written.
    pub rule: String,
    /// What is wrong with it.
    pub problem: RuleProblem,
}

impl NetworkRule {
    /// Parse `rule`, written `[PROTO:]HOST[:PORT]`.
    ///
    /// # Errors
    ///
    /// Returns a [`RuleError`] that names `rule` and its problem when it is empty,
    /// names an unknown protocol, a wildcard or otherwise invalid host, an IPv6
    /// address or block with a port but without brackets, port 0 or a port out of
    /// range, has text after the brackets of an IPv6 address, or names a block
    /// with an invalid prefix, with host bits set, of IPv4-mapped IPv6 addresses,
    /// or on a host name.
    pub fn parse(rule: &str) -> Result<Self, RuleError> {
        Self::parse_problem(rule).map_err(|problem| {
            RuleError {
                rule: rule.to_owned(),
                problem,
            }
        })
    }

    /// Parse `rule`, failing with its problem.
    fn parse_problem(rule: &str) -> Result<Self, RuleProblem> {
        if rule.is_empty() {
            return Err(RuleProblem::Empty);
        }
        if let Some((prefix, rest)) = rule.split_once(':')
            && let Some(protocol) = RuleProtocol::from_name(prefix)
        {
            let (host, port) = parse_destination(rest)?;
            return Ok(Self {
                protocol,
                host,
                port,
            });
        }
        match parse_destination(rule) {
            Ok((host, port)) => {
                Ok(Self {
                    protocol: RuleProtocol::Any,
                    host,
                    port,
                })
            },
            Err(problem) => {
                // `HTTP:example.com` reads as an unknown protocol, not as a bad port.
                if let Some((prefix, rest)) = rule.split_once(':')
                    && !prefix.is_empty()
                    && prefix.chars().all(|c| c.is_ascii_alphabetic())
                    && parse_destination(rest).is_ok()
                {
                    return Err(RuleProblem::UnknownProtocol(prefix.to_owned()));
                }
                Err(problem)
            },
        }
    }
}

/// Parse `HOST[:PORT]`.
fn parse_destination(text: &str) -> Result<(RuleHost, u16), RuleProblem> {
    if let Some(inner) = text.strip_prefix('[') {
        let Some((address, after)) = inner.split_once(']') else {
            return Err(RuleProblem::InvalidIpv6(inner.to_owned()));
        };
        let host = parse_ipv6(address)?;
        let port = if after.is_empty() {
            DEFAULT_PORT
        } else if let Some(port) = after.strip_prefix(':') {
            parse_port(port)?
        } else {
            return Err(RuleProblem::TrailingText(after.to_owned()));
        };
        return Ok((host, port));
    }
    if text.matches(':').count() >= 2 {
        let problem = match parse_ipv6(text) {
            Ok(host) => return Ok((host, DEFAULT_PORT)),
            Err(problem) => problem,
        };
        // `2001:db8:::22` and `2a0a:a440::/29:443` are an address and a block with a
        // port but without brackets; `::ffff:10.0.0.0/104` is a block whose own
        // problem counts.
        let address_problem = matches!(problem, RuleProblem::InvalidIpv6(_));
        if let Some((address, port)) = text.rsplit_once(':')
            && (address_problem || port.bytes().all(|byte| byte.is_ascii_digit()))
            && parse_ipv6(address).is_ok()
        {
            return Err(RuleProblem::UnbracketedIpv6 {
                address: address.to_owned(),
                port: port.to_owned(),
            });
        }
        return Err(if address_problem {
            RuleProblem::InvalidHost(text.to_owned())
        } else {
            problem
        });
    }
    let (host, port) = match text.split_once(':') {
        Some((host, port)) => (host, parse_port(port)?),
        None => (text, DEFAULT_PORT),
    };
    Ok((parse_host(host)?, port))
}

/// Parse an IPv6 address or block, `ADDRESS` or `ADDRESS/PREFIX`, without
/// brackets.
fn parse_ipv6(text: &str) -> Result<RuleHost, RuleProblem> {
    let (address, prefix) = match text.split_once('/') {
        Some((address, prefix)) => (address, Some(prefix)),
        None => (text, None),
    };
    let address: Ipv6Addr = address
        .parse()
        .map_err(|_| RuleProblem::InvalidIpv6(address.to_owned()))?;
    match prefix {
        None => Ok(RuleHost::Ip(IpAddr::V6(address))),
        Some(prefix) => parse_block(IpAddr::V6(address), prefix),
    }
}

/// The block of `address` and the prefix `prefix`, as written: 0 to 32 for
/// IPv4 and 0 to 128 for IPv6, with every address bit after it clear, and not a
/// block of IPv4-mapped IPv6 addresses.
fn parse_block(
    address: IpAddr,
    prefix: &str,
) -> Result<RuleHost, RuleProblem> {
    let max = full_prefix(address);
    let length = Some(prefix)
        .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|text| text.parse::<u8>().ok())
        .filter(|&length| length <= max)
        .ok_or_else(|| {
            RuleProblem::InvalidPrefix {
                prefix: prefix.to_owned(),
                max,
            }
        })?;
    if let IpAddr::V6(v6) = address
        && length >= 96
        && let Some(v4) = v6.to_ipv4_mapped()
    {
        let ipv4 = length.saturating_sub(96);
        return Err(RuleProblem::MappedBlock {
            block: format!("{v6}/{prefix}"),
            ipv4: format!("{}/{ipv4}", network_address(IpAddr::V4(v4), ipv4)),
        });
    }
    let network = network_address(address, length);
    if network != address {
        return Err(RuleProblem::HostBitsSet {
            block: format!("{address}/{prefix}"),
            network: format!("{network}/{length}"),
        });
    }
    Ok(RuleHost::Block {
        address,
        prefix: length,
    })
}

/// Parse a port, 1 to 65535.
fn parse_port(text: &str) -> Result<u16, RuleProblem> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(RuleProblem::InvalidPort(text.to_owned()));
    }
    match text.parse::<u16>() {
        Ok(0) => Err(RuleProblem::PortZero),
        Ok(port) => Ok(port),
        Err(_) => Err(RuleProblem::InvalidPort(text.to_owned())),
    }
}

/// Parse a host that is not in brackets: an IPv4 address or block, or a host
/// name.
fn parse_host(text: &str) -> Result<RuleHost, RuleProblem> {
    if text.is_empty() {
        return Err(RuleProblem::MissingHost);
    }
    if let Ok(address) = text.parse::<Ipv4Addr>() {
        return Ok(RuleHost::Ip(IpAddr::V4(address)));
    }
    if text.contains('*') {
        return Err(RuleProblem::Wildcard(text.to_owned()));
    }
    if let Some((host, prefix)) = text.split_once('/') {
        if let Ok(address) = host.parse::<Ipv4Addr>() {
            return parse_block(IpAddr::V4(address), prefix);
        }
        if host.is_empty() {
            return Err(RuleProblem::MissingHost);
        }
        let name = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        if is_host_name(&name) {
            return Err(RuleProblem::PrefixOnName(host.to_owned()));
        }
        return Err(RuleProblem::InvalidHost(text.to_owned()));
    }
    let name = text.strip_suffix('.').unwrap_or(text).to_ascii_lowercase();
    if is_host_name(&name) {
        Ok(RuleHost::Name(name))
    } else {
        Err(RuleProblem::InvalidHost(text.to_owned()))
    }
}

/// Whether `name`, lower-cased and without a trailing dot, is a valid host name:
/// at most 253 characters of labels of 1 to 63 letters, digits and hyphens, none
/// starting or ending with a hyphen, the last not all digits, so that a malformed
/// address such as `9.9.9.9.9` is no name.
fn is_host_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_NAME_LENGTH {
        return false;
    }
    let valid_labels = name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= MAX_LABEL_LENGTH
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    });
    valid_labels
        && name
            .rsplit('.')
            .next()
            .is_some_and(|last| !last.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and build long names"
)]
mod tests {
    use super::*;

    /// The rule that `text` parses to.
    fn parsed(text: &str) -> Result<NetworkRule, RuleError> {
        NetworkRule::parse(text)
    }

    /// A rule of `protocol`, `host` and `port`.
    fn rule(
        protocol: RuleProtocol,
        host: RuleHost,
        port: u16,
    ) -> NetworkRule {
        NetworkRule {
            protocol,
            host,
            port,
        }
    }

    /// The host of the name `name`.
    fn name(name: &str) -> RuleHost {
        RuleHost::Name(name.to_owned())
    }

    /// The host of the address `address`.
    fn ip(address: &str) -> Result<RuleHost, std::net::AddrParseError> {
        Ok(RuleHost::Ip(address.parse()?))
    }

    /// Every example of the design parses to the stated rule.
    #[test]
    fn the_design_examples_parse() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            parsed("1.2.3.4")?,
            rule(RuleProtocol::Any, ip("1.2.3.4")?, 443)
        );
        assert_eq!(
            parsed("dogs.com")?,
            rule(RuleProtocol::Any, name("dogs.com"), 443)
        );
        assert_eq!(
            parsed("UDP:1.1.2.3:1234")?,
            rule(RuleProtocol::Udp, ip("1.1.2.3")?, 1234)
        );
        assert_eq!(
            parsed("TCP:[2001:db8::1]:22")?,
            rule(RuleProtocol::Tcp, ip("2001:db8::1")?, 22)
        );
        assert_eq!(
            parsed("2001:db8::1")?,
            rule(RuleProtocol::Any, ip("2001:db8::1")?, 443)
        );
        assert_eq!(
            parsed("UDP:8.8.8.8:53")?,
            rule(RuleProtocol::Udp, ip("8.8.8.8")?, 53)
        );
        assert_eq!(
            parsed("TCP:9.9.9.9:853")?,
            rule(RuleProtocol::Tcp, ip("9.9.9.9")?, 853)
        );
        Ok(())
    }

    /// The protocol is case-insensitive, the port defaults to 443, IPv6 works in
    /// brackets with and without a port and bare, and names are lower-cased and
    /// lose a trailing dot.
    #[test]
    fn protocols_ports_addresses_and_names() -> Result<(), Box<dyn std::error::Error>> {
        for (text, protocol) in [
            ("tcp:a.example", RuleProtocol::Tcp),
            ("Udp:a.example", RuleProtocol::Udp),
            ("aNy:a.example", RuleProtocol::Any),
            ("a.example", RuleProtocol::Any),
        ] {
            assert_eq!(
                parsed(text)?,
                rule(protocol, name("a.example"), 443),
                "{text}"
            );
        }
        assert_eq!(
            parsed("Example.COM.:8080")?,
            rule(RuleProtocol::Any, name("example.com"), 8080)
        );
        assert_eq!(
            parsed("localhost")?,
            rule(RuleProtocol::Any, name("localhost"), 443)
        );
        assert_eq!(
            parsed("localhost:65535")?,
            rule(RuleProtocol::Any, name("localhost"), 65535)
        );
        assert_eq!(parsed("[::1]")?, rule(RuleProtocol::Any, ip("::1")?, 443));
        assert_eq!(
            parsed("udp:[::1]:1")?,
            rule(RuleProtocol::Udp, ip("::1")?, 1)
        );
        assert_eq!(parsed("::1")?, rule(RuleProtocol::Any, ip("::1")?, 443));
        assert_eq!(
            parsed("TCP:127.0.0.1:22")?,
            rule(RuleProtocol::Tcp, ip("127.0.0.1")?, 22)
        );
        assert_eq!(
            parsed("my-host.example")?,
            rule(RuleProtocol::Any, name("my-host.example"), 443)
        );
        Ok(())
    }

    /// A rule shows in its full form, with an IPv6 address in brackets.
    #[test]
    fn a_rule_shows_in_full() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(parsed("dogs.com")?.to_string(), "ANY:dogs.com:443");
        assert_eq!(parsed("2001:db8::1")?.to_string(), "ANY:[2001:db8::1]:443");
        assert_eq!(parsed("udp:1.1.2.3:1234")?.to_string(), "UDP:1.1.2.3:1234");
        let policy = NetworkPolicy::Rules(vec![parsed("dogs.com")?, parsed("tcp:[::1]:22")?]);
        assert_eq!(
            policy.rules_text(),
            "network=[\"ANY:dogs.com:443\", \"TCP:[::1]:22\"]"
        );
        assert_eq!(NetworkPolicy::Rules(vec![]).rules_text(), "network=[]");
        assert_eq!(NetworkPolicy::Deny.rules_text(), "network=False");
        assert_eq!(NetworkPolicy::AllowAll.rules_text(), "network=True");
        Ok(())
    }

    /// Every example rule of the `network` entry of the Starlark reference parses
    /// to the meaning that the page gives it, and every invalid example fails.
    #[test]
    fn the_reference_examples_parse() -> Result<(), Box<dyn std::error::Error>> {
        for (text, full) in [
            ("1.2.3.4", "ANY:1.2.3.4:443"),
            ("dogs.com", "ANY:dogs.com:443"),
            ("UDP:1.1.2.3:1234", "UDP:1.1.2.3:1234"),
            ("TCP:[2001:db8::1]:22", "TCP:[2001:db8::1]:22"),
            ("2001:db8::1", "ANY:[2001:db8::1]:443"),
            ("TCP:140.82.112.0/20:22", "TCP:140.82.112.0/20:22"),
            ("ANY:192.30.252.0/22", "ANY:192.30.252.0/22:443"),
            ("UDP:[2a0a:a440::/29]:443", "UDP:[2a0a:a440::/29]:443"),
            ("2a0a:a440::/29", "ANY:[2a0a:a440::/29]:443"),
            ("TCP:[2a0a:a440::/29]:22", "TCP:[2a0a:a440::/29]:22"),
            ("UDP:8.8.8.8:53", "UDP:8.8.8.8:53"),
            ("TCP:9.9.9.9:853", "TCP:9.9.9.9:853"),
            ("index.crates.io", "ANY:index.crates.io:443"),
            ("static.crates.io", "ANY:static.crates.io:443"),
            ("localhost:8080", "ANY:localhost:8080"),
            ("2001:db8::1:22", "ANY:[2001:db8::1:22]:443"),
        ] {
            assert_eq!(parsed(text)?.to_string(), full, "{text}");
        }
        for text in [
            "",
            "HTTP:example.com",
            "*.example.com",
            "2001:db8:::22",
            "140.82.112.1/20",
            "::ffff:0:0/96",
            "2a0a:a440::1/29:22",
            "localhost:abc",
            "TCP:",
            ":443",
            "[1.2.3.4]:22",
        ] {
            assert!(parsed(text).is_err(), "{text}");
        }
        for text in ["TCP:", ":443"] {
            assert_eq!(
                parsed(text).map_err(|error| error.problem),
                Err(RuleProblem::MissingHost),
                "{text}"
            );
        }
        assert_eq!(
            parsed("[1.2.3.4]:22").map_err(|error| error.problem),
            Err(RuleProblem::InvalidIpv6("1.2.3.4".to_owned()))
        );
        assert_eq!(
            parsed("localhost:abc").map_err(|error| error.problem),
            Err(RuleProblem::UnknownProtocol("localhost".to_owned()))
        );
        assert_eq!(
            parsed("2a0a:a440::1/29:22").map_err(|error| error.problem),
            Err(RuleProblem::InvalidPrefix {
                prefix: "29:22".to_owned(),
                max: 128,
            })
        );
        Ok(())
    }

    /// Each invalid form fails with its problem, and the error names the rule.
    #[test]
    fn invalid_rules_fail() {
        for (text, problem) in [
            ("", RuleProblem::Empty),
            ("tcp:", RuleProblem::MissingHost),
            (":443", RuleProblem::MissingHost),
            (
                "HTTP:1.2.3.4:5",
                RuleProblem::UnknownProtocol("HTTP".to_owned()),
            ),
            (
                "icmp:example.com",
                RuleProblem::UnknownProtocol("icmp".to_owned()),
            ),
            (
                "*.example.com",
                RuleProblem::Wildcard("*.example.com".to_owned()),
            ),
            ("tcp:*:22", RuleProblem::Wildcard("*".to_owned())),
            (
                "my_host.com",
                RuleProblem::InvalidHost("my_host.com".to_owned()),
            ),
            (
                "-a.example",
                RuleProblem::InvalidHost("-a.example".to_owned()),
            ),
            (
                "a..example",
                RuleProblem::InvalidHost("a..example".to_owned()),
            ),
            (
                "9.9.9.9.9",
                RuleProblem::InvalidHost("9.9.9.9.9".to_owned()),
            ),
            ("a b", RuleProblem::InvalidHost("a b".to_owned())),
            (
                &format!("{}.example", "a".repeat(64)),
                RuleProblem::InvalidHost(format!("{}.example", "a".repeat(64))),
            ),
            ("1:2:3", RuleProblem::InvalidHost("1:2:3".to_owned())),
            ("2001:db8:::22", RuleProblem::UnbracketedIpv6 {
                address: "2001:db8::".to_owned(),
                port: "22".to_owned(),
            }),
            (
                "[2001:db8::1",
                RuleProblem::InvalidIpv6("2001:db8::1".to_owned()),
            ),
            (
                "[1.2.3.4]:22",
                RuleProblem::InvalidIpv6("1.2.3.4".to_owned()),
            ),
            ("[::1]x", RuleProblem::TrailingText("x".to_owned())),
            ("[::1]:22x", RuleProblem::InvalidPort("22x".to_owned())),
            ("1.2.3.4:0", RuleProblem::PortZero),
            (
                "1.2.3.4:65536",
                RuleProblem::InvalidPort("65536".to_owned()),
            ),
            ("1.2.3.4:", RuleProblem::InvalidPort(String::new())),
            ("1.2.3.4:-1", RuleProblem::InvalidPort("-1".to_owned())),
            (
                "udp:1.2.3.4:53:1",
                RuleProblem::InvalidHost("1.2.3.4:53:1".to_owned()),
            ),
        ] {
            assert_fails(text, problem);
        }
        let message = parsed("*.dogs.com").err().map(|error| error.to_string());
        assert_eq!(
            message.as_deref(),
            Some(
                "network rule \"*.dogs.com\": the host \"*.dogs.com\" is a wildcard, which a rule \
                 cannot name"
            )
        );
    }

    /// Check that `text` fails with `problem`, in an error that names the rule.
    fn assert_fails(
        text: &str,
        problem: RuleProblem,
    ) {
        assert_eq!(
            parsed(text),
            Err(RuleError {
                rule: text.to_owned(),
                problem,
            }),
            "{text}"
        );
    }

    /// Each invalid block fails with its problem: host bits set, a prefix that is
    /// not a number or is too long, a prefix on a host name, a wildcard, a block of
    /// IPv4-mapped IPv6 addresses, and an IPv6 block with a port but without
    /// brackets.
    #[test]
    fn invalid_blocks_fail() {
        for (text, problem) in [
            ("140.82.112.1/20", RuleProblem::HostBitsSet {
                block: "140.82.112.1/20".to_owned(),
                network: "140.82.112.0/20".to_owned(),
            }),
            ("TCP:[2a0a:a440::1/29]:22", RuleProblem::HostBitsSet {
                block: "2a0a:a440::1/29".to_owned(),
                network: "2a0a:a440::/29".to_owned(),
            }),
            ("2a0a:a441::/29", RuleProblem::HostBitsSet {
                block: "2a0a:a441::/29".to_owned(),
                network: "2a0a:a440::/29".to_owned(),
            }),
            ("10.0.0.0/33", invalid_prefix("33", 32)),
            ("10.0.0.0/256", invalid_prefix("256", 32)),
            ("10.0.0.0/x", invalid_prefix("x", 32)),
            ("10.0.0.0/", invalid_prefix("", 32)),
            ("tcp:10.0.0.0/-1:22", invalid_prefix("-1", 32)),
            ("10.0.0.0/+8", invalid_prefix("+8", 32)),
            ("[::/129]", invalid_prefix("129", 128)),
            ("2a0a::/1x", invalid_prefix("1x", 128)),
            (
                "example.com/24",
                RuleProblem::PrefixOnName("example.com".to_owned()),
            ),
            (
                "tcp:Example.com./24:22",
                RuleProblem::PrefixOnName("Example.com.".to_owned()),
            ),
            (
                "my_host/24",
                RuleProblem::InvalidHost("my_host/24".to_owned()),
            ),
            ("/24", RuleProblem::MissingHost),
            (
                "*.example.com/24",
                RuleProblem::Wildcard("*.example.com/24".to_owned()),
            ),
            ("::ffff:10.0.0.0/104", RuleProblem::MappedBlock {
                block: "::ffff:10.0.0.0/104".to_owned(),
                ipv4: "10.0.0.0/8".to_owned(),
            }),
            ("udp:[::ffff:0:0/96]:53", RuleProblem::MappedBlock {
                block: "::ffff:0.0.0.0/96".to_owned(),
                ipv4: "0.0.0.0/0".to_owned(),
            }),
            ("[::ffff:192.0.2.1/128]", RuleProblem::MappedBlock {
                block: "::ffff:192.0.2.1/128".to_owned(),
                ipv4: "192.0.2.1/32".to_owned(),
            }),
            ("2a0a:a440::/29:443", RuleProblem::UnbracketedIpv6 {
                address: "2a0a:a440::/29".to_owned(),
                port: "443".to_owned(),
            }),
            (
                "[2a0a:a440::]/29",
                RuleProblem::TrailingText("/29".to_owned()),
            ),
        ] {
            assert_fails(text, problem);
        }
    }

    /// The problem of the prefix `prefix` of a family whose full length is `max`.
    fn invalid_prefix(
        prefix: &str,
        max: u8,
    ) -> RuleProblem {
        RuleProblem::InvalidPrefix {
            prefix: prefix.to_owned(),
            max,
        }
    }

    /// The block `address/prefix`.
    fn block(
        address: &str,
        prefix: u8,
    ) -> Result<RuleHost, std::net::AddrParseError> {
        Ok(RuleHost::Block {
            address: address.parse()?,
            prefix,
        })
    }

    /// Each form of a block parses to its protocol, block and port, and shows in
    /// full, with an IPv6 block in brackets.
    #[test]
    fn blocks_parse_and_show_in_full() -> Result<(), Box<dyn std::error::Error>> {
        for (text, expected, full) in [
            (
                "140.82.112.0/20",
                rule(RuleProtocol::Any, block("140.82.112.0", 20)?, 443),
                "ANY:140.82.112.0/20:443",
            ),
            (
                "ANY:192.30.252.0/22",
                rule(RuleProtocol::Any, block("192.30.252.0", 22)?, 443),
                "ANY:192.30.252.0/22:443",
            ),
            (
                "TCP:140.82.112.0/20:22",
                rule(RuleProtocol::Tcp, block("140.82.112.0", 20)?, 22),
                "TCP:140.82.112.0/20:22",
            ),
            (
                "UDP:[2a0a:a440::/29]:443",
                rule(RuleProtocol::Udp, block("2a0a:a440::", 29)?, 443),
                "UDP:[2a0a:a440::/29]:443",
            ),
            (
                "2a0a:a440::/29",
                rule(RuleProtocol::Any, block("2a0a:a440::", 29)?, 443),
                "ANY:[2a0a:a440::/29]:443",
            ),
            (
                "tcp:[2A0A:A440::/29]",
                rule(RuleProtocol::Tcp, block("2a0a:a440::", 29)?, 443),
                "TCP:[2a0a:a440::/29]:443",
            ),
            (
                "1.2.3.4/32:80",
                rule(RuleProtocol::Any, block("1.2.3.4", 32)?, 80),
                "ANY:1.2.3.4/32:80",
            ),
            (
                "tcp:[::1/128]:22",
                rule(RuleProtocol::Tcp, block("::1", 128)?, 22),
                "TCP:[::1/128]:22",
            ),
            (
                "0.0.0.0/0",
                rule(RuleProtocol::Any, block("0.0.0.0", 0)?, 443),
                "ANY:0.0.0.0/0:443",
            ),
            (
                "::/0",
                rule(RuleProtocol::Any, block("::", 0)?, 443),
                "ANY:[::/0]:443",
            ),
            (
                "[2001:DB8::/48]",
                rule(RuleProtocol::Any, block("2001:db8::", 48)?, 443),
                "ANY:[2001:db8::/48]:443",
            ),
        ] {
            let parsed = parsed(text)?;
            assert_eq!(parsed, expected, "{text}");
            assert_eq!(parsed.to_string(), full, "{text}");
            assert_eq!(NetworkRule::parse(full)?, expected, "{full}");
        }
        let policy = NetworkPolicy::Rules(vec![
            parsed("TCP:140.82.112.0/20:22")?,
            parsed("UDP:[2a0a:a440::/29]:443")?,
        ]);
        assert_eq!(
            policy.rules_text(),
            "network=[\"TCP:140.82.112.0/20:22\", \"UDP:[2a0a:a440::/29]:443\"]"
        );
        let message = parsed("140.82.112.1/20")
            .err()
            .map(|error| error.to_string());
        assert_eq!(
            message.as_deref(),
            Some(
                "network rule \"140.82.112.1/20\": the block \"140.82.112.1/20\" has host bits \
                 set; the block of that prefix is \"140.82.112.0/20\""
            )
        );
        Ok(())
    }
}

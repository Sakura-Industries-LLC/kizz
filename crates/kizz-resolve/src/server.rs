// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The spec of an extra DNS server.

use std::{
    fmt,
    net::{IpAddr, Ipv6Addr, SocketAddr},
};

use crate::{HostName, HostNameError};

/// How kizz talks to a DNS server.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Transport {
    /// Plain DNS, no prefix: UDP, and TCP when an answer is truncated. Port 53.
    Plain,
    /// `udp:`: plain DNS over UDP only. Port 53.
    Udp,
    /// `tcp:`: plain DNS over TCP only. Port 53.
    Tcp,
    /// `dot:`: DNS over TLS. Port 853.
    Tls,
    /// `doh:`: DNS over HTTPS, at the path [`DOH_PATH`](Transport::DOH_PATH). Port 443.
    Https,
}

impl Transport {
    /// The path of a DNS over HTTPS query.
    pub const DOH_PATH: &str = "/dns-query";

    /// The port of the transport when a spec names none.
    #[must_use]
    pub fn default_port(self) -> u16 {
        match self {
            Self::Plain | Self::Udp | Self::Tcp => 53,
            Self::Tls => 853,
            Self::Https => 443,
        }
    }

    /// Whether the transport uses TLS, and so can take a `#tls-name`.
    #[must_use]
    pub fn uses_tls(self) -> bool {
        matches!(self, Self::Tls | Self::Https)
    }

    /// The prefix of the transport in a spec, with its colon, or `""` for plain DNS.
    #[must_use]
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Udp => "udp:",
            Self::Tcp => "tcp:",
            Self::Tls => "dot:",
            Self::Https => "doh:",
        }
    }
}

/// An extra DNS server, from a spec `[udp:|tcp:|dot:|doh:]IP[:port][#tls-name]`.
///
/// An IPv6 address with a port is written in brackets, `[2001:db8::1]:53`; without a
/// port the brackets are optional. A TLS transport verifies the server's certificate
/// against the address unless `#tls-name` names the host to verify instead.
/// [`fmt::Display`] writes the spec back in its full form.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DnsServer {
    /// How kizz talks to the server.
    transport: Transport,
    /// The address and port of the server.
    address: SocketAddr,
    /// The name that the server's certificate is verified against.
    tls_name: Option<HostName>,
}

/// An invalid DNS server spec: the spec as given and what is wrong with it.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("invalid DNS server `{spec}`: {problem}")]
pub struct DnsServerError {
    /// The spec as given.
    pub spec: String,
    /// What is wrong with it.
    pub problem: DnsServerProblem,
}

/// What is wrong with a DNS server spec.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum DnsServerProblem {
    /// The spec, or an item of a comma list, is empty.
    #[error("the spec is empty")]
    Empty,
    /// The address is not an IPv4 or IPv6 address.
    #[error("`{0}` is not an IP address")]
    Address(String),
    /// The port is not a number from 1 to 65535.
    #[error("`{0}` is not a port from 1 to 65535")]
    Port(String),
    /// A `#tls-name` follows a transport without TLS.
    #[error("a `#name` needs the prefix `dot:` or `doh:`")]
    NameWithoutTls,
    /// The `#tls-name` is not a host name.
    #[error(transparent)]
    Name(HostNameError),
}

impl DnsServer {
    /// Parse one spec.
    ///
    /// # Errors
    ///
    /// A [`DnsServerError`] that quotes `spec` when it is invalid.
    pub fn parse(spec: &str) -> Result<Self, DnsServerError> {
        parse(spec.trim()).map_err(|problem| {
            DnsServerError {
                spec: spec.to_owned(),
                problem,
            }
        })
    }

    /// Parse a comma list of specs, such as `doh:1.1.1.1,dot:9.9.9.9,8.8.8.8`, in
    /// order. A blank text is an empty list; an empty item is an error.
    ///
    /// # Errors
    ///
    /// The [`DnsServerError`] of the first invalid spec.
    pub fn parse_list(text: &str) -> Result<Vec<Self>, DnsServerError> {
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        text.split(',').map(Self::parse).collect()
    }

    /// How kizz talks to the server.
    #[must_use]
    pub fn transport(&self) -> Transport {
        self.transport
    }

    /// The address and port of the server.
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The name that the server's certificate is verified against, when the spec
    /// names one; the address otherwise.
    #[must_use]
    pub fn tls_name(&self) -> Option<&HostName> {
        self.tls_name.as_ref()
    }
}

/// Parse `spec`, already trimmed.
fn parse(spec: &str) -> Result<DnsServer, DnsServerProblem> {
    if spec.is_empty() {
        return Err(DnsServerProblem::Empty);
    }
    let (transport, rest) = split_transport(spec);
    let (rest, tls_name) = match rest.split_once('#') {
        Some((rest, name)) => {
            if !transport.uses_tls() {
                return Err(DnsServerProblem::NameWithoutTls);
            }
            (
                rest,
                Some(HostName::new(name).map_err(DnsServerProblem::Name)?),
            )
        },
        None => (rest, None),
    };
    let (ip, port) = split_address(rest)?;
    let port = match port {
        Some(port) => parse_port(port)?,
        None => transport.default_port(),
    };
    Ok(DnsServer {
        transport,
        address: SocketAddr::new(ip, port),
        tls_name,
    })
}

/// The transport of `spec` by its prefix, case-insensitive, and the rest.
fn split_transport(spec: &str) -> (Transport, &str) {
    for transport in [
        Transport::Udp,
        Transport::Tcp,
        Transport::Tls,
        Transport::Https,
    ] {
        let prefix = transport.prefix();
        if let Some((head, rest)) = spec.split_at_checked(prefix.len())
            && head.eq_ignore_ascii_case(prefix)
        {
            return (transport, rest);
        }
    }
    (Transport::Plain, spec)
}

/// The address of `text`, `IP[:port]`, and its port text if any.
fn split_address(text: &str) -> Result<(IpAddr, Option<&str>), DnsServerProblem> {
    if let Some(inner) = text.strip_prefix('[') {
        let Some((ip, after)) = inner.split_once(']') else {
            return Err(DnsServerProblem::Address(text.to_owned()));
        };
        let ip = ip
            .parse::<Ipv6Addr>()
            .map_err(|_| DnsServerProblem::Address(text.to_owned()))?;
        let port = match after {
            "" => None,
            _ => {
                Some(
                    after
                        .strip_prefix(':')
                        .ok_or_else(|| DnsServerProblem::Address(text.to_owned()))?,
                )
            },
        };
        return Ok((IpAddr::V6(ip), port));
    }
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Ok((ip, None));
    }
    match text.rsplit_once(':') {
        Some((ip, port)) if !ip.contains(':') => {
            let ip = ip
                .parse::<IpAddr>()
                .map_err(|_| DnsServerProblem::Address(ip.to_owned()))?;
            Ok((ip, Some(port)))
        },
        _ => Err(DnsServerProblem::Address(text.to_owned())),
    }
}

/// The port of `text`, from 1 to 65535.
fn parse_port(text: &str) -> Result<u16, DnsServerProblem> {
    match text.parse::<u16>() {
        Ok(port) if port != 0 && text.bytes().all(|byte| byte.is_ascii_digit()) => Ok(port),
        _ => Err(DnsServerProblem::Port(text.to_owned())),
    }
}

impl fmt::Display for DnsServer {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(f, "{}{}", self.transport.prefix(), self.address)?;
        if let Some(name) = &self.tls_name {
            write!(f, "#{name}")?;
        }
        Ok(())
    }
}

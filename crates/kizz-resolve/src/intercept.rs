// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The interface of DNS interception, with no DNS library.
//!
//! The tracer redirects every DNS call of a traced command to a loopback
//! endpoint of kizz that belongs to that command. The endpoint parses each query
//! into a [`Question`], asks the command's [`Decider`] for a [`Verdict`], and
//! answers, forwards or refuses. Before it sends a forwarded reply it tells the
//! decider what the reply held ([`Forwarded`]), so that the decider can allow the
//! addresses and aliases that came back.
//!
//! An [`EndpointFactory`] opens the [`Endpoint`] of one command for a decider.
//! Nothing here is stored, and nothing is hashed into a step key or the cache
//! check.

use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

/// The record type of a question, as its number on the wire.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct RecordType(pub u16);

impl RecordType {
    /// An IPv4 address.
    pub const A: Self = Self(1);
    /// An IPv6 address.
    pub const AAAA: Self = Self(28);
    /// A canonical name: an alias.
    pub const CNAME: Self = Self(5);
    /// A service binding for HTTPS.
    pub const HTTPS: Self = Self(65);
    /// A service binding.
    pub const SVCB: Self = Self(64);

    /// Whether the type asks for addresses: A or AAAA.
    #[must_use]
    pub const fn is_address(self) -> bool {
        self.0 == Self::A.0 || self.0 == Self::AAAA.0
    }
}

impl fmt::Display for RecordType {
    /// The usual name of a known type, else `TYPE<number>`.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match *self {
            Self::A => f.write_str("A"),
            Self::CNAME => f.write_str("CNAME"),
            Self::AAAA => f.write_str("AAAA"),
            Self::SVCB => f.write_str("SVCB"),
            Self::HTTPS => f.write_str("HTTPS"),
            Self(number) => write!(f, "TYPE{number}"),
        }
    }
}

/// One question of a query: a name and a record type.
///
/// The name is kept as text, lower-cased and without its final dot, and need
/// not be a valid [`HostName`](crate::HostName): a command can ask anything.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Question {
    /// The queried name, normalized.
    name: String,
    /// The record type.
    record_type: RecordType,
}

impl Question {
    /// The question for `name` and `record_type`. The name is lower-cased
    /// (ASCII only) and loses one final dot; the root, `.`, becomes empty.
    #[must_use]
    pub fn new(
        name: &str,
        record_type: RecordType,
    ) -> Self {
        let name = name.strip_suffix('.').unwrap_or(name);
        Self {
            name: name.to_ascii_lowercase(),
            record_type,
        }
    }

    /// The queried name, lower-cased and without its final dot.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The record type.
    #[must_use]
    pub const fn record_type(&self) -> RecordType {
        self.record_type
    }
}

/// The transport of a query, as the command sent it.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum QueryTransport {
    /// A datagram.
    Udp,
    /// A stream.
    Tcp,
}

/// Why a query was refused, as the report names it.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum RefusalReason {
    /// The name is not listed, nor an allowed alias of a listed name.
    Unlisted,
    /// The command runs under `network=False`.
    NetworkFalse,
    /// The asked server is not an allowed DNS server.
    NotAnAllowedDnsServer,
}

impl RefusalReason {
    /// The reason's name in the report: `unlisted`, `network_false` or
    /// `not_an_allowed_dns_server`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unlisted => "unlisted",
            Self::NetworkFalse => "network_false",
            Self::NotAnAllowedDnsServer => "not_an_allowed_dns_server",
        }
    }
}

impl fmt::Display for RefusalReason {
    /// The reason's name ([`Self::as_str`]).
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An address that an answer holds, with the time it may be kept.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct AnsweredAddress {
    /// The address.
    pub address: IpAddr,
    /// Its TTL.
    pub ttl: Duration,
}

/// What the endpoint does with a query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Verdict {
    /// Answer with these addresses, each of the question's family; an empty
    /// list is an empty answer with no error.
    Answer(Vec<AnsweredAddress>),
    /// Forward the query to this upstream server and relay its reply.
    Forward(SocketAddr),
    /// Answer REFUSED, for this reason.
    Refuse(RefusalReason),
}

/// An address record of a forwarded reply: A or AAAA, with its owner name.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct AddressRecord {
    /// The owner name, normalized as [`Question::name`].
    pub owner: String,
    /// The address.
    pub address: IpAddr,
    /// The record's TTL.
    pub ttl: Duration,
}

/// What a forwarded reply held, as far as the decider needs it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Forwarded {
    /// The response code, as its number on the wire: 0 is no error.
    pub response_code: u16,
    /// Each A and AAAA record.
    pub addresses: Vec<AddressRecord>,
    /// Each alias target: of a CNAME record, and of an SVCB or HTTPS record in
    /// alias form, normalized as [`Question::name`].
    pub aliases: Vec<String>,
    /// Each `ipv4hint` and `ipv6hint` address of an SVCB or HTTPS record.
    pub hints: Vec<IpAddr>,
}

/// The answering policy of one command.
///
/// The endpoint calls it from its own threads, so it is shared.
pub trait Decider: Send + Sync + fmt::Debug {
    /// What to do with `question`, which the command sent over `transport` to
    /// the original `server`.
    fn decide(
        &self,
        server: SocketAddr,
        transport: QueryTransport,
        question: &Question,
    ) -> Verdict;

    /// Note what the reply of a forward of `question` to `server` held. The
    /// endpoint calls this before it sends that reply to the command.
    fn forwarded(
        &self,
        server: SocketAddr,
        question: &Question,
        answer: &Forwarded,
    );
}

/// The DNS endpoint of one command. It closes its sockets when dropped.
///
/// `kizz-core` adapts it to the tracer's redirect.
pub trait Endpoint: Send + Sync + fmt::Debug {
    /// The loopback address, of `server`'s family, that answers for the
    /// original `server` over `transport`, or `None` when there is none: as for
    /// an IPv6 server when `::1` is not available, or past the most endpoints
    /// that a command may have.
    fn endpoint(
        &self,
        transport: QueryTransport,
        server: SocketAddr,
    ) -> Option<SocketAddr>;
}

/// Opens the [`Endpoint`] of one command.
pub trait EndpointFactory: Send + Sync + fmt::Debug {
    /// The endpoint of a command that `decider` answers for.
    fn open(
        &self,
        decider: Arc<dyn Decider>,
    ) -> Arc<dyn Endpoint>;
}

/// Unit tests for the question and the reasons.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use super::{Question, RecordType, RefusalReason};

    /// A name is lower-cased and loses one final dot only.
    #[test]
    fn a_question_normalizes_its_name() {
        let question = Question::new("GitHub.COM.", RecordType::AAAA);
        assert_eq!(question.name(), "github.com");
        assert_eq!(question.record_type(), RecordType::AAAA);
        assert_eq!(Question::new(".", RecordType::A).name(), "");
        assert_eq!(Question::new("a..", RecordType::A).name(), "a.");
        assert_eq!(
            Question::new("not a host_name", RecordType::A).name(),
            "not a host_name"
        );
    }

    /// The constants carry their wire numbers, and only A and AAAA ask for
    /// addresses.
    #[test]
    fn record_types_have_their_numbers() {
        assert_eq!(
            [
                RecordType::A,
                RecordType::CNAME,
                RecordType::AAAA,
                RecordType::SVCB,
                RecordType::HTTPS
            ]
            .map(|kind| kind.0),
            [1, 5, 28, 64, 65]
        );
        assert!(RecordType::A.is_address());
        assert!(RecordType::AAAA.is_address());
        assert!(!RecordType::HTTPS.is_address());
        assert_eq!(RecordType::HTTPS.to_string(), "HTTPS");
        assert_eq!(RecordType(16).to_string(), "TYPE16");
    }

    /// The reasons have the names of the report.
    #[test]
    fn reasons_have_their_report_names() {
        assert_eq!(RefusalReason::Unlisted.to_string(), "unlisted");
        assert_eq!(RefusalReason::NetworkFalse.to_string(), "network_false");
        assert_eq!(
            RefusalReason::NotAnAllowedDnsServer.to_string(),
            "not_an_allowed_dns_server"
        );
    }
}

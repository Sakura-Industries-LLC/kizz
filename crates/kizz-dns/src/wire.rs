// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The DNS wire format of the interception endpoint, with `hickory-proto`.
//!
//! Pure functions, with no socket:
//!
//! * [`parse_query`] reads a query into its ID, its flags and its one [`Question`], or a
//!   [`QueryFailure`] that holds the REFUSED reply to send, when one can be built.
//! * [`refused`], [`server_failure`] and [`answer`] build the reply to a query.
//! * [`fit_udp`] fits a reply to the size that the query advertised.
//! * [`read_response`] reads an upstream response into a [`Forwarded`].
//! * [`frame`] and [`unframe`] add and remove the two-byte length of TCP.
//!
//! Bytes that do not parse never panic: they give an error or no reply.

use std::net::IpAddr;

use hickory_proto::{
    op::{Edns, Message, MessageType, OpCode, Query, ResponseCode},
    rr::{
        DNSClass, RData, Record,
        rdata::{A, AAAA, SVCB, svcb::SvcParamValue},
    },
};
use kizz_resolve::{AddressRecord, AnsweredAddress, Forwarded, Question, RecordType};

/// The largest UDP reply to a query without EDNS.
pub const PLAIN_UDP_SIZE: u16 = 512;

/// The payload size that a reply of kizz advertises in its EDNS record.
pub const REPLY_UDP_SIZE: u16 = 1232;

/// The length of a DNS header.
const HEADER_LENGTH: usize = 12;

/// The largest TTL of a record (RFC 2181, section 8).
const MAX_TTL: u32 = 0x7FFF_FFFF;

/// Why a message could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    /// The bytes are not a DNS message.
    #[error("malformed DNS message: {0}")]
    Malformed(String),
    /// The message is a query, where a response was expected.
    #[error("DNS message is not a response")]
    NotAResponse,
    /// The message could not be encoded.
    #[error("cannot encode DNS message: {0}")]
    Encode(String),
}

/// A query that kizz answers: one question of class IN, with opcode QUERY.
#[derive(Clone, Debug)]
pub struct ParsedQuery {
    /// The message ID.
    id: u16,
    /// The recursion-desired bit.
    recursion_desired: bool,
    /// The question, normalized.
    question: Question,
    /// The question as it came, echoed in a reply.
    query: Query,
    /// Whether the query carried an EDNS record.
    edns: bool,
    /// The largest UDP reply that the query accepts.
    udp_size: u16,
}

impl ParsedQuery {
    /// The message ID.
    #[must_use]
    pub const fn id(&self) -> u16 {
        self.id
    }

    /// The recursion-desired bit.
    #[must_use]
    pub const fn recursion_desired(&self) -> bool {
        self.recursion_desired
    }

    /// The one question.
    #[must_use]
    pub const fn question(&self) -> &Question {
        &self.question
    }

    /// The largest UDP reply that the query accepts: 512 bytes without EDNS,
    /// else the advertised payload size, and never less than 512.
    #[must_use]
    pub const fn udp_size(&self) -> u16 {
        self.udp_size
    }
}

/// A message that is not one ordinary query (Q8): another opcode, a question
/// count other than 1, a class other than IN, or bytes that do not parse.
///
/// It holds the REFUSED reply, with the same ID, when one can be built: never
/// for fewer bytes than a header, nor for a message that is a response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryFailure {
    /// The REFUSED reply to send, if any.
    reply: Option<Vec<u8>>,
}

impl QueryFailure {
    /// The REFUSED reply to send, or `None` when no reply is sent.
    #[must_use]
    pub fn reply(&self) -> Option<&[u8]> {
        self.reply.as_deref()
    }
}

/// Reads a query. A message that kizz does not answer gives a
/// [`QueryFailure`].
///
/// # Errors
///
/// Returns a [`QueryFailure`] for a message that is not one ordinary query.
pub fn parse_query(bytes: &[u8]) -> Result<ParsedQuery, QueryFailure> {
    let Some(header) = bytes.get(..HEADER_LENGTH) else {
        return Err(QueryFailure { reply: None });
    };
    if header.get(2).is_some_and(|flags| flags & 0x80 != 0) {
        // A response: never answer it, so that two endpoints cannot loop.
        return Err(QueryFailure { reply: None });
    }
    let Ok(message) = Message::from_vec(bytes) else {
        return Err(QueryFailure {
            reply: refused_header(header),
        });
    };
    let edns = message.edns.is_some();
    let udp_size = message.edns.as_ref().map_or(PLAIN_UDP_SIZE, |edns| {
        edns.max_payload().max(PLAIN_UDP_SIZE)
    });
    let ordinary = message.metadata.op_code == OpCode::Query
        && message.metadata.message_type == MessageType::Query;
    let query = match message.queries.as_slice() {
        [query] if ordinary && query.query_class == DNSClass::IN => query.clone(),
        _ => {
            let mut reply = reply_to(&message, ResponseCode::Refused);
            if let [query] = message.queries.as_slice() {
                reply.add_query(query.clone());
            }
            return Err(QueryFailure {
                reply: reply.to_vec().ok(),
            });
        },
    };
    let question = Question::new(
        &query.name.to_ascii(),
        RecordType(u16::from(query.query_type)),
    );
    Ok(ParsedQuery {
        id: message.metadata.id,
        recursion_desired: message.metadata.recursion_desired,
        question,
        query,
        edns,
        udp_size,
    })
}

/// The REFUSED reply of bytes that hold a header but do not parse: the header
/// with its ID, opcode and recursion-desired bit, and no record.
fn refused_header(header: &[u8]) -> Option<Vec<u8>> {
    let [first, second, flags, ..] = *header else {
        return None;
    };
    // QR, the opcode and RD of the query; RA and REFUSED (5).
    let mut reply = vec![first, second, 0x80 | (flags & 0x79), 0x80 | 5];
    reply.extend_from_slice(&[0; 8]);
    Some(reply)
}

/// An empty response to `message`, with `code`, its ID and opcode, the
/// recursion-desired bit copied and recursion-available set, and an EDNS record
/// when the query had one.
fn reply_to(
    message: &Message,
    code: ResponseCode,
) -> Message {
    let mut reply = Message::error_msg(message.metadata.id, message.metadata.op_code, code);
    reply.metadata.recursion_desired = message.metadata.recursion_desired;
    reply.metadata.recursion_available = true;
    if message.edns.is_some() {
        reply.set_edns(reply_edns());
    }
    reply
}

/// The EDNS record of a reply.
fn reply_edns() -> Edns {
    let mut edns = Edns::new();
    edns.set_max_payload(REPLY_UDP_SIZE);
    edns
}

/// A reply to `query` with `code`, its question and no record.
fn reply_with_code(
    query: &ParsedQuery,
    code: ResponseCode,
) -> Message {
    let mut reply = Message::error_msg(query.id, OpCode::Query, code);
    reply.metadata.recursion_desired = query.recursion_desired;
    reply.metadata.recursion_available = true;
    reply.add_query(query.query.clone());
    if query.edns {
        reply.set_edns(reply_edns());
    }
    reply
}

/// Encodes `message`.
fn encode(message: &Message) -> Result<Vec<u8>, WireError> {
    message
        .to_vec()
        .map_err(|error| WireError::Encode(error.to_string()))
}

/// The REFUSED reply to `query`.
///
/// # Errors
///
/// Returns [`WireError::Encode`] when the reply cannot be encoded.
pub fn refused(query: &ParsedQuery) -> Result<Vec<u8>, WireError> {
    encode(&reply_with_code(query, ResponseCode::Refused))
}

/// The SERVFAIL reply to `query`.
///
/// # Errors
///
/// Returns [`WireError::Encode`] when the reply cannot be encoded.
pub fn server_failure(query: &ParsedQuery) -> Result<Vec<u8>, WireError> {
    encode(&reply_with_code(query, ResponseCode::ServFail))
}

/// The answer to `query`: an A or AAAA record for the question's name for each
/// of `addresses` of the question's family, with its TTL in whole seconds. An
/// address of the other family, or a question of another type, gives no
/// record; no record at all is an empty answer with NOERROR.
///
/// # Errors
///
/// Returns [`WireError::Encode`] when the reply cannot be encoded.
pub fn answer(
    query: &ParsedQuery,
    addresses: &[AnsweredAddress],
) -> Result<Vec<u8>, WireError> {
    let mut reply = reply_with_code(query, ResponseCode::NoError);
    let record_type = query.question.record_type();
    for answered in addresses {
        let ttl = u32::try_from(answered.ttl.as_secs()).map_or(MAX_TTL, |ttl| ttl.min(MAX_TTL));
        let data = match answered.address {
            IpAddr::V4(address) if record_type == RecordType::A => RData::A(A(address)),
            IpAddr::V6(address) if record_type == RecordType::AAAA => RData::AAAA(AAAA(address)),
            IpAddr::V4(_) | IpAddr::V6(_) => continue,
        };
        reply.add_answer(Record::from_rdata(query.query.name.clone(), ttl, data));
    }
    encode(&reply)
}

/// Fits a UDP reply to `limit` bytes (see [`ParsedQuery::udp_size`]).
///
/// A reply that fits is kept. One that does not keeps its header and question,
/// and its EDNS record, with the truncation bit set; one that does not parse
/// keeps its header only, with the truncation bit set and no record. `None`
/// when not even a header can be sent.
#[must_use]
pub fn fit_udp(
    reply: &[u8],
    limit: u16,
) -> Option<Vec<u8>> {
    let limit = usize::from(limit);
    if reply.len() <= limit {
        return Some(reply.to_vec());
    }
    if let Ok(message) = Message::from_vec(reply)
        && let Ok(truncated) = message.truncate().to_vec()
        && truncated.len() <= limit
    {
        return Some(truncated);
    }
    let [first, second, flags, code, ..] = *reply.get(..HEADER_LENGTH)? else {
        return None;
    };
    let mut header = vec![first, second, flags | 0x02, code];
    header.extend_from_slice(&[0; 8]);
    (header.len() <= limit).then_some(header)
}

/// Reads an upstream response into what the decider needs: the response code,
/// each A and AAAA record of the answer section with its owner and TTL, each
/// CNAME target, and for SVCB and HTTPS records the target of the alias form
/// and every `ipv4hint` and `ipv6hint` address. Other sections are not read.
///
/// # Errors
///
/// Returns [`WireError::Malformed`] for bytes that do not parse, and
/// [`WireError::NotAResponse`] for a query.
pub fn read_response(bytes: &[u8]) -> Result<Forwarded, WireError> {
    let message =
        Message::from_vec(bytes).map_err(|error| WireError::Malformed(error.to_string()))?;
    if message.metadata.message_type != MessageType::Response {
        return Err(WireError::NotAResponse);
    }
    let mut forwarded = Forwarded {
        response_code: u16::from(message.metadata.response_code),
        ..Forwarded::default()
    };
    for record in &message.answers {
        match &record.data {
            RData::A(A(address)) => {
                forwarded
                    .addresses
                    .push(address_record(record, IpAddr::V4(*address)));
            },
            RData::AAAA(AAAA(address)) => {
                forwarded
                    .addresses
                    .push(address_record(record, IpAddr::V6(*address)));
            },
            RData::CNAME(target) => forwarded.aliases.push(normalized(&target.0.to_ascii())),
            RData::SVCB(binding) => read_binding(binding, &mut forwarded),
            RData::HTTPS(binding) => read_binding(&binding.0, &mut forwarded),
            _ => {},
        }
    }
    Ok(forwarded)
}

/// The address record of `record`, which holds `address`.
fn address_record(
    record: &Record,
    address: IpAddr,
) -> AddressRecord {
    AddressRecord {
        owner: normalized(&record.name.to_ascii()),
        address,
        ttl: std::time::Duration::from_secs(u64::from(record.ttl)),
    }
}

/// A name normalized as [`Question::name`].
fn normalized(name: &str) -> String {
    Question::new(name, RecordType::A).name().to_owned()
}

/// Notes the alias target and the hints of an SVCB or HTTPS record.
fn read_binding(
    binding: &SVCB,
    forwarded: &mut Forwarded,
) {
    if binding.svc_priority == 0 {
        forwarded
            .aliases
            .push(normalized(&binding.target_name.to_ascii()));
    }
    for (_, value) in &binding.svc_params {
        match value {
            SvcParamValue::Ipv4Hint(hint) => {
                forwarded
                    .hints
                    .extend(hint.0.iter().map(|address| IpAddr::V4(address.0)));
            },
            SvcParamValue::Ipv6Hint(hint) => {
                forwarded
                    .hints
                    .extend(hint.0.iter().map(|address| IpAddr::V6(address.0)));
            },
            _ => {},
        }
    }
}

/// `message` with the two-byte length of TCP before it, or `None` when it is
/// longer than 65535 bytes.
#[must_use]
pub fn frame(message: &[u8]) -> Option<Vec<u8>> {
    let length = u16::try_from(message.len()).ok()?;
    let mut framed = Vec::with_capacity(message.len().saturating_add(2));
    framed.extend_from_slice(&length.to_be_bytes());
    framed.extend_from_slice(message);
    Some(framed)
}

/// The first message of a TCP stream `buffer`, and the number of bytes that it
/// and its length take, or `None` while the buffer does not hold it whole.
#[must_use]
pub fn unframe(buffer: &[u8]) -> Option<(&[u8], usize)> {
    let [high, low, ..] = *buffer else {
        return None;
    };
    let end = usize::from(u16::from_be_bytes([high, low])).checked_add(2)?;
    Some((buffer.get(2..end)?, end))
}

/// Unit tests of the wire format.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
        time::Duration,
    };

    use hickory_proto::{
        op::{Edns, Message, MessageType, OpCode, Query, ResponseCode},
        rr::{
            DNSClass, Name, RData, Record, RecordType as HickoryType,
            rdata::{
                A, AAAA, CNAME, HTTPS, SVCB,
                svcb::{IpHint, SvcParamKey, SvcParamValue},
            },
        },
    };
    use kizz_resolve::{AddressRecord, AnsweredAddress, RecordType};

    use super::{
        PLAIN_UDP_SIZE, WireError, answer, fit_udp, frame, parse_query, read_response, refused,
        server_failure, unframe,
    };

    /// The name `text`, which is valid.
    fn name(text: &str) -> Name {
        Name::from_ascii(text).unwrap()
    }

    /// A query with ID 0x1234 for `text` and `kind`, RD set.
    fn query_message(
        text: &str,
        kind: HickoryType,
    ) -> Message {
        let mut message = Message::new(0x1234, MessageType::Query, OpCode::Query);
        message.metadata.recursion_desired = true;
        message.add_query(Query::query(name(text), kind));
        message
    }

    /// The bytes of `message`.
    fn bytes(message: &Message) -> Vec<u8> {
        message.to_vec().unwrap()
    }

    /// The reply bytes `reply`, parsed.
    fn parsed(reply: &[u8]) -> Message {
        Message::from_vec(reply).unwrap()
    }

    /// A query that hickory builds parses to its ID, flags and question.
    #[test]
    fn a_query_parses_to_its_question() {
        let query = parse_query(&bytes(&query_message("GitHub.COM.", HickoryType::AAAA))).unwrap();
        assert_eq!(query.id(), 0x1234);
        assert!(query.recursion_desired());
        assert_eq!(query.question().name(), "github.com");
        assert_eq!(query.question().record_type(), RecordType::AAAA);
        assert_eq!(query.udp_size(), PLAIN_UDP_SIZE);

        let mut message = query_message("example.org.", HickoryType::HTTPS);
        message.metadata.recursion_desired = false;
        let mut edns = Edns::new();
        edns.set_max_payload(4096);
        message.set_edns(edns);
        let query = parse_query(&bytes(&message)).unwrap();
        assert!(!query.recursion_desired());
        assert_eq!(query.question().record_type(), RecordType::HTTPS);
        assert_eq!(query.udp_size(), 4096);
    }

    /// Each built reply parses back with its code, ID, question and records.
    #[test]
    fn built_replies_parse_back() {
        let query = parse_query(&bytes(&query_message("Example.org.", HickoryType::A))).unwrap();
        for (reply, code) in [
            (refused(&query).unwrap(), ResponseCode::Refused),
            (server_failure(&query).unwrap(), ResponseCode::ServFail),
        ] {
            let reply = parsed(&reply);
            assert_eq!(reply.metadata.id, 0x1234);
            assert_eq!(reply.metadata.message_type, MessageType::Response);
            assert_eq!(reply.metadata.response_code, code);
            assert!(reply.metadata.recursion_desired);
            assert!(reply.metadata.recursion_available);
            assert_eq!(reply.queries, vec![Query::query(
                name("Example.org."),
                HickoryType::A
            )]);
            assert_eq!(reply.answers.len(), 0);
            assert!(reply.edns.is_none());
        }

        let addresses = [
            AnsweredAddress {
                address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
                ttl: Duration::from_secs(60),
            },
            AnsweredAddress {
                address: IpAddr::V6(Ipv6Addr::LOCALHOST),
                ttl: Duration::from_secs(60),
            },
            AnsweredAddress {
                address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)),
                ttl: Duration::from_secs(u64::MAX),
            },
        ];
        let reply = parsed(&answer(&query, &addresses).unwrap());
        assert_eq!(reply.metadata.id, 0x1234);
        assert_eq!(reply.metadata.response_code, ResponseCode::NoError);
        assert_eq!(reply.queries.len(), 1);
        assert_eq!(reply.answers, vec![
            Record::from_rdata(
                name("Example.org."),
                60,
                RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))
            ),
            Record::from_rdata(
                name("Example.org."),
                0x7FFF_FFFF,
                RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))
            ),
        ]);

        let mut message = query_message("example.org.", HickoryType::AAAA);
        message.metadata.recursion_desired = false;
        message.set_edns(Edns::new());
        let query = parse_query(&bytes(&message)).unwrap();
        let reply = parsed(&answer(&query, &addresses).unwrap());
        assert!(!reply.metadata.recursion_desired);
        assert!(reply.metadata.recursion_available);
        assert!(reply.edns.is_some());
        assert_eq!(reply.answers, vec![Record::from_rdata(
            name("example.org."),
            60,
            RData::AAAA(AAAA(Ipv6Addr::LOCALHOST))
        )]);

        let reply = parsed(&answer(&query, &[]).unwrap());
        assert_eq!(reply.metadata.response_code, ResponseCode::NoError);
        assert_eq!(reply.answers.len(), 0);
    }

    /// Another opcode, no or two questions, or another class give REFUSED with
    /// the same ID and opcode, and the question when there is one; a response
    /// gives no reply.
    #[test]
    fn unusual_queries_are_refused() {
        let mut notify = query_message("example.org.", HickoryType::A);
        notify.metadata.op_code = OpCode::Notify;
        let mut two = query_message("example.org.", HickoryType::A);
        two.add_query(Query::query(name("example.com."), HickoryType::A));
        let mut chaos = Query::query(name("version.bind."), HickoryType::TXT);
        chaos.set_query_class(DNSClass::CH);
        let mut chaos_message = Message::new(0x1234, MessageType::Query, OpCode::Query);
        chaos_message.add_query(chaos.clone());
        let mut none = query_message("example.org.", HickoryType::A);
        none.queries.clear();
        for (message, questions) in [(notify, 1), (two, 0), (chaos_message, 1), (none, 0)] {
            let failure = parse_query(&bytes(&message)).unwrap_err();
            let reply = parsed(failure.reply().unwrap());
            assert_eq!(reply.metadata.id, 0x1234);
            assert_eq!(reply.metadata.message_type, MessageType::Response);
            assert_eq!(reply.metadata.op_code, message.metadata.op_code);
            assert_eq!(reply.metadata.response_code, ResponseCode::Refused);
            assert_eq!(reply.queries.len(), questions);
        }

        let mut response = query_message("example.org.", HickoryType::A);
        response.metadata.message_type = MessageType::Response;
        assert_eq!(parse_query(&bytes(&response)).unwrap_err().reply(), None);
    }

    /// Truncated, empty and random bytes give the failure of Q8 and no panic:
    /// no reply without a whole header, else REFUSED with the header's ID.
    #[test]
    fn malformed_queries_never_panic() {
        assert_eq!(parse_query(&[]).unwrap_err().reply(), None);
        assert_eq!(parse_query(&[0x12, 0x34, 0x01]).unwrap_err().reply(), None);

        let whole = bytes(&query_message("example.org.", HickoryType::A));
        for end in 12..whole.len() {
            let failure = parse_query(&whole[..end]).unwrap_err();
            let reply = parsed(failure.reply().unwrap());
            assert_eq!(reply.metadata.id, 0x1234);
            assert_eq!(reply.metadata.response_code, ResponseCode::Refused);
            assert!(reply.metadata.recursion_desired);
            assert_eq!(reply.queries.len(), 0);
        }

        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for length in 0..600_usize {
            let mut random = Vec::with_capacity(length);
            while random.len() < length {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                random.extend_from_slice(&state.to_be_bytes());
            }
            random.truncate(length);
            if let Err(failure) = parse_query(&random)
                && let Some(reply) = failure.reply()
            {
                assert_eq!(reply.get(..2), random.get(..2));
            }
            let _forwarded = read_response(&random);
            let _fitted = fit_udp(&random, PLAIN_UDP_SIZE);
            let _unframed = unframe(&random);
        }
    }

    /// A response with a CNAME chain gives its addresses and both aliases.
    #[test]
    fn a_cname_chain_gives_its_aliases_and_addresses() {
        let mut message = query_message("www.example.org.", HickoryType::A).into_response();
        message.add_answer(Record::from_rdata(
            name("www.example.org."),
            300,
            RData::CNAME(CNAME(name("Edge.Example.NET."))),
        ));
        message.add_answer(Record::from_rdata(
            name("edge.example.net."),
            30,
            RData::CNAME(CNAME(name("a.cdn.example."))),
        ));
        message.add_answer(Record::from_rdata(
            name("A.cdn.example."),
            20,
            RData::A(A(Ipv4Addr::new(198, 51, 100, 7))),
        ));
        message.add_additional(Record::from_rdata(
            name("other.example."),
            20,
            RData::A(A(Ipv4Addr::new(203, 0, 113, 9))),
        ));
        let forwarded = read_response(&bytes(&message)).unwrap();
        assert_eq!(forwarded.response_code, 0);
        assert_eq!(forwarded.aliases, ["edge.example.net", "a.cdn.example"]);
        assert_eq!(forwarded.addresses, [AddressRecord {
            owner: "a.cdn.example".to_owned(),
            address: IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)),
            ttl: Duration::from_secs(20),
        }]);
        assert_eq!(forwarded.hints.len(), 0);
    }

    /// An HTTPS record in alias form gives its target, and none of its own
    /// owner; a service form record gives both hints and no alias.
    #[test]
    fn https_records_give_their_aliases_and_hints() {
        let mut message = query_message("example.org.", HickoryType::HTTPS).into_response();
        message.add_answer(Record::from_rdata(
            name("example.org."),
            300,
            RData::HTTPS(HTTPS(SVCB::new(0, name("Pool.Example.NET."), Vec::new()))),
        ));
        let forwarded = read_response(&bytes(&message)).unwrap();
        assert_eq!(forwarded.aliases, ["pool.example.net"]);
        assert_eq!(forwarded.addresses.len(), 0);
        assert_eq!(forwarded.hints.len(), 0);

        let mut message = query_message("example.org.", HickoryType::HTTPS).into_response();
        message.add_answer(Record::from_rdata(
            name("example.org."),
            300,
            RData::HTTPS(HTTPS(SVCB::new(1, name("."), vec![
                (
                    SvcParamKey::Ipv4Hint,
                    SvcParamValue::Ipv4Hint(IpHint(vec![
                        A(Ipv4Addr::new(192, 0, 2, 10)),
                        A(Ipv4Addr::new(192, 0, 2, 11)),
                    ])),
                ),
                (
                    SvcParamKey::Ipv6Hint,
                    SvcParamValue::Ipv6Hint(IpHint(vec![AAAA(Ipv6Addr::new(
                        0x2001, 0xDB8, 0, 0, 0, 0, 0, 1,
                    ))])),
                ),
            ]))),
        ));
        message.metadata.response_code = ResponseCode::NoError;
        let forwarded = read_response(&bytes(&message)).unwrap();
        assert_eq!(forwarded.aliases.len(), 0);
        assert_eq!(forwarded.addresses.len(), 0);
        assert_eq!(forwarded.hints, [
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11)),
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xDB8, 0, 0, 0, 0, 0, 1)),
        ]);
    }

    /// The response code is read, and a query or bad bytes are errors.
    #[test]
    fn a_response_gives_its_code_and_a_query_is_refused() {
        let mut message = query_message("missing.example.", HickoryType::A).into_response();
        message.metadata.response_code = ResponseCode::NXDomain;
        assert_eq!(read_response(&bytes(&message)).unwrap().response_code, 3);
        let query = bytes(&query_message("example.org.", HickoryType::A));
        assert!(matches!(
            read_response(&query),
            Err(WireError::NotAResponse)
        ));
        assert!(matches!(read_response(&[]), Err(WireError::Malformed(_))));
        assert!(matches!(
            read_response(&query[..15]),
            Err(WireError::Malformed(_))
        ));
    }

    /// A reply that does not fit is truncated to its question with TC set; one
    /// that fits is kept; a header alone is the last resort.
    #[test]
    fn a_large_udp_reply_is_truncated() {
        let query = parse_query(&bytes(&query_message("example.org.", HickoryType::A))).unwrap();
        let addresses: Vec<AnsweredAddress> = (0..64_u8)
            .map(|last| {
                AnsweredAddress {
                    address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, last)),
                    ttl: Duration::from_secs(60),
                }
            })
            .collect();
        let full = answer(&query, &addresses).unwrap();
        assert!(full.len() > usize::from(PLAIN_UDP_SIZE));
        assert_eq!(fit_udp(&full, 4096).unwrap(), full);
        let fitted = fit_udp(&full, query.udp_size()).unwrap();
        assert!(fitted.len() <= usize::from(PLAIN_UDP_SIZE));
        let fitted = parsed(&fitted);
        assert!(fitted.metadata.truncation);
        assert_eq!(fitted.metadata.id, 0x1234);
        assert_eq!(fitted.queries.len(), 1);
        assert_eq!(fitted.answers.len(), 0);

        let mut garbage = full.clone();
        garbage.truncate(600);
        let header = fit_udp(&garbage, PLAIN_UDP_SIZE).unwrap();
        assert_eq!(header.len(), 12);
        let header = parsed(&header);
        assert!(header.metadata.truncation);
        assert_eq!(header.metadata.id, 0x1234);
        assert_eq!(header.queries.len(), 0);
    }

    /// TCP framing adds and removes the two-byte length.
    #[test]
    fn tcp_framing_round_trips() {
        let message = bytes(&query_message("example.org.", HickoryType::A));
        let mut stream = frame(&message).unwrap();
        assert_eq!(
            stream.get(..2),
            Some(&u16::try_from(message.len()).unwrap().to_be_bytes()[..])
        );
        stream.extend_from_slice(&frame(b"ab").unwrap());
        let (first, used) = unframe(&stream).unwrap();
        assert_eq!(first, message);
        assert_eq!(unframe(&stream[used..]), Some((&b"ab"[..], 4)));
        assert_eq!(unframe(&stream[..used.saturating_sub(1)]), None);
        assert_eq!(unframe(&[0]), None);
        assert_eq!(unframe(&[]), None);
        assert_eq!(unframe(&[0, 0]), Some((&[][..], 2)));
        assert_eq!(frame(&vec![0; 65_536]), None);
        assert!(frame(&vec![0; 65_535]).is_some());
    }
}

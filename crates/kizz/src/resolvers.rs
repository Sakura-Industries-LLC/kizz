// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The resolvers of kizz's own name lookups ("DNS servers" in `architecture.md`):
//! the binary builds the set for `kizz build` and `kizz run` from the extra servers
//! of `--dns-server` and `KIZZ_DNS_SERVERS`.
//!
//! The system resolver is always in the set, first, and each extra server adds one
//! resolver beside it; no server replaces another. The set starts nothing when it is
//! made: the resolvers of `kizz_dns`, each with its own thread, start together the
//! first time the engine asks for them, so a build that looks up no name starts no
//! resolver thread and reads no resolver configuration. A resolver that cannot start
//! stays in the set as one that answers every name with its failure, so the others
//! still serve: a name is unresolved only when no resolver gives an address for it.
//! The servers serve kizz's own lookups only and are never added to the allow-list of
//! any command.
//!
//! `kizz build` and `kizz run` make their set once, right after parsing, and pass it
//! to the engine of the command through its options
//! ([`crate::build::EngineOptions`]).

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    sync::{Arc, OnceLock},
};

use kizz_core::NameLookups;
use kizz_dns::{DnsError, DnsLookup, SYSTEM_RESOLVER};
use kizz_resolve::{DnsServer, HostName, LookupError, NameLookup};

/// One resolver of the set, before it starts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Member<'set> {
    /// The system resolver: `/etc/resolv.conf` and `/etc/hosts`.
    System,
    /// An extra server of `--dns-server` or `KIZZ_DNS_SERVERS`.
    Server(&'set DnsServer),
}

impl Member<'_> {
    /// The name of the resolver in messages, as `kizz_dns` names it.
    fn name(self) -> String {
        match self {
            Self::System => SYSTEM_RESOLVER.to_owned(),
            Self::Server(server) => server.to_string(),
        }
    }
}

/// A resolver that could not start: it answers every name with the failure.
#[derive(Debug)]
struct FailedStart {
    /// The name of the resolver in messages.
    name: String,
    /// Why it could not start.
    reason: String,
}

impl NameLookup for FailedStart {
    fn name(&self) -> &str {
        &self.name
    }

    fn lookup(
        &self,
        names: &[HostName],
    ) -> Vec<Result<BTreeSet<IpAddr>, LookupError>> {
        names
            .iter()
            .map(|name| {
                Err(LookupError::ServerFailure {
                    resolver: self.name.clone(),
                    name: name.clone(),
                    reason: format!("the resolver could not start: {}", self.reason),
                })
            })
            .collect()
    }
}

/// The set of resolvers of one `kizz build` or `kizz run`, started on first use.
pub(crate) struct Resolvers {
    /// The extra servers, without duplicates, in order.
    servers: Vec<DnsServer>,
    /// The caller environment, whose `SSL_CERT_FILE` and `SSL_CERT_DIR` the TLS of an
    /// extra server trusts.
    environment: BTreeMap<String, String>,
    /// The resolvers once started.
    started: OnceLock<Vec<Arc<dyn NameLookup>>>,
}

impl Resolvers {
    /// The set of the system resolver and of `servers`, with the caller environment
    /// `environment`; nothing starts yet.
    pub(crate) fn new(
        servers: Vec<DnsServer>,
        environment: BTreeMap<String, String>,
    ) -> Self {
        Self {
            servers,
            environment,
            started: OnceLock::new(),
        }
    }

    /// The resolvers of the set, in order: the system resolver, then each extra
    /// server.
    pub(crate) fn members(&self) -> Vec<Member<'_>> {
        std::iter::once(Member::System)
            .chain(self.servers.iter().map(Member::Server))
            .collect()
    }

    /// The started resolvers, in the order of [`Resolvers::members`], which the first
    /// call starts and later calls share. A resolver that cannot start is a
    /// [`FailedStart`] one that fails every name with its error, so it never keeps the
    /// others from serving.
    fn started_lookups(&self) -> &[Arc<dyn NameLookup>] {
        self.lookups_with(|member| {
            Ok(match member {
                Member::System => {
                    Arc::new(DnsLookup::system().map_err(|error| error_text(&error))?)
                },
                Member::Server(server) => {
                    Arc::new(
                        DnsLookup::server(server, &self.environment)
                            .map_err(|error| error_text(&error))?,
                    )
                },
            })
        })
    }

    /// [`Resolvers::started_lookups`], each member started by `start`, which gives
    /// the resolver or why it could not start.
    fn lookups_with(
        &self,
        start: impl Fn(Member<'_>) -> Result<Arc<dyn NameLookup>, String>,
    ) -> &[Arc<dyn NameLookup>] {
        self.started.get_or_init(|| {
            self.members()
                .into_iter()
                .map(|member| {
                    start(member).unwrap_or_else(|reason| -> Arc<dyn NameLookup> {
                        Arc::new(FailedStart {
                            name: member.name(),
                            reason,
                        })
                    })
                })
                .collect()
        })
    }

    /// Whether the resolvers have started.
    #[cfg(test)]
    fn has_started(&self) -> bool {
        self.started.get().is_some()
    }
}

impl NameLookups for Resolvers {
    fn lookups(&self) -> Vec<Arc<dyn NameLookup>> {
        self.started_lookups().to_vec()
    }
}

/// The message of the start failure `error`.
fn error_text(error: &DnsError) -> String {
    error.to_string()
}

impl std::fmt::Debug for Resolvers {
    fn fmt(
        &self,
        formatter: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        formatter
            .debug_struct("Resolvers")
            .field("servers", &self.servers)
            .field("started", &self.started.get().is_some())
            .finish_non_exhaustive()
    }
}

/// Unit tests for the set of resolvers.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and unwrap"
)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        net::IpAddr,
        sync::Arc,
    };

    use kizz_core::NameLookups;
    use kizz_resolve::{DnsServer, HostName, LookupError, fake::FakeLookup};

    use super::{Member, Resolvers};

    /// The server of the valid spec `spec`.
    fn server(spec: &str) -> DnsServer {
        DnsServer::parse(spec).unwrap()
    }

    /// Without an extra server, the set holds the system resolver alone, and making
    /// it starts nothing.
    #[test]
    fn the_system_resolver_alone() {
        let resolvers = Resolvers::new(Vec::new(), BTreeMap::new());
        assert_eq!(resolvers.members(), [Member::System]);
        assert!(!resolvers.has_started());
    }

    /// With extra servers, the system resolver comes first and each server follows,
    /// in order; making the set starts nothing.
    #[test]
    fn the_system_resolver_and_the_extra_servers() {
        let first = server("8.8.8.8");
        let second = server("dot:9.9.9.9");
        let resolvers = Resolvers::new(vec![first.clone(), second.clone()], BTreeMap::new());
        assert_eq!(resolvers.members(), [
            Member::System,
            Member::Server(&first),
            Member::Server(&second)
        ]);
        assert!(!resolvers.has_started());
    }

    /// A resolver that cannot start stays in the set, by its name, and fails every
    /// name with its reason, while the others still answer; the set starts once and
    /// is shared by later calls.
    #[test]
    fn a_resolver_that_cannot_start_leaves_the_others() {
        let extra = server("8.8.8.8");
        let resolvers = Resolvers::new(vec![extra.clone()], BTreeMap::new());
        let name = HostName::new("a.example").unwrap();
        let address: IpAddr = "192.0.2.1".parse().unwrap();
        let started = resolvers.lookups_with(|member| {
            match member {
                Member::System => Err("no thread".to_owned()),
                Member::Server(_) => {
                    Ok(Arc::new(
                        FakeLookup::new("8.8.8.8:53").answer(&name, [address]),
                    ))
                },
            }
        });
        assert_eq!(started.len(), 2);
        assert_eq!(started[0].name(), "system resolver");
        assert_eq!(started[0].lookup(std::slice::from_ref(&name)), [Err(
            LookupError::ServerFailure {
                resolver: "system resolver".to_owned(),
                name: name.clone(),
                reason: "the resolver could not start: no thread".to_owned(),
            }
        )]);
        assert_eq!(started[1].lookup(std::slice::from_ref(&name)), [Ok(
            BTreeSet::from([address])
        )]);
        assert!(resolvers.has_started());
        let shared = NameLookups::lookups(&resolvers);
        assert_eq!(shared.len(), 2);
        assert!(Arc::ptr_eq(&shared[1], &started[1]));
        assert_eq!(Member::Server(&extra).name(), extra.to_string());
    }
}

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
//! The set also gives the engine the nameservers of `/etc/resolv.conf`, which every
//! list of rules allows on UDP and TCP port 53: the file is read once, the first time
//! the engine asks, and a file that is missing, unreadable or names no server gives
//! none.
//!
//! `kizz build` and `kizz run` make their set once, right after parsing, and pass it
//! to the engine of the command through its options
//! ([`crate::build::EngineOptions`]).

use std::{
    collections::BTreeMap,
    net::IpAddr,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use kizz_core::{NameLookups, SystemNameservers};
use kizz_dns::{DnsError, DnsLookup, SYSTEM_RESOLVER};
use kizz_resolve::{Addresses, DnsServer, HostName, LookupError, NameLookup, nameservers};

/// The resolver configuration of the system, whose nameservers the allow-lists get.
const RESOLV_CONF: &str = "/etc/resolv.conf";

/// What the engine of `kizz build` and `kizz run` gets from the binary: the
/// resolvers of kizz's own lookups and the nameservers that the allow-lists get.
pub trait ResolverSet: NameLookups + SystemNameservers + Send {}

impl<T: NameLookups + SystemNameservers + Send> ResolverSet for T {}

/// The set of a command that looks no name up: no resolver and no nameserver.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NoResolvers;

impl NameLookups for NoResolvers {
    fn lookups(&self) -> Vec<Arc<dyn NameLookup>> {
        Vec::new()
    }
}

impl SystemNameservers for NoResolvers {
    fn nameservers(&self) -> Vec<IpAddr> {
        Vec::new()
    }
}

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
    ) -> Vec<Result<Addresses, LookupError>> {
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
    /// The resolver configuration whose nameservers the allow-lists get:
    /// [`RESOLV_CONF`], or the file of the developer variable
    /// [`crate::environment::TEST_RESOLV_CONF`], or another file in the unit tests.
    resolv_conf: PathBuf,
    /// The nameservers of `resolv_conf` once read.
    nameservers: OnceLock<Vec<IpAddr>>,
    /// The port at which the system resolver asks the nameservers of `resolv_conf`,
    /// without `/etc/hosts`, when the developer variable replaces the system
    /// configuration; `None` for the real system resolver.
    test_port: Option<u16>,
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
            nameservers: OnceLock::new(),
            resolv_conf: PathBuf::from(RESOLV_CONF),
            test_port: None,
        }
    }

    /// The set, whose nameservers come from the file `resolv_conf` instead of
    /// [`RESOLV_CONF`].
    #[cfg(test)]
    fn with_resolv_conf(
        self,
        resolv_conf: PathBuf,
    ) -> Self {
        Self {
            resolv_conf,
            ..self
        }
    }

    /// The set, whose system resolver is configured by the file `resolv_conf` and asks
    /// its nameservers at `port`, without `/etc/hosts`, and whose nameservers come
    /// from that file: the developer variable
    /// [`crate::environment::TEST_RESOLV_CONF`], which only debug builds read.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn with_test_system(
        self,
        resolv_conf: PathBuf,
        port: u16,
    ) -> Self {
        Self {
            resolv_conf,
            test_port: Some(port),
            ..self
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
                    Arc::new(self.start_system().map_err(|error| error_text(&error))?)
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

    /// The system resolver: the real one, or that of the developer variable.
    fn start_system(&self) -> Result<DnsLookup, DnsError> {
        match self.test_port {
            None => DnsLookup::system(),
            Some(port) => {
                // A file that cannot be read names no nameserver, which `system_at`
                // refuses with its reason.
                let text = std::fs::read_to_string(&self.resolv_conf).unwrap_or_default();
                DnsLookup::system_at(&text, port)
            },
        }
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

impl SystemNameservers for Resolvers {
    fn nameservers(&self) -> Vec<IpAddr> {
        self.nameservers
            .get_or_init(|| {
                std::fs::read_to_string(&self.resolv_conf).map_or_default(|text| nameservers(&text))
            })
            .clone()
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
    use std::{collections::BTreeMap, fs, net::IpAddr, sync::Arc, time::Duration};

    use kizz_core::{NameLookups, SystemNameservers};
    use kizz_resolve::{DnsServer, HostName, LookupError, fake::FakeLookup};

    use super::{Member, Resolvers};

    /// The TTL of the fake's answers.
    const TTL: Duration = Duration::from_secs(300);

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
                    Ok(Arc::new(FakeLookup::new("8.8.8.8:53").answer(
                        &name,
                        [address],
                        TTL,
                    )))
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
            BTreeMap::from([(address, TTL)])
        )]);
        assert!(resolvers.has_started());
        let shared = NameLookups::lookups(&resolvers);
        assert_eq!(shared.len(), 2);
        assert!(Arc::ptr_eq(&shared[1], &started[1]));
        assert_eq!(Member::Server(&extra).name(), extra.to_string());
    }

    /// The nameservers are those of the resolver configuration alone, never an
    /// extra server; the file is read once, so a later change is not seen.
    #[test]
    fn the_nameservers_of_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("resolv.conf");
        fs::write(&file, "nameserver 127.0.0.1\nnameserver ::1\n").unwrap();
        let resolvers = Resolvers::new(vec![server("127.0.0.3")], BTreeMap::new())
            .with_resolv_conf(file.clone());
        let expected: Vec<IpAddr> = vec!["127.0.0.1".parse().unwrap(), "::1".parse().unwrap()];
        assert_eq!(resolvers.nameservers(), expected);
        fs::write(&file, "nameserver 127.0.0.2\n").unwrap();
        assert_eq!(resolvers.nameservers(), expected);
        assert!(!resolvers.has_started());
    }

    /// A missing file, or one that names no server, gives no nameserver.
    #[test]
    fn no_file_or_no_server_gives_none() {
        let dir = tempfile::tempdir().unwrap();
        let missing = Resolvers::new(vec![server("127.0.0.3")], BTreeMap::new())
            .with_resolv_conf(dir.path().join("missing"));
        assert_eq!(missing.nameservers(), Vec::<IpAddr>::new());
        let file = dir.path().join("resolv.conf");
        fs::write(&file, "search example\noptions ndots:1\n").unwrap();
        let empty = Resolvers::new(Vec::new(), BTreeMap::new()).with_resolv_conf(file);
        assert_eq!(empty.nameservers(), Vec::<IpAddr>::new());
    }

    /// The developer variable's set takes its nameservers from its file, and its
    /// system resolver asks them at its port: an unreadable file leaves a system
    /// resolver that fails every name, by its name.
    #[test]
    fn the_test_system_replaces_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("resolv.conf");
        fs::write(&file, "nameserver 127.0.0.9\n").unwrap();
        let resolvers = Resolvers::new(Vec::new(), BTreeMap::new()).with_test_system(file, 5353);
        assert_eq!(resolvers.nameservers(), vec![
            "127.0.0.9".parse::<IpAddr>().unwrap()
        ]);
        assert!(!resolvers.has_started());
        let missing = Resolvers::new(Vec::new(), BTreeMap::new())
            .with_test_system(dir.path().join("missing"), 5353);
        let name = HostName::new("a.example").unwrap();
        let started = NameLookups::lookups(&missing);
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].name(), "system resolver");
        assert!(started[0].lookup(std::slice::from_ref(&name))[0].is_err());
    }
}

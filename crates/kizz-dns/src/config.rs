// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The hickory configuration of a resolver: its nameservers, its options, and the
//! TLS of its encrypted transports.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use hickory_resolver::config::{
    ConnectionConfig, LookupIpStrategy, NameServerConfig, ProtocolConfig, ResolveHosts,
    ResolverConfig, ResolverOpts,
};
use kizz_resolve::{DnsServer, Transport};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, pem::PemObject},
};

/// The variable that names a file of trusted certificates, as the HTTP fetcher reads
/// it.
const SSL_CERT_FILE: &str = "SSL_CERT_FILE";

/// The variable that names directories of trusted certificates, separated by colons,
/// as the HTTP fetcher reads it.
const SSL_CERT_DIR: &str = "SSL_CERT_DIR";

/// The certificate bundles of the Linux distributions, in the order they are tried
/// when neither [`SSL_CERT_FILE`] nor [`SSL_CERT_DIR`] is set; the first that exists
/// is the system trust store. The HTTP fetcher tries the same.
const SYSTEM_BUNDLES: [&str; 6] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "/etc/pki/tls/cacert.pem",
    "/etc/ssl/cert.pem",
];

/// The certificate directories that are read when no bundle of [`SYSTEM_BUNDLES`]
/// exists.
const SYSTEM_DIRECTORIES: [&str; 2] = ["/etc/ssl/certs", "/etc/pki/tls/certs"];

/// The largest file that is read as certificates; a larger one is skipped.
const LARGEST_CERTIFICATE_FILE: u64 = 16 * 1024 * 1024;

/// Where the trusted certificates come from: [`SSL_CERT_FILE`] and the directories of
/// [`SSL_CERT_DIR`] of `environment` when either is set, else the system trust store.
pub(crate) fn certificate_sources(environment: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let value = |name: &str| {
        environment
            .get(name)
            .filter(|value| !value.trim().is_empty())
    };
    let file = value(SSL_CERT_FILE).map(PathBuf::from);
    let directories: Vec<PathBuf> = value(SSL_CERT_DIR).map_or_default(|list| {
        list.split(':')
            .filter(|directory| !directory.is_empty())
            .map(PathBuf::from)
            .collect()
    });
    if file.is_some() || !directories.is_empty() {
        return file.into_iter().chain(directories).collect();
    }
    SYSTEM_BUNDLES
        .iter()
        .map(Path::new)
        .find(|bundle| bundle.is_file())
        .map_or_else(
            || SYSTEM_DIRECTORIES.iter().map(PathBuf::from).collect(),
            |bundle| vec![bundle.to_path_buf()],
        )
}

/// The trusted certificates of `sources`, each a PEM file or a directory of PEM
/// files, without repeats. A source that cannot be read adds nothing.
pub(crate) fn load_certificates(sources: &[PathBuf]) -> Vec<CertificateDer<'static>> {
    let mut seen = BTreeSet::new();
    let mut certificates = Vec::new();
    for source in sources {
        let files = if source.is_dir() {
            directory_files(source)
        } else {
            vec![source.clone()]
        };
        for file in files {
            for certificate in file_certificates(&file) {
                if seen.insert(certificate.as_ref().to_vec()) {
                    certificates.push(certificate);
                }
            }
        }
    }
    certificates
}

/// The files of `directory`, sorted, symbolic links followed; none when it cannot be
/// read.
fn directory_files(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
}

/// The certificates of the PEM file `file`; none when it cannot be read or is larger
/// than [`LARGEST_CERTIFICATE_FILE`].
fn file_certificates(file: &Path) -> Vec<CertificateDer<'static>> {
    let small = fs::metadata(file).is_ok_and(|metadata| metadata.len() <= LARGEST_CERTIFICATE_FILE);
    let Some(bytes) = small.then(|| fs::read(file).ok()).flatten() else {
        return Vec::new();
    };
    pem_certificates(&bytes)
}

/// The certificates of the PEM text `pem`, up to its first malformed item.
pub(crate) fn pem_certificates(pem: &[u8]) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_slice_iter(pem)
        .map_while(Result::ok)
        .collect()
}

/// The TLS client configuration of a resolver: the cryptography of `aws-lc-rs`, the
/// safe default protocol versions, and `roots` as the only trusted certificates.
///
/// # Errors
///
/// The reason when `rustls` refuses the configuration.
pub(crate) fn tls_config(roots: Vec<CertificateDer<'static>>) -> Result<ClientConfig, String> {
    let mut store = RootCertStore::empty();
    store.add_parsable_certificates(roots);
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("cannot set up TLS: {error}"))?
        .with_root_certificates(store)
        .with_no_client_auth();
    Ok(config)
}

/// The hickory configuration of the extra DNS server `server`: its address, and one
/// connection for each protocol of its transport, at its port. A TLS transport
/// verifies the certificate against the spec's `#tls-name`, or else the address.
pub(crate) fn name_server(server: &DnsServer) -> NameServerConfig {
    let address = server.address();
    let tls_name: Arc<str> = server.tls_name().map_or_else(
        || Arc::from(address.ip().to_string()),
        |name| Arc::from(name.as_ref()),
    );
    let protocols = match server.transport() {
        Transport::Plain => vec![ProtocolConfig::Udp, ProtocolConfig::Tcp],
        Transport::Udp => vec![ProtocolConfig::Udp],
        Transport::Tcp => vec![ProtocolConfig::Tcp],
        Transport::Tls => {
            vec![ProtocolConfig::Tls {
                server_name: tls_name,
            }]
        },
        Transport::Https => {
            vec![ProtocolConfig::Https {
                server_name: tls_name,
                path: Arc::from(Transport::DOH_PATH),
            }]
        },
    };
    let connections = protocols
        .into_iter()
        .map(|protocol| at_port(ConnectionConfig::new(protocol), address.port()))
        .collect();
    NameServerConfig::new(address.ip(), true, connections)
}

/// `connection`, at the port `port`.
fn at_port(
    mut connection: ConnectionConfig,
    port: u16,
) -> ConnectionConfig {
    connection.port = port;
    connection
}

/// The configuration of the system resolver of the `resolv.conf` text `text`, with
/// each nameserver asked at `port` in place of 53: for tests, those of the crate and
/// those of the `kizz` binary through its developer variable.
///
/// # Errors
///
/// The reason when `text` names no nameserver.
pub(crate) fn system_text(
    text: &str,
    port: u16,
) -> Result<(ResolverConfig, ResolverOpts), String> {
    let (config, options) = hickory_resolver::system_conf::parse_resolv_conf(text)
        .map_err(|error| format!("cannot read the resolver configuration: {error}"))?;
    let (domain, search, servers) = config.into_parts();
    let servers = servers
        .into_iter()
        .map(|server| {
            let connections = server
                .connections
                .into_iter()
                .map(|connection| at_port(connection, port))
                .collect();
            NameServerConfig::new(server.ip, server.trust_negative_responses, connections)
        })
        .collect();
    Ok((ResolverConfig::from_parts(domain, search, servers), options))
}

/// The configuration of the system resolver: that of `/etc/resolv.conf`, or none,
/// with hickory's default options, when the file is missing, unreadable or names no
/// nameserver.
pub(crate) fn system() -> (ResolverConfig, ResolverOpts) {
    hickory_resolver::system_conf::read_system_conf().unwrap_or_else(|_| {
        (
            ResolverConfig::from_name_servers(Vec::new()),
            ResolverOpts::default(),
        )
    })
}

/// `options`, as kizz uses them: A and AAAA records together, at most `timeout` for a
/// request, and `/etc/hosts` only when `hosts` says so.
pub(crate) fn options(
    mut options: ResolverOpts,
    timeout: Duration,
    hosts: bool,
) -> ResolverOpts {
    options.ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
    options.timeout = options.timeout.min(timeout);
    options.use_hosts_file = if hosts {
        ResolveHosts::Always
    } else {
        ResolveHosts::Never
    };
    options
}

/// Unit tests of the mapping of each DNS server spec to the hickory configuration.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::{collections::BTreeMap, net::IpAddr, sync::Arc, time::Duration};

    use hickory_resolver::config::{LookupIpStrategy, ProtocolConfig, ResolveHosts, ResolverOpts};
    use kizz_resolve::DnsServer;

    use super::{certificate_sources, name_server, options, pem_certificates};

    /// The protocols and ports of the connections of the server of `spec`.
    fn connections(spec: &str) -> (IpAddr, Vec<(ProtocolConfig, u16)>) {
        let config = name_server(&DnsServer::parse(spec).unwrap());
        let connections = config
            .connections
            .iter()
            .map(|connection| (connection.protocol.clone(), connection.port))
            .collect();
        (config.ip, connections)
    }

    #[test]
    fn plain_dns_is_udp_and_then_tcp_on_port_53() {
        let (ip, connections) = connections("8.8.8.8");
        assert_eq!(ip, "8.8.8.8".parse::<IpAddr>().unwrap());
        assert_eq!(connections, [
            (ProtocolConfig::Udp, 53),
            (ProtocolConfig::Tcp, 53)
        ]);
    }

    #[test]
    fn udp_and_tcp_prefixes_keep_one_protocol_and_the_port() {
        assert_eq!(connections("udp:127.0.0.1:5353").1, [(
            ProtocolConfig::Udp,
            5353
        )]);
        assert_eq!(connections("tcp:[::1]:5300").1, [(
            ProtocolConfig::Tcp,
            5300
        )]);
        assert_eq!(
            connections("tcp:[::1]:5300").0,
            "::1".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn tls_verifies_the_address_unless_a_name_is_given() {
        assert_eq!(connections("dot:9.9.9.9").1, [(
            ProtocolConfig::Tls {
                server_name: Arc::from("9.9.9.9")
            },
            853
        )]);
        assert_eq!(connections("dot:9.9.9.9:8853#dns.quad9.net").1, [(
            ProtocolConfig::Tls {
                server_name: Arc::from("dns.quad9.net")
            },
            8853
        )]);
        assert_eq!(connections("dot:2001:db8::1").1, [(
            ProtocolConfig::Tls {
                server_name: Arc::from("2001:db8::1")
            },
            853
        )]);
    }

    #[test]
    fn https_asks_at_the_dns_query_path() {
        assert_eq!(connections("doh:1.1.1.1").1, [(
            ProtocolConfig::Https {
                server_name: Arc::from("1.1.1.1"),
                path: Arc::from("/dns-query"),
            },
            443
        )]);
        assert_eq!(
            connections("DoH:[2001:db8::2]:8443#Cloudflare-DNS.com").1,
            [(
                ProtocolConfig::Https {
                    server_name: Arc::from("cloudflare-dns.com"),
                    path: Arc::from("/dns-query"),
                },
                8443
            )]
        );
    }

    #[test]
    fn options_ask_for_both_families_within_the_timeout() {
        let short = options(ResolverOpts::default(), Duration::from_secs(1), true);
        assert_eq!(short.ip_strategy, LookupIpStrategy::Ipv4AndIpv6);
        assert_eq!(short.timeout, Duration::from_secs(1));
        assert!(matches!(short.use_hosts_file, ResolveHosts::Always));
        let mut slow = ResolverOpts::default();
        slow.timeout = Duration::from_secs(2);
        let kept = options(slow, Duration::from_secs(5), false);
        assert_eq!(kept.timeout, Duration::from_secs(2));
        assert!(matches!(kept.use_hosts_file, ResolveHosts::Never));
    }

    #[test]
    fn the_certificate_variables_replace_the_system_store() {
        let environment = BTreeMap::from([
            ("SSL_CERT_FILE".to_owned(), "/tmp/a.pem".to_owned()),
            ("SSL_CERT_DIR".to_owned(), "/tmp/b::/tmp/c".to_owned()),
        ]);
        assert_eq!(
            certificate_sources(&environment),
            ["/tmp/a.pem", "/tmp/b", "/tmp/c"].map(std::path::PathBuf::from)
        );
        let blank = BTreeMap::from([("SSL_CERT_FILE".to_owned(), " ".to_owned())]);
        assert!(
            !certificate_sources(&blank)
                .iter()
                .any(|path| path.ends_with("a.pem"))
        );
    }

    #[test]
    fn a_pem_text_without_certificates_gives_none() {
        assert_eq!(pem_certificates(b"not a certificate").len(), 0);
    }
}

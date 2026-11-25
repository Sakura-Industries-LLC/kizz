// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! What the HTTP fetcher takes from the caller environment: the proxies, the
//! hosts that bypass them, and where the trusted certificates are.
//!
//! The fetcher reads these names in the map that it is built from, never in the
//! process environment. An empty value counts as unset. Each proxy name is read in
//! its lower-case form first and its upper-case form second, as curl reads them: the
//! lower-case form wins when both are set, and an empty lower-case value falls
//! through to the upper-case one.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use ureq::tls::{Certificate, PemItem, parse_pem};

use super::target::{HttpScheme, Target};

/// `HTTPS_PROXY`: the proxy for `https` URLs, such as `http://proxy:3128`, when
/// [`HTTPS_PROXY_LOWER`] is not set.
pub const HTTPS_PROXY: &str = "HTTPS_PROXY";

/// `https_proxy`: the proxy for `https` URLs; it wins over [`HTTPS_PROXY`].
pub const HTTPS_PROXY_LOWER: &str = "https_proxy";

/// `HTTP_PROXY`: the proxy for `http` URLs, when [`HTTP_PROXY_LOWER`] is not set.
pub const HTTP_PROXY: &str = "HTTP_PROXY";

/// `http_proxy`: the proxy for `http` URLs; it wins over [`HTTP_PROXY`].
pub const HTTP_PROXY_LOWER: &str = "http_proxy";

/// `ALL_PROXY`: the proxy for the URLs whose scheme has no proxy of its own, when
/// [`ALL_PROXY_LOWER`] is not set.
pub const ALL_PROXY: &str = "ALL_PROXY";

/// `all_proxy`: the proxy for the URLs whose scheme has no proxy of its own; it wins
/// over [`ALL_PROXY`].
pub const ALL_PROXY_LOWER: &str = "all_proxy";

/// `NO_PROXY`: the hosts that are reached without a proxy, separated by commas,
/// when [`NO_PROXY_LOWER`] is not set.
pub const NO_PROXY: &str = "NO_PROXY";

/// `no_proxy`: the hosts that are reached without a proxy, separated by commas; it
/// replaces [`NO_PROXY`], and the two lists are not merged.
pub const NO_PROXY_LOWER: &str = "no_proxy";

/// `SSL_CERT_FILE`: a file of trusted certificates in PEM form, which replaces the
/// system trust store.
pub const SSL_CERT_FILE: &str = "SSL_CERT_FILE";

/// `SSL_CERT_DIR`: directories of trusted certificates in PEM form, separated by
/// `:`, which replace the system trust store.
pub const SSL_CERT_DIR: &str = "SSL_CERT_DIR";

/// The names that the HTTP fetcher reads in the caller environment that it is
/// built from.
pub const VARIABLES: [&str; 10] = [
    HTTPS_PROXY_LOWER,
    HTTPS_PROXY,
    HTTP_PROXY_LOWER,
    HTTP_PROXY,
    ALL_PROXY_LOWER,
    ALL_PROXY,
    NO_PROXY_LOWER,
    NO_PROXY,
    SSL_CERT_FILE,
    SSL_CERT_DIR,
];

/// The names that give the proxy of `https` URLs, in the order they are tried.
const HTTPS_PROXY_ORDER: [&str; 4] = [HTTPS_PROXY_LOWER, HTTPS_PROXY, ALL_PROXY_LOWER, ALL_PROXY];

/// The names that give the proxy of `http` URLs, in the order they are tried.
const HTTP_PROXY_ORDER: [&str; 4] = [HTTP_PROXY_LOWER, HTTP_PROXY, ALL_PROXY_LOWER, ALL_PROXY];

/// The names that give the hosts that bypass the proxy, in the order they are
/// tried; the first one set is the whole list.
const NO_PROXY_ORDER: [&str; 2] = [NO_PROXY_LOWER, NO_PROXY];

/// The certificate bundles of the Linux distributions, in the order they are
/// tried when neither [`SSL_CERT_FILE`] nor [`SSL_CERT_DIR`] is set; the first that
/// exists is the system trust store.
const SYSTEM_BUNDLES: [&str; 6] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "/etc/pki/tls/cacert.pem",
    "/etc/ssl/cert.pem",
];

/// The certificate directories that are read when no bundle of
/// [`SYSTEM_BUNDLES`] exists.
const SYSTEM_DIRECTORIES: [&str; 2] = ["/etc/ssl/certs", "/etc/pki/tls/certs"];

/// The largest file that is read as certificates; a larger one is skipped.
const LARGEST_CERTIFICATE_FILE: u64 = 16 * 1024 * 1024;

/// A proxy setting: the name it came from, and its value, which may hold a
/// credential and is never printed.
#[derive(Clone)]
pub(crate) struct ProxySetting {
    /// The name it came from, such as `HTTPS_PROXY`.
    pub(crate) name: &'static str,
    /// The proxy URL.
    pub(crate) url: String,
}

/// What the fetcher takes from the caller environment.
#[derive(Clone, Default)]
pub(crate) struct Settings {
    /// The proxy of `https` URLs: the first set of [`HTTPS_PROXY_ORDER`].
    https_proxy: Option<ProxySetting>,
    /// The proxy of `http` URLs: the first set of [`HTTP_PROXY_ORDER`].
    http_proxy: Option<ProxySetting>,
    /// The entries of the first set of [`NO_PROXY_ORDER`].
    no_proxy: Vec<NoProxy>,
    /// [`SSL_CERT_FILE`].
    cert_file: Option<PathBuf>,
    /// The directories of [`SSL_CERT_DIR`].
    cert_directories: Vec<PathBuf>,
}

impl Settings {
    /// The settings that `environment` gives.
    pub(crate) fn new(environment: &BTreeMap<String, String>) -> Self {
        let value = |name: &str| {
            environment
                .get(name)
                .filter(|value| !value.trim().is_empty())
                .cloned()
        };
        let setting = |names: &[&'static str]| {
            names
                .iter()
                .find_map(|&name| value(name).map(|url| ProxySetting { name, url }))
        };
        Self {
            https_proxy: setting(&HTTPS_PROXY_ORDER),
            http_proxy: setting(&HTTP_PROXY_ORDER),
            no_proxy: NO_PROXY_ORDER
                .iter()
                .find_map(|&name| value(name))
                .map_or_default(|list| NoProxy::list(&list)),
            cert_file: value(SSL_CERT_FILE).map(PathBuf::from),
            cert_directories: value(SSL_CERT_DIR).map_or_default(|list| {
                list.split(':')
                    .filter(|directory| !directory.is_empty())
                    .map(PathBuf::from)
                    .collect()
            }),
        }
    }

    /// The proxy that a request to `target` goes through, or `None` when it goes
    /// straight to the host: no proxy is set for its scheme, or the bypass list
    /// ([`NO_PROXY_LOWER`], else [`NO_PROXY`]) names the host.
    pub(crate) fn proxy_for(
        &self,
        target: &Target,
    ) -> Option<&ProxySetting> {
        let proxy = match target.scheme() {
            HttpScheme::Https => self.https_proxy.as_ref(),
            HttpScheme::Http => self.http_proxy.as_ref(),
        }?;
        let bypassed = self
            .no_proxy
            .iter()
            .any(|entry| entry.matches(target.host(), target.port()));
        (!bypassed).then_some(proxy)
    }

    /// Whether any proxy is set.
    pub(crate) const fn has_proxy(&self) -> bool {
        self.https_proxy.is_some() || self.http_proxy.is_some()
    }

    /// Where the trusted certificates come from: [`SSL_CERT_FILE`] and the
    /// directories of [`SSL_CERT_DIR`] when either is set, else the system trust
    /// store.
    pub(crate) fn certificate_sources(&self) -> Vec<PathBuf> {
        if self.cert_file.is_some() || !self.cert_directories.is_empty() {
            return self
                .cert_file
                .iter()
                .chain(&self.cert_directories)
                .cloned()
                .collect();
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
}

/// The trusted certificates of `sources`, each a PEM file or a directory of PEM
/// files, without repeats. A source that cannot be read adds nothing.
pub(crate) fn load_certificates(sources: &[PathBuf]) -> Vec<Certificate<'static>> {
    let mut seen = BTreeSet::new();
    let mut certificates = Vec::new();
    for source in sources {
        let files = if source.is_dir() {
            directory_files(source).unwrap_or_default()
        } else {
            vec![source.clone()]
        };
        for file in files {
            for certificate in file_certificates(&file) {
                if seen.insert(certificate.der().to_vec()) {
                    certificates.push(certificate);
                }
            }
        }
    }
    certificates
}

/// The files of `directory`, sorted, symbolic links followed.
fn directory_files(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// The certificates of the PEM file `file`, up to its first malformed item; none
/// when it cannot be read or is larger than [`LARGEST_CERTIFICATE_FILE`].
fn file_certificates(file: &Path) -> Vec<Certificate<'static>> {
    let small = fs::metadata(file).is_ok_and(|metadata| metadata.len() <= LARGEST_CERTIFICATE_FILE);
    let Some(bytes) = small.then(|| fs::read(file).ok()).flatten() else {
        return Vec::new();
    };
    let mut certificates = Vec::new();
    for item in parse_pem(&bytes) {
        match item {
            Ok(PemItem::Certificate(certificate)) => certificates.push(certificate),
            Ok(_) => {},
            Err(_) => break,
        }
    }
    certificates
}

/// One entry of the bypass list, [`NO_PROXY_LOWER`] or [`NO_PROXY`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum NoProxy {
    /// `*`: every host.
    Every,
    /// A host name, a domain or an IP address, lower-cased, with an optional
    /// port. A domain also matches the names under it.
    Host {
        /// The name or address, without a leading `.` or `*.`, and without `[]`.
        name: String,
        /// The port, when the entry names one.
        port: Option<u16>,
    },
}

impl NoProxy {
    /// The entries of the bypass list `list`, separated by commas or white
    /// space.
    fn list(list: &str) -> Vec<Self> {
        list.split(|c: char| c == ',' || c.is_whitespace())
            .filter(|entry| !entry.is_empty())
            .filter_map(Self::entry)
            .collect()
    }

    /// The entry `text`, or `None` when it names nothing.
    fn entry(text: &str) -> Option<Self> {
        if text == "*" {
            return Some(Self::Every);
        }
        let text = text.to_ascii_lowercase();
        let (name, port) = if let Some(literal) = text.strip_prefix('[') {
            let (inside, rest) = literal.split_once(']')?;
            (
                inside.to_owned(),
                rest.strip_prefix(':').and_then(|port| port.parse().ok()),
            )
        } else if text.matches(':').count() == 1 {
            let (name, port) = text.split_once(':')?;
            (name.to_owned(), port.parse().ok())
        } else {
            (text.clone(), None)
        };
        let name = name
            .strip_prefix("*.")
            .or_else(|| name.strip_prefix('.'))
            .unwrap_or(&name)
            .to_owned();
        (!name.is_empty()).then_some(Self::Host { name, port })
    }

    /// Whether the entry names `host`, lower-cased with any `[]`, at `port`.
    fn matches(
        &self,
        host: &str,
        port: u16,
    ) -> bool {
        match self {
            Self::Every => true,
            Self::Host { name, port: wanted } => {
                let host = host
                    .strip_prefix('[')
                    .and_then(|inside| inside.strip_suffix(']'))
                    .unwrap_or(host);
                let named = host == name
                    || host
                        .strip_suffix(name.as_str())
                        .is_some_and(|before| before.ends_with('.'));
                named && wanted.is_none_or(|wanted| wanted == port)
            },
        }
    }
}

/// Unit tests for the settings.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::collections::BTreeMap;

    use super::{NoProxy, Settings};
    use crate::http::target::Target;

    /// The settings of `pairs`.
    fn settings(pairs: &[(&str, &str)]) -> Settings {
        let environment: BTreeMap<String, String> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        Settings::new(&environment)
    }

    /// The proxy of `url` under `settings`, by the name it came from.
    fn proxy_name(
        settings: &Settings,
        url: &str,
    ) -> Option<&'static str> {
        settings
            .proxy_for(&Target::parse(url).unwrap())
            .map(|proxy| proxy.name)
    }

    /// Each scheme takes the first set of its names: for `https`, `https_proxy`,
    /// `HTTPS_PROXY`, `all_proxy`, `ALL_PROXY`; for `http`, `http_proxy`,
    /// `HTTP_PROXY`, `all_proxy`, `ALL_PROXY`. An empty value is unset, so an
    /// empty lower-case value falls through to the upper-case one.
    #[test]
    fn each_scheme_has_its_proxy() {
        for (url, order) in [
            ("https://h/", [
                "https_proxy",
                "HTTPS_PROXY",
                "all_proxy",
                "ALL_PROXY",
            ]),
            ("http://h/", [
                "http_proxy",
                "HTTP_PROXY",
                "all_proxy",
                "ALL_PROXY",
            ]),
        ] {
            // With the names from the `skip`th on set, the `skip`th wins.
            for skip in 0..order.len() {
                let pairs: Vec<(&str, &str)> = order
                    .iter()
                    .skip(skip)
                    .map(|&name| (name, "http://proxy"))
                    .collect();
                assert_eq!(
                    proxy_name(&settings(&pairs), url),
                    order.get(skip).copied(),
                    "{url} {pairs:?}"
                );
                // The same, with the names before the `skip`th set but empty.
                let mut emptied: Vec<(&str, &str)> =
                    order.iter().take(skip).map(|&name| (name, " ")).collect();
                emptied.extend(&pairs);
                assert_eq!(
                    proxy_name(&settings(&emptied), url),
                    order.get(skip).copied(),
                    "{url} {emptied:?}"
                );
            }
        }
        let both = settings(&[("HTTPS_PROXY", "http://a"), ("HTTP_PROXY", "http://b")]);
        assert_eq!(proxy_name(&both, "https://h/"), Some("HTTPS_PROXY"));
        assert_eq!(proxy_name(&both, "http://h/"), Some("HTTP_PROXY"));
        let lower = settings(&[("https_proxy", "http://a"), ("http_proxy", "http://b")]);
        assert_eq!(proxy_name(&lower, "https://h/"), Some("https_proxy"));
        assert_eq!(proxy_name(&lower, "http://h/"), Some("http_proxy"));
        assert_eq!(proxy_name(&settings(&[]), "http://h/"), None);
        assert!(!settings(&[]).has_proxy());
        assert!(!settings(&[("http_proxy", ""), ("NO_PROXY", "h")]).has_proxy());
        assert!(settings(&[("http_proxy", "http://d")]).has_proxy());
    }

    /// `NO_PROXY` entries name hosts, domains, addresses and ports, and `*`
    /// names every host.
    #[test]
    fn no_proxy_entries_bypass_the_proxy() {
        let base = [("HTTP_PROXY", "http://proxy")];
        let with = |list: &str| {
            let mut pairs = base.to_vec();
            pairs.push(("NO_PROXY", list));
            settings(&pairs)
        };
        let listed = with("localhost, .example.com,*.corp.net 10.0.0.1,[::1],host:8080");
        for bypassed in [
            "http://localhost/",
            "http://LOCALHOST:9/",
            "http://example.com/",
            "http://a.example.com/",
            "http://b.corp.net/",
            "http://10.0.0.1/",
            "http://[::1]:80/",
            "http://host:8080/",
        ] {
            assert_eq!(proxy_name(&listed, bypassed), None, "{bypassed}");
        }
        for proxied in [
            "http://localhost.other/",
            "http://notexample.com/",
            "http://10.0.0.11/",
            "http://host:8081/",
        ] {
            assert_eq!(
                proxy_name(&listed, proxied),
                Some("HTTP_PROXY"),
                "{proxied}"
            );
        }
        assert_eq!(proxy_name(&with("*"), "http://anything/"), None);
        assert_eq!(NoProxy::list(" , "), Vec::new());
        // `no_proxy` is the whole list when it is set; `NO_PROXY` counts only when it
        // is not, an empty `no_proxy` included.
        let lower = |pairs: &[(&'static str, &'static str)]| {
            let mut all = base.to_vec();
            all.extend(pairs);
            settings(&all)
        };
        assert_eq!(
            proxy_name(&lower(&[("no_proxy", "localhost")]), "http://localhost/"),
            None
        );
        let both = lower(&[("no_proxy", "other.net"), ("NO_PROXY", "localhost")]);
        assert_eq!(proxy_name(&both, "http://localhost/"), Some("HTTP_PROXY"));
        assert_eq!(proxy_name(&both, "http://other.net/"), None);
        let emptied = lower(&[("no_proxy", ""), ("NO_PROXY", "localhost")]);
        assert_eq!(proxy_name(&emptied, "http://localhost/"), None);
    }

    /// `SSL_CERT_FILE` and `SSL_CERT_DIR` replace the system trust store.
    #[test]
    fn certificate_files_replace_the_system_store() {
        let named = settings(&[("SSL_CERT_FILE", "/a.pem"), ("SSL_CERT_DIR", "/b:/c")]);
        assert_eq!(
            named.certificate_sources(),
            ["/a.pem", "/b", "/c"].map(std::path::PathBuf::from)
        );
        assert_ne!(
            settings(&[]).certificate_sources(),
            Vec::<std::path::PathBuf>::new()
        );
    }
}

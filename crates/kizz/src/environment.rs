// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The environment variables that kizz reads from its own environment.
//!
//! [`VARIABLES`] lists every variable that changes what the `kizz` command does or
//! prints: those that kizz's own code reads, through the constants that the code
//! uses, and those that its terminal library, `console`, reads to decide whether to
//! style output under `--color=auto`. [`DEVELOPER_VARIABLES`] lists the variables
//! that only the tests of kizz and its debug builds read. The reference documents
//! every variable of both lists, and its coverage test checks that the code reads
//! no variable that the lists lack.

use std::{collections::BTreeSet, ffi::OsStr};

use kizz_store::location::{HOME, KIZZ_CACHE_DIR, XDG_CACHE_HOME};
use kizz_trace::AbsolutePath;

/// The variable of the extra DNS servers of kizz's own name lookups, a comma list
/// with the syntax of `--dns-server`, whose servers add to the option's.
pub const DNS_SERVERS: &str = "KIZZ_DNS_SERVERS";

/// The variable that, set to any non-empty value, lets the traced commands of
/// `kizz build`, `kizz run` and `kizz execute` connect to the socket of
/// `systemd-resolved`, which glibc's `nss-resolve` uses; it is refused by default.
pub const ALLOW_NSS_RESOLVE: &str = "KIZZ_ALLOW_NSS_RESOLVE";

/// The variable that, set to any non-empty value, lets the traced commands of
/// `kizz build`, `kizz run` and `kizz execute` connect to the sockets of `nscd`;
/// they are refused by default.
pub const ALLOW_NSCD_SOCKETS: &str = "KIZZ_ALLOW_NSCD_SOCKETS";

/// The variable that makes thread starts fail on purpose; only debug builds, which
/// tests use, read it.
pub const FAIL_THREAD_STARTS: &str = "KIZZ_TEST_FAIL_THREAD_STARTS";

/// The variable that makes kizz fault outside every stack guard right after it
/// installs its handler of stack overflows; only debug builds, which tests use,
/// read it.
pub const TEST_FAULT: &str = "KIZZ_TEST_FAULT";

/// The variable that makes the merge of a build's or a run's own clone fail on
/// purpose, as a temporary failure would; only debug builds, which tests use, read
/// it.
pub const FAIL_MERGE: &str = "KIZZ_TEST_FAIL_MERGE";

/// The variable that makes `kizz build` and `kizz run` print, on standard error,
/// one line of timings for their clone of the cache and one for its merge, when
/// its value is `1`.
pub const CACHE_TIMINGS: &str = "KIZZ_CACHE_TIMINGS";

/// The variable that lets the tracer's tests skip the checks of system calls that
/// the tracer never saw; only those tests read it, never the `kizz` command.
pub const SKIP_BLOCKED_SYSCALLS: &str = "KIZZ_TEST_SKIP_BLOCKED_SYSCALLS";

/// The variable that replaces the system resolver configuration of `kizz build`,
/// `kizz run` and `kizz execute`, as `PORT:FILE`: the system resolver asks the
/// nameservers of the `resolv.conf` file `FILE` at `PORT`, without `/etc/hosts`, the
/// intercepted DNS of traced commands takes the nameservers of `FILE` as the
/// system's, and every query that kizz forwards goes to `PORT` instead of port 53;
/// only debug builds, which tests use, read it.
pub const TEST_RESOLV_CONF: &str = "KIZZ_TEST_RESOLV_CONF";

/// Every variable that the `kizz` command reads from its own environment: the three
/// that locate the cache, `HOME` also for `~` in output and in path patterns; the
/// `PATH` in which `kizz execute` looks up its program, and in which the git fetcher
/// finds `git`; `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE` and `TERM`, which `console`
/// reads to decide whether to style standard output and standard error under
/// `--color=auto`; the switch of the cache timings; the names that the fetchers
/// of remote modules read in the caller environment ([`kizz_fetch_net::VARIABLES`]):
/// the proxies, upper- and lower-case, the trusted certificates, the GitHub token
/// and API, and the S3 keys, region and endpoints; [`DNS_SERVERS`], the extra
/// DNS servers of `kizz build` and `kizz run`; and [`ALLOW_NSS_RESOLVE`] and
/// [`ALLOW_NSCD_SOCKETS`], which leave the sockets of resolver services alone.
pub const VARIABLES: [&str; 32] = [
    KIZZ_CACHE_DIR,
    XDG_CACHE_HOME,
    HOME,
    kizz_core::PATH_VARIABLE,
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "TERM",
    CACHE_TIMINGS,
    kizz_fetch_net::HTTPS_PROXY,
    kizz_fetch_net::HTTP_PROXY,
    kizz_fetch_net::ALL_PROXY,
    kizz_fetch_net::NO_PROXY,
    kizz_fetch_net::HTTPS_PROXY_LOWER,
    kizz_fetch_net::HTTP_PROXY_LOWER,
    kizz_fetch_net::ALL_PROXY_LOWER,
    kizz_fetch_net::NO_PROXY_LOWER,
    kizz_fetch_net::SSL_CERT_FILE,
    kizz_fetch_net::SSL_CERT_DIR,
    kizz_fetch_net::GITHUB_TOKEN,
    kizz_fetch_net::GH_TOKEN,
    kizz_fetch_net::KIZZ_GITHUB_API,
    kizz_fetch_net::AWS_ACCESS_KEY_ID,
    kizz_fetch_net::AWS_SECRET_ACCESS_KEY,
    kizz_fetch_net::AWS_SESSION_TOKEN,
    kizz_fetch_net::AWS_REGION,
    kizz_fetch_net::AWS_DEFAULT_REGION,
    kizz_fetch_net::AWS_ENDPOINT_URL_S3,
    kizz_fetch_net::AWS_ENDPOINT_URL,
    DNS_SERVERS,
    ALLOW_NSS_RESOLVE,
    ALLOW_NSCD_SOCKETS,
];

/// The variables that only the tests of kizz and its debug builds read, which the
/// reference documents for developers.
pub const DEVELOPER_VARIABLES: [&str; 5] = [
    SKIP_BLOCKED_SYSCALLS,
    FAIL_THREAD_STARTS,
    TEST_FAULT,
    FAIL_MERGE,
    TEST_RESOLV_CONF,
];

/// The Unix sockets to which the tracer refuses the `connect` of each traced
/// command, as the values `nss_resolve` of [`ALLOW_NSS_RESOLVE`] and `nscd` of
/// [`ALLOW_NSCD_SOCKETS`] say: those of `systemd-resolved` and of `nscd`
/// ([`kizz_core::resolver_sockets`]), less those whose variable has a non-empty
/// value. Neither variable is in any step key.
#[must_use]
pub fn refused_sockets(
    nss_resolve: Option<&OsStr>,
    nscd: Option<&OsStr>,
) -> BTreeSet<AbsolutePath> {
    let set = |value: Option<&OsStr>| value.is_some_and(|value| !value.is_empty());
    kizz_core::resolver_sockets(set(nss_resolve), set(nscd))
}

/// [`refused_sockets`] from kizz's own environment.
#[must_use]
pub fn refused_sockets_from_environment() -> BTreeSet<AbsolutePath> {
    let nss_resolve = std::env::var_os(ALLOW_NSS_RESOLVE);
    let nscd = std::env::var_os(ALLOW_NSCD_SOCKETS);
    refused_sockets(nss_resolve.as_deref(), nscd.as_deref())
}

/// Unit tests for the lists of variables.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::ffi::OsStr;

    use super::{VARIABLES, refused_sockets};

    /// Every name that the fetchers read in the caller environment is listed, the
    /// four lower-case proxy names included, and no name is listed twice.
    #[test]
    fn the_fetcher_variables_are_listed_once() {
        for name in kizz_fetch_net::VARIABLES {
            assert!(VARIABLES.contains(&name), "{name} is not listed");
        }
        for name in ["https_proxy", "http_proxy", "all_proxy", "no_proxy"] {
            assert!(VARIABLES.contains(&name), "{name} is not listed");
        }
        let mut sorted = VARIABLES.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), VARIABLES.len());
    }

    /// The refused sockets hold those of `systemd-resolved` and `nscd` by
    /// default, and each variable with a non-empty value removes its own; an
    /// empty value counts as unset.
    #[test]
    fn each_variable_removes_its_own_sockets() {
        let sockets = |nss_resolve: Option<&str>, nscd: Option<&str>| {
            refused_sockets(nss_resolve.map(OsStr::new), nscd.map(OsStr::new))
                .iter()
                .map(|path| path.as_path().display().to_string())
                .collect::<Vec<_>>()
        };
        let owned = |paths: &[&str]| {
            let mut paths: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
            paths.sort_unstable();
            paths
        };
        let resolve = [
            "/run/systemd/resolve/io.systemd.Resolve",
            "/var/run/systemd/resolve/io.systemd.Resolve",
        ];
        let nscd = ["/run/nscd/socket", "/var/run/nscd/socket"];
        let all = owned(&[resolve[0], resolve[1], nscd[0], nscd[1]]);
        assert_eq!(sockets(None, None), all);
        assert_eq!(sockets(Some(""), Some("")), all);
        assert_eq!(sockets(Some("1"), None), owned(&nscd));
        assert_eq!(sockets(None, Some("yes")), owned(&resolve));
        assert_eq!(sockets(Some("1"), Some("0")), Vec::<String>::new());
    }
}

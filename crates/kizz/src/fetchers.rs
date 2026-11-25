// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The scheme registry of the fetchers that kizz is compiled with ("Crates and
//! module boundaries" in `architecture.md`): the binary builds it and gives it to
//! the engine of `kizz build` and `kizz run`.
//!
//! Each fetcher is built from the caller environment that the command collected,
//! and reads nothing else of the environment.

use std::{collections::BTreeMap, sync::Arc};

use kizz_fetch::{Fetcher, Registry, Scheme};
use kizz_fetch_net::{GithubFetcher, HttpFetcher};

/// The registry of every fetcher that kizz is compiled with, each built from the
/// caller environment `environment`: the HTTP fetcher serves `https` and `http`,
/// and the GitHub fetcher `github`.
pub(crate) fn registry(environment: &BTreeMap<String, String>) -> Registry {
    let http: Arc<dyn Fetcher> = Arc::new(HttpFetcher::new(environment));
    let github: Arc<dyn Fetcher> = Arc::new(GithubFetcher::new(environment));
    Registry::from_pairs([
        (Scheme::Https, Arc::clone(&http)),
        (Scheme::Http, http),
        (Scheme::Github, github),
    ])
}

/// Unit tests for the registry.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::collections::BTreeMap;

    use kizz_fetch::Scheme;

    use super::registry;

    /// The registry holds exactly the schemes of the fetchers built so far:
    /// `github`, `http` and `https`.
    #[test]
    fn the_registry_holds_github_http_and_https() {
        assert_eq!(registry(&BTreeMap::new()).schemes(), [
            Scheme::Github,
            Scheme::Http,
            Scheme::Https
        ]);
    }
}

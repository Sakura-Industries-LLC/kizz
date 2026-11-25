// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The scheme registry of the fetchers that kizz is compiled with ("Crates and
//! module boundaries" in `architecture.md`): the binary builds it and gives it to
//! the engine of `kizz build` and `kizz run`.
//!
//! Each fetcher is built from the caller environment that the command collected,
//! and reads nothing else of the environment.

use std::{collections::BTreeMap, path::Path, sync::Arc};

use kizz_fetch::{Fetcher, Registry, Scheme};
use kizz_fetch_net::{GitFetcher, GithubFetcher, HttpFetcher};

/// The registry of every fetcher that kizz is compiled with, each built from the
/// caller environment `environment`: the HTTP fetcher serves `https` and `http`,
/// the GitHub fetcher `github`, and the git fetcher `git+https` (and so its alias
/// `git`), `git+ssh` and `git+file`, with its bare repositories in `git_dir`, the
/// cache's `<cache>/fetch/git`.
pub(crate) fn registry(
    environment: &BTreeMap<String, String>,
    git_dir: &Path,
) -> Registry {
    let http: Arc<dyn Fetcher> = Arc::new(HttpFetcher::new(environment));
    let github: Arc<dyn Fetcher> = Arc::new(GithubFetcher::new(environment));
    let git: Arc<dyn Fetcher> = Arc::new(GitFetcher::new(environment, git_dir));
    Registry::from_pairs([
        (Scheme::Https, Arc::clone(&http)),
        (Scheme::Http, http),
        (Scheme::Github, github),
        (Scheme::GitHttps, Arc::clone(&git)),
        (Scheme::GitSsh, Arc::clone(&git)),
        (Scheme::GitFile, git),
    ])
}

/// Unit tests for the registry.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::{collections::BTreeMap, path::Path};

    use kizz_fetch::{Scheme, Source};

    use super::registry;

    /// The registry holds exactly the schemes of the fetchers built so far:
    /// `git+file`, `git+https`, `git+ssh`, `github`, `http` and `https`, and the
    /// alias `git` reaches the fetcher of `git+https`.
    #[test]
    fn the_registry_holds_git_github_http_and_https() {
        let registry = registry(&BTreeMap::new(), Path::new("/cache/fetch/git"));
        assert_eq!(registry.schemes(), [
            Scheme::GitFile,
            Scheme::GitHttps,
            Scheme::GitSsh,
            Scheme::Github,
            Scheme::Http,
            Scheme::Https
        ]);
        let alias = Source::parse("git://host/org/repo.git//file?ref=main").unwrap();
        assert!(registry.fetcher(&alias).is_ok());
    }
}

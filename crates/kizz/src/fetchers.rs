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
use kizz_fetch_net::{GitFetcher, GithubFetcher, HttpFetcher, S3Fetcher};

/// The registry of every fetcher that kizz is compiled with, each built from the
/// caller environment `environment`: the HTTP fetcher serves `https` and `http`,
/// the GitHub fetcher `github`, the git fetcher `git+https` (and so its alias
/// `git`), `git+ssh` and `git+file`, with its bare repositories in `git_dir`, the
/// cache's `<cache>/fetch/git`, and the S3 fetcher `s3`.
pub(crate) fn registry(
    environment: &BTreeMap<String, String>,
    git_dir: &Path,
) -> Registry {
    let http: Arc<dyn Fetcher> = Arc::new(HttpFetcher::new(environment));
    let github: Arc<dyn Fetcher> = Arc::new(GithubFetcher::new(environment));
    let git: Arc<dyn Fetcher> = Arc::new(GitFetcher::new(environment, git_dir));
    let s3: Arc<dyn Fetcher> = Arc::new(S3Fetcher::new(environment));
    Registry::from_pairs([
        (Scheme::Https, Arc::clone(&http)),
        (Scheme::Http, http),
        (Scheme::Github, github),
        (Scheme::GitHttps, Arc::clone(&git)),
        (Scheme::GitSsh, Arc::clone(&git)),
        (Scheme::GitFile, git),
        (Scheme::S3, s3),
    ])
}

/// Unit tests for the registry.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::{collections::BTreeMap, path::Path};

    use kizz_fetch::{Scheme, Source, UnknownScheme};

    use super::registry;

    /// The registry holds every scheme: `git+file`, `git+https`, `git+ssh`,
    /// `github`, `http`, `https` and `s3`, and the alias `git` reaches the fetcher
    /// of `git+https`. An unknown scheme's message lists all seven: the message of
    /// a URL whose scheme kizz does not know, and the registry's own.
    #[test]
    fn the_registry_holds_every_scheme() {
        let registry = registry(&BTreeMap::new(), Path::new("/cache/fetch/git"));
        assert_eq!(registry.schemes(), [
            Scheme::GitFile,
            Scheme::GitHttps,
            Scheme::GitSsh,
            Scheme::Github,
            Scheme::Http,
            Scheme::Https,
            Scheme::S3
        ]);
        let alias = Source::parse("git://host/org/repo.git//file?ref=main").unwrap();
        assert!(registry.fetcher(&alias).is_ok());
        let s3 = Source::parse("s3://bucket/key").unwrap();
        assert!(registry.fetcher(&s3).is_ok());
        let parsed = Source::parse("ftp://host/file").unwrap_err().to_string();
        let registered = UnknownScheme {
            scheme: Scheme::S3,
            registered: registry.schemes(),
        }
        .to_string();
        for name in [
            "git+file",
            "git+https",
            "git+ssh",
            "github",
            "http",
            "https",
            "s3",
        ] {
            let quoted = format!("`{name}`");
            assert!(parsed.contains(&quoted), "{parsed}");
            assert!(registered.contains(&quoted), "{registered}");
        }
    }
}

// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The URL that one request of the HTTP fetcher goes to, and the redirect rules.
//!
//! The first target is the source's URL as written, userinfo included; each
//! redirect names the next one, which [`Target::join`] reads relative to the
//! current one.

/// The scheme of a request: `https` or `http`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HttpScheme {
    /// `https`.
    Https,
    /// `http`.
    Http,
}

impl HttpScheme {
    /// The scheme's name.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Https => "https",
            Self::Http => "http",
        }
    }

    /// The port that a URL of the scheme means when it names none.
    const fn default_port(self) -> u16 {
        match self {
            Self::Https => 443,
            Self::Http => 80,
        }
    }

    /// The scheme whose name is `name`, in any case.
    fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("https") {
            Some(Self::Https)
        } else if name.eq_ignore_ascii_case("http") {
            Some(Self::Http)
        } else {
            None
        }
    }
}

/// Whether a redirect from a URL of `from` to a URL of `to` is followed: every
/// redirect is, except one from `https` to `http`, which would send the request,
/// and the answer, in clear text.
pub(crate) fn redirect_allowed(
    from: HttpScheme,
    to: HttpScheme,
) -> bool {
    !(from == HttpScheme::Https && to == HttpScheme::Http)
}

/// Whether an HTTP `status` is a redirect that names its target in `Location`.
pub(crate) const fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// The URL of one request.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Target {
    /// The scheme.
    scheme: HttpScheme,
    /// The authority as written, userinfo included.
    authority: String,
    /// The host, lower-cased, without its port; an IP literal keeps its `[]`.
    host: String,
    /// The port, the scheme's default when the URL names none.
    port: u16,
    /// The path and the query as written: empty, or starting with `/` or `?`.
    rest: String,
}

impl Target {
    /// The target of `url`, an absolute `https` or `http` URL without a fragment;
    /// `None` when it is not one, or when its host or port cannot be read.
    pub(crate) fn parse(url: &str) -> Option<Self> {
        let (scheme_name, after) = url.split_once("://")?;
        let scheme = HttpScheme::from_name(scheme_name)?;
        let end = after.find(['/', '?']).unwrap_or(after.len());
        let authority = after.get(..end)?;
        let rest = after.get(end..)?;
        let host_and_port = authority
            .rsplit_once('@')
            .map_or(authority, |(_userinfo, host)| host);
        let (host, port) = split_port(host_and_port)?;
        if host.is_empty() {
            return None;
        }
        Some(Self {
            scheme,
            authority: authority.to_owned(),
            host: host.to_ascii_lowercase(),
            port: port.unwrap_or_else(|| scheme.default_port()),
            rest: rest.to_owned(),
        })
    }

    /// The scheme.
    pub(crate) const fn scheme(&self) -> HttpScheme {
        self.scheme
    }

    /// The host, lower-cased, without its port; an IP literal keeps its `[]`.
    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    /// The port.
    pub(crate) const fn port(&self) -> u16 {
        self.port
    }

    /// The URL to request: the scheme in lower case, then the authority, the
    /// path and the query as written. It may hold a credential: never print it.
    pub(crate) fn url(&self) -> String {
        format!("{}://{}{}", self.scheme.name(), self.authority, self.rest)
    }

    /// Whether `other` has the same origin: scheme, host and port.
    pub(crate) fn same_origin(
        &self,
        other: &Self,
    ) -> bool {
        self.scheme == other.scheme && self.host == other.host && self.port == other.port
    }

    /// The target that `location`, the `Location` of a redirect from this
    /// target, names: an absolute URL, a URL without a scheme (`//host/path`), an
    /// absolute path, a query, or a path relative to this target's path. Its
    /// fragment is dropped. `None` when it names no `https` or `http` URL.
    pub(crate) fn join(
        &self,
        location: &str,
    ) -> Option<Self> {
        let location = location
            .split_once('#')
            .map_or(location, |(before, _fragment)| before)
            .trim();
        let scheme = self.scheme.name();
        let url = if has_scheme(location) {
            location.to_owned()
        } else if location.starts_with("//") {
            format!("{scheme}:{location}")
        } else if location.starts_with('/') {
            format!("{scheme}://{}{location}", self.authority)
        } else if location.starts_with('?') || location.is_empty() {
            let path = self.path();
            format!("{scheme}://{}{path}{location}", self.authority)
        } else {
            let path = self.path();
            let directory = path
                .rfind('/')
                .and_then(|slash| path.get(..=slash))
                .unwrap_or("/");
            format!("{scheme}://{}{directory}{location}", self.authority)
        };
        Self::parse(&url)
    }

    /// The path, without the query.
    fn path(&self) -> &str {
        self.rest
            .split_once('?')
            .map_or(self.rest.as_str(), |(path, _query)| path)
    }
}

/// Whether `reference` starts with a scheme and `:`, as RFC 3986 spells a
/// scheme: a letter, then letters, digits, `+`, `.` and `-`.
fn has_scheme(reference: &str) -> bool {
    let Some((scheme, _rest)) = reference.split_once(':') else {
        return false;
    };
    let mut characters = scheme.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && characters.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

/// The host and the port of `host_and_port`, such as `example.com:8080` or
/// `[::1]:80`; `None` when the port is not a decimal number that fits.
fn split_port(host_and_port: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = if host_and_port.starts_with('[') {
        let close = host_and_port.find(']')?;
        let end = close.checked_add(1)?;
        (host_and_port.get(..end)?, host_and_port.get(end..)?)
    } else {
        match host_and_port.rfind(':') {
            Some(colon) => (host_and_port.get(..colon)?, host_and_port.get(colon..)?),
            None => (host_and_port, ""),
        }
    };
    if port.is_empty() {
        return Some((host, None));
    }
    let digits = port.strip_prefix(':')?;
    if digits.is_empty() {
        return Some((host, None));
    }
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((host, Some(digits.parse().ok()?)))
}

/// Unit tests for targets and the redirect rules.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use super::{HttpScheme, Target, is_redirect, redirect_allowed};

    /// The redirect policy: https to http is refused, and every other pair of
    /// schemes is followed.
    #[test]
    fn https_to_http_is_the_only_refused_redirect() {
        assert!(!redirect_allowed(HttpScheme::Https, HttpScheme::Http));
        assert!(redirect_allowed(HttpScheme::Http, HttpScheme::Https));
        assert!(redirect_allowed(HttpScheme::Https, HttpScheme::Https));
        assert!(redirect_allowed(HttpScheme::Http, HttpScheme::Http));
    }

    /// The redirect statuses that name a target.
    #[test]
    fn redirect_statuses() {
        for status in [301, 302, 303, 307, 308] {
            assert!(is_redirect(status), "{status}");
        }
        for status in [200, 300, 304, 305, 400] {
            assert!(!is_redirect(status), "{status}");
        }
    }

    /// A target keeps the authority, the path and the query as written, and reads
    /// the host and the port.
    #[test]
    fn targets_keep_what_is_written() {
        let target =
            Target::parse("HTTPS://user:pass@Example.COM:8443/a/b%20c/?x=1&y=%2F").unwrap();
        assert_eq!(target.scheme(), HttpScheme::Https);
        assert_eq!(target.host(), "example.com");
        assert_eq!(target.port(), 8443);
        assert_eq!(
            target.url(),
            "https://user:pass@Example.COM:8443/a/b%20c/?x=1&y=%2F"
        );
        let plain = Target::parse("http://[::1]/").unwrap();
        assert_eq!(plain.host(), "[::1]");
        assert_eq!(plain.port(), 80);
        assert!(Target::parse("ftp://host/file").is_none());
        assert!(Target::parse("http://host:port/file").is_none());
        assert!(Target::parse("http:///file").is_none());
    }

    /// Each form of `Location` is read relative to the current target, and the
    /// origin compares scheme, host and port.
    #[test]
    fn locations_are_joined() {
        let base = Target::parse("http://user@host:8080/dir/file?q=1").unwrap();
        let join = |location: &str| base.join(location).map(|target| target.url());
        assert_eq!(join("https://other/x").as_deref(), Some("https://other/x"));
        assert_eq!(join("//other/x").as_deref(), Some("http://other/x"));
        assert_eq!(
            join("/x?y=2").as_deref(),
            Some("http://user@host:8080/x?y=2")
        );
        assert_eq!(
            join("?y=2").as_deref(),
            Some("http://user@host:8080/dir/file?y=2")
        );
        assert_eq!(
            join("next").as_deref(),
            Some("http://user@host:8080/dir/next")
        );
        assert_eq!(
            join("next#part").as_deref(),
            Some("http://user@host:8080/dir/next")
        );
        assert_eq!(join("ftp://other/x"), None);
        assert!(base.same_origin(&base.join("/x").unwrap()));
        assert!(!base.same_origin(&base.join("//other/x").unwrap()));
        assert!(!base.same_origin(&base.join("https://host:8080/x").unwrap()));
    }
}

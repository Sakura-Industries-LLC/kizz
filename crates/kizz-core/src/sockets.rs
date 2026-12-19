// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Per-step Unix socket policy (`run(..., sockets=...)`).
//!
//! `sockets=False` (the default) maps to [`SocketsPolicy::Deny`],
//! `sockets=True` maps to [`SocketsPolicy::AllowAll`], and a list of pattern
//! strings maps to [`SocketsPolicy::Patterns`]; an empty list allows no socket, the
//! same as `False`. Each pattern is one of:
//!
//! * a path glob, which starts with `/` and is matched against the socket path that the
//!   kernel will reach, which the tracer resolves within the command's root, with every
//!   `..` and every symbolic link resolved, the final component included: `*` and `?`
//!   stay within one path component, `**` crosses components, and `[...]` is a character
//!   class. `~` and variables are not expanded. Where `/var/run` is a link to `/run`, a
//!   pattern must name `/run`, which then matches both spellings. A path that cannot be
//!   resolved, such as a missing one, is refused. A backslash escapes the next character.
//!   A path that is not valid UTF-8 matches no pattern;
//! * `@name` for an abstract socket, where the glob after the `@` is matched against the
//!   name in the escaped form that kizz prints, with each byte that is not printable
//!   ASCII as `\xNN`. In it `*`, `?` and `[...]` work as usual, `**` is the same as `*`,
//!   and a backslash is a literal character.
//!
//! A path pattern matches no abstract name and an abstract pattern matches no path.
//! [`SocketPattern::parse`] reports invalid patterns via [`SocketPatternError`].
//!
//! The socket policy is excluded from step keys and is never persisted. The engine
//! gives each traced command the [`SocketAccess`] of [`SocketsPolicy::access`], which
//! the tracer enforces; an untraced or interactive command is not checked.

use std::{fmt, sync::Arc};

use globset::{GlobBuilder, GlobMatcher};
use kizz_trace::{AbsolutePath, Connection, SocketAccess, SocketPolicy};

/// The prefix of an abstract socket pattern.
const ABSTRACT_PREFIX: char = '@';

/// Which Unix sockets the command of a step may connect to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SocketsPolicy {
    /// `sockets=False`: no Unix socket.
    #[default]
    Deny,
    /// `sockets=True`: any Unix socket, only recorded.
    AllowAll,
    /// `sockets=[...]`: only the sockets that the patterns match, in the order
    /// written.
    Patterns(Vec<SocketPattern>),
}

impl SocketsPolicy {
    /// The policy as a message names it: `sockets=False`, `sockets=True`, or
    /// `sockets=[...]` with each pattern as written, such as
    /// `sockets=["/run/user/*/ssh-agent.socket"]`.
    #[must_use]
    pub fn rules_text(&self) -> String {
        match self {
            Self::Deny => "sockets=False".to_owned(),
            Self::AllowAll => "sockets=True".to_owned(),
            Self::Patterns(patterns) => {
                let patterns: Vec<String> = patterns
                    .iter()
                    .map(|pattern| format!("\"{pattern}\""))
                    .collect();
                format!("sockets=[{}]", patterns.join(", "))
            },
        }
    }

    /// Whether the policy allows the socket at `path`.
    #[must_use]
    pub fn allows_path(
        &self,
        path: &AbsolutePath,
    ) -> bool {
        match self {
            Self::Deny => false,
            Self::AllowAll => true,
            Self::Patterns(patterns) => patterns.iter().any(|pattern| pattern.matches_path(path)),
        }
    }

    /// Whether the policy allows the abstract socket `name`, without its leading
    /// NUL byte.
    #[must_use]
    pub fn allows_abstract(
        &self,
        name: &[u8],
    ) -> bool {
        match self {
            Self::Deny => false,
            Self::AllowAll => true,
            Self::Patterns(patterns) => {
                patterns
                    .iter()
                    .any(|pattern| pattern.matches_abstract(name))
            },
        }
    }

    /// The access that the tracer enforces for this policy: [`SocketAccess::Deny`],
    /// [`SocketAccess::AllowAll`], or [`SocketAccess::Allow`] over the patterns.
    #[must_use]
    pub fn access(&self) -> SocketAccess {
        match self {
            Self::Deny => SocketAccess::Deny,
            Self::AllowAll => SocketAccess::AllowAll,
            Self::Patterns(patterns) => {
                SocketAccess::Allow(Arc::new(PatternPolicy {
                    patterns: patterns.clone(),
                }))
            },
        }
    }
}

/// The [`SocketPolicy`] of a `sockets` list: a socket is allowed when any of the
/// patterns matches it.
#[derive(Debug)]
struct PatternPolicy {
    /// The patterns, in the order written.
    patterns: Vec<SocketPattern>,
}

impl SocketPolicy for PatternPolicy {
    fn allows(
        &self,
        socket: &Connection,
    ) -> bool {
        match socket {
            // The tracer gives the path that it resolved, which alone decides.
            Connection::UnixPath(path, resolved) => {
                let reached = resolved.as_ref().unwrap_or(path);
                self.patterns
                    .iter()
                    .any(|pattern| pattern.matches_path(reached))
            },
            Connection::UnixAbstract(name) => {
                self.patterns
                    .iter()
                    .any(|pattern| pattern.matches_abstract(name))
            },
            Connection::Ip(..) => false,
        }
    }
}

/// What a socket pattern matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    /// Socket paths.
    Path,
    /// Abstract socket names.
    Abstract,
}

/// One pattern of a `sockets` list.
#[derive(Debug, Clone)]
pub struct SocketPattern {
    /// The pattern, as written.
    text: String,
    /// Whether it matches paths or abstract names.
    target: Target,
    /// The compiled glob: over the normalized path, or over the escaped name after
    /// the `@`.
    matcher: GlobMatcher,
}

impl PartialEq for SocketPattern {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        self.text == other.text
    }
}

impl Eq for SocketPattern {}

impl fmt::Display for SocketPattern {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// What is wrong with a socket pattern.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SocketPatternProblem {
    /// The pattern is empty.
    #[error("the pattern is empty")]
    Empty,
    /// The pattern neither starts with `/` nor with `@`.
    #[error(
        "a pattern must be an absolute path that starts with `/`, or `@name` for an abstract socket"
    )]
    NotAbsolute,
    /// The pattern is `@` with no name.
    #[error("an abstract socket pattern needs a name after `@`")]
    NoAbstractName,
    /// The glob is malformed.
    #[error("{0}")]
    Glob(String),
}

/// An invalid pattern of a `sockets` list.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("sockets pattern \"{pattern}\": {problem}")]
pub struct SocketPatternError {
    /// The pattern, as written.
    pub pattern: String,
    /// What is wrong with it.
    pub problem: SocketPatternProblem,
}

impl SocketPattern {
    /// Parse `text`: a path glob that starts with `/`, or `@name` for an abstract
    /// socket.
    ///
    /// # Errors
    ///
    /// Returns a [`SocketPatternError`] that names `text` and its problem when it is
    /// empty, relative, `@` alone, or a malformed glob, such as one with an unclosed
    /// `[`.
    pub fn parse(text: &str) -> Result<Self, SocketPatternError> {
        let error = |problem| {
            SocketPatternError {
                pattern: text.to_owned(),
                problem,
            }
        };
        let (target, glob) = if let Some(name) = text.strip_prefix(ABSTRACT_PREFIX) {
            if name.is_empty() {
                return Err(error(SocketPatternProblem::NoAbstractName));
            }
            (Target::Abstract, name.to_owned())
        } else if text.is_empty() {
            return Err(error(SocketPatternProblem::Empty));
        } else if text.starts_with('/') {
            (Target::Path, normalize(text))
        } else {
            return Err(error(SocketPatternProblem::NotAbsolute));
        };
        let matcher = GlobBuilder::new(&glob)
            .literal_separator(target == Target::Path)
            .backslash_escape(target == Target::Path)
            .build()
            .map_err(|glob_error| error(SocketPatternProblem::Glob(glob_error.kind().to_string())))?
            .compile_matcher();
        Ok(Self {
            text: text.to_owned(),
            target,
            matcher,
        })
    }

    /// The pattern, as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether this is a path pattern that matches `path`. A path that is not valid
    /// UTF-8 matches no pattern.
    #[must_use]
    pub fn matches_path(
        &self,
        path: &AbsolutePath,
    ) -> bool {
        self.target == Target::Path
            && path
                .as_path()
                .to_str()
                .is_some_and(|path| self.matcher.is_match(path))
    }

    /// Whether this is an abstract pattern that matches the abstract socket `name`,
    /// without its leading NUL byte, in the escaped form that kizz prints.
    #[must_use]
    pub fn matches_abstract(
        &self,
        name: &[u8],
    ) -> bool {
        self.target == Target::Abstract
            && self
                .matcher
                .is_match(name.escape_ascii().to_string().as_str())
    }
}

/// The absolute glob `text` with `.` components and repeated separators removed,
/// as the tracer normalizes paths.
fn normalize(text: &str) -> String {
    let components: Vec<&str> = text
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .collect();
    format!("/{}", components.join("/"))
}

/// Unit tests of the patterns and the policy.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]
mod tests {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

    use super::*;

    /// An absolute path for a test.
    fn path(text: &str) -> AbsolutePath {
        AbsolutePath::new(text).unwrap()
    }

    /// The pattern `text`, which must be valid.
    fn pattern(text: &str) -> SocketPattern {
        SocketPattern::parse(text).unwrap()
    }

    #[test]
    fn a_star_stays_in_one_component_and_two_stars_cross_components() {
        let one = pattern("/run/user/*/ssh-agent.socket");
        assert!(one.matches_path(&path("/run/user/1000/ssh-agent.socket")));
        assert!(!one.matches_path(&path("/run/user/1000/x/ssh-agent.socket")));
        let two = pattern("/tmp/**");
        assert!(two.matches_path(&path("/tmp/a")));
        assert!(two.matches_path(&path("/tmp/a/b/c.sock")));
        assert!(!two.matches_path(&path("/var/tmp/a")));
    }

    #[test]
    fn question_marks_and_classes_match_one_character() {
        let question = pattern("/tmp/s?.sock");
        assert!(question.matches_path(&path("/tmp/s1.sock")));
        assert!(!question.matches_path(&path("/tmp/s12.sock")));
        assert!(!question.matches_path(&path("/tmp/s/.sock")));
        let class = pattern("/tmp/[ab].sock");
        assert!(class.matches_path(&path("/tmp/a.sock")));
        assert!(!class.matches_path(&path("/tmp/c.sock")));
    }

    #[test]
    fn an_exact_path_matches_only_itself_and_spellings_differ() {
        let exact = pattern("/run/nscd/socket");
        assert!(exact.matches_path(&path("/run/nscd/socket")));
        assert!(!exact.matches_path(&path("/var/run/nscd/socket")));
        assert!(!exact.matches_path(&path("/run/nscd/socket2")));
        assert!(!pattern("/var/run/nscd/socket").matches_path(&path("/run/nscd/socket")));
        assert!(pattern("/run//nscd/./socket").matches_path(&path("/run/nscd/socket")));
    }

    #[test]
    fn a_backslash_escapes_a_glob_character_in_a_path() {
        let escaped = pattern(r"/tmp/a\*b");
        assert!(escaped.matches_path(&path("/tmp/a*b")));
        assert!(!escaped.matches_path(&path("/tmp/axb")));
    }

    #[test]
    fn abstract_patterns_match_abstract_names_only() {
        let name = pattern("@kizz");
        assert!(name.matches_abstract(b"kizz"));
        assert!(!name.matches_abstract(b"kizz2"));
        assert!(!name.matches_path(&path("/kizz")));
        let glob = pattern("@na*");
        assert!(glob.matches_abstract(b"name"));
        assert!(glob.matches_abstract(b"na/me"));
        assert!(!glob.matches_abstract(b"other"));
        assert!(pattern("@na**").matches_abstract(b"na/m/e"));
        assert!(!pattern("/**").matches_abstract(b"kizz"));
        assert!(!pattern("/kizz").matches_abstract(b"kizz"));
    }

    #[test]
    fn abstract_names_match_in_their_escaped_form() {
        let escaped = pattern(r"@kizz\x00x");
        assert!(escaped.matches_abstract(b"kizz\0x"));
        assert!(!escaped.matches_abstract(b"kizz0x"));
        assert!(pattern("@kizz*").matches_abstract(b"kizz\xff"));
    }

    #[test]
    fn a_path_that_is_not_utf_8_matches_nothing() {
        let invalid = AbsolutePath::new(OsStr::from_bytes(b"/tmp/\xff.sock")).unwrap();
        assert!(!pattern("/tmp/**").matches_path(&invalid));
        assert!(!pattern("/tmp/*").matches_path(&invalid));
        assert!(SocketsPolicy::AllowAll.allows_path(&invalid));
    }

    #[test]
    fn invalid_patterns_are_errors() {
        for (text, problem) in [
            ("relative", SocketPatternProblem::NotAbsolute),
            ("run/x", SocketPatternProblem::NotAbsolute),
            ("~/x", SocketPatternProblem::NotAbsolute),
            ("", SocketPatternProblem::Empty),
            ("@", SocketPatternProblem::NoAbstractName),
        ] {
            let error = SocketPattern::parse(text).unwrap_err();
            assert_eq!(error, SocketPatternError {
                pattern: text.to_owned(),
                problem,
            });
        }
        let error = SocketPattern::parse("/tmp/[ab").unwrap_err();
        assert!(
            matches!(error.problem, SocketPatternProblem::Glob(_)),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .starts_with("sockets pattern \"/tmp/[ab\": "),
            "{error}"
        );
        assert!(SocketPattern::parse("@[ab").is_err());
    }

    #[test]
    fn the_policy_allows_what_its_patterns_match() {
        let socket = path("/tmp/s.sock");
        assert!(!SocketsPolicy::Deny.allows_path(&socket));
        assert!(!SocketsPolicy::Deny.allows_abstract(b"kizz"));
        assert!(SocketsPolicy::AllowAll.allows_abstract(b"kizz"));
        assert!(!SocketsPolicy::Patterns(Vec::new()).allows_path(&socket));
        let listed = SocketsPolicy::Patterns(vec![pattern("/tmp/*.sock"), pattern("@kizz")]);
        assert!(listed.allows_path(&socket));
        assert!(listed.allows_abstract(b"kizz"));
        assert!(!listed.allows_path(&path("/run/s.sock")));
        assert_eq!(SocketsPolicy::default(), SocketsPolicy::Deny);
    }

    #[test]
    fn the_rules_text_names_the_policy() {
        assert_eq!(SocketsPolicy::Deny.rules_text(), "sockets=False");
        assert_eq!(SocketsPolicy::AllowAll.rules_text(), "sockets=True");
        assert_eq!(
            SocketsPolicy::Patterns(vec![pattern("/a/*"), pattern("@b")]).rules_text(),
            "sockets=[\"/a/*\", \"@b\"]"
        );
        assert_eq!(pattern("/a//b").as_str(), "/a//b");
        assert_eq!(pattern("/a/*"), pattern("/a/*"));
        assert_ne!(pattern("/a/*"), pattern("/a/?"));
    }

    #[test]
    fn the_access_of_a_policy_is_what_the_tracer_enforces() {
        let socket = Connection::UnixPath(path("/tmp/s.sock"), None);
        let named = Connection::UnixAbstract(b"kizz".to_vec());
        assert_eq!(SocketsPolicy::Deny.access(), SocketAccess::Deny);
        assert_eq!(SocketsPolicy::AllowAll.access(), SocketAccess::AllowAll);
        let listed =
            SocketsPolicy::Patterns(vec![pattern("/tmp/*.sock"), pattern("@kizz")]).access();
        assert!(matches!(listed, SocketAccess::Allow(_)));
        assert!(listed.allows(&socket));
        assert!(listed.allows(&named));
        assert!(!listed.allows(&Connection::UnixPath(path("/run/s.sock"), None)));
        // A resolved path decides, not the path as given.
        assert!(listed.allows(&Connection::UnixPath(
            path("/run/link.sock"),
            Some(path("/tmp/s.sock"))
        )));
        assert!(!listed.allows(&Connection::UnixPath(
            path("/tmp/link.sock"),
            Some(path("/run/s.sock"))
        )));
        assert!(!listed.allows(&Connection::UnixAbstract(b"other".to_vec())));
        let empty = SocketsPolicy::Patterns(Vec::new()).access();
        assert!(!empty.allows(&socket));
    }
}

// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Unit tests for source URLs: the grammar, the canonical and display forms,
//! module resolution and file names.

use super::{Location, Scheme, Source, SourceKind, SourceProblem, is_full_commit_id, is_remote};

/// Parse `url`, which must parse.
fn parse(url: &str) -> Source {
    Source::parse(url).unwrap_or_else(|error| panic!("{url}: {error}"))
}

/// The problem of `url`, which must not parse.
fn problem(url: &str) -> SourceProblem {
    Source::parse(url).map_or_else(
        |error| error.problem,
        |source| panic!("{url} parsed: {source:?}"),
    )
}

/// The message of `url`'s error, which must not parse.
fn message(url: &str) -> String {
    Source::parse(url).map_or_else(
        |error| error.to_string(),
        |source| panic!("{url} parsed: {source:?}"),
    )
}

/// Every form of the URL table parses to its scheme, kind and parts.
#[test]
fn every_form_parses() {
    let cases = [
        (
            "https://example.com/path/file.txt?x=1",
            Scheme::Https,
            SourceKind::File,
            Location::Http {
                host: "example.com".to_owned(),
                path: "/path/file.txt".to_owned(),
                query: Some("x=1".to_owned()),
            },
        ),
        (
            "http://example.com/path/file",
            Scheme::Http,
            SourceKind::File,
            Location::Http {
                host: "example.com".to_owned(),
                path: "/path/file".to_owned(),
                query: None,
            },
        ),
        (
            "github://owner/repo//path/in/repo.star?ref=v3",
            Scheme::Github,
            SourceKind::File,
            Location::Github {
                owner: "owner".to_owned(),
                repository: "repo".to_owned(),
                path: "path/in/repo.star".to_owned(),
                git_ref: "v3".to_owned(),
            },
        ),
        (
            "git+https://host/any/depth/repo.git//path/in/repo?ref=main",
            Scheme::GitHttps,
            SourceKind::File,
            Location::Git {
                repository: "git+https://host/any/depth/repo.git".to_owned(),
                path: "path/in/repo".to_owned(),
                git_ref: "main".to_owned(),
            },
        ),
        (
            "git://host/x.git//p?ref=r",
            Scheme::GitHttps,
            SourceKind::File,
            Location::Git {
                repository: "git+https://host/x.git".to_owned(),
                path: "p".to_owned(),
                git_ref: "r".to_owned(),
            },
        ),
        (
            "git+ssh://git@host/org/repo.git//path?ref=v1",
            Scheme::GitSsh,
            SourceKind::File,
            Location::Git {
                repository: "git+ssh://git@host/org/repo.git".to_owned(),
                path: "path".to_owned(),
                git_ref: "v1".to_owned(),
            },
        ),
        (
            "git+file:///abs/path/repo.git//path?ref=main",
            Scheme::GitFile,
            SourceKind::File,
            Location::Git {
                repository: "git+file:///abs/path/repo.git".to_owned(),
                path: "path".to_owned(),
                git_ref: "main".to_owned(),
            },
        ),
        (
            "s3://bucket/key/file.tgz",
            Scheme::S3,
            SourceKind::File,
            Location::S3 {
                bucket: "bucket".to_owned(),
                key: "key/file.tgz".to_owned(),
            },
        ),
        (
            "s3://bucket/prefix/",
            Scheme::S3,
            SourceKind::Tree,
            Location::S3 {
                bucket: "bucket".to_owned(),
                key: "prefix/".to_owned(),
            },
        ),
    ];
    for (url, scheme, kind, location) in cases {
        let source = parse(url);
        assert_eq!(source.scheme(), scheme, "{url}");
        assert_eq!(source.kind(), kind, "{url}");
        assert_eq!(source.location(), &location, "{url}");
        assert_eq!(source.written(), url);
        assert_eq!(source.fragment(), None);
    }
}

/// The URL that git connects with uses git's own transport scheme, and `git://`
/// is git over https.
#[test]
fn git_remotes_use_the_transport_scheme() {
    let remotes = [
        (
            "git+https://host/org/repo.git//p?ref=r",
            "https://host/org/repo.git",
        ),
        (
            "git://host/org/repo.git//p?ref=r",
            "https://host/org/repo.git",
        ),
        (
            "git+ssh://git@host/org/repo.git//p?ref=r",
            "ssh://git@host/org/repo.git",
        ),
        ("git+file:///srv/repo.git//p?ref=r", "file:///srv/repo.git"),
    ];
    for (url, remote) in remotes {
        assert_eq!(parse(url).remote(), Some(remote), "{url}");
    }
    assert_eq!(parse("https://h/a").remote(), None);
}

/// `git://` is an alias: its canonical URL is the `git+https://` one.
#[test]
fn git_alias_has_the_git_https_canonical_url() {
    let alias = parse("git://host/x.git//p?ref=r");
    let full = parse("git+https://host/x.git//p?ref=r");
    assert_eq!(alias.canonical(), "git+https://host/x.git//p?ref=r");
    assert_eq!(alias.canonical(), full.canonical());
    assert_eq!(alias.location(), full.location());
}

/// The scheme and host are lower-cased, the path, query and `ref` keep their
/// case, and the fragment is dropped.
#[test]
fn canonical_form_lowercases_scheme_and_host_only() {
    let cases = [
        (
            "HTTPS://Example.COM/Path/File.TXT?Q=A#ttl=1",
            "https://example.com/Path/File.TXT?Q=A",
        ),
        ("Http://Example.COM:8080/A", "http://example.com:8080/A"),
        (
            "GitHub://Owner/Repo//Dir/F.star?ref=Main",
            "github://owner/Repo//Dir/F.star?ref=Main",
        ),
        (
            "GIT+HTTPS://Host.Example/Org/Repo.git//Dir/F?ref=Feature/X",
            "git+https://host.example/Org/Repo.git//Dir/F?ref=Feature/X",
        ),
        (
            "Git://HOST/X.git//P?ref=R",
            "git+https://host/X.git//P?ref=R",
        ),
        ("S3://Bucket/Key/Obj", "s3://bucket/Key/Obj"),
    ];
    for (url, canonical) in cases {
        assert_eq!(parse(url).canonical(), canonical, "{url}");
    }
    let git = parse("git+https://h/r.git//p?ref=Main");
    assert_eq!(git.git_ref(), Some("Main"));
}

/// Two URLs that differ only in their fragment have one canonical URL, and the
/// fragment is kept apart.
#[test]
fn fragment_is_not_part_of_the_canonical_url() {
    let plain = parse("github://o/r//lib.star?ref=v1");
    let with = parse("github://o/r//lib.star?ref=v1#ttl=5&on_failure=warn");
    let other = parse("github://o/r//lib.star?ref=v1#ttl=${LIB_TTL:-0}");
    assert_eq!(plain.canonical(), with.canonical());
    assert_eq!(plain.canonical(), other.canonical());
    assert!(!with.canonical().contains('#'));
    assert!(!with.display().contains('#'));
    assert_eq!(with.fragment(), Some("ttl=5&on_failure=warn"));
    assert_eq!(parse("https://h/a#").fragment(), Some(""));
}

/// For every scheme but `git+ssh`, URLs that differ only in userinfo have one
/// canonical URL, and neither it nor the display form holds userinfo.
#[test]
fn userinfo_is_never_part_of_the_identity() {
    let templates = [
        "https://{}host/a/file.txt",
        "http://{}host/a/file.txt",
        "git+https://{}host/org/repo.git//p?ref=r",
        "git://{}host/org/repo.git//p?ref=r",
        "git+file://{}/srv/repo.git//p?ref=r",
        "github://{}owner/repo//p?ref=r",
        "s3://{}bucket/key",
    ];
    for template in templates {
        let urls = ["", "alice@", "alice:secret@"].map(|userinfo| template.replace("{}", userinfo));
        let sources = urls.each_ref().map(|url| parse(url));
        let [none, user, password] = &sources;
        assert_eq!(none.canonical(), user.canonical(), "{template}");
        assert_eq!(none.canonical(), password.canonical(), "{template}");
        for source in &sources {
            for text in [source.canonical(), source.display()] {
                assert!(!text.contains("alice"), "{text}");
                assert!(!text.contains("secret"), "{text}");
                assert!(!text.contains('@'), "{text}");
            }
            assert!(!format!("{source:?}").contains("secret"));
            assert!(!source.to_string().contains("secret"));
        }
        assert!(password.written().contains("alice:secret@"), "{template}");
    }
}

/// A `git+ssh` user name is part of the address: different users are different
/// sources, and a password is dropped.
#[test]
fn git_ssh_keeps_the_user_name_and_drops_the_password() {
    let git = parse("git+ssh://git@host/org/repo.git//p?ref=r");
    let alice = parse("git+ssh://alice@host/org/repo.git//p?ref=r");
    let nobody = parse("git+ssh://host/org/repo.git//p?ref=r");
    let secret = parse("git+ssh://git:secret@host/org/repo.git//p?ref=r");
    assert_eq!(git.canonical(), "git+ssh://git@host/org/repo.git//p?ref=r");
    assert_eq!(
        alice.canonical(),
        "git+ssh://alice@host/org/repo.git//p?ref=r"
    );
    assert_eq!(nobody.canonical(), "git+ssh://host/org/repo.git//p?ref=r");
    assert_ne!(git.canonical(), alice.canonical());
    assert_ne!(git.canonical(), nobody.canonical());
    assert_ne!(alice.canonical(), nobody.canonical());
    assert_eq!(secret.canonical(), git.canonical());
    assert_eq!(secret.display(), "git+ssh://git@host/org/repo.git//p?ref=r");
    assert!(!format!("{secret:?}").contains("secret"));
    assert_eq!(
        secret.written(),
        "git+ssh://git:secret@host/org/repo.git//p?ref=r"
    );
    assert_eq!(secret.remote(), Some("ssh://git:secret@host/org/repo.git"));
}

/// The display form is the URL as written, without its fragment or
/// credentials.
#[test]
fn display_form_is_the_written_url_without_credentials() {
    let source = parse("git://Tok@Host/x.git//p?ref=r#ttl=1");
    assert_eq!(source.display(), "git://Host/x.git//p?ref=r");
    assert_eq!(source.to_string(), source.display());
    let source = parse("HTTPS://user:pw@Example.com/a?b=c");
    assert_eq!(source.display(), "HTTPS://Example.com/a?b=c");
}

/// An error names the URL without its credentials.
#[test]
fn errors_never_show_credentials() {
    for url in [
        "https://alice:secret@/dir/a.txt",
        "git+https://alice:secret@h/r.git//p",
        "git+ssh://git:secret@h/r.git//p",
        "s3://alice:secret@b/k?x",
    ] {
        let text = message(url);
        assert!(!text.contains("secret"), "{text}");
        if !url.starts_with("git+ssh") {
            assert!(!text.contains("alice"), "{text}");
        }
    }
    assert!(message("git+ssh://git:secret@h/r.git//p").starts_with("`git+ssh://git@h/r.git//p`"));
}

/// A user name or password with an unencoded `/`, `?` or `#` ends the authority
/// early and leaves part of the credential where the host should be: such a URL
/// fails, and its error shows only the scheme, or nothing when the text is not
/// a URL, so no part of the credential is printed.
#[test]
fn malformed_userinfo_never_reaches_an_error() {
    let cases = [
        (
            "https://alice:se/cret@h/a.txt",
            SourceProblem::InvalidHost(super::NETWORK_HOST),
            "https://",
        ),
        (
            "https://alice:se?cret@h/a.txt",
            SourceProblem::InvalidHost(super::NETWORK_HOST),
            "https://",
        ),
        (
            "https://alice:se#cret@h/a.txt",
            SourceProblem::InvalidHost(super::NETWORK_HOST),
            "https://",
        ),
        (
            "git+https://alice:se/cret@h/r.git//p?ref=x",
            SourceProblem::InvalidHost(super::NETWORK_HOST),
            "git+https://",
        ),
        (
            "git+ssh://git:se/cret@h/r.git//p?ref=x",
            SourceProblem::InvalidHost(super::NETWORK_HOST),
            "git+ssh://",
        ),
        (
            "s3://alice:se/cret@b/k",
            SourceProblem::InvalidHost("an S3 bucket name"),
            "s3://",
        ),
        (
            "github://alice:se/cret@o/r//p?ref=x",
            SourceProblem::InvalidHost("a GitHub owner name"),
            "github://",
        ),
        (
            "git+file://alice:se/cret@/r.git//p?ref=x",
            SourceProblem::FileHost,
            "git+file://",
        ),
        (
            "ftp://alice:se/cret@h/a",
            SourceProblem::UnknownScheme("ftp".to_owned()),
            "ftp://",
        ),
        ("https:/alice:secret@h/a.txt", SourceProblem::NotUrl, ""),
        ("alice:secret@h/a.txt", SourceProblem::NotUrl, ""),
        ("https:/alice:se@h/a://b", SourceProblem::NotUrl, ""),
        ("https:/alice:se#cret@h/a://b", SourceProblem::NotUrl, ""),
    ];
    for (url, expected, shown) in cases {
        let error = Source::parse(url)
            .map_or_else(|error| error, |source| panic!("{url} parsed: {source:?}"));
        assert_eq!(error.problem, expected, "{url}");
        assert_eq!(error.url, shown, "{url}");
        for text in [error.to_string(), format!("{error:?}")] {
            for secret in ["alice", "secret", "se/cret", "cret", ":se", "git:"] {
                assert!(!text.contains(secret), "{url}: {text}");
            }
        }
    }
    let text = message("https://alice:se/cret@h/a.txt");
    assert!(
        text.starts_with("`https://`: the URL's host is not valid"),
        "{text}"
    );
    assert!(text.contains("percent-encoded"), "{text}");
    let text = message("https:/alice:secret@h/a.txt");
    assert!(
        text.contains("not shown because it may hold a credential"),
        "{text}"
    );
    assert!(text.contains("not a URL"), "{text}");
    assert_eq!(
        message("lib/a.star"),
        "`lib/a.star`: it is not a URL: expected `scheme://...`"
    );
}

/// A percent-encoded `/`, `?`, `#` or `@` in userinfo is userinfo: the URL
/// parses, and its canonical URL and display form hold none of it.
#[test]
fn encoded_userinfo_is_userinfo() {
    let source = parse("https://alice:se%2Fc%3Fr%23e%40t@h/a.txt");
    assert_eq!(source.canonical(), "https://h/a.txt");
    assert_eq!(source.display(), "https://h/a.txt");
    assert_eq!(source.written(), "https://alice:se%2Fc%3Fr%23e%40t@h/a.txt");
    let source = parse("git+ssh://git:pass%2F1@h/r.git//p?ref=x");
    assert_eq!(source.canonical(), "git+ssh://git@h/r.git//p?ref=x");
    assert_eq!(source.remote(), Some("ssh://git:pass%2F1@h/r.git"));
}

/// Hosts with a port, IPv4 addresses and IP literals parse; the host is
/// lower-cased and the port kept.
#[test]
fn hosts_with_ports_parse() {
    let cases = [
        (
            "https://Example.COM:8080/a",
            "https://example.com:8080/a",
            "example.com:8080",
        ),
        (
            "http://127.0.0.1:8080/a",
            "http://127.0.0.1:8080/a",
            "127.0.0.1:8080",
        ),
        ("https://[::1]:8080/a", "https://[::1]:8080/a", "[::1]:8080"),
        ("https://[::1]/a", "https://[::1]/a", "[::1]"),
        (
            "https://[2001:DB8::7]/a",
            "https://[2001:db8::7]/a",
            "[2001:db8::7]",
        ),
        (
            "https://[::FFFF:127.0.0.1]:443/a",
            "https://[::ffff:127.0.0.1]:443/a",
            "[::ffff:127.0.0.1]:443",
        ),
        (
            "https://[v1.fe80::a+en1]/a",
            "https://[v1.fe80::a+en1]/a",
            "[v1.fe80::a+en1]",
        ),
        (
            "https://u:p@Example.COM:8080/a",
            "https://example.com:8080/a",
            "example.com:8080",
        ),
        (
            "https://my_host.example~1/a",
            "https://my_host.example~1/a",
            "my_host.example~1",
        ),
    ];
    for (url, canonical, host) in cases {
        let source = parse(url);
        assert_eq!(source.canonical(), canonical, "{url}");
        assert!(
            matches!(source.location(), Location::Http { host: parsed, .. } if parsed == host),
            "{url}: {source:?}"
        );
    }
    let git = parse("git+https://[::1]:8080/r.git//p?ref=x");
    assert_eq!(git.canonical(), "git+https://[::1]:8080/r.git//p?ref=x");
    assert_eq!(git.remote(), Some("https://[::1]:8080/r.git"));
    let ssh = parse("git+ssh://git@Example.COM:2222/r.git//p?ref=x");
    assert_eq!(
        ssh.canonical(),
        "git+ssh://git@example.com:2222/r.git//p?ref=x"
    );
    assert_eq!(
        parse("git+ssh://127.0.0.1:22/r.git//p?ref=x").canonical(),
        "git+ssh://127.0.0.1:22/r.git//p?ref=x"
    );
}

/// A host, owner or bucket with characters that it cannot hold is an error
/// that says so, and a host that is only a port is an empty host.
#[test]
fn invalid_hosts_are_errors() {
    for url in [
        "https://h:/a",
        "https://h:80x/a",
        "https://h:1:2/a",
        "https://[::1/a",
        "https://[::1]x/a",
        "https://[::1]:/a",
        "https://[::g]/a",
        "https://[1.2.3.4]/a",
        "https://[v1]/a",
        "https://[]/a",
        "https://h%zz/a",
        "https://h%/a",
        "https://h\"/a",
        "https://h o/a",
        "git+https://h:x/r.git//p?ref=x",
        "git+ssh://git@h:x/r.git//p?ref=x",
    ] {
        assert_eq!(
            problem(url),
            SourceProblem::InvalidHost(super::NETWORK_HOST),
            "{url}"
        );
        let scheme = url.split_once("://").map_or("", |(scheme, _)| scheme);
        assert_eq!(
            Source::parse(url).err().map(|error| error.url),
            Some(format!("{scheme}://")),
            "{url}"
        );
    }
    assert_eq!(
        problem("github://o:1/r//p?ref=x"),
        SourceProblem::InvalidHost("a GitHub owner name")
    );
    assert_eq!(
        problem("s3://b:1/k"),
        SourceProblem::InvalidHost("an S3 bucket name")
    );
    assert_eq!(
        problem("s3://b%41/k"),
        SourceProblem::InvalidHost("an S3 bucket name")
    );
    assert_eq!(problem("https://:8080/a"), SourceProblem::EmptyHost);
    assert_eq!(problem("http://alice@:8080/a"), SourceProblem::EmptyHost);
    assert!(message("github://o:1/r//p?ref=x").contains("expected a GitHub owner name"));
}

/// `ref` is required on `github` and `git+` URLs, and the error says why.
#[test]
fn ref_is_required() {
    for url in [
        "github://o/r//p",
        "git+https://h/r.git//p",
        "git://h/r.git//p",
        "git+ssh://git@h/r.git//p",
        "git+file:///r.git//p",
        "git+https://h/r.git//p?",
    ] {
        assert_eq!(problem(url), SourceProblem::MissingRef, "{url}");
        let text = message(url);
        assert!(text.contains("?ref="), "{text}");
        assert!(text.contains("no implicit default branch"), "{text}");
    }
    assert_eq!(
        problem("git+https://h/r.git//p?ref="),
        SourceProblem::EmptyRef
    );
    assert_eq!(
        problem("git+https://h/r.git//p?ref=a&ref=b"),
        SourceProblem::RepeatedRef
    );
}

/// A full `refs/...` name and a percent-encoded `/` are accepted as the `ref`.
#[test]
fn full_ref_names_are_accepted() {
    let source = parse("git+https://h/r.git//p?ref=refs/heads/main");
    assert_eq!(source.git_ref(), Some("refs/heads/main"));
    let source = parse("github://o/r//p?ref=refs/tags/v1.0");
    assert_eq!(source.git_ref(), Some("refs/tags/v1.0"));
    let source = parse("git+https://h/r.git//p?ref=feature%2Fx");
    assert_eq!(source.git_ref(), Some("feature/x"));
}

/// A 40-digit and a 64-digit hexadecimal `ref` are immutable; a tag name and a
/// short hexadecimal string are not.
#[test]
fn full_commit_ids_are_immutable() {
    let sha1 = "0123456789abcdef0123456789ABCDEF01234567";
    let sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    assert!(is_full_commit_id(sha1));
    assert!(is_full_commit_id(sha256));
    assert!(parse(&format!("git+https://h/r.git//p?ref={sha1}")).is_immutable());
    assert!(parse(&format!("github://o/r//p?ref={sha256}")).is_immutable());
    for git_ref in [
        "v1.2.3",
        "abc1234",
        "main",
        "0123456789abcdef0123456789abcdef0123456g",
    ] {
        assert!(
            !parse(&format!("git+https://h/r.git//p?ref={git_ref}")).is_immutable(),
            "{git_ref}"
        );
    }
    assert!(!parse("https://h/0123456789abcdef0123456789abcdef01234567").is_immutable());
    assert!(!parse("s3://b/k").is_immutable());
}

/// A trailing `/` makes a tree on `git+` and `s3` URLs, and `//` with nothing
/// after it is the whole repository.
#[test]
fn trailing_slash_makes_a_tree() {
    let tree = parse("git+https://h/r.git//docs/?ref=x");
    assert_eq!(tree.kind(), SourceKind::Tree);
    let whole = parse("git+https://h/r.git//?ref=x");
    assert_eq!(whole.kind(), SourceKind::Tree);
    assert!(matches!(whole.location(), Location::Git { path, .. } if path.is_empty()));
    assert_eq!(
        parse("git+ssh://git@h/r.git//a/b/?ref=x").kind(),
        SourceKind::Tree
    );
    assert_eq!(
        parse("git+file:///r.git//a/?ref=x").kind(),
        SourceKind::Tree
    );
    assert_eq!(parse("s3://bucket/prefix/").kind(), SourceKind::Tree);
    assert_eq!(parse("s3://bucket/").kind(), SourceKind::Tree);
    assert_eq!(
        parse("git+https://h/r.git//docs?ref=x").kind(),
        SourceKind::File
    );
    assert_eq!(parse("s3://bucket/prefix").kind(), SourceKind::File);
}

/// A tree on `github` is an error that points at the `git+https` form.
#[test]
fn trees_on_github_are_errors() {
    let text = message("github://owner/repo//path/?ref=x");
    assert!(
        text.contains("git+https://github.com/owner/repo.git//path/"),
        "{text}"
    );
    assert!(matches!(
        problem("github://owner/repo//?ref=x"),
        SourceProblem::GithubTree(_)
    ));
}

/// An `https` or `http` URL is always one file, whatever its path ends with:
/// it never parses to a tree and never fails for its trailing `/`, which stays
/// in the URL that is sent, in the canonical URL and in the display form.
#[test]
fn http_urls_are_always_one_file() {
    let cases = [
        (
            "https://host/download/latest/",
            "https://host/download/latest/",
            "/download/latest/",
        ),
        ("https://h/a/", "https://h/a/", "/a/"),
        ("http://h/a/", "http://h/a/", "/a/"),
        ("https://h/", "https://h/", "/"),
        ("https://h", "https://h", ""),
        ("HTTPS://u:p@H/A/?q=1", "https://h/A/?q=1", "/A/"),
    ];
    for (url, canonical, expected_path) in cases {
        let source = parse(url);
        assert_eq!(source.kind(), SourceKind::File, "{url}");
        assert_eq!(source.written(), url);
        assert_eq!(source.canonical(), canonical);
        assert!(
            matches!(source.location(), Location::Http { path, .. } if path == expected_path),
            "{url}"
        );
    }
    assert_eq!(parse("HTTPS://u:p@H/A/?q=1").display(), "HTTPS://H/A/?q=1");
    assert_ne!(
        parse("https://h/a/").canonical(),
        parse("https://h/a").canonical()
    );
}

/// Malformed URLs fail with a message that names the problem.
#[test]
fn malformed_urls_name_the_problem() {
    let cases = [
        (
            "github://o/r//p?ref=x&depth=1",
            SourceProblem::UnknownParameter("depth".to_owned()),
            "`depth`",
        ),
        (
            "git+https://h/r.git//p?ref=x&x=1",
            SourceProblem::UnknownParameter("x".to_owned()),
            "`x`",
        ),
        (
            "git+ssh://h/r.git//p?branch=x",
            SourceProblem::UnknownParameter("branch".to_owned()),
            "`branch`",
        ),
        (
            "s3://bucket/key?versionId=1",
            SourceProblem::S3Query,
            "percent-encode",
        ),
        ("s3://bucket/key?", SourceProblem::S3Query, "takes no query"),
        ("https:///a.txt", SourceProblem::EmptyHost, "empty host"),
        (
            "git+https:///r.git//p?ref=x",
            SourceProblem::EmptyHost,
            "empty host",
        ),
        (
            "git+ssh://git@/r.git//p?ref=x",
            SourceProblem::EmptyHost,
            "empty host",
        ),
        (
            "github:///repo//p?ref=x",
            SourceProblem::EmptyOwner,
            "empty owner",
        ),
        (
            "github://o//p?ref=x",
            SourceProblem::EmptyRepository,
            "empty repository",
        ),
        (
            "git+https://h//p?ref=x",
            SourceProblem::EmptyRepository,
            "empty repository",
        ),
        (
            "github://o/org/r//p?ref=x",
            SourceProblem::GithubRepository,
            "`owner/repo`",
        ),
        ("s3:///key", SourceProblem::EmptyBucket, "empty bucket"),
        ("s3://bucket", SourceProblem::MissingKey, "no object"),
        (
            "git+https://h/r.git/p?ref=x",
            SourceProblem::MissingSeparator,
            "no `//` after the repository",
        ),
        (
            "git+file:///r.git?ref=x",
            SourceProblem::MissingSeparator,
            "no `//` after the repository",
        ),
        (
            "github://o/r/p?ref=x",
            SourceProblem::MissingSeparator,
            "no `//` after the repository",
        ),
        (
            "git+file://host/r.git//p?ref=x",
            SourceProblem::FileHost,
            "takes no host",
        ),
        (
            "ftp://h/a",
            SourceProblem::UnknownScheme("ftp".to_owned()),
            "`ftp` is not supported",
        ),
        ("lib/a.star", SourceProblem::NotUrl, "not a URL"),
        (
            "git+https://h/r.git//a%zz?ref=x",
            SourceProblem::Escape,
            "hexadecimal",
        ),
    ];
    for (url, expected, phrase) in cases {
        assert_eq!(problem(url), expected, "{url}");
        let text = message(url);
        assert!(text.contains(phrase), "{url}: {text}");
    }
}

/// A path in a repository that the entry path rules reject is an error.
#[test]
fn repository_paths_follow_the_entry_path_rules() {
    for url in [
        "git+https://h/r.git//a/../b?ref=x",
        "git+https://h/r.git//a//b?ref=x",
        "github://o/r//a%5Cb?ref=x",
        "git+https://h/r.git//a/../?ref=x",
    ] {
        assert!(
            matches!(problem(url), SourceProblem::RepositoryPath(_)),
            "{url}"
        );
    }
}

/// `${` outside the fragment is literal text and part of the canonical URL.
#[test]
fn dollar_brace_outside_the_fragment_is_literal() {
    let source = parse("https://h/${DIR}/a.txt?v=${V}#ttl=${T}");
    assert_eq!(source.canonical(), "https://h/${DIR}/a.txt?v=${V}");
    assert_ne!(
        source.canonical(),
        parse("https://h/x/a.txt?v=1").canonical()
    );
    let source = parse("git+https://h/r.git//${X}/a.star?ref=${R}");
    assert_eq!(
        source.canonical(),
        "git+https://h/r.git//${X}/a.star?ref=${R}"
    );
    assert_eq!(source.git_ref(), Some("${R}"));
}

/// A remote `load` target starts with a scheme and `://`.
#[test]
fn remote_targets_are_told_from_local_ones() {
    for target in [
        "https://h/a.star",
        "git+ssh://h/r.git//a?ref=x",
        "s3://b/k",
        "a1+.-://x",
    ] {
        assert!(is_remote(target), "{target}");
    }
    for target in [
        "lib#1.star",
        "lib/a.star",
        "/abs/lib.star",
        "HTTPS://h/a.star",
        "1a://x",
        "://x",
        "lib/a://b",
        "https:/h/a.star",
    ] {
        assert!(!is_remote(target), "{target}");
    }
}

/// Relative module paths resolve inside the repository at the same `ref`, and
/// leaving the repository's root is an error.
#[test]
fn relative_modules_resolve_inside_the_repository() {
    let module = parse("git+https://tok@h/r.git//lib/a.star?ref=v1#ttl=5");
    let sibling = module.resolve_module("b.star").unwrap();
    assert_eq!(
        sibling.canonical(),
        "git+https://h/r.git//lib/b.star?ref=v1"
    );
    assert_eq!(sibling.remote(), Some("https://tok@h/r.git"));
    assert_eq!(sibling.fragment(), None);
    let parent = module.resolve_module("../c.star").unwrap();
    assert_eq!(parent.canonical(), "git+https://h/r.git//c.star?ref=v1");
    let nested = module.resolve_module("./sub/../d/e.star").unwrap();
    assert_eq!(
        nested.canonical(),
        "git+https://h/r.git//lib/d/e.star?ref=v1"
    );
    let error = module.resolve_module("../../x.star").unwrap_err();
    assert_eq!(
        error.problem,
        SourceProblem::LeavesRepository("../../x.star".to_owned())
    );
    assert!(!error.to_string().contains("tok"));

    let github = parse("github://o/r//lib/a.star?ref=v3");
    let sibling = github.resolve_module("b.star").unwrap();
    assert_eq!(sibling.canonical(), "github://o/r//lib/b.star?ref=v3");
    assert!(matches!(
        github.resolve_module("../../x.star").unwrap_err().problem,
        SourceProblem::LeavesRepository(_)
    ));

    let odd = module.resolve_module("x#1 y.star").unwrap();
    assert!(matches!(odd.location(), Location::Git { path, .. } if path == "lib/x#1 y.star"));
    assert_eq!(odd.fragment(), None);
}

/// Relative module paths resolve against the URL's path for `https`, `http`
/// and `s3` sources, and under an `https` or `http` module a target that ends in
/// `/` is one module file.
#[test]
fn relative_modules_resolve_against_the_url_path() {
    let module = parse("https://h/a/b.star?token=1");
    assert_eq!(
        module.resolve_module("c.star").unwrap().canonical(),
        "https://h/a/c.star"
    );
    assert_eq!(
        module.resolve_module("../c.star").unwrap().canonical(),
        "https://h/c.star"
    );
    assert!(matches!(
        module.resolve_module("../../c.star").unwrap_err().problem,
        SourceProblem::LeavesRoot(_)
    ));
    let directory = parse("https://h/a/");
    assert_eq!(
        directory.resolve_module("c.star").unwrap().canonical(),
        "https://h/a/c.star"
    );
    for (target, canonical) in [
        ("sub/", "https://h/a/sub/"),
        ("./", "https://h/a/"),
        ("..", "https://h/"),
        ("../", "https://h/"),
        ("x/../y/.", "https://h/a/y/"),
    ] {
        let resolved = module.resolve_module(target).unwrap();
        assert_eq!(resolved.canonical(), canonical, "{target}");
        assert_eq!(resolved.kind(), SourceKind::File, "{target}");
    }
    assert_eq!(
        parse("http://h/a/b.star")
            .resolve_module("sub/")
            .unwrap()
            .canonical(),
        "http://h/a/sub/"
    );
    assert!(matches!(
        module.resolve_module("sub//").unwrap_err().problem,
        SourceProblem::ModuleEmptySegment(_)
    ));
    let s3 = parse("s3://b/lib/a.star");
    assert_eq!(
        s3.resolve_module("../c.star").unwrap().canonical(),
        "s3://b/c.star"
    );
    assert_eq!(
        s3.resolve_module("d e.star").unwrap().canonical(),
        "s3://b/lib/d%20e.star"
    );
}

/// A full URL passes through; an absolute local path, an empty target and an
/// empty segment are errors, and so is a directory under a `git+`, `github` or
/// `s3` module.
#[test]
fn module_targets_that_are_not_relative_paths() {
    let module = parse("git+https://h/r.git//lib/a.star?ref=v1");
    let full = module
        .resolve_module("github://o/other//x.star?ref=v2#ttl=9")
        .unwrap();
    assert_eq!(full.canonical(), "github://o/other//x.star?ref=v2");
    assert_eq!(full.fragment(), Some("ttl=9"));
    assert_eq!(
        module
            .resolve_module("/home/me/lib.star")
            .unwrap_err()
            .problem,
        SourceProblem::AbsoluteModule("/home/me/lib.star".to_owned())
    );
    assert!(message_of(&module, "/home/me/lib.star").contains("absolute local path"));
    assert!(message_of(&parse("https://h/a/b.star"), "/abs.star").contains("absolute local path"));
    for parent in [
        "git+https://h/r.git//lib/a.star?ref=v1",
        "github://o/r//lib/a.star?ref=v1",
        "s3://b/lib/a.star",
    ] {
        let parent = parse(parent);
        for target in ["dir/", "./", "../", ".", "sub/.."] {
            assert!(
                matches!(
                    parent.resolve_module(target).unwrap_err().problem,
                    SourceProblem::ModuleNotFile(_)
                ),
                "{parent} {target}"
            );
        }
    }
    for parent in [&module, &parse("https://h/a/b.star")] {
        assert!(matches!(
            parent.resolve_module("").unwrap_err().problem,
            SourceProblem::ModuleNotFile(_)
        ));
        assert!(matches!(
            parent.resolve_module("a//b.star").unwrap_err().problem,
            SourceProblem::ModuleEmptySegment(_)
        ));
    }
}

/// The message of resolving `target` against `module`, which must fail.
fn message_of(
    module: &Source,
    target: &str,
) -> String {
    module.resolve_module(target).unwrap_err().to_string()
}

/// The file name is the percent-decoded last segment of the URL's path, or of
/// the path in the repository or of the key.
#[test]
fn file_names_come_from_the_last_segment() {
    let cases = [
        ("https://h/a/b%20c.txt?x=1", "b c.txt"),
        ("http://h/tool", "tool"),
        ("github://o/r//dir/f.txt?ref=v", "f.txt"),
        ("git+https://h/r.git//dir/sub/g%20h.sh?ref=v", "g h.sh"),
        ("git+file:///r.git//top.md?ref=v", "top.md"),
        ("s3://b/k/obj.tgz", "obj.tgz"),
    ];
    for (url, name) in cases {
        assert_eq!(parse(url).file_name().unwrap(), name, "{url}");
    }
}

/// A file source with no usable last segment has no file name: the URL parses,
/// and only asking for its file name fails, with the message that asks to give
/// `to` a file name.
#[test]
fn no_usable_segment_asks_for_a_file_name() {
    for url in [
        "https://h/",
        "https://h",
        "https://host/download/latest/",
        "http://h/a/",
        "https://h?x=1",
        "https://h/a/..",
        "https://h/a/%2F",
        "s3://b/",
    ] {
        let source = parse(url);
        if matches!(source.scheme(), Scheme::Https | Scheme::Http) {
            assert_eq!(source.kind(), SourceKind::File, "{url}");
        }
        let error = source.file_name().unwrap_err();
        assert_eq!(error.problem, SourceProblem::NoFileName, "{url}");
        assert!(
            error.to_string().contains("give `to` a file name"),
            "{error}"
        );
    }
}

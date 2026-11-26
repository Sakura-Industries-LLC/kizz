// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The git fetcher against local repositories that each test creates in a
//! temporary directory with `git`, reached through `git+file` URLs: resolution of
//! branches, tags and commits, "unchanged" across commits that leave the path
//! alone, the executable bit, trees and their entries, partial fetches, one bare
//! repository per remote that holds no credential, the classes of errors, the
//! helper's environment, a missing `git`, and cancellation. The helper's
//! environment and cancellation are shown with a fake `git` on the `PATH` of the
//! fetcher's environment. Every child process, the tests' own `git` included, gets
//! an explicit environment, and no test reaches the network.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used,
    reason = "test code: the tests assert, start threads, index and unwrap"
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use kizz_fetch::{
    BatchSink, Cancellation, Entry, EntryKind, ErrorClass, FetchError, FetchProblem, Fetcher,
    FileInfo, Request, Resolution, Resolved, Scheme, Source, ValidatorKind,
};
use kizz_fetch_net::GitFetcher;
use tempfile::TempDir;

/// A user name and a password that a URL carries, which must never be stored or
/// shown.
const USERINFO: &str = "alice:staple-battery";

/// The password of [`USERINFO`].
const PASSWORD: &str = "staple-battery";

/// The user name of [`USERINFO`].
const USER: &str = "alice";

/// A request that is not cancelled and has no header.
fn request() -> Request {
    Request::new(Cancellation::new())
}

/// The environment of every child process of the tests, the fetcher's helper
/// included: the test's `PATH`, a home of its own, and no system configuration.
fn base_environment(home: &Path) -> BTreeMap<String, String> {
    let mut environment = BTreeMap::new();
    environment.insert("PATH".to_owned(), std::env::var("PATH").unwrap_or_default());
    environment.insert("HOME".to_owned(), home.display().to_string());
    environment.insert("XDG_CONFIG_HOME".to_owned(), home.display().to_string());
    environment.insert("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned());
    environment
}

/// An upstream repository in a temporary directory, the fetcher's cache beside
/// it.
struct Fixture {
    /// The temporary directory.
    temp: TempDir,
}

impl Fixture {
    /// A new upstream repository, on branch `main`, whose `upload-pack` honours
    /// partial fetches, as a hosting service's does.
    fn new() -> Self {
        let fixture = Self {
            temp: TempDir::new().unwrap(),
        };
        fs::create_dir_all(fixture.home()).unwrap();
        fs::create_dir_all(fixture.upstream()).unwrap();
        fixture.git(&["init", "--quiet", "--initial-branch=main"]);
        fixture.git(&["config", "uploadpack.allowFilter", "true"]);
        fixture
    }

    /// The home directory of every child process.
    fn home(&self) -> PathBuf {
        self.temp.path().join("home")
    }

    /// The upstream repository's working tree.
    fn upstream(&self) -> PathBuf {
        self.temp.path().join("upstream")
    }

    /// The directory of the fetcher's bare repositories.
    fn git_dir(&self) -> PathBuf {
        self.temp.path().join("cache/fetch/git")
    }

    /// The environment of the fetcher.
    fn environment(&self) -> BTreeMap<String, String> {
        base_environment(&self.home())
    }

    /// A fetcher with the real `git`.
    fn fetcher(&self) -> GitFetcher {
        GitFetcher::new(&self.environment(), self.git_dir())
    }

    /// Run `git` with `arguments` in the upstream repository, and return its
    /// standard output.
    fn git(
        &self,
        arguments: &[&str],
    ) -> String {
        run_git(&self.upstream(), &self.home(), arguments)
    }

    /// Write `content` to the upstream file `path`.
    fn write(
        &self,
        path: &str,
        content: &str,
    ) {
        let file = self.upstream().join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    /// Commit everything upstream, and return the commit ID.
    fn commit(
        &self,
        message: &str,
    ) -> String {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--allow-empty", "-m", message]);
        self.git(&["rev-parse", "HEAD"]).trim().to_owned()
    }

    /// The `git+file` URL of `rest`, the path and query in the upstream
    /// repository.
    fn url(
        &self,
        rest: &str,
    ) -> String {
        format!("git+file://{}//{rest}", self.upstream().display())
    }

    /// The `git+file` URL of `rest` with [`USERINFO`].
    fn url_with_userinfo(
        &self,
        rest: &str,
    ) -> String {
        format!(
            "git+file://{USERINFO}@{}//{rest}",
            self.upstream().display()
        )
    }

    /// The type and ID of every object of the bare repository of `source`.
    fn objects(
        &self,
        fetcher: &GitFetcher,
        url: &str,
    ) -> BTreeSet<(String, String)> {
        let repository = fetcher.repository(&source(url)).unwrap();
        let listing = run_git(&repository, &self.home(), &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objecttype) %(objectname)",
        ]);
        listing
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(kind, id)| (kind.to_owned(), id.to_owned()))
            .collect()
    }

    /// The IDs of the blobs of the bare repository of `url`.
    fn blobs(
        &self,
        fetcher: &GitFetcher,
        url: &str,
    ) -> BTreeSet<String> {
        self.objects(fetcher, url)
            .into_iter()
            .filter(|(kind, _)| kind == "blob")
            .map(|(_, id)| id)
            .collect()
    }
}

/// Run `git` with `arguments` in `directory`, with an explicit environment, and
/// return its standard output; panic when it fails.
fn run_git(
    directory: &Path,
    home: &Path,
    arguments: &[&str],
) -> String {
    let output = Command::new("git")
        .args(arguments)
        .env_clear()
        .envs(base_environment(home))
        .env("GIT_AUTHOR_NAME", "Kizz Test")
        .env("GIT_AUTHOR_EMAIL", "test@kizz.invalid")
        .env("GIT_COMMITTER_NAME", "Kizz Test")
        .env("GIT_COMMITTER_EMAIL", "test@kizz.invalid")
        .current_dir(directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// The source of `url`.
fn source(url: &str) -> Source {
    Source::parse(url).unwrap()
}

/// The check of `url` against `previous`.
fn resolve(
    fetcher: &GitFetcher,
    url: &str,
    previous: Option<&Resolved>,
) -> Result<Resolution, FetchError> {
    fetcher.resolve(
        &source(url),
        previous.map(|resolved| &resolved.validator),
        &request(),
    )
}

/// The check of `url` against `previous`, which must answer "changed".
fn changed(
    fetcher: &GitFetcher,
    url: &str,
    previous: Option<&Resolved>,
) -> Resolved {
    match resolve(fetcher, url, previous).unwrap() {
        Resolution::Changed(resolved) => resolved,
        Resolution::Unchanged(newer) => panic!("{url}: unchanged, {newer:?}"),
    }
}

/// The content and the file information of the file `url` at `at`.
fn content(
    fetcher: &GitFetcher,
    url: &str,
    at: &Resolved,
) -> Result<(String, FileInfo), FetchError> {
    let mut sink = Vec::new();
    let info = fetcher.get(&source(url), at, &request(), &mut sink)?;
    Ok((String::from_utf8(sink).unwrap(), info))
}

/// The commit that `resolved` names, as its revision and as its commit part.
fn commit_of(resolved: &Resolved) -> String {
    let commit = resolved
        .validator
        .get(ValidatorKind::Commit)
        .unwrap()
        .to_owned();
    assert_eq!(
        resolved.revision.as_ref().map(kizz_fetch::Revision::as_str),
        Some(commit.as_str())
    );
    commit
}

/// A batch sink that keeps each entry's content, and the order of its calls.
#[derive(Default)]
struct Collect {
    /// The content of each finished entry, by path.
    files: BTreeMap<String, String>,
    /// The entry being written.
    current: Vec<u8>,
    /// The paths in the order they were started.
    order: Vec<String>,
}

impl BatchSink for Collect {
    fn start(
        &mut self,
        entry: &Entry,
    ) -> std::io::Result<()> {
        self.order.push(entry.path.clone());
        self.current.clear();
        Ok(())
    }

    fn write(
        &mut self,
        _entry: &Entry,
        bytes: &[u8],
    ) -> std::io::Result<()> {
        self.current.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(
        &mut self,
        entry: &Entry,
    ) -> std::io::Result<()> {
        self.files.insert(
            entry.path.clone(),
            String::from_utf8(std::mem::take(&mut self.current)).unwrap(),
        );
        Ok(())
    }
}

/// The contents of `entries` of the tree `url` at `at`, fetched in one batch.
fn batch(
    fetcher: &GitFetcher,
    url: &str,
    at: &Resolved,
    entries: &[Entry],
) -> BTreeMap<String, String> {
    let mut sink = Collect::default();
    fetcher
        .get_batch(&source(url), at, entries, &request(), &mut sink)
        .unwrap();
    assert_eq!(
        sink.order,
        entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>()
    );
    sink.files
}

/// A file at a branch, at an annotated tag and at a full commit ID resolves to
/// its commit, and its content is the blob's there; a name that is both a tag and
/// a branch resolves to the tag, and `refs/heads/<name>` to the branch.
#[test]
fn a_file_resolves_at_a_branch_a_tag_and_a_commit() {
    let fixture = Fixture::new();
    fixture.write("dir/file.txt", "one\n");
    let first = fixture.commit("first");
    fixture.git(&["tag", "--annotate", "--message=v1", "v1"]);
    fixture.write("dir/file.txt", "two\n");
    let second = fixture.commit("second");
    fixture.git(&["branch", "both", &first]);
    fixture.git(&["tag", "both", &second]);
    let git = fixture.fetcher();

    let main = fixture.url("dir/file.txt?ref=main");
    let at_main = changed(&git, &main, None);
    assert_eq!(commit_of(&at_main), second);
    let object = at_main.validator.get(ValidatorKind::Object).unwrap();
    let blob = fixture.git(&["rev-parse", &format!("{second}:dir/file.txt")]);
    assert_eq!(object, format!("100644 {}", blob.trim()));
    assert_eq!(
        content(&git, &main, &at_main).unwrap(),
        ("two\n".to_owned(), FileInfo { executable: false })
    );

    for (reference, commit, text) in [
        ("v1", &first, "one\n"),
        (first.as_str(), &first, "one\n"),
        ("refs/tags/v1", &first, "one\n"),
        ("refs/heads/main", &second, "two\n"),
        ("both", &second, "two\n"),
        ("refs/heads/both", &first, "one\n"),
    ] {
        let url = fixture.url(&format!("dir/file.txt?ref={reference}"));
        let resolved = changed(&git, &url, None);
        assert_eq!(&commit_of(&resolved), commit, "{reference}");
        assert_eq!(
            content(&git, &url, &resolved).unwrap().0,
            text,
            "{reference}"
        );
    }
}

/// A new commit that does not touch the path answers "unchanged" with the new
/// commit as revision, for a file and for a tree; a commit that changes the file
/// answers a new validator; a change of the executable bit alone, which keeps the
/// blob ID, answers a new validator too, and each revision reports its own bit.
#[test]
fn a_commit_that_leaves_the_path_alone_is_unchanged() {
    let fixture = Fixture::new();
    fixture.write("docs/file.txt", "one\n");
    fixture.write("other.txt", "other\n");
    let first = fixture.commit("first");
    let git = fixture.fetcher();
    let file = fixture.url("docs/file.txt?ref=main");
    let tree = fixture.url("docs/?ref=main");

    let old_file = changed(&git, &file, None);
    let old_tree = changed(&git, &tree, None);
    assert_eq!(commit_of(&old_tree), first);
    assert_eq!(
        old_tree.validator.get(ValidatorKind::Object).unwrap(),
        fixture.git(&["rev-parse", &format!("{first}:docs")]).trim()
    );
    assert_eq!(
        resolve(&git, &file, Some(&old_file)).unwrap(),
        Resolution::Unchanged(None)
    );

    fixture.write("other.txt", "moved\n");
    let second = fixture.commit("second");
    for (url, old) in [(&file, &old_file), (&tree, &old_tree)] {
        let Resolution::Unchanged(Some(newer)) = resolve(&git, url, Some(old)).unwrap() else {
            panic!("{url}: not unchanged with a newer validator");
        };
        assert_eq!(commit_of(&newer), second);
        assert_eq!(
            newer.validator.get(ValidatorKind::Object),
            old.validator.get(ValidatorKind::Object)
        );
    }

    fixture.write("docs/file.txt", "three\n");
    fixture.commit("third");
    let third = changed(&git, &file, Some(&old_file));
    assert_ne!(
        third.validator.get(ValidatorKind::Object),
        old_file.validator.get(ValidatorKind::Object)
    );
    assert_eq!(content(&git, &file, &third).unwrap().0, "three\n");
    changed(&git, &tree, Some(&old_tree));

    fixture.git(&["update-index", "--chmod=+x", "docs/file.txt"]);
    fixture.git(&["commit", "--quiet", "-m", "executable"]);
    let executable = changed(&git, &file, Some(&third));
    let (old_object, new_object) = (
        third.validator.get(ValidatorKind::Object).unwrap(),
        executable.validator.get(ValidatorKind::Object).unwrap(),
    );
    assert_eq!(
        old_object.strip_prefix("100644 "),
        new_object.strip_prefix("100755 ")
    );
    assert_eq!(
        content(&git, &file, &executable).unwrap(),
        ("three\n".to_owned(), FileInfo { executable: true })
    );
    assert_eq!(
        content(&git, &file, &third).unwrap(),
        ("three\n".to_owned(), FileInfo { executable: false })
    );
}

/// A tree lists nested files with their paths relative to it, blob IDs,
/// executable bits and kinds, a symbolic link and a submodule included, and every
/// size unknown; the whole repository lists everything; a subdirectory lists only
/// what is below it; the files come in one batch, and a symbolic link is not a file.
#[test]
fn a_tree_lists_its_entries() {
    let fixture = Fixture::new();
    fixture.write("top.txt", "top\n");
    fixture.write("docs/a.md", "aaa\n");
    fixture.write("docs/guide/b.md", "bb\n");
    fixture.write("docs/run.sh", "#!/bin/sh\n");
    fs::set_permissions(
        fixture.upstream().join("docs/run.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::os::unix::fs::symlink("a.md", fixture.upstream().join("docs/link")).unwrap();
    let first = fixture.commit("first");
    fixture.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{first},docs/sub"),
    ]);
    fixture.git(&["commit", "--quiet", "-m", "submodule"]);
    let git = fixture.fetcher();

    let docs = fixture.url("docs/?ref=main");
    let at = changed(&git, &docs, None);
    let entries = git.list(&source(&docs), &at, &request()).unwrap();
    let shown: Vec<(&str, Option<u64>, bool, EntryKind)> = entries
        .iter()
        .map(|entry| {
            (
                entry.path.as_str(),
                entry.size,
                entry.executable,
                entry.kind,
            )
        })
        .collect();
    assert_eq!(shown, [
        ("a.md", None, false, EntryKind::File),
        ("guide/b.md", None, false, EntryKind::File),
        ("link", None, false, EntryKind::SymbolicLink),
        ("run.sh", None, true, EntryKind::File),
        ("sub", None, false, EntryKind::Submodule),
    ]);
    let blob = fixture.git(&["rev-parse", "HEAD:docs/a.md"]);
    assert_eq!(entries[0].id, blob.trim());
    assert_eq!(entries[4].id, first);

    let files: Vec<Entry> = entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::File)
        .cloned()
        .collect();
    let contents = batch(&git, &docs, &at, &files);
    assert_eq!(
        contents,
        BTreeMap::from([
            ("a.md".to_owned(), "aaa\n".to_owned()),
            ("guide/b.md".to_owned(), "bb\n".to_owned()),
            ("run.sh".to_owned(), "#!/bin/sh\n".to_owned()),
        ])
    );
    let mut one = Vec::new();
    git.get_entry(&source(&docs), &at, &entries[1], &request(), &mut one)
        .unwrap();
    assert_eq!(one, b"bb\n");
    for not_a_file in [&entries[2], &entries[4]] {
        let error = git
            .get_entry(&source(&docs), &at, not_a_file, &request(), &mut Vec::new())
            .unwrap_err();
        assert_eq!(
            error.problem(),
            &FetchProblem::NotAFile(not_a_file.path.clone())
        );
    }

    let whole = fixture.url("?ref=main");
    let at_whole = changed(&git, &whole, None);
    let paths: Vec<String> = git
        .list(&source(&whole), &at_whole, &request())
        .unwrap()
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    assert_eq!(paths, [
        "docs/a.md",
        "docs/guide/b.md",
        "docs/link",
        "docs/run.sh",
        "docs/sub",
        "top.txt"
    ]);

    let guide = fixture.url("docs/guide/?ref=main");
    let at_guide = changed(&git, &guide, None);
    let listed = git.list(&source(&guide), &at_guide, &request()).unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        ["b.md"]
    );
}

/// After one of many files changes upstream, the check fetches the new commit
/// and trees without blobs, the first listing and the relisting add no blob, and
/// the fetch of the changed entry transfers exactly that blob. A file source
/// fetches its own blob only.
#[test]
fn only_the_changed_blob_is_transferred() {
    let fixture = Fixture::new();
    for name in ["a", "b", "c", "d", "e"] {
        fixture.write(&format!("tree/{name}.txt"), &format!("{name} one\n"));
    }
    fixture.write("elsewhere.txt", "not fetched\n");
    fixture.commit("first");
    let git = fixture.fetcher();
    let tree = fixture.url("tree/?ref=main");

    let first = changed(&git, &tree, None);
    let entries = git.list(&source(&tree), &first, &request()).unwrap();
    assert_eq!(
        fixture.blobs(&git, &tree),
        BTreeSet::new(),
        "the first listing fetched no blob"
    );
    batch(&git, &tree, &first, &entries);
    let before = fixture.blobs(&git, &tree);
    assert_eq!(before.len(), 5, "{before:?}");

    fixture.write("tree/c.txt", "c two\n");
    fixture.commit("second");
    let second = changed(&git, &tree, Some(&first));
    assert_eq!(
        fixture.blobs(&git, &tree),
        before,
        "the check fetched no blob"
    );
    let relisted = git.list(&source(&tree), &second, &request()).unwrap();
    assert_eq!(
        fixture.blobs(&git, &tree),
        before,
        "the relisting fetched no blob"
    );
    let new_blob = fixture
        .git(&["rev-parse", "HEAD:tree/c.txt"])
        .trim()
        .to_owned();
    let changed_entry: Vec<Entry> = relisted
        .into_iter()
        .filter(|entry| entry.path == "c.txt")
        .collect();
    assert_eq!(changed_entry[0].id, new_blob);
    assert_eq!(
        batch(&git, &tree, &second, &changed_entry),
        BTreeMap::from([("c.txt".to_owned(), "c two\n".to_owned())])
    );
    let after = fixture.blobs(&git, &tree);
    let added: Vec<&String> = after.difference(&before).collect();
    assert_eq!(added, [&new_blob]);
    assert!(before.is_subset(&after));

    let fresh = Fixture {
        temp: TempDir::new().unwrap(),
    };
    let alone = GitFetcher::new(&fixture.environment(), fresh.git_dir());
    let file = fixture.url("tree/a.txt?ref=main");
    let at = changed(&alone, &file, None);
    assert_eq!(content(&alone, &file, &at).unwrap().0, "a one\n");
    let wanted = fixture
        .git(&["rev-parse", "HEAD:tree/a.txt"])
        .trim()
        .to_owned();
    assert_eq!(fixture.blobs(&alone, &file), BTreeSet::from([wanted]));
}

/// Decision 13: listing transfers no blob, and fetching transfers exactly the
/// blobs asked for. In a fresh cache, after `resolve` and `list` of a tree the
/// bare repository holds no blob at all; after `get_batch` of a subset of its
/// entries it holds exactly the blobs of that subset.
#[test]
fn a_listing_transfers_no_blob_and_a_batch_only_its_own() {
    let fixture = Fixture::new();
    for name in ["a", "b", "c", "d"] {
        fixture.write(&format!("docs/{name}.md"), &format!("{name}\n"));
    }
    fixture.write("docs/deep/e.md", "e\n");
    fixture.write("other.txt", "other\n");
    fixture.commit("first");
    let git = fixture.fetcher();
    let docs = fixture.url("docs/?ref=main");

    let at = changed(&git, &docs, None);
    let entries = git.list(&source(&docs), &at, &request()).unwrap();
    assert_eq!(entries.len(), 5);
    assert!(entries.iter().all(|entry| entry.size.is_none()));
    assert!(
        !fixture.objects(&git, &docs).is_empty(),
        "the commit and its trees are there"
    );
    assert_eq!(fixture.blobs(&git, &docs), BTreeSet::new());

    let subset: Vec<Entry> = entries
        .iter()
        .filter(|entry| entry.path == "b.md" || entry.path == "deep/e.md")
        .cloned()
        .collect();
    assert_eq!(subset.len(), 2);
    assert_eq!(
        batch(&git, &docs, &at, &subset),
        BTreeMap::from([
            ("b.md".to_owned(), "b\n".to_owned()),
            ("deep/e.md".to_owned(), "e\n".to_owned()),
        ])
    );
    let expected: BTreeSet<String> = subset.iter().map(|entry| entry.id.clone()).collect();
    assert_eq!(fixture.blobs(&git, &docs), expected);
}

/// The real `git` on the tests' `PATH`.
fn real_git() -> PathBuf {
    std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .map(|directory| Path::new(directory).join("git"))
        .find(|candidate| candidate.is_file())
        .unwrap()
}

/// The command lines that the fetcher runs, recorded by a `git` that logs its
/// arguments and runs the real one: no `rev-list` names anything but a tree as a
/// starting point, also on the first fetch of a file and of entries, when their
/// blobs are missing (git before 2.45 refuses a missing starting point); and the
/// commands that `list` runs after `resolve` read no blob: no `ls-tree -l`, no
/// `fetch`, no `cat-file`.
#[test]
fn the_fetcher_never_walks_from_a_blob_and_lists_without_blobs() {
    let fixture = Fixture::new();
    fixture.write("docs/a.md", "a\n");
    fixture.write("docs/guide/b.md", "b\n");
    fixture.write("top.txt", "top\n");
    fixture.commit("first");
    let log = fixture.temp.path().join("log");
    let environment = fake_git(
        &fixture,
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"",
            log.display(),
            real_git().display()
        ),
    );
    let git = GitFetcher::new(&environment, fixture.git_dir());
    let read_log = || {
        let text = fs::read_to_string(&log).unwrap_or_default();
        fs::write(&log, "").unwrap();
        text
    };

    let docs = fixture.url("docs/?ref=main");
    let at = changed(&git, &docs, None);
    read_log();
    let entries = git.list(&source(&docs), &at, &request()).unwrap();
    let listing = read_log();
    assert!(
        listing.lines().any(|line| line.contains("ls-tree")),
        "{listing}"
    );
    for line in listing.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        for refused in ["fetch", "cat-file", "-l", "--long", "rev-list"] {
            assert!(!words.contains(&refused), "list ran {line}");
        }
    }

    batch(&git, &docs, &at, &entries);
    let top = fixture.url("top.txt?ref=main");
    let at_top = changed(&git, &top, None);
    assert_eq!(content(&git, &top, &at_top).unwrap().0, "top\n");
    let nested = fixture.url("docs/guide/b.md?ref=main");
    let at_nested = changed(&git, &nested, None);
    assert_eq!(content(&git, &nested, &at_nested).unwrap().0, "b\n");
    let rest = read_log();
    let walks: Vec<&str> = rest
        .lines()
        .filter(|line| line.split_whitespace().any(|word| word == "rev-list"))
        .collect();
    assert_eq!(walks.len(), 3, "{rest}");
    for walk in walks {
        let words: Vec<&str> = walk.split_whitespace().collect();
        let at = words.iter().position(|word| *word == "rev-list").unwrap();
        let starts: Vec<&str> = words[at + 1..]
            .iter()
            .copied()
            .filter(|word| !word.starts_with('-'))
            .collect();
        assert_eq!(starts.len(), 1, "{walk}");
        assert_eq!(
            fixture.git(&["cat-file", "-t", starts[0]]).trim(),
            "tree",
            "{walk}"
        );
    }
}

/// Every file under `directory`, recursively.
fn files_under(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(next) = pending.pop() {
        for item in fs::read_dir(&next).unwrap() {
            let path = item.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found
}

/// The cache holds one bare, partial repository per remote, reused by a second
/// source of the remote, and a URL that differs only in userinfo shares it. No
/// file of the cache, no repository configuration, validator, revision or error
/// holds the password or the user name, and the configuration names no URL.
#[test]
fn one_partial_repository_per_remote() {
    let fixture = Fixture::new();
    fixture.write("file.txt", "file\n");
    fixture.write("docs/a.md", "a\n");
    fixture.commit("first");
    let git = fixture.fetcher();
    let file = fixture.url_with_userinfo("file.txt?ref=main");
    let docs = fixture.url("docs/?ref=main");

    let at_file = changed(&git, &file, None);
    assert_eq!(content(&git, &file, &at_file).unwrap().0, "file\n");
    let at_docs = changed(&git, &docs, None);
    git.list(&source(&docs), &at_docs, &request()).unwrap();

    let repository = git.repository(&source(&file)).unwrap();
    assert_eq!(git.repository(&source(&docs)).unwrap(), repository);
    let repositories: Vec<PathBuf> = fs::read_dir(fixture.git_dir())
        .unwrap()
        .map(|item| item.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "git"))
        .collect();
    assert_eq!(repositories, std::slice::from_ref(&repository));

    let configuration = run_git(&repository, &fixture.home(), &[
        "config", "--file", "config", "--list",
    ]);
    for expected in [
        "extensions.partialclone=origin",
        "remote.origin.promisor=true",
        "remote.origin.partialclonefilter=blob:none",
    ] {
        assert!(
            configuration.lines().any(|line| line == expected),
            "{configuration}"
        );
    }
    assert!(!configuration.contains("url"), "{configuration}");
    assert!(!repository.join("FETCH_HEAD").exists());

    for path in files_under(&fixture.git_dir()) {
        let bytes = fs::read(&path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(PASSWORD), "{}", path.display());
        assert!(!text.contains(USER), "{}", path.display());
    }
    let missing = fixture.url_with_userinfo("missing.txt?ref=main");
    let missing_ref = fixture.url_with_userinfo("file.txt?ref=nope");
    let errors = [
        resolve(&git, &missing, None).unwrap_err(),
        resolve(&git, &missing_ref, None).unwrap_err(),
    ];
    let shown = format!(
        "{at_file:?} {} {errors:?} {} {}",
        at_file.revision.as_ref().unwrap(),
        errors[0],
        errors[1]
    );
    assert!(!shown.contains(PASSWORD), "{shown}");
    assert!(!shown.contains(USER), "{shown}");
}

/// A missing ref, a missing commit, a missing path, a file asked for as a tree, a
/// tree asked for as a file and a symbolic link asked for as a file are
/// "definite" and say what to change; a remote that does not exist is "no
/// answer".
#[test]
fn errors_are_definite_or_no_answer() {
    let fixture = Fixture::new();
    fixture.write("file.txt", "file\n");
    fixture.write("dir/inner.txt", "inner\n");
    std::os::unix::fs::symlink("file.txt", fixture.upstream().join("link")).unwrap();
    fixture.commit("first");
    let git = fixture.fetcher();
    let absent = "1".repeat(40);
    let cases = [
        (
            fixture.url("file.txt?ref=nope"),
            "neither a tag nor a branch",
        ),
        (
            fixture.url("file.txt?ref=refs/heads/nope"),
            "`refs/heads/nope` does not exist",
        ),
        (
            fixture.url(&format!("file.txt?ref={absent}")),
            "does not exist",
        ),
        (
            fixture.url("missing.txt?ref=main"),
            "`missing.txt` is not in the repository",
        ),
        (fixture.url("file.txt/?ref=main"), "remove the trailing `/`"),
        (fixture.url("dir?ref=main"), "add a trailing `/`"),
        (fixture.url("link?ref=main"), "symbolic link"),
    ];
    for (url, said) in cases {
        let error = resolve(&git, &url, None).unwrap_err();
        assert_eq!(error.class(), ErrorClass::Definite, "{url}: {error}");
        assert!(error.to_string().contains(said), "{url}: {error}");
    }

    let nowhere = format!(
        "git+file://{}/missing.git//file.txt?ref=main",
        fixture.temp.path().display()
    );
    let error = resolve(&git, &nowhere, None).unwrap_err();
    assert!(
        matches!(error.problem(), FetchProblem::GitTransport(_)),
        "{error}"
    );
    assert_eq!(error.class(), ErrorClass::NoAnswer);
    let pinned = format!(
        "git+file://{}/missing.git//file.txt?ref={absent}",
        fixture.temp.path().display()
    );
    assert_eq!(
        resolve(&git, &pinned, None).unwrap_err().class(),
        ErrorClass::NoAnswer
    );
}

/// Entry paths leave the fetcher well formed and unique: a tree with a `..`
/// entry, a backslash, a newline or an entry listed twice is refused, naming it.
#[test]
fn entry_paths_are_checked() {
    let fixture = Fixture::new();
    fixture.write("good.txt", "good\n");
    fixture.commit("first");
    let blob = fixture
        .git(&["rev-parse", "HEAD:good.txt"])
        .trim()
        .to_owned();
    let branch = |name: &str, listing: &str| {
        let tree_file = fixture.temp.path().join(format!("{name}.tree"));
        fs::write(&tree_file, listing).unwrap();
        let output = Command::new("git")
            .args(["mktree", "-z"])
            .env_clear()
            .envs(base_environment(&fixture.home()))
            .current_dir(fixture.upstream())
            .stdin(fs::File::open(&tree_file).unwrap())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let tree = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        let commit = Command::new("git")
            .args(["commit-tree", "-m", name, &tree])
            .env_clear()
            .envs(base_environment(&fixture.home()))
            .env("GIT_AUTHOR_NAME", "Kizz Test")
            .env("GIT_AUTHOR_EMAIL", "test@kizz.invalid")
            .env("GIT_COMMITTER_NAME", "Kizz Test")
            .env("GIT_COMMITTER_EMAIL", "test@kizz.invalid")
            .current_dir(fixture.upstream())
            .output()
            .unwrap();
        assert!(
            commit.status.success(),
            "{}",
            String::from_utf8_lossy(&commit.stderr)
        );
        let commit = String::from_utf8(commit.stdout).unwrap().trim().to_owned();
        fixture.git(&["update-ref", &format!("refs/heads/{name}"), &commit]);
    };
    let entry = |path: &str| format!("100644 blob {blob}\t{path}\0");
    branch("parent", &entry(".."));
    branch("backslash", &entry("back\\slash.txt"));
    branch("newline", &entry("new\nline.txt"));
    branch(
        "twice",
        &format!("{}{}", entry("twice.txt"), entry("twice.txt")),
    );
    let git = fixture.fetcher();
    for (name, said) in [
        ("parent", "`..` component"),
        ("backslash", "backslash"),
        ("newline", "newline"),
        ("twice", "twice"),
    ] {
        let url = fixture.url(&format!("?ref={name}"));
        let at = changed(&git, &url, None);
        let error = git.list(&source(&url), &at, &request()).unwrap_err();
        assert_ne!(error.class(), ErrorClass::NoAnswer, "{name}: {error}");
        assert!(error.to_string().contains(said), "{name}: {error}");
    }
}

/// A fake `git` in a directory of its own, on the `PATH` of the environment it
/// returns, which runs `script`.
fn fake_git(
    fixture: &Fixture,
    script: &str,
) -> BTreeMap<String, String> {
    let bin = fixture.temp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let program = bin.join("git");
    write_through_child(&program, &format!("#!/bin/sh\n{script}\n"), 0o755);
    let mut environment = fixture.environment();
    let path = format!("{}:{}", bin.display(), environment["PATH"]);
    environment.insert("PATH".to_owned(), path);
    environment
}

/// Write `content` to the file `path` through a short child process, `/bin/sh`,
/// and give it the mode `mode`. The test process never holds the file open for
/// writing, so no child that another test starts can hold a copy of a write
/// handle on it when the file is executed, which would fail with "Text file busy"
/// (`ETXTBSY`): the start of the fetcher's helper is a `fork` and an `exec`.
fn write_through_child(
    path: &Path,
    content: &str,
    mode: u32,
) {
    let status = Command::new("/bin/sh")
        .env_clear()
        .args(["-c", "printf '%s' \"$2\" > \"$1\"", "sh"])
        .arg(path)
        .arg(content)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Variables that a case adds to the caller environment.
type Extra<'a> = &'a [(&'a str, &'a str)];

/// The helper runs with `GIT_TERMINAL_PROMPT=0` and standard input from
/// `/dev/null`, with the caller environment but the variables that point git at
/// another repository. kizz sets no ssh of its own: with neither `GIT_SSH_COMMAND`
/// nor `GIT_SSH` in the caller environment the helper has neither, and the
/// caller's own each arrive with its exact value, an empty one included. The URL
/// is on its command line.
#[test]
fn the_helper_never_prompts() {
    let fixture = Fixture::new();
    let record = fixture.temp.path().join("record");
    let script = format!(
        "env > '{0}/env'\nreadlink /proc/self/fd/0 > '{0}/stdin'\nprintf '%s\\n' \"$@\" > \
         '{0}/arguments'\nexit 0",
        record.display()
    );
    fs::create_dir_all(&record).unwrap();
    let base = fake_git(&fixture, &script);
    let url = fixture.url("file.txt?ref=main");
    let cases: [(Extra, Option<&str>, Option<&str>); 5] = [
        (&[], None, None),
        (
            &[("GIT_SSH_COMMAND", "ssh -i key")],
            Some("ssh -i key"),
            None,
        ),
        (
            &[("GIT_SSH", "/usr/bin/plink")],
            None,
            Some("/usr/bin/plink"),
        ),
        (&[("GIT_SSH_COMMAND", "")], Some(""), None),
        (&[("GIT_SSH", "")], None, Some("")),
    ];
    for (extra, ssh_command, ssh) in cases {
        let mut environment = base.clone();
        environment.insert("GIT_TERMINAL_PROMPT".to_owned(), "1".to_owned());
        environment.insert("GIT_DIR".to_owned(), "/elsewhere/.git".to_owned());
        environment.insert("KIZZ_TEST_MARK".to_owned(), "kept".to_owned());
        for (name, value) in extra {
            environment.insert((*name).to_owned(), (*value).to_owned());
        }
        let git = GitFetcher::new(&environment, fixture.git_dir());
        let error = resolve(&git, &url, None).unwrap_err();
        assert_eq!(
            error.problem(),
            &FetchProblem::RefNotFound("main".to_owned())
        );
        let seen = fs::read_to_string(record.join("env")).unwrap();
        let variables: BTreeMap<&str, &str> = seen
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        assert_eq!(variables.get("GIT_TERMINAL_PROMPT"), Some(&"0"), "{seen}");
        assert_eq!(variables.get("KIZZ_TEST_MARK"), Some(&"kept"), "{seen}");
        assert_eq!(variables.get("GIT_DIR"), None, "{seen}");
        assert_eq!(
            variables.get("GIT_SSH_COMMAND").copied(),
            ssh_command,
            "{seen}"
        );
        assert_eq!(variables.get("GIT_SSH").copied(), ssh, "{seen}");
        assert_eq!(
            fs::read_to_string(record.join("stdin")).unwrap().trim(),
            "/dev/null"
        );
        let arguments = fs::read_to_string(record.join("arguments")).unwrap();
        let upstream = format!("file://{}", fixture.upstream().display());
        let tail: Vec<&str> = arguments.lines().rev().take(5).collect();
        assert_eq!(tail, [
            "refs/heads/main",
            "refs/tags/main^{}",
            "refs/tags/main",
            upstream.as_str(),
            "ls-remote"
        ]);
    }
}

/// The session ID of the process whose `/proc/<pid>/stat` is `stat`.
fn session_of(stat: &str) -> String {
    let (_, rest) = stat.rsplit_once(") ").unwrap();
    rest.split_whitespace().nth(3).unwrap().to_owned()
}

/// The helper has no controlling terminal: a fake `git` that the fetcher starts
/// leads a new session, whose ID is its own process ID and differs from the
/// test's, and it cannot open `/dev/tty`. The session check stands without a
/// terminal too, where opening `/dev/tty` alone would prove nothing.
#[test]
fn the_helper_has_no_controlling_terminal() {
    let fixture = Fixture::new();
    let record = fixture.temp.path().join("record");
    fs::create_dir_all(&record).unwrap();
    let script = format!(
        "echo $$ > '{0}/pid'\ncat /proc/$$/stat > '{0}/stat'\nif ( : < /dev/tty ) 2>/dev/null; \
         then echo opened > '{0}/tty'; else echo refused > '{0}/tty'; fi\nexit 0",
        record.display()
    );
    let environment = fake_git(&fixture, &script);
    let git = GitFetcher::new(&environment, fixture.git_dir());
    resolve(&git, &fixture.url("file.txt?ref=main"), None).unwrap_err();

    let pid = fs::read_to_string(record.join("pid"))
        .unwrap()
        .trim()
        .to_owned();
    let stat = fs::read_to_string(record.join("stat")).unwrap();
    let session = session_of(&stat);
    assert_eq!(session, pid, "{stat}");
    let own = session_of(&fs::read_to_string("/proc/self/stat").unwrap());
    assert_ne!(session, own);
    assert_eq!(
        fs::read_to_string(record.join("tty")).unwrap().trim(),
        "refused"
    );
}

/// A `git+ssh` host, a `git+ssh` user name and a `git+https` host that begin
/// with `-`, written literally and percent-encoded, are each a usage error that
/// names the URL without its userinfo, in every operation; no `git` ran and
/// nothing was created in the cache directory. A `-` elsewhere in a host or user
/// name is accepted.
#[test]
fn a_host_or_user_name_that_begins_with_a_dash_runs_nothing() {
    let fixture = Fixture::new();
    let calls = fixture.temp.path().join("calls");
    let environment = fake_git(
        &fixture,
        &format!("echo \"$*\" >> '{}'\nexit 1", calls.display()),
    );
    let cache = fixture.temp.path().join("cache");
    let git = GitFetcher::new(&environment, fixture.git_dir());
    let commit = "a".repeat(40);
    let at = Resolved {
        validator: kizz_fetch::Validator::new([(ValidatorKind::Commit, commit.clone())]),
        revision: Some(kizz_fetch::Revision::new(commit)),
    };
    let entry = Entry {
        path: "a.md".to_owned(),
        id: "b".repeat(40),
        size: None,
        executable: false,
        kind: EntryKind::File,
    };
    for (url, shown) in [
        (
            "git+ssh://-oProxyCommand=x/org/repo.git//f?ref=main",
            "git+ssh://-oProxyCommand=x/org/repo.git",
        ),
        (
            "git+ssh://-oProxyCommand=x@host/org/repo.git//f?ref=main",
            "git+ssh://-oProxyCommand=x@host/org/repo.git",
        ),
        (
            "git+https://-host/org/repo.git//f?ref=main",
            "git+https://-host/org/repo.git",
        ),
        (
            "git+https://user:secret@-host/org/repo.git//f?ref=main",
            "git+https://-host/org/repo.git",
        ),
        (
            "git+ssh://%2DoProxyCommand=x/org/repo.git//f?ref=main",
            "git+ssh://%2DoProxyCommand=x/org/repo.git",
        ),
        (
            "git+ssh://%2DoProxyCommand=x@host/org/repo.git//f?ref=main",
            "git+ssh://%2DoProxyCommand=x@host/org/repo.git",
        ),
        (
            "git+https://%2Dhost/org/repo.git//f?ref=main",
            "git+https://%2Dhost/org/repo.git",
        ),
    ] {
        let file = source(url);
        let tree = source(&url.replace("//f?", "//d/?"));
        let errors = [
            git.resolve(&file, None, &request()).unwrap_err(),
            git.get(&file, &at, &request(), &mut Vec::new())
                .unwrap_err(),
            git.list(&tree, &at, &request()).unwrap_err(),
            git.get_entry(&tree, &at, &entry, &request(), &mut Vec::new())
                .unwrap_err(),
            git.get_batch(
                &tree,
                &at,
                std::slice::from_ref(&entry),
                &request(),
                &mut Collect::default(),
            )
            .unwrap_err(),
        ];
        for error in errors {
            assert_eq!(error.class(), ErrorClass::Usage, "{url}: {error}");
            let text = error.to_string();
            assert!(text.contains("may not begin with `-`"), "{url}: {text}");
            assert!(text.contains(shown), "{url}: {text}");
            assert!(
                !text.contains("secret") && !text.contains("user:"),
                "{url}: {text}"
            );
        }
    }
    assert!(!calls.exists(), "git ran");
    assert!(!cache.exists(), "the cache directory was created");

    for url in [
        "git+ssh://git-user@my-host/org/repo.git//f?ref=main",
        "git+https://my-host/org/repo.git//f?ref=main",
    ] {
        let error = git.resolve(&source(url), None, &request()).unwrap_err();
        assert_ne!(error.class(), ErrorClass::Usage, "{url}: {error}");
    }
    assert!(calls.exists(), "an accepted name runs git");
}

/// Without `git` on the `PATH` of the caller environment, an operation fails
/// with an error that says `git` is needed only by builds that use `git+` URLs.
#[test]
fn without_git_the_error_says_who_needs_it() {
    let fixture = Fixture::new();
    let url = fixture.url("file.txt?ref=main");
    let pinned = fixture.url(&format!("file.txt?ref={}", "a".repeat(40)));
    for path in [Some(""), None] {
        let mut environment = fixture.environment();
        match path {
            Some(path) => environment.insert("PATH".to_owned(), path.to_owned()),
            None => environment.remove("PATH"),
        };
        let git = GitFetcher::new(&environment, fixture.git_dir());
        for target in [&url, &pinned] {
            let error = resolve(&git, target, None).unwrap_err();
            assert_eq!(error.class(), ErrorClass::Local, "{error}");
            assert!(
                error
                    .to_string()
                    .contains("needed only by builds that use `git+` URLs"),
                "{error}"
            );
        }
    }
}

/// Whether the process `pid` is gone: it has no entry in `/proc`, or it is a
/// zombie that waits to be reaped by its new parent.
fn gone(pid: &str) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => {
            stat.rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z') || rest.starts_with('X'))
        },
    }
}

/// A cancelled fetch whose helper hangs, together with a child of its own, ends
/// with "cancelled" in under 2 seconds and leaves no process of the helper's group
/// behind.
#[test]
fn a_cancelled_fetch_kills_the_helper() {
    let fixture = Fixture::new();
    let pids = fixture.temp.path().join("pids");
    let script = format!(
        "echo $$ >> '{0}'\nsleep 600 &\necho $! >> '{0}'\nwait",
        pids.display()
    );
    let environment = fake_git(&fixture, &script);
    let git = GitFetcher::new(&environment, fixture.git_dir());
    let cancellation = Cancellation::new();
    let canceller = cancellation.clone();
    let watcher = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        canceller.cancel();
    });
    let started = Instant::now();
    let error = git
        .resolve(
            &source(&fixture.url("file.txt?ref=main")),
            None,
            &Request::new(cancellation),
        )
        .unwrap_err();
    let elapsed = started.elapsed();
    watcher.join().unwrap();
    assert_eq!(error.problem(), &FetchProblem::Cancelled);
    assert_eq!(error.class(), ErrorClass::Cancelled);
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    let recorded = fs::read_to_string(&pids).unwrap();
    let listed: Vec<&str> = recorded.lines().collect();
    assert_eq!(listed.len(), 2, "{recorded}");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !listed.iter().all(|pid| gone(pid)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    for pid in listed {
        assert!(gone(pid), "process {pid} is still running");
    }
}

/// A request with headers is a usage error, made before `git` runs.
#[test]
fn headers_are_not_accepted() {
    let fixture = Fixture::new();
    let git = fixture.fetcher();
    let with_headers = request().with_headers([("Authorization".to_owned(), "x".to_owned())]);
    let error = git
        .resolve(
            &source(&fixture.url("file.txt?ref=main")),
            None,
            &with_headers,
        )
        .unwrap_err();
    assert_eq!(
        error.problem(),
        &FetchProblem::HeadersNotAccepted(Scheme::GitFile)
    );
    assert!(!fixture.git_dir().exists());
}

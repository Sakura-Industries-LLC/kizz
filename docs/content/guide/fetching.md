+++
title = "Fetching and vendoring"
weight = 8
+++

Kizz can read Starlark modules and single files from other places than the project: a web server, GitHub,
a git repository or an S3 bucket.
This page shows how to share build code that way, how to bring a file into the project, how to mirror a tree of files,
and how to vendor a tree: keep its mirror in the project's Git repository.
The [Starlark reference](@/reference/starlark.md#remote-modules) gives every rule of remote modules,
and [the `fetch()` entry](@/reference/starlark.md#fetch) every rule of fetching a file,
[of mirroring a tree](@/reference/starlark.md#mirroring-a-tree) and [of vendoring](@/reference/starlark.md#vendoring).

## Remote modules

A `load` whose target starts with a scheme and `://` loads a remote module:

```starlark
load("git+https://git.example.com/team/build.git//lib/go.star?ref=v3", "go_build")

env.inherit("PATH", "HOME")
go_build("./cmd/server")
```

* Kizz fetches the module itself, before the program runs, and keeps it in the cache.
  Every task that loads the same URL in a build shares one copy, checked at most once per build.
* The module may load its siblings by relative paths, such as `load("helper.star", "x")`.
  For a repository they come from the module's own commit, so a module never mixes two versions of its library.
* A `ref` that is a full commit ID is never checked again once fetched: pin a commit for builds that must not move.
* When a module changes upstream, the next build prints a warning that names the URL and both revisions,
  and runs again the commands of the tasks that load it.

## Fetching a file

`fetch()` writes one file of a remote source into the project, where a command can read it:

```starlark
schema = fetch("https://example.com/schemas/v2/api.json", "build/schemas/")
run("validate", "--schema", schema.path, "api.yaml")
```

* A `to` that ends in `/` is a directory, and the file keeps the last segment of the URL's path, here `api.json`.
  Any other `to` names the file: `fetch("https://example.com/download/latest/", "build/tool.tar.gz")`.
* The file is written only when its content differs, so an unchanged file keeps its timestamps,
  and a command that reads it runs again only when the content changes.
* The file is checked upstream at most once per build, like a remote module;
  `ttl` and `on_failure` are keyword arguments of `fetch()`, not a fragment of its URL.
* A file deleted or edited in the project is written again from the cache.
* `sha256="<64 hexadecimal digits>"` pins the content: a file with another hash fails the task,
  and a pinned file is never checked again once it is in the cache.
* `headers={"Authorization": "Bearer " + env.caller("TOKEN")}` adds request headers to an `https` or `http` request.
  Kizz never stores or prints them, and drops them on a redirect to another origin: another scheme, host or port.

## Mirroring a tree

A `git+` or `s3` URL whose path ends in `/` names a tree, and `fetch()` mirrors it into a directory:

```starlark
fetch(
    "git+https://git.example.com/org/arch.git//docs/?ref=main",
    "vendor/arch-docs/",
    match=["**/*.md", "**/*.svg"],
)
```

* `match` picks the files by their paths in the tree, here every Markdown and SVG file at any depth.
  Only those files are downloaded, and only when they changed.
* The directory then holds exactly those files: a file that disappears upstream, or that a changed `match` leaves out, is deleted,
  and a directory that the fetch created goes with its last file.
* Kizz keeps the list of the files it wrote in the cache.
  A file in the directory that no fetch wrote, and that the mirror would have to delete,
  stops the task with a message that names it, and nothing is changed; move it out and build again.
* A file that you edited in the mirror is overwritten when upstream changes it, with a warning that names it.

Keep mirrors out of Git, for example with the directory in `.gitignore`, and keep other files out of a mirrored directory.
A mirror that you do want in Git is a vendored one.

## Vendoring

`vendor=True` keeps a mirror that the project commits, such as documentation or schemas that must build without the network:

````markdown
## Vendor the architecture docs

```starlark name=vendor-arch-docs
fetch(
    "git+https://git.example.com/org/arch.git//docs/?ref=main",
    "vendor/arch-docs/",
    match=["**/*.md", "**/*.svg"],
    vendor=True,
)
```
````

* Kizz keeps the list of the vendored files in `vendor/arch-docs/.kizz.vendor`, with the SHA-256 hash of each,
  instead of in the cache, and commits nothing itself: commit the directory with its `.kizz.vendor`.
  The file holds no URL, revision or time, so it changes only when the vendored files change,
  and `sha256sum --check .kizz.vendor` in the directory checks the files.
* Give the task a name and no targets, and run it with `kizz run vendor-arch-docs` when you want to take upstream's changes;
  review the diff and commit it.
  `kizz build` never runs the task, so a build in CI never rewrites committed files.
* The mirror rules hold with `.kizz.vendor` as the record: a vendored file that upstream removed is deleted,
  one you edited is overwritten with a warning when upstream changed it,
  and a file that `.kizz.vendor` does not list stops the task, which names it.
* A fresh clone works with an empty cache: files that match upstream are kept as they are.
* Without `vendor=True`, a mirror that finds a `.kizz.vendor` stops and suggests `vendor=True`.

## Checking less often, and working through outages

The URL's fragment sets how often kizz checks the module and what it does when upstream does not answer:

```starlark
load("https://example.com/kizz/lint.star#ttl=${LINT_TTL:-3600}&on_failure=warn", "lint")
```

* `ttl` is how many seconds a successful check stays fresh.
* `on_failure=warn` uses the stored copy with a warning when upstream gives no answer; `reuse` does so silently.
* `${VAR}` and `${VAR:-default}` read the environment that kizz was started with, and work only in this fragment.

Credentials and proxies come from that environment too, as the [environment reference](@/reference/environment.md) lists.
Signed S3 requests go over `http` only to a loopback, private or link-local address,
whether the endpoint is written as an address or reached through a host name, every address of the name counting;
any other address is refused, carrier-grade NAT included, and so is a signed `http` request that a proxy would carry.

## Working offline

`kizz build --offline` and `kizz run --offline` use what the cache already holds and ask no upstream:

```text
kizz build --offline ci
```

* `--offline` is about kizz's own fetches only: remote modules and `fetch()`.
  It does not block the network access of commands, so a command that downloads something still does,
  and kizz records its connections as in any build.
* No source is checked and `ttl` is ignored: a module or a file in the cache is used as it is.
  So offline works only where the content was fetched before, on this machine, into this cache.
* A file or a mirror that the cache does not hold is used from the project, read-only, and nothing is recorded in the cache.
  With `sha256=`, the existing file is checked against the hash: a match is used with no warning, and a mismatch fails the task,
  naming both hashes.
  Otherwise the file or mirror is used as it is, with a warning that kizz cannot verify it.
  A missing file or directory fails the task, and so does a remote module that the cache does not hold.
* A vendored tree is checked against its `.kizz.vendor`, even with an empty cache,
  and only the files that do not match are warned about; nothing is written.
* The next build without `--offline` checks sources by the usual rules: a source still fresh by `ttl`,
  or an immutable source in the store, is not checked.
  Mirrors follow the mirror table as usual: files that hold upstream's content are adopted, others are overwritten,
  and a file that upstream does not have stops the task.

If the cache was emptied, for example by `kizz cache reset`, and a build then complains about files it fetched before,
remove the fetched files and directories and build again online to fetch them afresh.
A reset that would leave a mirror's files untracked asks whether to delete them or keep them;
[cleaning up mirrors](@/guide/caching.md#cleaning-up-mirrors) explains `--remove-mirrors` and `--keep-mirrors`.
The [command-line reference](@/reference/command-line.md#offline) gives every rule of `--offline`.

## Seeing what was fetched

Kizz records each task's fetches with the task: every `fetch()` and every remote module of its last build.
A fetch that changed files gets a line in the build's output, with how many:

```text
fetched file `https://example.com/schemas/v2/api.json` in kizz.md:5 (Validate): changed 1 file (1 written, 0 removed)
```

An unchanged fetch prints nothing.
`kizz build --explain` and `kizz run --explain` print every fetch, unchanged ones included, with how kizz decided,
and `kizz why` shows the fetches of the most recent build under each task, after its commands:

```text
  fetch 1: file `https://example.com/schemas/v2/api.json`
    fresh by `ttl`: the last successful check is 120 seconds old, so upstream was not checked
    revision: `"5f3a"` before, `"5f3a"` now
    files: 0 written, 0 removed, 0 adopted
```

* The URL is the canonical one, which never holds a password; header values and credentials are never shown.
* The decision is one of: checked upstream and changed, checked upstream and unchanged, fresh by `ttl` with its age,
  reused from this build, read at the commit of the module that loads it, immutable, offline, or reused after a failed check,
  with the error.
* A copy used after a failed check, or offline without a check, is marked stale.
* A file or a tree also says how many files the fetch wrote, removed and adopted in the build.
* `on_failure="reuse"` prints nothing during the build, but `kizz why` shows the fetch with its error, as it does for `"warn"`.

The report of `kizz run --output` lists the same fetches, as [the report reference](@/reference/execute-report.md#fetches) says.
`kizz cache reset` and `kizz cache clean` remove a task's fetches with its other records.

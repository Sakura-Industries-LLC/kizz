+++
title = "Fetching and vendoring"
weight = 8
+++

Kizz can read Starlark modules, files and trees of files from other places than the project: a web server, GitHub,
a git repository or an S3 bucket.
This page shows how to share build code that way, how to bring a file into the project, how to mirror a tree of files,
how to vendor a tree, which means keeping its mirror in the project's Git repository, and how to build without the network.
The [Starlark reference](@/reference/starlark.md#remote-modules) gives every rule of remote modules,
and [the `fetch()` entry](@/reference/starlark.md#fetch) every rule of fetching a file,
[of mirroring a tree](@/reference/starlark.md#mirroring-a-tree) and [of vendoring](@/reference/starlark.md#vendoring).

Kizz's own fetches, of remote modules and of `fetch()`, are never restricted by the network policy of commands:
the [`network`](@/reference/starlark.md#network) argument of `run()` governs only the network access of the command it runs,
which kizz denies by default, and a `network` list needs no rule for what kizz itself fetches.
The [standard library](@/guide/stdlib.md) uses `fetch()` this way to read the published address blocks of a service,
such as GitHub's, and turn them into rules.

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
* When a module changes upstream, the next build runs again the commands of the tasks that load it,
  and ends with the line `warning: 1 remote module that changed; first: <file:line>; details: kizz why <file:line>`;
  `--verbose` follows it with the whole warning, which names the URL and both revisions.
* A module is one file.
  An `https` or `http` URL is always one file, whatever its path ends with, so `https://example.com/kizz/latest/` loads one module;
  a `git+` or `s3` URL whose path ends in `/` names a tree, which `load` refuses.

## Fetching a file

`fetch()` writes one file of a remote source into the project, where a command can read it:

```starlark
schema = fetch("https://example.com/schemas/v2/api.json", "build/schemas/")
run("validate", "--schema", schema.path, "api.yaml")
```

* A `to` that ends in `/` is a directory, and the file keeps the last segment of the URL's path, here `api.json`.
  So a directory `to` needs a URL whose path has a last segment.
* Any other `to` names the file, and then any URL works: `fetch("https://example.com/download/latest/", "build/tool.tar.gz")`.
* An `https` or `http` URL is always one file, whatever its path ends with: `https://example.com/download/latest/` is one file,
  never a directory, and with a directory `to` it fails with a message that asks for a file name.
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
  Only those files are downloaded, and only when they changed: listing the tree downloads no file content,
  so a file that `match` skips is never downloaded.
* The directory then holds exactly those files: a file that disappears upstream, or that a changed `match` leaves out, is deleted,
  and a directory that the fetch created goes with its last file.
* Kizz keeps the list of the files it wrote in the cache.
  A file in the directory that no fetch wrote, and that the mirror would have to delete,
  stops the task with a message that names it, and nothing is changed; move it out and build again.
* A file that you edited in the mirror is overwritten when upstream changes it, with a warning that names it.
* Only `git+` and `s3` URLs have trees.
  A `github://` URL is one file; mirror a GitHub tree with `git+https://github.com/owner/repo.git//path/?ref=<ref>`.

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

## Working offline

`kizz build --offline` and `kizz run --offline` use what the cache already holds and ask no upstream:

```text
kizz build --offline ci
```

* `--offline` is about kizz's own fetches only: remote modules and `fetch()`.
  It neither blocks nor allows the network access of commands, which their `network` argument governs as in any build:
  denied by default, limited to its rules with a list, and allowed and recorded with `network = True`.
  Nor does it stop kizz from looking up the host names of a list's rules, which a step with such a list still needs.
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

## Credentials

Credentials and transport settings come from the environment that kizz was started with, for `load()` and `fetch()` alike.
Kizz never stores or prints them, and they are never part of a source's identity or of a hash.
The [environment reference](@/reference/environment.md) gives every rule of each variable.

* `github://`: [`GITHUB_TOKEN`](@/reference/environment.md#github-token), or else [`GH_TOKEN`](@/reference/environment.md#gh-token);
  without either, the requests are anonymous.
  [`KIZZ_GITHUB_API`](@/reference/environment.md#kizz-github-api) points kizz at GitHub Enterprise.
* `s3://`: anonymous without keys, or else signed with [`AWS_ACCESS_KEY_ID`](@/reference/environment.md#aws-access-key-id),
  [`AWS_SECRET_ACCESS_KEY`](@/reference/environment.md#aws-secret-access-key) and, for temporary keys,
  [`AWS_SESSION_TOKEN`](@/reference/environment.md#aws-session-token).
  The region is [`AWS_REGION`](@/reference/environment.md#aws-region),
  or else [`AWS_DEFAULT_REGION`](@/reference/environment.md#aws-default-region), or else `us-east-1`.
  [`AWS_ENDPOINT_URL_S3`](@/reference/environment.md#aws-endpoint-url-s3),
  or else [`AWS_ENDPOINT_URL`](@/reference/environment.md#aws-endpoint-url), names an S3-compatible service.
  Kizz reads static keys only: no profile, no SSO session, no instance role and no assumed role.
* Signed S3 requests over `http`: with keys set, kizz sends them to an `http` endpoint only when its address is a loopback,
  private or link-local address, whether the endpoint names the address or a host name resolves to it,
  and then every address of the name must be one, and kizz connects only to an address that passed the check.
  Any other address is refused before anything is sent, carrier-grade NAT included.
  When a proxy is set, such an endpoint must be in [`no_proxy`](@/reference/environment.md#no-proxy-1),
  because kizz refuses to send a signed request through a proxy over `http`.
  Without keys, an `http` endpoint is used anonymously.
* `https` and `http`: the proxies of [`https_proxy`](@/reference/environment.md#https-proxy-1),
  [`HTTPS_PROXY`](@/reference/environment.md#https-proxy), [`http_proxy`](@/reference/environment.md#http-proxy-1),
  [`HTTP_PROXY`](@/reference/environment.md#http-proxy), [`all_proxy`](@/reference/environment.md#all-proxy-1),
  [`ALL_PROXY`](@/reference/environment.md#all-proxy),
  [`no_proxy`](@/reference/environment.md#no-proxy-1) and [`NO_PROXY`](@/reference/environment.md#no-proxy),
  the lower-case form winning when both are set,
  and the certificate authorities of [`SSL_CERT_FILE`](@/reference/environment.md#ssl-cert-file)
  and [`SSL_CERT_DIR`](@/reference/environment.md#ssl-cert-dir).
  A token for a web server goes in `headers`, read with `env.caller()`.
* `git+`: `git` uses its own settings, as the next sections say,
  and finds `git` itself on [`PATH`](@/reference/environment.md#path).

## Checking less often, and the failure policy

By default kizz checks each source upstream once per build.
`ttl` makes a successful check stay fresh for that many seconds, and `on_failure` says what to do when upstream gives no answer.
For `fetch()` both are keyword arguments; for a remote module they go in the URL's fragment:

```starlark
load("https://example.com/kizz/lint.star#ttl=${LINT_TTL:-3600}&on_failure=warn", "lint")
```

* `ttl`, by default 0, is how many seconds a successful check stays fresh.
  Kizz has no option and no environment variable of its own for it.
* `on_failure` applies only when the cache holds a copy and upstream gave no answer, such as a connection or DNS error, a timeout,
  an HTTP 5xx or 429, a rate limit, or a git transport failure.
  `"fail"`, the default, fails the task; `"warn"` uses the stored copy with a warning; `"reuse"` does so silently.
  A build holds the warnings of `"warn"` until it ends and counts them on one line,
  `warning: 1 fetch warning; first: kizz.md:3; details: kizz why kizz.md:3`, which `--verbose` follows with each whole warning.
* A definite answer, such as not found, access denied or a `ref` that does not exist, fails the task whatever `on_failure` says,
  and so does any failure when the cache holds no copy.
* A failed check is remembered for the rest of the build, and a failed fetch fails only its task.
* `${VAR}` and `${VAR:-default}` read the environment that kizz was started with,
  and work only in the fragment of a `load` statement's URL.
  They do not work in `fetch()`, in functions or in task code; read the environment there with `env.caller()`:
  `fetch(url, "build/", ttl=int(env.caller("DOCS_TTL", "0")))`.

## The git requirement

`git+https://`, `git+ssh://`, `git+file://` and `git://` URLs need the `git` program on the caller's `PATH`.
Only a build that uses such a URL needs `git`; any other build, and kizz itself, never runs it.
`git://` is another way to write `git+https://`: it is not git's own unauthenticated protocol.

Kizz keeps one bare, partial repository of each remote in its cache, and downloads the content only of the files that a build uses.
Each commit that kizz fetched keeps a ref there, until `kizz cache reset --all`,
as [the caching guide](@/guide/caching.md#fetched-content) says.

## Git and ssh

Kizz runs `git` with the caller's whole environment, so an ssh agent, credential helpers,
proxies and git's own configuration work as they do outside kizz.

* Kizz sets no ssh command of its own.
  The caller's `GIT_SSH_COMMAND` and `GIT_SSH`, and git configuration such as `core.sshCommand`, reach `git` untouched,
  so a key or a jump host chosen there works in a build.
* Kizz runs `git` without a terminal.
  A question for a passphrase, a password or an unknown host key fails the fetch, instead of waiting for an answer on the terminal.
  So use an ssh agent that holds the key, or a key without a passphrase, and add the host to `known_hosts` before the build,
  for example by connecting once with `ssh`.
* A host or user name that begins with `-` in a `git+ssh` or `git+https` URL is refused before `git` runs.
* A `git+ssh` URL keeps its user name, which is part of the address,
  so `git+ssh://git@host/...` and `git+ssh://host/...` are two sources.

## Seeing what was fetched

Kizz records each task's fetches with the task: every `fetch()` and every remote module of its last build.
A fetch that changed files gets a step line in the build's output, under the line of its task, with how many.
A task whose only change is that fetch shows the fetch's text as its status:

```text
Validate  kizz.md:5  changed 1 file (1 written, 0 removed)  OK  0.3s
  fetch  file `https://example.com/schemas/v2/api.json`  changed 1 file (1 written, 0 removed)  OK  0.3s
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
* A copy that kizz used without verifying it upstream is marked stale: after a failed check, or offline,
  as [`stale`](@/reference/starlark.md#stale) says.
* A file or a tree also says how many files the fetch wrote, removed and adopted in the build.
* `on_failure="reuse"` prints nothing during the build, but `kizz why` shows the fetch with its error, as it does for `"warn"`.

The report of `kizz run --output` lists the same fetches, as [the report reference](@/reference/execute-report.md#fetches) says.
`kizz cache reset` and `kizz cache clean` remove a task's fetches with its other records.

## What is not supported

These are not supported:

* Trees over `https` or `http`: kizz reads no WebDAV and no directory listing, so such a URL is always one file.
* Trees over `github://`, which serves single files; use `git+https://github.com/owner/repo.git//path/?ref=<ref>`.
* A local override that would make a build use a local copy in place of a remote URL.
* AWS credentials other than static keys: profiles, SSO, instance roles and assumed roles.
* A `--ttl` option or a TTL environment variable of kizz itself: `ttl` is set in the script.
* A remote or shared cache: the fetch store is part of the cache of one machine and user.

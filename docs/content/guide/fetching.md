+++
title = "Fetching and vendoring"
weight = 8
+++

Kizz can fetch Starlark modules, individual files, and directory trees from external sources—HTTP/HTTPS servers, GitHub,
Git repositories, and S3 buckets.
This page covers sharing build code, fetching files into a project, mirroring directory trees, vendoring trees into Git,
and building offline.
For full syntax and options, see the [Starlark reference](@/reference/starlark.md#remote-modules)
and [`fetch()`](@/reference/starlark.md#fetch)
(including [mirroring a tree](@/reference/starlark.md#mirroring-a-tree) and [vendoring](@/reference/starlark.md#vendoring)).

Kizz's own fetches (remote `load()` and `fetch()`) are not subject to command network policies.
The [`network`](@/reference/starlark.md#network) argument of `run()` applies only to the traced command itself,
so you do not need to add kizz's fetch URLs to a command's `network` allow-list.
The [standard library](@/guide/stdlib.md) uses `fetch()` this way to download a service's published CIDR blocks
(such as GitHub's) and turn them into `network` rules.

<!-- rumdl-disable-next-line MD057 -->
![Diagram showing upstream sources flowing through kizz's freshness gate and fetch store into remote loads, single files, mirrors, and vendored trees](../../diagrams/fetching-and-vendoring.png)

## Remote modules

Any `load()` target starting with `<scheme>://` loads a remote Starlark module:

```starlark
load("git+https://git.example.com/team/build.git//lib/go.star?ref=v3", "go_build")

env.inherit("PATH", "HOME")
go_build("./cmd/server")
```

* Kizz fetches remote modules before running the task program and stores them in the local cache.
  Every task loading the same URL in a build shares one copy, checked upstream at most once per build.
* A remote module can load sibling modules by relative path, such as `load("helper.star", "x")`.
  In a Git repository, sibling loads resolve against the same commit, so a module never mixes versions.
* A `ref` pinned to a full commit ID is never checked upstream again once cached—pin a commit when builds must stay reproducible.
* When a remote module updates upstream, the next build re-runs the commands in tasks that load it
  and finishes with `warning: 1 remote module that changed; first: <file:line>; details: kizz why <file:line>`.
  Pass `--verbose` to see the full warning with the URL and both revisions.
* A module must be a single file.
  `https://` and `http://` URLs always represent a single file regardless of trailing slashes
  (so `https://example.com/kizz/latest/` loads one module).
  By contrast, a `git+` or `s3://` URL ending in `/` names a directory tree, which `load()` rejects.

## Fetching a file

`fetch()` writes a remote file into your project so build commands can read it:

```starlark
schema = fetch("https://example.com/schemas/v2/api.json", "build/schemas/")
run("validate", "--schema", schema.path, "api.yaml")
```

* If `to` ends in `/`, it names a target directory and the file keeps the URL's final path segment (`api.json` above).
  A directory target therefore requires a URL with a final path segment.
* Otherwise, `to` names the destination file directly, which works with any URL—for example,
  `fetch("https://example.com/download/latest/", "build/tool.tar.gz")`.
* `https://` and `http://` URLs always point to a single file, even if the URL ends with `/`.
  Passing a directory `to` with such a URL fails and asks for an explicit file name.
* Kizz writes the file only when its content changes, preserving timestamps on unchanged files so downstream commands stay cached.
* Like remote modules, each URL is checked upstream at most once per build.
  `ttl` and `on_failure` are keyword arguments to `fetch()`, not URL fragment parameters.
* If a fetched file is edited or deleted in the project, kizz restores it from the cache.
* Pass `sha256="<64 hexadecimal digits>"` to pin exact content: a mismatched hash fails the task,
  and a pinned file is never checked upstream again once cached.
* Pass `headers={"Authorization": "Bearer " + env.caller("TOKEN")}` to send custom HTTP headers on `https://` or `http://` requests.
  Kizz never stores or prints headers, and strips them on redirects to a different origin (scheme, host, or port).

## Mirroring a tree

A `git+` or `s3://` URL ending in `/` names a directory tree.
`fetch()` mirrors that tree into a local directory:

```starlark
fetch(
    "git+https://git.example.com/org/arch.git//docs/?ref=main",
    "vendor/arch-docs/",
    match=["**/*.md", "**/*.svg"],
)
```

* `match` filters files by their relative path in the tree—here, all Markdown and SVG files at any depth.
  Listing the tree does not download file contents,
  so unmatched files are never downloaded and matched files are fetched only when they change.
* Kizz keeps the target directory in exact sync with the matched tree:
  files removed upstream or excluded by a changed `match` pattern are deleted,
  and directories created by the fetch are removed once empty.
* Kizz tracks the files it wrote in the cache.
  If a mirror needs to delete a file that was not written by a fetch,
  the task stops with an error naming that file and leaves the directory untouched; move the file out and re-run.
* If you edit a mirrored file locally and upstream changes it, kizz overwrites it with a warning naming the file.
* Only `git+` and `s3://` URLs support directory trees.
  `github://` URLs fetch single files only; to mirror a GitHub directory,
  use `git+https://github.com/owner/repo.git//path/?ref=<ref>`.

Keep non-vendored mirrors out of Git (for example, add the directory to `.gitignore`) and avoid placing other files inside them.
If you want to commit a mirrored tree to Git, vendor it instead.

## Vendoring

`vendor=True` maintains a mirrored tree intended to be committed to Git, such as documentation or schemas needed for offline builds:

````markdown
## Vendor the architecture docs

```starlark vendor-arch-docs runnable
fetch(
    "git+https://git.example.com/org/arch.git//docs/?ref=main",
    "vendor/arch-docs/",
    match=["**/*.md", "**/*.svg"],
    vendor=True,
)
```
````

* Instead of storing mirror state in the cache,
  kizz records the vendored files and their SHA-256 hashes in `vendor/arch-docs/.kizz.vendor`.
  Kizz never runs `git commit`—commit the directory and `.kizz.vendor` yourself.
  The manifest omits URLs, revisions, and timestamps so it only changes when file contents change,
  and you can verify it directly with `sha256sum --check .kizz.vendor`.
* Mark the task `runnable` without `tags=`, and run `kizz run vendor-arch-docs` when you want to pull updates, review the diff,
  and commit.
  Because `kizz build` ignores untagged tasks, CI builds never rewrite committed files.
* Standard mirror rules apply using `.kizz.vendor` as the manifest: files removed upstream are deleted,
  locally edited files are overwritten with a warning when upstream updates them,
  and unexpected files not listed in `.kizz.vendor` stop the task with an error naming them.
* Fresh clones work cleanly even with an empty cache: existing files matching upstream are kept as-is.
* Running a mirror without `vendor=True` in a directory that already contains `.kizz.vendor` stops
  and suggests adding `vendor=True`.

## Working offline

`kizz build --offline` and `kizz run --offline` build using cached content without contacting upstream servers:

```text
kizz build --offline ci
```

* `--offline` applies only to kizz's own fetches (remote modules and `fetch()`).
  It does not allow or block network access for traced commands, which still follow their `network` setting
  (denied by default, restricted by an allow-list, or allowed and recorded with `network = True`).
  It also does not stop kizz from resolving hostnames listed in a command's `network` allow-list.
* Kizz skips all upstream checks and ignores `ttl`, using cached modules and files as-is.
  Offline builds therefore require that the content was previously fetched into this machine's cache.
* If a fetched file or mirror is not in the cache, kizz uses the existing copy in the project read-only without updating the cache:
    * Files with `sha256=` are verified against the hash
      (matching files succeed with no warning; mismatches fail and print both hashes).
    * Other existing files and mirrors are used as-is with a warning that kizz cannot verify them.
    * Missing files, missing directories, and uncached remote modules fail the task.
* Vendored trees are still verified against their `.kizz.vendor` manifest even with an empty cache;
  kizz warns only about mismatched files and writes nothing.
* The next online build resumes normal freshness checks (skipping sources still fresh by `ttl` or immutable in the cache).
  Mirrors follow standard adoption rules: files matching upstream are adopted, modified ones are overwritten,
  and extra files not present upstream stop the task.

If you cleared the cache (for example, with `kizz cache reset`) and a later build complains about previously fetched files,
delete those fetched files or directories and run an online build to re-fetch them cleanly.
When a cache reset would leave mirrored files untracked, kizz asks whether to remove or keep them;
see [cleaning up mirrors](@/guide/caching.md#cleaning-up-mirrors) for `--remove-mirrors` and `--keep-mirrors`,
and the [command-line reference](@/reference/command-line.md#offline) for all `--offline` rules.

## Credentials

Both remote `load()` and `fetch()` read credentials and transport settings from the environment kizz was started with.
Kizz never stores or prints these values, and they are never part of a source's identity or hash.
See the [environment reference](@/reference/environment.md) for full details on each variable.

* **`github://`**: Uses [`GITHUB_TOKEN`](@/reference/environment.md#github-token),
  falling back to [`GH_TOKEN`](@/reference/environment.md#gh-token); if neither is set, requests are anonymous.
  Set [`KIZZ_GITHUB_API`](@/reference/environment.md#kizz-github-api) for GitHub Enterprise.
* **`s3://`**: Sends anonymous requests when no keys are set,
  or signs requests using [`AWS_ACCESS_KEY_ID`](@/reference/environment.md#aws-access-key-id),
  [`AWS_SECRET_ACCESS_KEY`](@/reference/environment.md#aws-secret-access-key),
  and optionally [`AWS_SESSION_TOKEN`](@/reference/environment.md#aws-session-token) for temporary credentials.
  The region comes from [`AWS_REGION`](@/reference/environment.md#aws-region),
  falling back to [`AWS_DEFAULT_REGION`](@/reference/environment.md#aws-default-region), then `us-east-1`.
  Set [`AWS_ENDPOINT_URL_S3`](@/reference/environment.md#aws-endpoint-url-s3)
  or [`AWS_ENDPOINT_URL`](@/reference/environment.md#aws-endpoint-url) for S3-compatible services.
  Kizz supports static keys only—not AWS profiles, SSO sessions, instance roles, or assumed roles.
* **Signed S3 requests over `http://`**: When keys are set,
  kizz sends signed requests to an `http://` endpoint only if it resolves to a loopback, private, or link-local address.
  If the endpoint uses a hostname, every resolved IP address must be in those ranges,
  and kizz connects only to an address that passed validation.
  All other addresses—including carrier-grade NAT—are refused before any request is sent.
  If an HTTP proxy is configured, you must add the endpoint to [`no_proxy`](@/reference/environment.md#no-proxy-1),
  because kizz refuses to send signed requests through a proxy over plain `http://`.
  Without keys, `http://` endpoints are accessed anonymously.
* **`https://` and `http://`**: Respects [`https_proxy`](@/reference/environment.md#https-proxy-1),
  [`HTTPS_PROXY`](@/reference/environment.md#https-proxy), [`http_proxy`](@/reference/environment.md#http-proxy-1),
  [`HTTP_PROXY`](@/reference/environment.md#http-proxy), [`all_proxy`](@/reference/environment.md#all-proxy-1),
  [`ALL_PROXY`](@/reference/environment.md#all-proxy), [`no_proxy`](@/reference/environment.md#no-proxy-1),
  and [`NO_PROXY`](@/reference/environment.md#no-proxy)
  (lowercase takes precedence when both are set),
  as well as custom CAs in [`SSL_CERT_FILE`](@/reference/environment.md#ssl-cert-file)
  and [`SSL_CERT_DIR`](@/reference/environment.md#ssl-cert-dir).
  Pass web server tokens via `headers` using `env.caller()`.
* **`git+`**: Locates `git` on [`PATH`](@/reference/environment.md#path) and lets `git` use its own settings, as described below.

## Checking less often, and the failure policy

By default, kizz checks each upstream source once per build.
Use `ttl` to keep a successful check fresh for a set number of seconds,
and `on_failure` to control what happens when upstream is unreachable.
For `fetch()`, pass them as keyword arguments; for remote `load()`, put them in the URL fragment:

```starlark
load("https://example.com/kizz/lint.star#ttl=${LINT_TTL:-3600}&on_failure=warn", "lint")
```

* `ttl` (default `0`): Number of seconds a successful check remains fresh.
  Kizz does not have a CLI flag or environment variable to override `ttl`.
* `on_failure`: Applies only when the cache already holds a copy and upstream is unreachable
  (connection or DNS errors, timeouts, HTTP 5xx or 429, rate limits, or Git transport failures):
    * `"fail"` (default): fails the task.
    * `"warn"`: reuses the cached copy and logs a warning.
      Warnings are summarized on one line at the end of the build
      (`warning: 1 fetch warning; first: kizz.md:3; details: kizz why kizz.md:3`), with full details printed under `--verbose`.
    * `"reuse"`: reuses the cached copy silently.
* Definite upstream errors (such as not found, access denied, or a nonexistent `ref`) always fail the task regardless of
  `on_failure`, as does any error when the cache does not have a copy.
* A failed check is remembered for the rest of the build, and a failed fetch fails only its own task.
* `${VAR}` and `${VAR:-default}` expand variables from the environment kizz was started with,
  and work only inside a `load()` URL fragment.
  In `fetch()`, functions, or task code, use `env.caller()` instead—for example,
  `fetch(url, "build/", ttl=int(env.caller("DOCS_TTL", "0")))`.

## The git requirement

`git+https://`, `git+ssh://`, `git+file://`, and `git://` URLs require `git` on the caller's `PATH`.
Builds that do not use Git URLs never invoke `git`.
Note that `git://` is a shorthand for `git+https://`, not Git's unauthenticated wire protocol.

Kizz maintains one bare, partial repository per Git remote in its cache, downloading only the blobs that builds actually use.
Each fetched commit keeps a ref under `refs/kizz/` until you run `kizz cache reset --all`
(see [the caching guide](@/guide/caching.md#fetched-content)).

## Git and ssh

Kizz invokes `git` with your full environment, so SSH agents, credential helpers, proxies,
and Git configuration work just as they do outside kizz.

* Kizz does not override your SSH command.
  `GIT_SSH_COMMAND`, `GIT_SSH`, and Git config options like `core.sshCommand` pass through untouched,
  so custom keys and jump hosts work normally.
* Kizz runs `git` without a controlling terminal.
  Any interactive prompt for a passphrase, password, or unknown host key fails the fetch immediately instead of hanging.
  Use an SSH agent or an unencrypted key, and add remote hosts to `known_hosts` beforehand
  (for example, by connecting once with `ssh`).
* Hostnames or usernames starting with `-` in `git+ssh` or `git+https` URLs are rejected before `git` runs.
* `git+ssh` URLs include the username in the source identity,
  so `git+ssh://git@host/...` and `git+ssh://host/...` are cached as separate sources.

## Seeing what was fetched

Kizz records every `fetch()` and remote `load()` alongside the task that used it.
When a fetch modifies files, kizz prints a step line under the task showing how many files changed.
If that fetch was the only change in the task, the task line uses the fetch summary as its status:

```text
Validate  kizz.md:5  changed 1 file (1 written, 0 removed)  OK  0.3s
  fetch  file `https://example.com/schemas/v2/api.json`  changed 1 file (1 written, 0 removed)  OK  0.3s
```

Unchanged fetches print nothing during normal builds.
Use `kizz build --explain` or `kizz run --explain` to print every fetch (including unchanged ones) and how kizz resolved it.
`kizz why` displays the fetches from the most recent build under each task, after its commands:

```text
  fetch 1: file `https://example.com/schemas/v2/api.json`
    fresh by `ttl`: the last successful check is 120 seconds old, so upstream was not checked
    revision: `"5f3a"` before, `"5f3a"` now
    files: 0 written, 0 removed, 0 adopted
```

* Displayed URLs are canonicalized and never contain passwords; header values and credentials are never printed.
* Each fetch records how it was decided: checked upstream and changed, checked upstream and unchanged, fresh by `ttl`
  (with age),
  reused from this build, read at the loading module's commit, immutable, offline, or reused after a failed check (with the error).
* Any copy used without upstream verification (offline or after a failed check) is marked stale
  (see [`stale`](@/reference/starlark.md#stale)).
* File and tree fetches also report how many files were written, removed, and adopted.
* `on_failure="reuse"` prints nothing during the build, but `kizz why` still records the fetch and its error, just like `"warn"`.

`kizz run --output` includes the same fetch records in its report
(see [the report reference](@/reference/execute-report.md#fetches)).
`kizz cache reset` and `kizz cache clean` remove a task's fetch records along with its other cache entries.

## What is not supported

Kizz does not support:

* **Directory trees over `https://` or `http://`**: kizz does not parse WebDAV or HTML directory indexes,
  so HTTP/HTTPS URLs always fetch a single file.
* **Directory trees over `github://`**: `github://` serves single files only;
  use `git+https://github.com/owner/repo.git//path/?ref=<ref>` instead.
* **Local overrides**: there is no mechanism to redirect a remote URL to a local copy.
* **Non-static AWS credentials**: profiles, SSO sessions, instance roles, and assumed roles are not supported.
* **Global TTL overrides**: there is no `--ttl` flag or environment variable; set `ttl` directly in `kizz.md` or Starlark.
* **Remote or shared caches**: the fetch store belongs to one machine and one user's local cache.

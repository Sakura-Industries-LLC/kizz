+++
title = "Environment variables"
weight = 2
+++

This page lists every environment variable that kizz reads, what it controls, and its default behavior.

## Overview

Every task starts with an empty environment.
This page documents the variables that kizz itself reads from its own process environment,
not the variables a task passes to its commands.

* **Cache location and home directory**: `KIZZ_CACHE_DIR`, `XDG_CACHE_HOME`, and `HOME` locate the cache.
  `HOME` is also used to expand `~/` in patterns and shorten paths in output.
* **Executable lookup**: `PATH` is used by `kizz execute` to find its target program,
  and by remote `load()` and `fetch()` calls to find `git` for `git+` URLs.
* **HTTP/HTTPS transport**: Upper- and lower-case proxy variables, `SSL_CERT_FILE`,
  and `SSL_CERT_DIR` configure how kizz fetches remote modules and files over `https://` and `http://`.
* **Remote source credentials**: `GITHUB_TOKEN`, `GH_TOKEN`, and `KIZZ_GITHUB_API` configure `github://` sources;
  `AWS_*` variables configure `s3://` sources for both remote `load()` and `fetch()`.
* **Terminal colors**: `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`, and `TERM` control ANSI styling under `--color=auto`,
  along with whether stdout is a terminal.
* **DNS**: `KIZZ_DNS_SERVERS` adds extra DNS servers for kizz's own hostname lookups in `kizz build` and `kizz run`.
* **Diagnostics**: `KIZZ_CACHE_TIMINGS` makes `kizz build` and `kizz run` print cache clone and merge timings.
* **Caller environment**: Read by `env.caller`, `env.inherit`, and `kizz execute`.
* **Developer testing**: `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS`, `KIZZ_TEST_FAIL_THREAD_STARTS`, `KIZZ_TEST_FAULT`,
  `KIZZ_TEST_FAIL_MERGE`, and `KIZZ_TEST_RESOLV_CONF` are internal variables for kizz developers.

Kizz reads all of these from the environment it was launched with.
A task's commands only see an environment variable if the task program explicitly adds it to the task environment.

Variables for remote sources are read by the fetchers used for [remote `load()`](@/reference/starlark.md#remote-modules)
and [`fetch()`](@/reference/starlark.md#fetch).
Because they hold credentials and transport settings, kizz never stores them in the cache, never prints them,
and excludes them from source identities and task hashes.
For `git+` URLs, kizz passes your full environment to `git`, so SSH agents, credential helpers, and Git SSH settings
(`core.sshCommand`, `GIT_SSH_COMMAND`, `GIT_SSH`) work just as they do outside kizz.
Kizz neither reads nor modifies `GIT_SSH_COMMAND` or `GIT_SSH`;
see [Git and ssh](@/guide/fetching.md#git-and-ssh) for how non-interactive prompts are handled.

Kizz uses fixed network timeouts that cannot be changed via environment variables: connections
(including proxy and TLS handshakes)
time out after 30 seconds, and transfers fail after 60 seconds with no bytes sent or received
(with no limit on total transfer duration).
Where Git supports it, kizz applies the same 60-second idle timeout to `git`.

## The caller's environment

The caller's environment is the process environment kizz inherited when it started.

* `kizz build` and `kizz run` expose it to task programs through `env.caller(name)` (read one variable) and `env.inherit(names...)`
  (copy variables into the task environment).
  Both functions only see variables whose names and values are valid UTF-8,
  and they read from a snapshot captured once before the first task runs rather than the live process environment.
* `kizz execute` passes kizz's entire environment unchanged
  (including non-UTF-8 bytes) to the target program and searches `PATH` to locate it.
* Any variable copied into a task with `env.inherit` or set via `env.caller` becomes part of each command's step key,
  so changing its value re-runs the commands that received it.

See [the kizz.md guide](@/guide/kizz-md.md) for how task environments work.

## `KIZZ_CACHE_DIR`

Overrides the cache directory location.
When set and non-empty, it must be an absolute path;
a relative path exits with status 2 and `KIZZ_CACHE_DIR must be an absolute path`.
When unset or empty, kizz falls back to `$XDG_CACHE_HOME/kizz`, then `~/.cache/kizz`.

* `kizz build`, `kizz run`, `kizz why`, `kizz cache clean`,
  and `kizz cache reset` read `KIZZ_CACHE_DIR` and create the directory if it does not exist.
  `kizz cache optimize` also reads it, but does not create a database if the cache is empty.
* `kizz list`, `kizz execute`, `kizz graph`, and `kizz image` never touch the cache and ignore `KIZZ_CACHE_DIR`.
* Parallel builds on the same host can share one cache directory safely:
  each build holds the cache lock only briefly to clone the database at startup and merge results back at the end
  (see [the clone and the merge](@/reference/command-line.md#the-clone-and-the-merge)).

```sh
KIZZ_CACHE_DIR=/var/tmp/kizz-ci kizz build ci
```

## `XDG_CACHE_HOME`

Base directory for user caches, following the XDG Base Directory Specification.
When `KIZZ_CACHE_DIR` is unset or empty and `XDG_CACHE_HOME` is an absolute path, kizz stores its cache at `$XDG_CACHE_HOME/kizz`.
Empty or relative values are ignored per the XDG spec, and kizz falls back to `HOME`.
Unset by default.

## `HOME`

The user's home directory.

* **Cache fallback**: Used as `$HOME/.cache/kizz` when neither `KIZZ_CACHE_DIR` nor a valid `XDG_CACHE_HOME` is set.
  If `HOME` is unset, empty, or relative in that case, kizz exits with status 2 and prints
  `cannot locate the kizz cache: set KIZZ_CACHE_DIR or XDG_CACHE_HOME to an absolute path, or set HOME to an absolute path`.
* **Output formatting**: `kizz build`, `kizz run`, and `kizz why` shorten paths under an absolute `HOME` to start with `~/`.
* **Patterns**: `ignore` and `track` patterns in `run()` starting with `~/` expand against an absolute `HOME`.
  If `HOME` is not an absolute path, using `~/` in a pattern fails that `run()`.

`kizz execute` does not read `HOME` itself, though it passes it through to the traced program.

## `PATH`

Colon-separated list of directories searched in order when `kizz execute` resolves a program name without `/`.
An empty entry means the current directory, and relative entries are resolved from the current directory.
Kizz selects the first regular file with an execute bit
and records every checked path under the command's first program in the report.
If `PATH` is unset, a program name without `/` is not found and `kizz execute` exits with status 127.

`kizz build` and `kizz run` do not use kizz's own `PATH` to resolve `run()` commands—those use the task environment's `PATH`
(usually copied with `env.inherit("PATH")`).
They do use kizz's `PATH` to find `git` for remote `load()` or `fetch()` calls using `git+https`, `git`, `git+ssh`,
or `git+file` URLs; builds without Git URLs do not require `git`.

```sh
PATH=/usr/bin kizz execute --output=report.txt -- wc -w notes.txt
```

## `NO_COLOR`

Disables ANSI color styling on both stdout and stderr whenever set (even if empty).
Applies only under `--color=auto` (the default): `--color=always` still enables color, and `CLICOLOR_FORCE` overrides `NO_COLOR`.
Does not affect the banner or live status line of `kizz build`, which depend on stdout being a terminal rather than color support.
Unset by default.

```sh
NO_COLOR=1 kizz build ci
```

## `CLICOLOR`

Setting `CLICOLOR=0` disables color styling just like `NO_COLOR`.
Any other value (or unset) defers to the remaining color rules.
Applies only under `--color=auto`, is overridden by `CLICOLOR_FORCE`, and does not affect the banner or live status line.

## `CLICOLOR_FORCE`

Forces ANSI color styling on both stdout and stderr when set to any value other than `0`
(including empty), even when output is redirected to a file or pipe.
Overrides `NO_COLOR`, `CLICOLOR`, and `TERM`.
Applies only under `--color=auto` (`--color=never` always disables color).
Does not enable the banner or live status line when stdout is not a terminal.
Unset by default (equivalent to `0`).

```sh
CLICOLOR_FORCE=1 kizz build ci | less -R
```

## `TERM`

Terminal type.
Under `--color=auto` when stdout is a terminal, kizz enables color only if `TERM` is set and not `dumb`
(unless `CLICOLOR_FORCE` forces color on).
`TERM` does not affect anything else in kizz's output,
and task commands only see it if the task copies it into the task environment.

Under `--color=auto`, kizz evaluates these four variables once for stdout and applies the result to both stdout and stderr:
both streams are styled if `CLICOLOR_FORCE` is set and not `0`, or if stdout is a terminal, `NO_COLOR` is unset,
`TERM` is set and not `dumb`, and `CLICOLOR` is not `0`.
Stderr is styled if and only if stdout is styled, regardless of whether stderr itself is a terminal.
Non-UTF-8 values are treated as unset for all four variables (handled by kizz's terminal library, `console`).
`TERM` does not affect the banner or live status line, which appear whenever stdout is a terminal.

## `KIZZ_CACHE_TIMINGS`

When set to `1`, prints cache clone and merge timing lines to stderr during `kizz build` and `kizz run`.
Any other value (or unset) prints nothing.
Unset by default, and ignored by all other commands.

* **Clone line** (printed after cloning the cache database):
  `kizz cache timings: clone: method <method>, <n> files (<r> reflinked, <h> hard-linked, <c> copied), <time>`.
  `<method>` is the active copy strategy when the clone finished
  (`reflink`, `hard-link`, or `copy`), and `<time>` is the total clone duration.
* **Merge line** (printed after merging the clone back):
  `kizz cache timings: merge: <n> journal entries, <a> applied, <s> skipped, <d> dropped, <time>; after it <l> L0 tables, <t> tables in all; compacted: no`.
  `<time>` covers merging, syncing the cache database, and deleting the clone.
  Table counts reflect the database state after merging and compaction checks (L0 is the top LSM level).
  If compaction ran, the suffix reads `compacted: yes, L0 tables <a> → <b>, tables <c> → <d>, <time>`.
  If the merge failed, the prefix reads `not merged` with the elapsed attempt time;
  unreadable table counts print as `after it the tables are unknown`, and a failed compaction check prints as `compacted: unknown`.

All durations are formatted in milliseconds to three decimal places (such as `12.345 ms`).
These lines are intended for profiling a busy cache, and their exact format may change.

```sh
KIZZ_CACHE_TIMINGS=1 kizz build ci
```

## `HTTPS_PROXY`

Proxy URL for `https` requests (`https://`, `github://`, and `s3://` with an `https` endpoint).
Accepts `http://`, `https://`, or `socks5://` URLs; `http` and `https` proxies tunnel traffic using `CONNECT`.
`https_proxy` takes precedence if both are set.
If neither is set, `ALL_PROXY` / `all_proxy` applies.
Unset by default (direct connection).
`git` uses its own proxy settings for `git+` URLs.

```sh
HTTPS_PROXY=http://proxy.internal:3128 kizz build ci
```

## `https_proxy`

Lowercase equivalent of `HTTPS_PROXY`.
Takes precedence over `HTTPS_PROXY` when both are set, matching `curl`.

## `HTTP_PROXY`

Proxy URL for plain `http` requests (`http://` sources and `s3://` sources with an `http` endpoint).
`http_proxy` takes precedence if both are set.
If neither is set, `ALL_PROXY` / `all_proxy` applies.
Unset by default.

## `http_proxy`

Lowercase equivalent of `HTTP_PROXY`.
Takes precedence over `HTTP_PROXY` when both are set.

## `ALL_PROXY`

Fallback proxy URL for requests when no scheme-specific proxy variable is set.
`all_proxy` takes precedence if both are set.
Unset by default.

## `all_proxy`

Lowercase equivalent of `ALL_PROXY`.
Takes precedence over `ALL_PROXY` when both are set.

## `NO_PROXY`

Comma- or space-separated list of hosts that kizz connects to directly, bypassing any configured proxy.
Entries can be hostnames, domains, or IP addresses (each with an optional port), or `*` to bypass proxies for all hosts.
Domain entries (with or without a leading `.` or `*.`) match subdomains as well.
`no_proxy` takes precedence over `NO_PROXY` when both are set—the two lists are not merged.
Unset by default, meaning all requests use the configured proxy.

If you use a local S3 endpoint over `http://` with static AWS keys, add it to `NO_PROXY` / `no_proxy`,
because kizz refuses to send signed requests through a proxy over plain HTTP
(see [`AWS_ENDPOINT_URL_S3`](@/reference/environment.md#aws-endpoint-url-s3)).

```sh
NO_PROXY=localhost,127.0.0.1,.internal HTTPS_PROXY=http://proxy.internal:3128 kizz build ci
```

## `no_proxy`

Lowercase equivalent of `NO_PROXY`.
Takes precedence over `NO_PROXY` when both are set.

## `SSL_CERT_FILE`

Path to a PEM file of trusted certificate authorities for `https` requests.
When `SSL_CERT_FILE` or `SSL_CERT_DIR` is set, kizz uses those certificates instead of the system trust store.
Unset by default (uses the system's CA bundle).

```sh
SSL_CERT_FILE=/etc/company/ca.pem kizz build ci
```

## `SSL_CERT_DIR`

Colon-separated list of directories containing PEM certificate authority files for `https` requests,
used alone or together with `SSL_CERT_FILE`.
Unset by default.

## `GITHUB_TOKEN`

Bearer token sent to the GitHub API for `github://` sources (`Authorization: Bearer`, sent only to the API origin).
Takes precedence over `GH_TOKEN`.
Without either token, requests are anonymous
(which works for public repositories under GitHub's lower rate limit;
rate-limit errors report the reset time and suggest setting a token).

Tokens are only sent over `https://`.
If a token is set while `KIZZ_GITHUB_API` uses `http://`, every `github://` load or fetch fails before sending any request,
with an error naming `KIZZ_GITHUB_API`.

```sh
GITHUB_TOKEN=$(gh auth token) kizz build ci
```

## `GH_TOKEN`

Fallback GitHub token for `github://` sources when `GITHUB_TOKEN` is unset (matches the GitHub CLI convention).

## `KIZZ_GITHUB_API`

Base URL for the GitHub API (for GitHub Enterprise), replacing the default `https://api.github.com`.
Must be an `https://` URL, or an `http://` URL when no GitHub token is set.

```sh
KIZZ_GITHUB_API=https://github.example.com/api/v3 kizz build ci
```

## `AWS_ACCESS_KEY_ID`

AWS access key ID used to sign `s3://` requests with AWS Signature Version 4.
When unset, requests are sent anonymously (which works for public buckets).
When set, `AWS_SECRET_ACCESS_KEY` is also required.
Kizz supports static keys only: it does not read `~/.aws` profiles, SSO sessions, instance roles, or assumed roles.

## `AWS_SECRET_ACCESS_KEY`

Secret key paired with `AWS_ACCESS_KEY_ID`.
Required whenever `AWS_ACCESS_KEY_ID` is set; if missing, every `s3://` load or fetch fails with an error naming this variable.

## `AWS_SESSION_TOKEN`

Optional session token for temporary AWS credentials, included in signed `s3://` requests.
Unset by default.

## `AWS_REGION`

AWS region for `s3://` requests.
Takes precedence over `AWS_DEFAULT_REGION`; if neither is set, defaults to `us-east-1`.

## `AWS_DEFAULT_REGION`

Fallback AWS region for `s3://` requests when `AWS_REGION` is unset.

## `AWS_ENDPOINT_URL_S3`

Custom S3 endpoint URL for S3-compatible services, replacing the regional AWS endpoint.
Takes precedence over `AWS_ENDPOINT_URL`.
Custom endpoints use path-style addressing (`<endpoint>/<bucket>/<key>`).
When neither variable is set, kizz uses the standard AWS endpoint for the configured region.

Rules for combining endpoint schemes and AWS keys:

* **No keys set**: an `http://` endpoint is accessed anonymously.
* **Keys set + `https://` endpoint**: requests are signed normally.
* **Keys set + `http://` endpoint**: requests are signed and sent only if the endpoint resolves to a loopback, private,
  or link-local IP address (`127.0.0.0/8`, `::1`, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`, `169.254.0.0/16`,
  or `fe80::/10`), whether written as a literal IP or a hostname.
  IPv4-mapped IPv6 addresses are evaluated as their underlying IPv4 address.
  All other addresses—including carrier-grade NAT (`100.64.0.0/10`)—are refused.
  For hostnames (including `localhost`), every resolved IP must fall within those ranges,
  and kizz connects only to a validated address.
  Otherwise, every `s3://` load or fetch fails before sending anything,
  with an error naming both the endpoint variable and the key variable (never leaking keys, tokens, or signatures).
* **Signed `http://` through a proxy**: Refused for the same reason, since credentials would cross the proxy in plain text;
  the error instructs you to add the endpoint to `no_proxy`.

```sh
AWS_ENDPOINT_URL_S3=http://127.0.0.1:9000 AWS_ACCESS_KEY_ID=minio AWS_SECRET_ACCESS_KEY=minio-secret kizz build ci
```

## `AWS_ENDPOINT_URL`

Fallback custom S3 endpoint URL when `AWS_ENDPOINT_URL_S3` is unset, subject to the same rules.

## `KIZZ_DNS_SERVERS`

Comma-separated list of extra DNS servers for kizz's own hostname lookups in `kizz build` and `kizz run`
(for [`network`](@/reference/starlark.md#names-in-rules) allow-list rules).
Uses the same syntax as [`--dns-server`](@/reference/command-line.md#dns-server), such as `doh:1.1.1.1,dot:9.9.9.9,8.8.8.8`.
Unset by default; an empty value does not add any servers.

`KIZZ_DNS_SERVERS` and `--dns-server` are combined: kizz uses the deduplicated union of both alongside the system resolver
(`/etc/resolv.conf` and `/etc/hosts`), and neither overrides the other.
An invalid server specification (such as `9.9.9.9.9`) or non-UTF-8 value exits with status 2 before anything runs,
even if `--dns-server` is valid.
These servers are used only for kizz's own lookups and are not automatically added to a command's `network` allow-list.
However, they are treated as allowed DNS servers:
a command's port-53 DNS query addressed to one of them may be forwarded without needing an explicit `network` rule
(see [DNS lookups](@/reference/starlark.md#dns-lookups)).
DNS server settings are not part of step keys, so changing them never invalidates cached steps.

```sh
KIZZ_DNS_SERVERS=dot:9.9.9.9 kizz build --dns-server=8.8.8.8 ci
```

## `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS`

For developers only: read by the tracer test suites
(`crates/kizz-trace-linux/tests/system_calls.rs` and `crates/kizz/tests/tracer_coverage.rs`), never by the `kizz` binary itself.
Those tests verify that the tracer observes specific system calls and syscall numbers.
If an outer seccomp filter blocks a syscall before kizz's tracer sees it, the test normally fails.
Setting this variable to `1` skips assertions for blocked syscalls that the tracer never saw
and prints a `NOTICE:` line naming them.
Any other value (or unset) keeps all checks strict.
Syscalls that the tracer does observe are always checked in full.

## `KIZZ_TEST_FAIL_THREAD_STARTS`

For developers only: an integer `N` (`0` to `4294967295`)
that makes the first `N` thread-spawn attempts in the `kizz` process fail with `EAGAIN`,
letting tests verify retry backoff and graceful error handling without panicking.
Retry wait durations for injected failures are recorded rather than slept.
Read only in builds with debug assertions enabled (such as test builds); release builds ignore it.
Unset by default; non-integer or out-of-range values are ignored.

## `KIZZ_TEST_FAULT`

For developers only: when set to any value,
kizz intentionally reads an inaccessible memory page immediately after installing its stack-overflow handler.
Because the fault lies outside any stack guard,
the handler passes it through and kizz terminates with `SIGSEGV` without printing its own error.
Used by end-to-end stack-overflow tests to confirm kizz never swallows real crashes.
Read only in builds with debug assertions enabled; release builds ignore it.

## `KIZZ_TEST_FAIL_MERGE`

For developers only: when set to any value, merging a build's or run's cache clone aborts before applying the first journal entry,
simulating a transient merge failure.
The build prints that its results were not merged yet, preserves its exit status,
and leaves the clone on disk for the next build or run to recover.
Used by end-to-end cache-clone tests.
Read only in builds with debug assertions enabled; release builds ignore it.

## `KIZZ_TEST_RESOLV_CONF`

For developers only: formatted as `PORT:FILE`, replaces the system resolver configuration for `kizz build`, `kizz run`,
and `kizz execute` so end-to-end tests can exercise hostnames in `network` rules
and intercepted DNS without relying on the host's resolver or port 53.
The system resolver queries the nameservers listed in `FILE` on port `PORT` and ignores `/etc/hosts`.
Intercepted DNS for traced commands also treats `FILE`'s nameservers as the system's and forwards queries to `PORT` instead of 53.
A missing, unreadable, or empty `FILE` causes all system resolver lookups to fail.
Read only in builds with debug assertions enabled; release builds ignore it.
Unset by default; values that do not match `<0..65535>:<file>` are ignored.

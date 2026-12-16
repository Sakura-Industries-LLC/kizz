+++
title = "Environment variables"
weight = 2
+++

This page lists every environment variable that kizz reads, with what it changes and its default.

## Overview

Each task starts with an empty environment.
This page covers the variables that kizz itself reads, not those that a task gives its commands.

* `KIZZ_CACHE_DIR`, `XDG_CACHE_HOME` and `HOME` locate the cache, and `HOME` also stands for `~` in output and in patterns.
* `PATH` is where `kizz execute` looks up its program, and where a remote `load()` or a `fetch()` of a `git+` URL finds `git`.
* The proxy variables, upper- and lower-case,
  `SSL_CERT_FILE` and `SSL_CERT_DIR` set how kizz reaches remote modules and fetched files over `https` and `http`.
* `GITHUB_TOKEN`, `GH_TOKEN` and `KIZZ_GITHUB_API` are for `github://` sources, and the `AWS_` variables for `s3://` sources,
  whether a remote `load()` or a `fetch()` names them.
* `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE` and `TERM` decide whether kizz styles its output, under `--color=auto`,
  together with whether standard output is a terminal.
* `KIZZ_DNS_SERVERS` adds DNS servers for kizz's own name lookups in `kizz build` and `kizz run`.
* `KIZZ_ALLOW_NSS_RESOLVE` and `KIZZ_ALLOW_NSCD_SOCKETS` let traced commands reach the sockets of `systemd-resolved` and `nscd`,
  which kizz refuses by default.
* `KIZZ_CACHE_TIMINGS` makes `kizz build` and `kizz run` print how long their clone of the cache and its merge took.
* The caller's environment is what `env.caller`, `env.inherit` and `kizz execute` read.
* `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS`, `KIZZ_TEST_FAIL_THREAD_STARTS`, `KIZZ_TEST_FAULT`,
  `KIZZ_TEST_FAIL_MERGE` and `KIZZ_TEST_RESOLV_CONF` are for the developers of kizz.

Kizz reads each variable from its own environment, which the command was started with.
A task's commands see a variable only when the task program puts it into the task environment.

The variables of remote sources are read from the caller's environment, as kizz was started,
by the fetchers that kizz runs for a [remote `load()`](@/reference/starlark.md#remote-modules) and
for [`fetch()`](@/reference/starlark.md#fetch).
Their values are credentials and transport settings: they are never stored in the cache, never printed,
and never part of a source's identity or of a task program's hash.
`git`, which kizz runs for `git+` URLs, gets the whole caller's environment, so its own settings work as they do outside kizz:
ssh keys through an ssh agent, credential helpers, and git's own choice of ssh,
such as `core.sshCommand` in its configuration or the `GIT_SSH_COMMAND` and `GIT_SSH` variables.
Kizz neither reads nor sets those two variables; they reach `git` untouched,
and [git and ssh](@/guide/fetching.md#git-and-ssh) explains what that means for prompts.

Kizz reaches upstream with fixed time limits, which no variable changes: a connection, proxy and TLS handshake included,
may take 30 seconds, and a transfer fails after 60 seconds in which no byte was received or sent;
a transfer has no limit on its total time.
`git` is held to the same 60 seconds without progress, where git offers the setting.

## The caller's environment

The caller's environment is the environment that kizz itself was started with.

* `kizz build` and `kizz run` give it to each task program,
  where `env.caller(name)` reads one variable and `env.inherit(names...)` copies variables into the task environment.
  These two functions see only the variables whose name and value are valid UTF-8.
  They read a copy that kizz takes once, before the first task program runs, not the process environment itself.
* `kizz execute` gives the program kizz's whole environment, unchanged, whatever bytes it holds,
  and looks the program up in its `PATH`.
* The variables that a task copies with `env.inherit`, or sets from a value of `env.caller`, are part of each command's step key,
  so a change to one runs the commands that received it again.

[The kizz.md page](@/guide/kizz-md.md) explains the task environment.

## `KIZZ_CACHE_DIR`

The cache directory.
When it is set and not empty, it must be an absolute path, and kizz uses that directory as the cache.
A relative path is an error, `KIZZ_CACHE_DIR must be an absolute path`, and the command exits with 2.
When it is unset or empty, kizz uses `$XDG_CACHE_HOME/kizz`, or else `~/.cache/kizz`.

* `kizz build`, `kizz run`, `kizz why`, `kizz cache clean` and `kizz cache reset` read it,
  and create the directory when it does not exist.
  `kizz cache optimize` reads it too, but does not create a database when the cache is empty.
* `kizz list`, `kizz execute`, `kizz graph` and `kizz image` never use the cache, so they do not read it.
* Builds and runs on one cache do not wait for each other while their tasks run,
  because each holds the cache's lock only to clone the cache and to merge its results back
  ([the clone and the merge](@/reference/command-line.md#the-clone-and-the-merge)).
  So parallel jobs on one host can share one cache.

```sh
KIZZ_CACHE_DIR=/var/tmp/kizz-ci kizz build ci
```

## `XDG_CACHE_HOME`

The base directory for user caches, from the XDG Base Directory Specification.
When `KIZZ_CACHE_DIR` is unset or empty and `XDG_CACHE_HOME` is an absolute path, the cache is `$XDG_CACHE_HOME/kizz`.
An empty or relative value is ignored, as that specification requires, and kizz goes on to `HOME`.
It has no default of its own.

## `HOME`

The home directory of the user.

* The cache: when neither `KIZZ_CACHE_DIR` nor a usable `XDG_CACHE_HOME` gives one, the cache is `$HOME/.cache/kizz`.
  When `HOME` is then unset, empty or relative, the command exits with 2 and the error
  `cannot locate the kizz cache: set KIZZ_CACHE_DIR or XDG_CACHE_HOME to an absolute path, or set HOME to an absolute path`.
* Output: `kizz build`, `kizz run` and `kizz why` show a path under an absolute `HOME` with `~/` in its place.
* Patterns: a pattern of `ignore` or `track` in a `run()` that starts with `~/` starts in an absolute `HOME`.
  Without an absolute `HOME`, such a pattern is an error of that `run()`.

`kizz execute` does not read `HOME` itself; its program gets it with the rest of the environment.

## `PATH`

The directories in which `kizz execute` looks up a program name without `/`, in order.
An empty entry means the current directory, and a relative entry is relative to it.
The first location that holds a regular file with an execute bit is the program,
and every location checked is an observation of the command's first program in the report.
When `PATH` is unset, a name without `/` is not found, and `kizz execute` exits with 127.

`kizz build` and `kizz run` do not use kizz's own `PATH` for commands:
`run()` looks a program up in the `PATH` of the task environment, which a task usually copies with `env.inherit("PATH")`.
They use it to find `git` for remote `load()` or `fetch()` calls with `git+https`, `git`, `git+ssh`, or `git+file` URLs;
builds without those URLs do not need `git`.

```sh
PATH=/usr/bin kizz execute --output=report.txt -- wc -w notes.txt
```

## `NO_COLOR`

Disables ANSI styling on both stdout and stderr whenever `NO_COLOR` is set (even if empty).
It applies only under `--color=auto`, the default: `--color=always` still styles, and `CLICOLOR_FORCE` overrides it.
It leaves the banner and the live status line of `kizz build` on a terminal as they are: they need a terminal, not color.
It is unset by default.

```sh
NO_COLOR=1 kizz build ci
```

## `CLICOLOR`

`CLICOLOR=0` turns color off, as `NO_COLOR` does.
Any other value, and an unset `CLICOLOR`, leave the choice to the other rules.
It applies only under `--color=auto`, and `CLICOLOR_FORCE` overrides it.
It leaves the banner and the live status line as they are.

## `CLICOLOR_FORCE`

Turns color on: when `CLICOLOR_FORCE` is set to anything but `0`, an empty value included, kizz styles both of its output streams,
also when they go to a file or a pipe.
It wins over `NO_COLOR`, `CLICOLOR` and `TERM`.
It applies only under `--color=auto`: `--color=never` turns color off whatever it says.
It styles only: the banner and the live status line still need standard output to be a terminal.
It is unset by default, which is the same as `0`.

```sh
CLICOLOR_FORCE=1 kizz build ci | less -R
```

## `TERM`

The type of the terminal.
Under `--color=auto`, kizz styles its output, when standard output is a terminal, only when `TERM` is set and is not `dumb`,
unless `CLICOLOR_FORCE` turns color on.
It changes nothing else in kizz's own output: a task's commands see it only when the task copies it into the task environment.

Under `--color=auto`, kizz decides once, for standard output, from these four variables, and styles both streams the same:
both are styled when `CLICOLOR_FORCE` is set and not `0`, or when standard output is a terminal, `NO_COLOR` is unset,
`TERM` is set and not `dumb`, and `CLICOLOR` is not `0`.
Standard error is styled only when standard output is, whether or not standard error is a terminal itself.
A value that is not valid UTF-8 counts as unset for each of the four.
The test of each variable belongs to the terminal library that kizz uses, `console`.
`TERM` does not decide the banner or the live status line, which show whenever standard output is a terminal.

## `KIZZ_CACHE_TIMINGS`

Prints cache clone and merge timings on stderr when set to `1` during `kizz build` and `kizz run`.
Any other value (or unset) prints nothing.
It is unset by default, and no other command reads it.

* The clone's line, printed once the run has made its clone of the cache database:
  `kizz cache timings: clone: method <method>, <n> files (<r> reflinked, <h> hard-linked, <c> copied), <time>`.
  The method is the one in force when the copy ended, `reflink`, `hard-link` or `copy`,
  and the time runs from the start of the clone to its completion.
* The merge's line, printed once the run has merged its clone back:
  `kizz cache timings: merge: <n> journal entries, <a> applied, <s> skipped, <d> dropped, <time>; after it <l> L0 tables, <t> tables in all; compacted: no`.
  The time is that of the merge, the sync of the cache database and the deletion of the clone.
  The tables are those of the cache database after the merge and the compaction check, before kizz closes it,
  and L0 is its top level.
  A compaction shows as `compacted: yes, L0 tables <a> → <b>, tables <c> → <d>, <time>`.
  When the clone was not merged, the first part is `not merged`, with the time when the merge was tried;
  tables that cannot be read show as `after it the tables are unknown`, and a compaction check that failed as `compacted: unknown`.

Every time is in milliseconds with three decimals, such as `12.345 ms`.
The lines are meant for measuring a busy cache; their form may change.

```sh
KIZZ_CACHE_TIMINGS=1 kizz build ci
```

## `HTTPS_PROXY`

Proxy for `https` requests (`https://`, `github://`, and `s3://` to an `https` endpoint).
It is an `http://`, `https://` or `socks5://` URL; an `http` or `https` proxy carries the request through a `CONNECT` tunnel.
`https_proxy` wins when both are set.
When neither is set, `ALL_PROXY` applies.
It is unset by default, and then kizz connects directly.
`git` reads its own proxy settings for `git+` URLs.

```sh
HTTPS_PROXY=http://proxy.internal:3128 kizz build ci
```

## `https_proxy`

The lower-case form of `HTTPS_PROXY`, with the same meaning.
When both are set, `https_proxy` wins, as in curl.

## `HTTP_PROXY`

The proxy of plain `http` requests: those of `http://` sources, and those of `s3://` sources to an `http` endpoint.
`http_proxy` wins when both are set.
When neither is set, `ALL_PROXY` applies.
It is unset by default.

## `http_proxy`

The lower-case form of `HTTP_PROXY`, with the same meaning.
When both are set, `http_proxy` wins.

## `ALL_PROXY`

Fallback proxy for any request whose scheme-specific proxy variable is unset.
`all_proxy` wins when both are set.
It is unset by default.

## `all_proxy`

The lower-case form of `ALL_PROXY`, with the same meaning.
When both are set, `all_proxy` wins.

## `NO_PROXY`

The hosts that kizz reaches directly, without a proxy: a list separated by commas or spaces of host names, domains and addresses,
each with an optional port, or `*` for every host.
A domain, written with or without a leading `.` or `*.`, also covers the names under it.
`no_proxy` wins when both are set: its list replaces this one, and the two are not merged.
It is unset by default, so every request goes through a proxy when one is set.
A local S3 endpoint over `http` with keys set belongs here,
because kizz refuses to send a signed request through a proxy over `http`
(see [`AWS_ENDPOINT_URL_S3`](@/reference/environment.md#aws-endpoint-url-s3)).

```sh
NO_PROXY=localhost,127.0.0.1,.internal HTTPS_PROXY=http://proxy.internal:3128 kizz build ci
```

## `no_proxy`

The lower-case form of `NO_PROXY`, with the same meaning.
When both are set, `no_proxy` wins.

## `SSL_CERT_FILE`

A file of trusted certificate authorities, in PEM form, for `https` requests.
When it or `SSL_CERT_DIR` is set, kizz trusts the authorities that they name instead of the system trust store.
It is unset by default, and then kizz uses the system trust store, the distribution's bundle.

```sh
SSL_CERT_FILE=/etc/company/ca.pem kizz build ci
```

## `SSL_CERT_DIR`

Directories of trusted certificate authorities, in PEM files, separated by `:`, for `https` requests, with `SSL_CERT_FILE` or alone.
It is unset by default.

## `GITHUB_TOKEN`

Bearer token sent to the GitHub API for `github://` sources (sent as `Authorization: Bearer` to the API origin only).
It wins over `GH_TOKEN`.
Without either, the requests are anonymous, which works for public repositories within GitHub's lower rate limit;
a refusal for that limit says when it resets and suggests a token.
A token is sent over `https` only: with a token set and `KIZZ_GITHUB_API` an `http` URL,
every `github://` load or fetch fails before any request, with an error that names `KIZZ_GITHUB_API`.

```sh
GITHUB_TOKEN=$(gh auth token) kizz build ci
```

## `GH_TOKEN`

The token of `github://` sources when `GITHUB_TOKEN` is not set, the name that the GitHub command-line tool uses.

## `KIZZ_GITHUB_API`

The URL of the GitHub API, for GitHub Enterprise, in place of `https://api.github.com`, the default.
It is an `https` URL, or an `http` URL used without a token.

```sh
KIZZ_GITHUB_API=https://github.example.com/api/v3 kizz build ci
```

## `AWS_ACCESS_KEY_ID`

Access key used to sign `s3://` requests with AWS Signature Version 4.
Without it, requests are sent anonymously (which works for public buckets).
When set, `AWS_SECRET_ACCESS_KEY` is also required.
Kizz supports static keys only: it does not read `~/.aws` profiles, SSO sessions, instance roles, or assumed roles.

## `AWS_SECRET_ACCESS_KEY`

The secret of `AWS_ACCESS_KEY_ID`, required with it;
an access key without its secret fails every `s3://` load or fetch with an error that names this variable.

## `AWS_SESSION_TOKEN`

The optional session token of temporary keys, sent with signed requests.
It is unset by default.

## `AWS_REGION`

The region of `s3://` requests.
It wins over `AWS_DEFAULT_REGION`; without either, the region is `us-east-1`.

## `AWS_DEFAULT_REGION`

The region of `s3://` requests when `AWS_REGION` is not set.

## `AWS_ENDPOINT_URL_S3`

The URL of the S3 endpoint, in place of the AWS endpoint of the region, for an S3-compatible service;
it wins over `AWS_ENDPOINT_URL`.
A custom endpoint uses path-style addressing, `<endpoint>/<bucket>/<key>`.
Without either variable, kizz uses the AWS endpoint of the region.

How the endpoint's scheme and the keys go together:

* With no key set, an `http` endpoint is used anonymously.
* With keys set and an `https` endpoint, requests are signed.
* With keys set and an `http` endpoint, requests are signed and sent only when the endpoint's address is a loopback,
  private or link-local address: `127.0.0.0/8`, `::1`, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`,
  `169.254.0.0/16` or `fe80::/10`, whether the endpoint is written as an address or reached through a host name.
  An IPv4-mapped IPv6 address counts as its IPv4 address.
  Every other address is refused, carrier-grade NAT `100.64.0.0/10` included.
  For a host name, `localhost` included, every address that it resolves to must be in those ranges,
  and kizz connects only to an address that passed the check.
  Otherwise every `s3://` load or fetch fails before anything is sent,
  with an error that names the endpoint variable and the key's variable and holds no key, token or signature.
* A signed request to an `http` endpoint that a proxy would carry is refused the same way,
  because it would cross the proxy in clear text; the error says to add the endpoint to `no_proxy`.

```sh
AWS_ENDPOINT_URL_S3=http://127.0.0.1:9000 AWS_ACCESS_KEY_ID=minio AWS_SECRET_ACCESS_KEY=minio-secret kizz build ci
```

## `AWS_ENDPOINT_URL`

The URL of the S3 endpoint when `AWS_ENDPOINT_URL_S3` is not set, with the same rules.

## `KIZZ_DNS_SERVERS`

Comma-separated list of extra DNS servers for kizz's own hostname lookups in `kizz build` and `kizz run`
(for [`network`](@/reference/starlark.md#names-in-rules) allow-list rules),
using the same syntax as [`--dns-server`](@/reference/command-line.md#dns-server), such as `doh:1.1.1.1,dot:9.9.9.9,8.8.8.8`.
Unset by default; an empty value adds no servers.

`KIZZ_DNS_SERVERS` and `--dns-server` combine: kizz uses the deduplicated union of both alongside the system resolver
(`/etc/resolv.conf` and `/etc/hosts`).
Neither replaces the other.
An invalid spec (such as `9.9.9.9.9`) or non-UTF-8 value exits with status 2 before anything runs,
even when `--dns-server` is valid.
These servers are used only by kizz's own lookups and are never automatically added to a command's `network` allow-list.
They are allowed DNS servers, though: a command's DNS query to one of them, at port 53, may be forwarded to it,
as [DNS lookups](@/reference/starlark.md#dns-lookups) describes, with no rule.
DNS server settings are not part of step keys, so changing them does not invalidate cached steps.

```sh
KIZZ_DNS_SERVERS=dot:9.9.9.9 kizz build --dns-server=8.8.8.8 ci
```

## `KIZZ_ALLOW_NSS_RESOLVE`

Set to any non-empty value to let the traced commands of `kizz build`,
`kizz run` and `kizz execute` connect to the socket of `systemd-resolved`, `/run/systemd/resolve/io.systemd.Resolve`
(also under `/var/run`).
Unset by default; an empty value counts as unset.

By default kizz refuses such a `connect` softly, in every `network` mode: the command gets `ECONNREFUSED` and goes on,
it is not stopped, and no connection is recorded. glibc's `nss-resolve` then reports itself unavailable,
and glibc falls back to `/etc/hosts` and plain DNS, whose queries kizz intercepts and answers by the command's `network` rules.
With the variable set, those lookups bypass the interception, and only the warm cache covers them:
the addresses of the names of the command's rules, which kizz looked up before the command started, are still allowed.
The variable is not part of any step key, so changing it does not invalidate cached steps.

## `KIZZ_ALLOW_NSCD_SOCKETS`

Set to any non-empty value to let the traced commands of `kizz build`,
`kizz run` and `kizz execute` connect to the sockets of `nscd`, `/run/nscd/socket` and `/var/run/nscd/socket`.
Unset by default; an empty value counts as unset.

By default kizz refuses such a `connect` softly, in every `network` mode: the command gets `ECONNREFUSED` and goes on,
it is not stopped, and no connection is recorded. glibc's `nscd` client then falls back to looking names up itself,
through `/etc/hosts` and plain DNS, whose queries kizz intercepts and answers by the command's `network` rules.
With the variable set, those lookups bypass the interception, and only the warm cache covers them:
the addresses of the names of the command's rules, which kizz looked up before the command started, are still allowed.
The variable is not part of any step key, so changing it does not invalidate cached steps.

## `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS`

For developers: only tests of the tracer read it, never the `kizz` command.
They are the tracer's system-call tests, in `crates/kizz-trace-linux/tests/system_calls.rs`, and the tracer conformance test,
in `crates/kizz/tests/tracer_coverage.rs`.
They check that the tracer sees certain system calls and system-call numbers that the tests make.
Where a seccomp filter installed before kizz's own refuses such a call, the tracer never sees it, and the test fails.
When the variable is `1`, the tests skip the checks of each call that the tracer never saw,
and print a line that starts with `NOTICE:` and names the calls; any other value, or none, keeps the tests strict.
A call that the tracer saw is checked in full either way.

## `KIZZ_TEST_FAIL_THREAD_STARTS`

For developers: a number N that makes the first N attempts to start a thread in the `kizz` process fail with `EAGAIN`,
so that tests can show how kizz waits, tries again, and finally fails with an error instead of a panic.
The waits of the attempts that it fails are recorded instead of spent.
Only builds with debug assertions read it, as the test builds of kizz have, and a release build ignores it.
A value that is not a whole number from 0 to 4294967295 is ignored, and so is the variable when it is unset, the default.

## `KIZZ_TEST_FAULT`

For developers: when it is set, to any value, kizz reads a page of memory that it mapped without access,
right after it installs its handler of stack overflows.
That fault lies outside every stack guard, so the handler hands it on, and kizz dies of `SIGSEGV` without an error of its own.
The end-to-end test of stack overflows sets it to show that kizz never swallows a real crash.
Only builds with debug assertions read it, as the test builds of kizz have, and a release build ignores it.

## `KIZZ_TEST_FAIL_MERGE`

For developers: when it is set, to any value,
the merge of a build's or a run's own clone into the cache stops before it applies its first journal entry,
as a failure that may be temporary would.
The build or the run then prints that its results were not merged into the cache yet, keeps its exit status, and leaves its clone,
which the next build or run recovers.
The end-to-end tests of cache clones set it to show that.
Only builds with debug assertions read it, as the test builds of kizz have, and a release build ignores it.

## `KIZZ_TEST_RESOLV_CONF`

For developers: `PORT:FILE`, which replaces the system resolver configuration of `kizz build`, `kizz run` and `kizz execute`,
so that end-to-end tests can use host names in `network` rules and intercepted DNS without the machine's resolver or port 53.
The system resolver then asks the nameservers of the `resolv.conf` file `FILE` at the port `PORT`, without `/etc/hosts`.
The intercepted DNS of traced commands takes the nameservers of `FILE` as the system's,
and every query that kizz forwards goes to the port `PORT` of its server instead of port 53.
A missing, unreadable, or empty `resolv.conf` leaves a system resolver that fails all lookups.
Only builds with debug assertions read it, as the test builds of kizz have, and a release build ignores it.
A value that is not a whole number from 0 to 65535, a colon and a file is ignored, and so is the variable when it is unset,
the default.

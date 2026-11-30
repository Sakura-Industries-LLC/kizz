+++
title = "Fetching and vendoring"
weight = 8
+++

Kizz can read Starlark modules from other places than the project: a web server, GitHub, a git repository or an S3 bucket.
This page shows how to share build code that way.
The [Starlark reference](@/reference/starlark.md#remote-modules) gives every rule.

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

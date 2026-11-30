+++
title = "Fetching and vendoring"
weight = 8
+++

Kizz can read Starlark modules and single files from other places than the project: a web server, GitHub,
a git repository or an S3 bucket.
This page shows how to share build code that way, and how to bring a file into the project.
The [Starlark reference](@/reference/starlark.md#remote-modules) gives every rule of remote modules,
and [the `fetch()` entry](@/reference/starlark.md#fetch) every rule of fetching a file.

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

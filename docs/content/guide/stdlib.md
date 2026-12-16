+++
title = "The standard library"
weight = 9
+++

Kizz knows nothing about particular services, languages or tools, and has no builtin for any of them.
The kizz repository instead keeps a standard library in its `stdlib/` directory:
Starlark scripts that a project loads like any other module, built only on kizz's generic primitives,
such as [`fetch()`](@/reference/starlark.md#fetch),
[`fs`](@/reference/starlark.md#fs) and the rules of [`network`](@/reference/starlark.md#network).
It starts with helpers for services, under `stdlib/service/`, and is meant to grow, with scripts for languages and other common,
reusable things.
Kizz does not ship the library inside its binary: a project loads each script from a copy or from a URL.

## Loading a script

Load a script in one of two ways:

* A local copy in the project, loaded by its path, which is relative to the file that holds the `load`:

  ```starlark
  load("build/stdlib/service/github.star", "github_meta", "github_rules")
  ```

* A [remote module](@/reference/starlark.md#remote-modules) URL of the kizz repository, pinned to a commit:

  ```starlark
  load("github://Sakura-Industries-LLC/kizz//stdlib/service/github.star?ref=<commit>", "github_meta", "github_rules")
  load("git+https://github.com/Sakura-Industries-LLC/kizz.git//stdlib/service/github.star?ref=<commit>", "github_rules")
  ```

  A full commit ID is recommended: kizz then stores the module once and never checks it again,
  and the script cannot change under the build.

Kizz's own build loads the script by its local path, from `build/common.star`,
as `load("../stdlib/service/github.star", "github_meta", "github_rules")`.

## GitHub: `stdlib/service/github.star`

GitHub serves `github.com` from addresses that rotate, so under a rule that names `github.com`,
a command can try to reach an address that kizz's own lookup did not see, and kizz denies it.
GitHub publishes the blocks of addresses of its services in its Meta API, `https://api.github.com/meta`,
and this script turns them into [CIDR rules](@/reference/starlark.md#allow-lists).

* `META_URL` is `"https://api.github.com/meta"`.
* `github_meta(to, url = META_URL, ttl = 86400, on_failure = "warn", headers = None)` fetches the Meta API with `fetch()` into the
  file `to` and returns its JSON value, read with `fs.read_json()`.
    * `to` is a path in the project that the caller chooses, relative to the task directory; put it in a directory that Git ignores,
      such as `target/`.
      `fetch()` has no form that keeps the content in memory, so the file is written there,
      and the first write gives the build one more pass, as any written file does.
    * `url` names another server, such as a GitHub Enterprise server.
    * `ttl` and `on_failure` are those of [`fetch()`](@/reference/starlark.md#fetch).
      A task program runs on every build, also when every step is cached, so the defaults ask GitHub at most once a day,
      and use the stored copy, with a warning, when GitHub gives no answer; with `ttl = 0`, every build would ask GitHub,
      whose hourly limit for anonymous callers is low.
    * `headers` is passed to `fetch()`, such as an `Authorization` header.
    * Under [`--offline`](@/reference/command-line.md#offline) GitHub is not asked and `ttl` is ignored: the stored copy is used,
      and without one an existing `to` file, with a warning; with neither, the task fails.
    * The fetch is kizz's own network use, which no `network` argument restricts.
* `github_cidrs(meta, keys)` returns the blocks under the given keys of the Meta API, such as `"git"`, `"web"` or `"api"`,
  in order and each once.
  A key that is missing, or that does not hold a list of strings, fails the task and names the key.
* `github_rules(meta, keys, port = 443, protocol = "TCP")` returns the `network` rules of those blocks:
  an IPv4 block as `TCP:140.82.112.0/20:22`, and an IPv6 block in brackets, as `TCP:[2a0a:a440::/29]:22`.
  The blocks pass through unchanged, so a published block with host bits set would be an error of `run()` that names the rule.

An example that allows `git` over SSH to the `git` blocks on port 22, and HTTPS to the `web` blocks on port 443:

```starlark
load("build/stdlib/service/github.star", "github_meta", "github_rules")

env.inherit("PATH", "HOME")
meta = github_meta("target/stdlib/github-meta.json")
github = github_rules(meta, ["git"], port=22) + github_rules(meta, ["web"], port=443)
run("git", "fetch", "origin", network=github, expect=[0])
```

The blocks are read when the task program runs, and a step's `network` list is never part of its key,
so a changed list of blocks runs no cached step again.
A service whose blocks never change needs no script: list its blocks as rules.

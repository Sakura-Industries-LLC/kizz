# The kizz standard library

`stdlib/` holds reusable Starlark scripts for kizz task programs.
Each script is built only on kizz's generic primitives, such as `fetch()`, `fs.read_json()` and `json`,
and on the Starlark language, so that kizz itself stays unaware of services:
kizz has no builtin that knows GitHub or any other service, and knowledge of a service lives here instead.

* `service/` holds scripts for services.
* Scripts for languages and other common reusable things come later, in directories of their own.

## Loading a script

A task program loads a script as it loads any module, and kizz does not embed the scripts in its binary:

* by local path, relative to the file that holds the `load`,
  such as `load("../stdlib/service/github.star", "github_meta", "github_rules")` from a file under `build/`;
* or as a remote module, by URL, from a copy of this repository.

A loaded script is part of the task program's hash, like any module, so a change to it gives the tasks that load it new step keys.

## `service/github.star`

Helpers for the address blocks of GitHub's Meta API, `https://api.github.com/meta`, whose keys, such as `git`, `web` and `api`,
hold lists of CIDR blocks.

```starlark
load("../stdlib/service/github.star", "github_meta", "github_rules")

meta = github_meta("target/github-meta.json")
run("git", "fetch", network=github_rules(meta, ["git"], port=22))
```

### `META_URL`

`"https://api.github.com/meta"`, the default `url` of `github_meta`.

### `github_meta()`

`github_meta(to, url = META_URL, ttl = 86400, on_failure = "warn", headers = None)` fetches the Meta API with `fetch()`
and returns its JSON value, read with `fs.read_json()`.

* `to`: the file that holds the fetched copy, relative to the task directory unless absolute.
  The caller chooses it, in a directory that the project's Git ignores.
  `fetch()` has no in-memory form, so the copy is a file of the project, and its first write gives the build another pass.
* `url`: another server, such as a GitHub Enterprise server.
* `ttl`: as in `fetch()`, the seconds during which a successful check is not repeated.
  A task program runs on every build, also when every command is cached,
  so the default of one day keeps builds from checking GitHub each time; an anonymous caller has a low hourly request limit there.
* `on_failure`: as in `fetch()`.
  The default, `"warn"`, uses the stored copy with a fetch warning when GitHub gives no answer; with no stored copy, the task fails.
* `headers`: as in `fetch()`, such as an `Authorization` header.

A build therefore checks GitHub once, then at most once per `ttl`, and not at all under `--offline` once the cache holds a copy.
A check is one conditional request, answered 304 when the content is unchanged; when the content is new or changed,
a second request downloads it.

### `github_cidrs()`

`github_cidrs(meta, keys)` returns the CIDR blocks under the given keys of `meta`, in order and without duplicates.
A key that is missing, or that does not hold a list of strings, fails the task, and the message names the key.

### `github_rules()`

`github_rules(meta, keys, port = 443, protocol = "TCP")` returns the `network` rules of the blocks that `github_cidrs()` returns:
`TCP:140.82.112.0/20:22` for an IPv4 block and `TCP:[2a0a:a440::/29]:22` for an IPv6 block.
The blocks pass through unchanged, so a published block with host bits set would be an error of the rule that names it.
A changed list of blocks re-runs no cached command, since a step's `network` is not part of its step key.

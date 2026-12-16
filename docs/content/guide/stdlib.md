+++
title = "The standard library"
weight = 9
+++

Kizz knows nothing about particular services, languages or tools, and has no builtin for any of them.
The kizz repository instead keeps a standard library in its `stdlib/` directory:
Starlark scripts that a project loads like any other module, built only on kizz's generic primitives,
such as [`fetch()`](@/reference/starlark.md#fetch),
[`fs`](@/reference/starlark.md#fs) and the rules of [`network`](@/reference/starlark.md#network).
It holds helpers for services, under `stdlib/service/`, and for languages and their tools, under `stdlib/language/`,
and is meant to grow with other common, reusable things.
Kizz does not ship the library inside its binary: a project loads each script from a copy or from a URL.

## Loading a script

Load a script in one of two ways:

* A local copy in the project, loaded by its path, which is relative to the file that holds the `load`:

  ```starlark
  load("build/stdlib/service/github.star", "github_meta", "github_rules")
  ```

* A [remote module](@/reference/starlark.md#remote-modules) URL of the kizz repository, pinned to a release tag or a commit,
  so the project gets a versioned copy.
  The standard library is available from the first kizz release that contains it:
  replace `<tag>` or `<commit>` with such a release tag, or a later commit.

  ```starlark
  load("github://Sakura-Industries-LLC/kizz//stdlib/language/rust.star?ref=<tag>", "crate_version")
  load("github://Sakura-Industries-LLC/kizz//stdlib/service/github.star?ref=<commit>", "github_meta", "github_rules")
  load("git+https://github.com/Sakura-Industries-LLC/kizz.git//stdlib/service/github.star?ref=<commit>", "github_rules")
  ```

  A tag names a release, but a tag can move,
  so kizz checks it again when the remote module's [`ttl`](@/reference/starlark.md#ttl) runs out.
  A full commit ID is immutable: kizz then stores the module once and never checks it again,
  and the script cannot change under the build.

Kizz's own build loads the scripts by their local paths:
`build/common.star` loads `load("../stdlib/service/github.star", "github_meta", "github_network")`,
and the tasks of `kizz.md` load `stdlib/language/rust.star` for every Cargo command and `stdlib/service/github.star`
for the release tasks.

The scripts set no environment: a task chooses the variables that its commands inherit.
A helper that runs a command takes the `network` rules,
`env` and every other option of [`run()`](@/reference/starlark.md#run) from its caller,
and defaults `expect` to `[0]` and `stream` to `True`, which the caller may override;
`cargo_metadata()` and `crate_version()` default `stream` to `False` instead.
Project policy, such as which variables a task inherits, a proxy, or how a tool is installed, stays with the project.

## GitHub: `stdlib/service/github.star`

GitHub serves `github.com` from addresses that rotate, so under a rule that names `github.com`,
a command can try to reach an address that kizz's own lookup did not see, and kizz denies it.
GitHub publishes the blocks of addresses of its services in its Meta API, `https://api.github.com/meta`,
and this script turns them into [CIDR rules](@/reference/starlark.md#allow-lists).

* `META_URL` is `"https://api.github.com/meta"`.
  `SSH_PORTS` is `[22, 443]`, since GitHub also serves SSH on port 443 at `ssh.github.com`,
  which an SSH configuration may select where port 22 is blocked; `HTTPS_PORT` is `443`.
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
* `github_network(meta, ssh = False, https = False)` returns the rules for reaching GitHub over TCP: with `ssh`,
  the `git` blocks on each of `SSH_PORTS`, and with `https`, the `web` blocks on `HTTPS_PORT`.
  It is what most tasks need; `github_rules` is for other keys, ports or protocols.

An example that allows `git` over SSH, on port 22 or 443, to the `git` blocks, and HTTPS to the `web` blocks:

```starlark
load("build/stdlib/service/github.star", "github_meta", "github_network")

env.inherit("PATH", "HOME")
meta = github_meta("target/stdlib/github-meta.json")
run("git", "fetch", "origin", network=github_network(meta, ssh=True, https=True), expect=[0])
```

The blocks are read when the task program runs, and a step's `network` list is never part of its key,
so a changed list of blocks runs no cached step again.
A service whose blocks never change needs no script: list its blocks as rules.

### Release tags

* `github_release(version, meta = None, remote = "origin", prefix = "v", network = None)` tags the committed `HEAD`
  as `prefix + version` and pushes exactly that tag to `remote` with `--no-follow-tags`, and returns the tag.
  It fails when tracked files have changes, or when the local tag names another commit; a tag already on `HEAD` is kept,
  so a rerun from the same commit retries the push.
* `github_unrelease(version, meta = None, remote = "origin", prefix = "v", network = None)` removes that tag from `remote`,
  with `--force-with-lease` on the object that `git ls-remote` saw, and then from the local repository.
  It fails, changing nothing, when the local and remote tags name different objects; a tag that exists nowhere is no error.
* `network` gives the rules of the commands that reach `remote`.
  Without it, `meta` gives `github_network(meta, ssh = True, https = True)`, since the remote may use SSH or HTTPS,
  and with neither the commands get no network, enough for a path or `file://` remote.
* The caller reads `version`, such as with `crate_version()` or `pyproject_version()`; the script knows no build tool.

```starlark
load("build/stdlib/language/rust.star", "crate_version")
load("build/stdlib/service/github.star", "github_meta", "github_release")

env.inherit("PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME", "SSH_AUTH_SOCK")
github_release(crate_version("my-crate"), meta=github_meta("target/stdlib/github-meta.json"))
```

## Rust: `stdlib/language/rust.star`

* `CRATES_IO` is `["index.crates.io", "static.crates.io"]`, the crates.io sparse index and download hosts,
  the `network` rules of a Cargo command that downloads the crates that `CARGO_HOME` lacks.
* `cargo_ignores(target_dir = None, cargo_home = None)` returns the `ignore` patterns of Cargo's mutable bookkeeping
  and compiler intermediates under `target_dir`, by default the task's `CARGO_TARGET_DIR` or `target`,
  and of Cargo's global cache database under `cargo_home`, by default the task's `CARGO_HOME` or `$HOME/.cargo`.
  Final binaries such as `target/release/<name>` stay tracked.
* `cargo(*args, program = "cargo", ignore = [], expect = [0], stream = True, **options)` runs Cargo with `args`,
  ignoring `cargo_ignores()` and `ignore`, and passes every other keyword argument to `run()`.
  The other helpers use it:
    * `cargo_metadata(locked = False, stream = False, **options)` returns the decoded `cargo metadata --no-deps --format-version 1`,
      with `--locked` when asked;
    * `crate_version(package, locked = False, **options)` returns the version of a workspace package, and fails, naming it,
      when the workspace has no such package;
    * `cargo_fmt(check = False, toolchain = None, **options)` runs `cargo [+toolchain] fmt --all [-- --check]`;
    * `cargo_clippy(*args, lints = [], **options)` runs `cargo clippy args [-- lints]`;
    * `cargo_test(*args, **options)`, `cargo_build(*args, **options)`
      and `cargo_doc(*args, **options)` run those subcommands with `args`;
    * `cargo_rustdoc(*args, static_dir = None, index_crate = None, rustdocflags = "-D warnings", env = None, **options)` runs
      `cargo doc args` with `rustdocflags`, unless `None`, as `RUSTDOCFLAGS` over the caller's `env`, and returns Cargo's doc
      directory, `<target_directory>/doc`.
      While `<doc directory>/<index_crate>/index.html` is missing, it runs the command with `always = True`; with `static_dir`,
      it makes that path a symbolic link to the doc directory, replacing it only when it points elsewhere;
    * `cargo_deny(program, *checks, **options)` runs `program check checks`,
      where the caller resolves the cargo-deny executable `program`.

## Python: `stdlib/language/python.star`

* `PYTHON_IGNORES` leaves Python's bytecode caches out of the dependencies.
* `uv_run(script, *args, ignore = [], expect = [0], stream = True, **options)` runs
  `uv run --no-project --no-python-downloads --no-cache script args`, ignoring `PYTHON_IGNORES` and `ignore`.
* `pyproject_version(path = "pyproject.toml", python = "python3", ignore = [], expect = [0], **options)` returns `[project].version`
  of a pyproject file, read with the `tomllib` of `python` (3.11 or later); a file without one fails the task and names it.
  It adds exit code 3, its "no version" code, to `expect` unless `expect` is `None`.

## License

The rest of kizz is AGPL-3.0-only, but every file under `stdlib/` is licensed under Apache-2.0, as `stdlib/LICENSE` states,
so a project can load the scripts or copy them without AGPL obligations.

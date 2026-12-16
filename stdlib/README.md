# The kizz standard library

`stdlib/` holds reusable Starlark scripts for kizz task programs.
Each script is built only on kizz's generic primitives, such as `fetch()`, `fs.read_json()` and `json`,
and on the Starlark language, so that kizz itself stays unaware of services:
kizz has no builtin that knows GitHub or any other service, and knowledge of a service lives here instead.

* `service/` holds scripts for services, such as `service/github.star`.
* `language/` holds scripts for languages and their tools, such as `language/rust.star` and `language/python.star`.

## Loading a script

A task program loads a script as it loads any module, and kizz does not embed the scripts in its binary:

* by local path, relative to the file that holds the `load`,
  such as `load("../stdlib/service/github.star", "github_meta", "github_rules")` from a file under `build/`;
* or as a remote module, by URL, from a copy of this repository.

A project outside this repository loads a versioned copy, pinned by `ref` to a release tag or to a full commit.
The standard library is available from the first kizz release that contains it;
replace `<tag>` or `<commit>` with such a release tag, or a later commit:

```starlark
load("github://Sakura-Industries-LLC/kizz//stdlib/language/rust.star?ref=<tag>", "crate_version")
load("github://Sakura-Industries-LLC/kizz//stdlib/service/github.star?ref=<commit>", "github_release")
```

A tag is a name that can move, so kizz checks it again under the `ttl` of remote modules; a full commit ID never changes,
so kizz stores the module once and never checks it again.

A loaded script is part of the task program's hash, like any module, so a change to it gives the tasks that load it new step keys.

The scripts set no environment: the task chooses the variables its commands inherit, with `env.inherit()` or `env.set()`.
A helper that runs a command takes the `network` rules, `env` and every other option of `run()` from its caller;
every such helper defaults `expect` to `[0]` and `stream` to `True` unless its description says otherwise,
and the caller may override both.

## `service/github.star`

Helpers for the address blocks of GitHub's Meta API, `https://api.github.com/meta`, whose keys, such as `git`, `web` and `api`,
hold lists of CIDR blocks.

```starlark
load("../stdlib/service/github.star", "github_meta", "github_network")

meta = github_meta("target/github-meta.json")
run("git", "fetch", network=github_network(meta, ssh=True))
```

### `META_URL`, `SSH_PORTS`, `HTTPS_PORT`

`META_URL` is `"https://api.github.com/meta"`, the default `url` of `github_meta`.
`SSH_PORTS` is `[22, 443]`: GitHub serves SSH on port 22, and on port 443 at `ssh.github.com`,
which an SSH configuration may select where port 22 is blocked.
`HTTPS_PORT` is `443`.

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

### `github_network()`

`github_network(meta, ssh = False, https = False)` returns the `network` rules for reaching GitHub over TCP: with `ssh`,
the `git` blocks on each of `SSH_PORTS`, and with `https`, the `web` blocks on `HTTPS_PORT`.
No rule names `github.com`, whose addresses rotate.
With neither, it returns no rules.

### `github_release()`

`github_release(version, meta = None, remote = "origin", prefix = "v", network = None)` tags the committed `HEAD`
as `prefix + version`, pushes exactly `refs/tags/<tag>` to `remote` with `--no-follow-tags`, and returns the tag.

* It fails when `git status --porcelain --untracked-files=no` shows changes, naming the tag.
* It creates the lightweight tag on `HEAD` when it is missing, keeps it when it already names `HEAD`,
  and fails when it names another commit, so a rerun from the same commit retries the push.
* `network`: the rules of the push.
  By default, `github_network(meta, ssh = True, https = True)` when `meta` is given, since `remote` may be an SSH or an HTTPS URL,
  and no network otherwise, which suffices for a path or `file://` remote.
* `version` is a string the caller reads, such as with `crate_version()` or `pyproject_version()`:
  the script knows nothing of Cargo or Python.

### `github_unrelease()`

`github_unrelease(version, meta = None, remote = "origin", prefix = "v", network = None)` removes the same tag from `remote`
and from the local repository, and returns the tag.

* It asks `git ls-remote --refs --exit-code` for the tag; when the remote has it and a local tag names another object,
  it fails and changes nothing.
* It deletes the remote tag with `--force-with-lease=<ref>:<object>`, then the local one with `git update-ref -d`.
* A tag that exists in neither place is no error.
* `meta` and `network` are as in `github_release()`, for `ls-remote` and the push.

## `language/rust.star`

Helpers for Cargo projects.
Every helper that runs Cargo passes `ignore = cargo_ignores()` plus the caller's `ignore`; the caller gives the arguments,
the environment and the `network` rules, such as `CRATES_IO` for commands that download crates.

```starlark
load("../stdlib/language/rust.star", "CRATES_IO", "cargo_clippy", "crate_version")

env.inherit("PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME")
cargo_clippy("--workspace", "--all-targets", lints=["-D", "warnings"], network=CRATES_IO)
print(crate_version("my-crate"))
```

* `CRATES_IO` is `["index.crates.io", "static.crates.io"]`, the sparse index and download hosts of crates.io,
  for a project whose Cargo configuration replaces no crates.io source.
* `cargo_ignores(target_dir = None, cargo_home = None)` returns the patterns of Cargo's mutable bookkeeping
  and intermediates under `target_dir` (default: the task's `CARGO_TARGET_DIR`, else `target`), for every profile and target triple:
  compiler probe caches, lock markers, `deps/`, `.fingerprint/`, `incremental/`, build-script bookkeeping and `out/` directories,
  and every `*.rlib`, `*.rmeta` and `*.d` file; and Cargo's global cache database under `cargo_home`
  (default: the task's `CARGO_HOME`, else `$HOME/.cargo`).
  Final binaries stay tracked.
* `cargo(*args, program = "cargo", ignore = [], expect = [0], stream = True, **options)` runs `program` with `args`,
  and every other keyword argument goes to `run()`; it returns the result.
  The helpers below are built on it.
* `cargo_metadata(locked = False, stream = False, **options)` returns the decoded output of
  `cargo metadata --no-deps --format-version 1`, with `--locked` when asked; it does not stream unless `stream = True`, and needs no
  network.
* `crate_version(package, locked = False, **options)` returns the version of the workspace package `package` from
  `cargo_metadata()`; a workspace without it fails the task and names the package.
* `cargo_fmt(check = False, toolchain = None, **options)` runs `cargo [+toolchain] fmt --all`, with `-- --check` when `check`.
* `cargo_clippy(*args, lints = [], **options)` runs `cargo clippy` with `args`, then `--` and `lints` when there are any.
* `cargo_test(*args, **options)`, `cargo_build(*args, **options)` and `cargo_doc(*args, **options)` run `cargo test`,
  `cargo build` and `cargo doc` with `args`; rustdoc flags go in `env = {"RUSTDOCFLAGS": ...}`.
* `cargo_rustdoc(*args, static_dir = None, index_crate = None, rustdocflags = "-D warnings", env = None, **options)` runs
  `cargo doc` with `args` and returns Cargo's doc directory, the `target_directory` of `cargo_metadata()` followed by `/doc`.
    * `rustdocflags`, unless `None`, is set as `RUSTDOCFLAGS` over the caller's `env`.
    * `index_crate`: a crate whose `<doc directory>/<index_crate>/index.html` must exist; while it is missing,
      the command runs with `always = True`, so a cached step cannot leave the documentation absent.
      Otherwise the caller's `always` applies.
    * `static_dir`: a path, such as a static directory of a site generator, that becomes a symbolic link to the doc directory;
      the link is replaced only when it points elsewhere.
      With `None`, no link is made.
* `cargo_deny(program, *checks, **options)` runs `program check` with `checks`, such as `"bans"` or `"advisories"`.
  The caller resolves the cargo-deny executable `program` as its tooling dictates, such as through mise.

## `language/python.star`

* `PYTHON_IGNORES` leaves out Python's bytecode caches: every `__pycache__` directory and its content,
  and the entry lists of the package directories under `lib/python<version>`, where a `__pycache__` appears and disappears.
  The modules themselves stay inputs.
* `uv_run(script, *args, ignore = [], expect = [0], stream = True, **options)` runs
  `uv run --no-project --no-python-downloads --no-cache script args`, ignoring `PYTHON_IGNORES` and `ignore`; every other keyword
  argument goes to `run()`, whose result it returns.
* `pyproject_version(path = "pyproject.toml", python = "python3", ignore = [], expect = [0], **options)` returns `[project].version`
  of the pyproject file `path`, read by the `tomllib` of `python`, Python 3.11 or later, run in isolated mode (`-I`).
  A file without a string version fails the task and names the file.
  The helper adds exit code 3, its "no version" code, to `expect` unless `expect` is `None`.
  `python` may be any program that accepts Python's arguments; the task's `PATH` finds a bare name.

## License

Unlike the rest of kizz, which is AGPL-3.0-only, every file under `stdlib/` is licensed under Apache-2.0; see [LICENSE](LICENSE).
Projects can load the scripts or copy them into their own repositories without taking on AGPL obligations.

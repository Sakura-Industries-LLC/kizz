+++
title = "Recommended usage"
weight = 5
+++

Practical patterns for structuring `kizz.md` files, carving out tool caches, troubleshooting re-runs,
and running kizz in CI or with AI agents.

## Use a small set of documented build tags

Give your project a handful of predictable tags and document each with `## Tag: <name>` so both teammates
and AI agents can run `kizz build <tag> --help`:

* `fix` — automated formatters and safe autofixes.
* `ci` — everything continuous integration verifies.
* `test` — test suites.
* `docs` — documentation builds.

Combine tags with spaces: `kizz build fix ci` runs shared tasks in fix mode
(via `"fix" in task.selected`) and runs the rest of `ci`.

## Carve out tool caches with `ignore=[]`

Because kizz is a **positive-space** build tool,
it traces everything a compiler or package manager touches—including internal incremental caches that tools rewrite on every run.
Put shared ignore lists in a `build/common.star` module:

```starlark
# build/common.star
CARGO_IGNORES = [
    "target/**/deps/**",
    "target/**/.fingerprint/**",
    "target/**/incremental/**",
    "target/**/build/**",
    "target/**/*.d",
    "target/**/*.rlib",
    "target/**/*.rmeta",
    "~/.cargo/.global-cache",
]

GO_IGNORES = ["~/.cache/go-build/**"]
NODE_IGNORES = ["~/.npm/_cacache/**"]
PYTHON_IGNORES = ["**/__pycache__/**", ".ruff_cache/**"]
```

Only ignore disposable caches that the tool can regenerate on its own—never ignore source files, manifests, or lockfiles.

## Inherit only the environment variables you need

Every command's environment is part of its cache key.
Avoid copying the entire shell environment (variables like `TERM_SESSION_ID` or `SHLVL` will bust the cache across terminals):

```starlark
env.inherit("PATH", "HOME")
env.load_file(".env", defaults={"RUST_LOG": "info"}, required=False)
```

## Allow the network only where it is needed

Kizz denies every traced command IPv4 and IPv6 network access by default, and a denied call stops the build.
Give `network` only to the commands that need the network,
and prefer an [allow-list](@/reference/starlark.md#allow-lists) of exactly the destinations they reach to `network=True`,
which allows any traffic.
Keep the lists in a shared module, as kizz's own build does in `build/common.star`:

```starlark
# build/common.star
load("../stdlib/service/github.star", "github_meta", "github_rules")

# Cargo's sparse index and crate downloads.
CRATES_IO = ["index.crates.io", "static.crates.io"]


def github(ssh=False, https=False):
    """Rules for GitHub's published address blocks: `git` on port 22, `web` on port 443."""
    meta = github_meta("target/stdlib/github-meta.json")
    rules = []
    if ssh:
        rules.extend(github_rules(meta, ["git"], port=22))
    if https:
        rules.extend(github_rules(meta, ["web"], port=443))
    return rules
```

```starlark
# a task of kizz.md
load("build/common.star", "CRATES_IO", "github")

env.inherit("PATH", "HOME")
run("cargo", "fetch", "--locked", network=CRATES_IO, expect=[0])
run("git", "push", "origin", "main", network=github(ssh=True), expect=[0])
```

* Name hosts whose addresses are stable, such as `index.crates.io`; kizz looks them up itself before the command starts.
* For a service whose addresses rotate, such as `github.com`, use the blocks that it publishes:
  the [standard library](@/guide/stdlib.md) reads GitHub's, and a service with fixed blocks just lists them.
* A command behind a proxy connects to the proxy: add a rule for it, such as `TCP:proxy.example:3128`.
* Enforcement is by address, protocol and port, so a host behind a shared CDN shares its allowance with its neighbors.

## Check every command's exit status

Always pass `expect=[0]` (or explicitly inspect `result.rc`).
In CI, pass `--fail-unchecked` so any command that silently exited non-zero fails the build:

```sh
kizz build --fail-unchecked --no-save-preload ci
```

## Troubleshooting: why did my task re-run?

When a cached task runs unexpectedly, follow this short loop:

1. Run `kizz why <name>` to see the exact paths and access kinds that changed.
2. Check the access kind:
    * `read` / `exec`: real content changed.
      If it's a tool's own cache or lockfile that changes every run, add it to `ignore=[...]`.
    * `probe`: the tool only ran `stat()` on a path (for example, a container marker or temp directory) and its mtime/inode changed.
      Ignore it if the tool does not depend on that metadata.
    * `missing`: a path the command previously looked for appeared.
    * `env changed` / `args changed`: run `kizz why -v <name>` to see the exact values.
3. For unfamiliar tools, run `kizz execute --compact --output=deps.txt -- <command>` first to inspect everything the tool touches
   before writing a task.

## Working with AI agents

Kizz is designed to give agents fast, complete feedback without flooding their context window:

* `kizz list`, `kizz run <name> --help`, and `kizz build <tag> --help` expose exact task and tag documentation without guessing.
* Successful builds print only a few lines; failures print the last 40 lines of output plus a `kizz why <name>` pointer.
* `kizz build --json` emits structured JSON Lines with a `summary` record last.
* `print(..., debug=True)` writes directly to stderr without polluting stdout or JSON records.

## How kizz compares to other tools

| Tool | Dependency model | Task format | Best fit |
| --- | --- | --- | --- |
| **kizz** | **Positive space** (traced via `ptrace`/seccomp; carve out `ignore=[]`) | Starlark in `kizz.md` | Fast, zero-maintenance local & CI Linux builds |
| **Make** | Negative space (manual file prerequisites + mtime) | `Makefile` | Ubiquitous simple rules, no tracing |
| **Just** | None (command runner, no caching) | `Justfile` | Project task shortcuts without incremental builds |
| **Bazel / Buck2** | Negative space (hermetic, explicit `BUILD` graphs) | Starlark `BUILD` files | Large polyglot monorepos needing remote execution |

## Other good habits

* **Use `cache=never` + `runnable` (no `tags=`)** for side-effecting tasks like deployments or releases
  so `kizz build` never triggers them by accident.
* **Use `untraced=True`** for test suites that themselves use `ptrace` (Linux allows only one ptrace tracer per process).
* **Use `timestamps=True`** for archive tools (`tar`, `zip`) that embed file mtimes in their output.
* **Pin remote fetches** with a full commit SHA (`ref=<sha>`) or `sha256="..."`, keep mirrors in `.gitignore`,
  and put `vendor=True` fetches in a `runnable` task without `tags=`.
* **Commit `.kizz.json`** for the directory where CI runs, and pass `--no-save-preload` in CI so builds never dirty the checkout.
* **Parallel CI jobs on one host** can share one cache:
  each build works on its own clone of it and holds the cache lock only for moments, so the jobs do not wait for each other
  ([the clone and the merge](@/reference/command-line.md#the-clone-and-the-merge)).
  Give each job its own worktree, though: two builds in one worktree at the same time overwrite each other's files.

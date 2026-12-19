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
For Rust and Python projects, the [Standard library appendix](@/stdlib/_index.md) already ships maintained ignore lists
(`cargo_ignores()` in [`stdlib/language/rust.star`](@/stdlib/language-rust.md) and `PYTHON_IGNORES` in
[`stdlib/language/python.star`](@/stdlib/language-python.md)).

## Inherit only the environment variables you need

Every command's environment is part of its cache key.
Avoid copying the entire shell environment (variables like `TERM_SESSION_ID` or `SHLVL` will bust the cache across terminals):

```starlark
env.inherit("PATH", "HOME")
env.load_file(".env", defaults={"RUST_LOG": "info"}, required=False)
```

## Allow the network only where it is needed

Kizz denies IPv4 and IPv6 network access to every traced command by default, and a denied call fails the build.
Pass `network` only to commands that actually need network access,
and prefer a tight [allow-list](@/reference/starlark.md#allow-lists) over `network=True`.

<!-- rumdl-disable-next-line MD057 -->
![Diagram showing kizz intercepting port-53 DNS calls to a per-command loopback endpoint, soft-refusing port 853 and Unix sockets that sockets does not allow, and enforcing the live allow-list on all other IPv4 and IPv6 traffic](../../diagrams/dns-interception.png)

Keep reusable lists in shared modules, as kizz's own build does:
[`stdlib/language/rust.star`](@/stdlib/language-rust.md) defines `CRATES_IO`,
and `build/common.star` defines hostname rules for GitHub:

```starlark
# build/common.star
def github(ssh=False, https=False):
    """Hostname rules for GitHub over HTTPS and/or SSH."""
    rules = []
    if https:
        rules += ["github.com", "api.github.com"]
    if ssh:
        rules += ["TCP:github.com:22", "TCP:ssh.github.com:443"]
    return rules
```

```starlark
# a task in kizz.md
load("build/common.star", "github")
load("stdlib/language/rust.star", "CRATES_IO", "crate_version")
load("stdlib/os/linux.star", "ssh_agent_sockets")
load("stdlib/service/github.star", "github_release")

env.inherit("PATH", "HOME", "SSH_AUTH_SOCK")
run("cargo", "fetch", "--locked", network=CRATES_IO, expect=[0])
github_release(crate_version("kizz"), network=github(ssh=True), sockets=ssh_agent_sockets())
```

* Use hostnames (such as `index.crates.io` or `github.com`):
  kizz resolves them before starting the command and intercepts the command's own plain-DNS lookups so rotating CDN
  or GitHub IPs stay aligned with the allow-list.
* For tools that use DNS over HTTPS exclusively
  (bypassing port-53 interception),
  allow the service's published CIDR blocks instead—[`stdlib/service/github.star`](@/stdlib/service-github.md) fetches GitHub's
  ranges automatically, and services with static ranges can be listed directly.
* Commands behind an HTTP or SOCKS proxy connect to the proxy itself, so include a rule for it (such as `TCP:proxy.example:3128`).
* Rules are enforced by IP address, protocol, and port,
  so allowing a host behind a shared CDN also permits other hosts sharing those IP addresses.

## Check every command's exit status

Always pass `expect=[0]` (or explicitly inspect `result.rc`).
In CI, pass `--fail-unchecked` so any command that silently exited non-zero fails the build:

```sh
kizz build --fail-unchecked --no-save-preload ci
```

## Prefer steps to inline shell scripts

Run each tool as its own `run()` step, and chain the steps through files under `tmp/` or through `stdin=`,
instead of a pipe or a script in `sh -c "..."`:

* Each step is cached on its own, and its outputs are restored on a hit, so a change reruns only the steps it affects.
* [`kizz why`](@/reference/command-line.md#kizz-why) explains each step: the command that changed, not one long script.
* [`fetch()`](@/reference/starlark.md#fetch) downloads with a checked copy kept in the cache, instead of `curl | sh`.
* [`network`](@/reference/starlark.md#network) and [`sockets`](@/reference/starlark.md#sockets) lists belong to one step,
  so only the command that needs a host or a socket gets it.
* Starlark carries the logic: conditions, loops and values are part of the task program, not of a shell string.

```starlark
listed = run("git", "ls-files", "*.md", expect=[0])
fs.write("tmp/markdown.txt", listed.stdout)
run("xargs", "rumdl", "check", stdin=fs.file("tmp/markdown.txt"), expect=[0])
```

The common uses of `sh -c`, and what to write instead:

* **Pipes** (`a | b`): pass the output of one step as the [`stdin`](@/reference/starlark.md#stdin) of the next:
  `run("b", stdin=run("a", expect=[0]).stdout, expect=[0])`,
  with [`stdout_bytes`](@/reference/starlark.md#stdout-bytes) for binary output, or `stdin=fs.file("tmp/a.out")` for a file.
* **Redirection** (`a > out`): [`fs.write("tmp/a.txt", result.stdout)`](@/reference/starlark.md#fs-write),
  or the tool's own output option, such as `run("cc", "-o", "tmp/a.out", "a.c", expect=[0])`.
* **`&&` chains**: consecutive steps, each with `expect=[0]`, so the first failure stops the task.
* **Conditionals** (`if`, `||`): Starlark `if`,
  on [`result.rc`](@/reference/starlark.md#rc) or [`fs.exists()`](@/reference/starlark.md#fs-exists):
  `if run("git", "diff", "--quiet", expect=[0, 1]).rc == 1:`.
* **Loops** (`for f in ...`): a Starlark `for` loop with one `run()` for each item.
* **`cd`**: [`cwd="web"`](@/reference/starlark.md#cwd).
* **Environment variables** (`VAR=value cmd`, `export`): [`env={"VAR": "value"}`](@/reference/starlark.md#env) for one step,
  or [`env.set()`](@/reference/starlark.md#env-set) for the rest of the task.
* **Globbing** (`*.txt`): [`fs.glob("docs/**/*.md")`](@/reference/starlark.md#fs-glob), passed as a list of arguments.
* **Downloads** (`curl`, `wget`): `fetch(url, "tmp/tool.tar.gz", sha256="...")`.

An inline shell is still right when the shell is the subject, such as a test of how a shell script behaves,
or when the plain steps would be clearly worse, such as a tool that only reads its configuration from a shell function.
Such a `run()` must then say why, in [`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason),
at least 20 characters long; without it, a shell with an inline script fails the task:

```starlark
run(
    "bash",
    "-c",
    "source tests/env.sh && check_env",
    inline_shell_reason="the test checks what env.sh defines in a bash session",
    expect=[0],
)
```

`kizz why --inline-shell-reasons` lists every reason given, for review
([the listing](@/reference/command-line.md#inline-shell-reasons)).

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
* A `run()` of a shell with an inline script fails unless it gives `inline_shell_reason`;
  [prefer steps to inline shell scripts](#prefer-steps-to-inline-shell-scripts).
* [`kizz skill`](@/reference/command-line.md#kizz-skill) prints a guide for agents, the [agent skill](@/skill/_index.md),
  and `kizz skill --install <dir>` installs a stub of it into the agent's skills directory, such as `.agents/skills`.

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
* **Prefer several small tasks to one large one**:
  kizz [learns the order](@/guide/kizz-md.md#execution-order-passes-and-failure-handling) between tasks from what each reads of what
  another wrote, and [parallel builds](@/guide/planned.md#kizz-build-parallel), which are planned, will run independent tasks at
  once, while the `run()` calls of one task always run in order.
  Split a target into several tasks unless its steps must stay in sequence.
* **Put each `kizz.md` close to what it builds**, one for each directory or component, instead of one master file:
  kizz [discovers](@/guide/kizz-md.md#discovery) every `kizz.md` in the current directory and below,
  and a build started in a directory builds only that tree.
* **Use the [standard library](@/stdlib/_index.md)** where it covers the job, not only for its ignore and network lists:
  `load()` its modules by path or as a [remote module](@/reference/starlark.md#remote-modules) pinned with `?ref=`.
* **Share the logic of common tasks** as Starlark functions in a module that the tasks [`load()`](@/reference/starlark.md#load),
  such as `build/common.star`, instead of repeating it in each task.

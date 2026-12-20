+++
title = "The standard library"
weight = 9
+++

Kizz stays intentionally unaware of specific services, languages, and build tools: it has no built-ins for GitHub, Cargo, or Python.
Instead, the kizz repository ships a reusable Starlark standard library in `stdlib/`, built purely on kizz's generic primitives
([`fetch()`](@/reference/starlark.md#fetch), [`fs`](@/reference/starlark.md#fs), [`run()`](@/reference/starlark.md#run),
and [`network`](@/reference/starlark.md#network) allow-lists).

Kizz does not embed these scripts in its binary.
Projects load them like any other Starlark module—either from a local copy or via a pinned remote URL.

For the full list of modules, constants, and function signatures
(generated directly from the `.star` files), see the [Standard library appendix](@/stdlib/_index.md).

## Layout

* `stdlib/service/` — helpers for external services, such as [GitHub](@/stdlib/service-github.md).
* `stdlib/language/` — helpers for languages and toolchains,
  such as [Rust](@/stdlib/language-rust.md) and [Python](@/stdlib/language-python.md).
* `stdlib/os/` — helpers for operating systems, such as [Linux](@/stdlib/os-linux.md).
* `stdlib/tool/` — helpers for general-purpose tools, such as [mise](@/stdlib/tool-mise.md), [containers](@/stdlib/tool-container.md),
  and [kizz itself](@/stdlib/tool-kizz.md).

## Loading a script

Load a standard library module in one of two ways:

* **Local path**, relative to the file containing the `load()` statement:

  ```starlark
  load("build/stdlib/service/github.star", "github_meta", "github_rules")
  ```

* **Remote module URL**, pinned to a kizz release tag or full commit SHA
  (see [Remote modules](@/reference/starlark.md#remote-modules)):

  ```starlark
  load("github://Sakura-Industries-LLC/kizz//stdlib/language/rust.star?ref=<tag>", "crate_version")
  load("github://Sakura-Industries-LLC/kizz//stdlib/service/github.star?ref=<commit>", "github_meta", "github_rules")
  load("git+https://github.com/Sakura-Industries-LLC/kizz.git//stdlib/service/github.star?ref=<commit>", "github_rules")
  ```

  Replace `<tag>` or `<commit>` with a kizz release tag (or commit SHA) that includes `stdlib/`.
  Because a Git tag can move, kizz re-checks tagged URLs when their [`ttl`](@/reference/starlark.md#ttl) expires.
  A full commit SHA is immutable, so kizz caches it once and never re-fetches it.

Kizz's own build loads the scripts locally: `kizz.md` loads `stdlib/language/rust.star` for Cargo tasks,
`build/docs.star` loads `stdlib/language/python.star` for Python ignore patterns,
and `kizz.md` loads `stdlib/service/github.star` for release tags.

## Design conventions

* **No hidden environment changes**: stdlib helpers never modify the task environment.
  Your task decides which variables to inherit or set with `env.inherit()` and `env.set()`.
* **Full `run()` pass-through**: every helper that runs a command accepts `network`, `env`, `ignore`,
  and every other keyword option of [`run()`](@/reference/starlark.md#run).
  Command helpers default to `expect=[0]` and `stream=True`
  (except `cargo_metadata()` and `crate_version()`, which default to `stream=False`), and callers can override both.
* **Project policy stays in your repo**: proxy handling, `.env` overrides, and tool resolution
  (such as `mise`) live in your own `build/` modules rather than in `stdlib/`.

## Examples

### GitHub network allow-lists and releases

Because kizz intercepts plain DNS lookups and answers them from its own cache,
hostname rules like `"github.com"` work reliably for most tools even as GitHub's IP addresses rotate.
For tools that use DNS over HTTPS exclusively
(bypassing port-53 interception),
[`stdlib/service/github.star`](@/stdlib/service-github.md) fetches GitHub's published CIDR blocks from the Meta API
(cached locally with a 24-hour TTL) and converts them into `network` rules:

```starlark
load("github://Sakura-Industries-LLC/kizz//stdlib/service/github.star?ref=<tag>", "github_meta", "github_network")

env.inherit("PATH", "HOME")
meta = github_meta("target/stdlib/github-meta.json")
run("git", "fetch", "origin", network=github_network(meta, ssh=True, https=True), expect=[0])
```

Combine [`crate_version()`](@/stdlib/language-rust.md#crate-version)
(or [`pyproject_version()`](@/stdlib/language-python.md#pyproject-version))
with [`github_release()`](@/stdlib/service-github.md#github-release) to tag and push a release.
Pass [`ssh_agent_sockets()`](@/stdlib/os-linux.md#ssh-agent-sockets) as `sockets` so that the push can reach an SSH agent:

```starlark
load("github://Sakura-Industries-LLC/kizz//stdlib/language/rust.star?ref=<tag>", "crate_version")
load("github://Sakura-Industries-LLC/kizz//stdlib/os/linux.star?ref=<tag>", "ssh_agent_sockets")
load("github://Sakura-Industries-LLC/kizz//stdlib/service/github.star?ref=<tag>", "github_meta", "github_release")

env.inherit("PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME", "SSH_AUTH_SOCK")
github_release(
    crate_version("my-crate"),
    meta=github_meta("target/stdlib/github-meta.json"),
    sockets=ssh_agent_sockets(),
)
```

### Cargo and Python helpers

[`stdlib/language/rust.star`](@/stdlib/language-rust.md) wraps Cargo subcommands with `cargo_ignores()` so compiler intermediates
and lock files do not cause spurious rebuilds while final binaries remain tracked:

```starlark
load("github://Sakura-Industries-LLC/kizz//stdlib/language/rust.star?ref=<tag>", "CRATES_IO", "cargo_clippy")

env.inherit("PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME")
cargo_clippy("--workspace", "--all-targets", lints=["-D", "warnings"], network=CRATES_IO)
```

[`stdlib/language/python.star`](@/stdlib/language-python.md) provides `PYTHON_IGNORES` for `__pycache__` noise,
`python_run()` for scripts on the installed interpreter, `uv_run()` for isolated script execution,
and `pyproject_version()` for reading `[project].version`.
[`stdlib/language/typst.star`](@/stdlib/language-typst.md) compiles Typst documents with `typst_compile()`,
leaving Typst's package cache out of the step's record.

### Tool pins, containers and nested builds

[`stdlib/tool/mise.star`](@/stdlib/tool-mise.md) checks, or with `fix=True` updates, the `[tools]` pins of `mise.toml`
against a reference file, such as the one a development image ships:

```starlark
load("github://Sakura-Industries-LLC/kizz//stdlib/tool/mise.star?ref=<tag>", "mise_pins")

env.inherit("PATH")
if fs.exists("/toolchain/mise.toml"):
    mise_pins("/toolchain/mise.toml", fix="fix" in task.selected)
```

[`stdlib/tool/kizz.star`](@/stdlib/tool-kizz.md) runs a nested kizz with its own cache (`nested_kizz()`),
or runs kizz in a container on the mounted project (`container_kizz()`),
built on `container_run()` from [`stdlib/tool/container.star`](@/stdlib/tool-container.md).

### Unix socket patterns

[`stdlib/os/linux.star`](@/stdlib/os-linux.md) returns ready-made [`sockets`](@/reference/starlark.md#sockets) patterns:
`ssh_agent_sockets()` for an SSH agent, and `resolver_sockets()` for the sockets of `systemd-resolved` and `nscd`.
Allowing the resolver sockets lets lookups bypass kizz's DNS interception (see [DNS lookups](@/reference/starlark.md#dns-lookups)).
For example, to push over SSH with the caller's agent:

```starlark
load("github://Sakura-Industries-LLC/kizz//stdlib/os/linux.star?ref=<tag>", "ssh_agent_sockets")

env.inherit("PATH", "HOME", "SSH_AUTH_SOCK")
run("git", "push", "origin", "main", network=True, sockets=ssh_agent_sockets(), expect=[0])
```

## License

While the rest of kizz is licensed under AGPL-3.0-only, every file under `stdlib/` is licensed under **Apache-2.0**
(see `stdlib/LICENSE`).
You can load or copy these scripts into your own repository without taking on AGPL obligations.

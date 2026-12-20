# The kizz standard library

`stdlib/` contains reusable Starlark modules for kizz task programs.
Each module is built purely on kizz's generic primitives
(`fetch()`, `fs`, `json`, and `run()`),
keeping kizz itself free of built-in knowledge of specific services, languages, or build tools.

* `service/` — helpers for external services (for example, `service/github.star`).
* `language/` — helpers for languages and toolchains (for example, `language/rust.star` and `language/python.star`).
* `os/` — helpers for operating systems (for example, `os/linux.star`).
* `tool/` — helpers for general-purpose tools (for example, `tool/mise.star` and `tool/kizz.star`).

## Loading a module

Kizz does not embed `stdlib/` in its binary.
Load modules the same way as any other Starlark file:

* **Locally**, by path relative to the file containing `load()`,
  such as `load("../stdlib/service/github.star", "github_meta", "github_network")` from `build/`.
* **Remotely**, by pinned URL from this repository (replace `<tag>` or `<commit>` with a release tag or full commit SHA):

```starlark
load("github://Sakura-Industries-LLC/kizz//stdlib/language/rust.star?ref=<tag>", "crate_version")
load("github://Sakura-Industries-LLC/kizz//stdlib/service/github.star?ref=<commit>", "github_release")
```

Tagged URLs are re-checked when their remote-module `ttl` expires; full commit SHAs are immutable and cached once.
Like any loaded module, a script's contents are included in the task program hash, so updating it invalidates tasks that load it.

## Conventions

* Modules do not modify the task environment; callers choose which variables to inherit or set.
* Command helpers forward `network`, `env`, `ignore`, and all other keyword options to `run()`,
  defaulting to `expect=[0]` and `stream=True` unless documented otherwise.

## API documentation

Every module, constant, and function is documented directly in its `.star` source file in pydoc style.
The documentation site builds the **Standard library appendix** directly from those docstrings:

* [service/github.star](service/github.star) — GitHub Meta API CIDR allow-lists
  (`github_meta`, `github_cidrs`, `github_rules`, `github_network`)
  and release tag management (`github_release`, `github_unrelease`).
* [language/rust.star](language/rust.star) — Cargo ignore patterns (`cargo_ignores`), crates.io host list (`CRATES_IO`),
  and Cargo wrappers (`cargo`, `cargo_metadata`, `crate_version`, `cargo_fmt`, `cargo_clippy`, `cargo_test`, `cargo_build`,
  `cargo_doc`, `cargo_rustdoc`, `cargo_deny`).
* [language/rust.star](language/rust.star) also provides the opt-in registry cache patterns (`cargo_registry_ignores`)
  for `--locked` builds.
* [language/python.star](language/python.star) — Python bytecode ignore patterns (`PYTHON_IGNORES`), script execution
  on the installed interpreter (`python_run`), isolated script execution (`uv_run`),
  and `pyproject.toml` version lookup (`pyproject_version`).
* [language/typst.star](language/typst.star) — Typst package cache patterns (`typst_ignores`), the package registry host
  (`TYPST_PACKAGES`), and document compilation (`typst_compile`).
* [os/linux.star](os/linux.star) — Unix socket patterns
  for the `sockets` option of `run()`: the system's name resolvers (`resolver_sockets`) and the SSH agent (`ssh_agent_sockets`).
* [tool/mise.star](tool/mise.star) — checking or fixing `mise.toml` tool pins against a reference file (`mise_pins`).
* [tool/container.star](tool/container.star) — running a command in a Podman or Docker container (`container_run`)
  and handing it the caller's SSH agent (`ssh_agent_args`).
* [tool/kizz.star](tool/kizz.star) — running kizz from a task: nested with its own cache (`nested_kizz`, `kizz_cache_dir`)
  or in a container on the mounted project (`container_kizz`).

Run `kizz build docs` to generate the full HTML appendix under `docs/public/stdlib/`.

## License

Unlike the rest of kizz (AGPL-3.0-only), every file under `stdlib/` is licensed under **Apache-2.0**; see [LICENSE](LICENSE).
Projects can load or vendor these scripts without taking on AGPL obligations.

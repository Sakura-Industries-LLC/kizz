# The kizz standard library

`stdlib/` contains reusable Starlark modules for kizz task programs.
Each module is built purely on kizz's generic primitives
(`fetch()`, `fs`, `json`, and `run()`),
keeping kizz itself free of built-in knowledge of specific services, languages, or build tools.

* `service/` — helpers for external services (for example, `service/github.star`).
* `language/` — helpers for languages and toolchains (for example, `language/rust.star` and `language/python.star`).
* `os/` — helpers for operating systems (for example, `os/linux.star`).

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
* [language/python.star](language/python.star) — Python bytecode ignore patterns (`PYTHON_IGNORES`), isolated script execution
  (`uv_run`), and `pyproject.toml` version lookup (`pyproject_version`).
* [os/linux.star](os/linux.star) — Unix socket patterns
  for the `sockets` option of `run()`: the system's name resolvers (`resolver_sockets`) and the SSH agent (`ssh_agent_sockets`).

Run `kizz build docs` to generate the full HTML appendix under `docs/public/stdlib/`.

## License

Unlike the rest of kizz (AGPL-3.0-only), every file under `stdlib/` is licensed under **Apache-2.0**; see [LICENSE](LICENSE).
Projects can load or vendor these scripts without taking on AGPL obligations.

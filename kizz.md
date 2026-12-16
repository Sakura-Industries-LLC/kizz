# Build kizz with kizz

Run `./bootstrap.sh` from a checkout to build and install kizz with Cargo.
It needs Rust 1.100 or later, mise, Node.js and npm.
It forwards arguments to `cargo install`, such as `--root "$HOME/.local"`.
The install root defaults to `CARGO_INSTALL_ROOT`, then `CARGO_HOME`, then `$HOME/.cargo`.
The installed binary runs `kizz run install-tools` to install the mise pins and verify that kizz can run a task.
Put the installation's `bin` directory on `PATH` before running these tasks.

`kizz build fix ci` is the quality gate.
It runs fixes, checks, tests, documentation builds, dependency checks and the release build.
Run `kizz list` to see runnable tasks and build tags, `kizz run <name> --help` for task docs,
or `kizz build <tag> --help` for tag docs.

## Tag: fix

Sort the spelling dictionary and fix Rust, Markdown, and Starlark formatting in place.

## Tag: ci

Check dictionary order and formatting, run Clippy and workspace tests, build docs, check dependency policy,
and build release binaries.

## Tag: test

Run the workspace test suite under Cargo.

## Tag: docs

Build the workspace Rustdoc API reference and the Zola documentation site.

## Tag: build

Build all workspace release binaries.

## Tag: tools

Check the minimum installed versions of cspell, rumdl, and Ruff.

---

Tasks tagged with both `fix` and `ci` use `task.selected` to choose their mode.
It contains only the task's tags that match the requested build tags.
`kizz build ci` checks formatting and dictionary order.
`kizz build fix ci` uses fix mode for those shared tasks and runs the remaining CI checks.
The formatters report failure if they cannot complete their work.

Each task lists the environment variables its operation uses in its own `task_env(...)` call. [build/common.star](build/common.star)
inherits only those names and reads matching overrides from the optional, ignored root `.env`.
Other `.env` entries never enter that task's command environment.
For the listed names, values in `.env` replace inherited shell values; this is intentional.
Sorting inherits only `PATH`.
Managed tool tasks also read mise installation locations.
Rust formatting also declares the home directories needed by Cargo and its explicitly selected nightly toolchain.
Cargo compilation tasks declare their toolchain and native build settings;
only the test task accepts `TMPDIR` and `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS`.
Proxy settings belong only to network operations.
For example, `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS=1` skips checks of system calls blocked by an outer seccomp filter.
[mise.toml](mise.toml) is the single source of the cargo-deny, cspell, rumdl and Ruff version pins.
Each managed tool task first checks the executable on its `PATH` against the minimum in that file.
If the executable is missing or unsuitable, the task runs the pinned executable resolved by `mise which`.
Markdown tasks put the selected Ruff directory first on rumdl's `PATH`.

Install [mise](https://mise.jdx.dev/getting-started.html) before bootstrapping.
If kizz is already installed, run `kizz run install-tools` or `mise install` to install the pinned tools.
Run `kizz build fix ci` directly.
You can also install each pinned tool with its named task.
Node.js and npm must be available for mise's cspell backend.
No kizz build target installs tools automatically.

Cargo, nightly rustfmt and Zola must already be installed.
No project Cargo command requires an up-to-date lock file; Cargo may refresh `Cargo.lock`, which is committed.
Commands whose exit status matters use `expect = [0]`; the advisory check deliberately only reports findings.

## Install all pinned tools

`kizz run install-tools` installs every tool in `mise.toml`.
Bootstrap runs this task using the binary it just installed.
Every `mise install` task allows only `MISE_INSTALL` of [build/common.star](build/common.star) and GitHub on port 443:
mise's version index, the download host of GitHub releases, the Sigstore trust root that mise uses to verify release attestations,
and for cspell's npm backend the npm registry, JSR and the OSV vulnerability database.
An installed tool needs none of them.

```starlark install-tools runnable cache=never
load("build/common.star", "MISE_INSTALL", "allow", "github", "mise_task_env")
mise_task_env("HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY")
run("mise", "install", network=allow(MISE_INSTALL, github(https=True)), stream=True, expect=[0])
```

## Install cspell

`kizz run install-cspell` installs the exact [mise.toml](mise.toml) pin through mise.
It is opt-in, runs on every invocation, and needs network access only when the tool is missing.

```starlark install-cspell runnable cache=never
load("build/common.star", "MISE_INSTALL", "allow", "github", "mise_task_env")
mise_task_env("HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY")
run("mise", "install", "cspell", network=allow(MISE_INSTALL, github(https=True)), stream=True, expect=[0])
```

## Install rumdl

`kizz run install-rumdl` installs the exact [mise.toml](mise.toml) pin through mise.
It is opt-in, runs on every invocation, and needs network access only when the tool is missing.

```starlark install-rumdl runnable cache=never
load("build/common.star", "MISE_INSTALL", "allow", "github", "mise_task_env")
mise_task_env("HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY")
run("mise", "install", "rumdl", network=allow(MISE_INSTALL, github(https=True)), stream=True, expect=[0])
```

## Install ruff

`kizz run install-ruff` installs the exact [mise.toml](mise.toml) pin through mise.
It is opt-in, runs on every invocation, and needs network access only when the tool is missing.

```starlark install-ruff runnable cache=never
load("build/common.star", "MISE_INSTALL", "allow", "github", "mise_task_env")
mise_task_env("HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY")
run("mise", "install", "ruff", network=allow(MISE_INSTALL, github(https=True)), stream=True, expect=[0])
```

## Check cspell version

`kizz run check-cspell` checks the minimum version independently of spelling.
The spelling task repeats this guard so running it directly also checks the tool.

```starlark check-cspell tags=[tools,ci] runnable
load("build/common.star", "mise_task_env", "mise_tool")
mise_task_env()
run(mise_tool("cspell"), "--version", expect=[0])
```

## Check rumdl version

`kizz run check-rumdl` checks the minimum version independently of Markdown checks.
The Markdown tasks also check the version before using it.

```starlark check-rumdl tags=[tools,fix,ci] runnable
load("build/common.star", "mise_task_env", "mise_tool")
mise_task_env()
run(mise_tool("rumdl"), "--version", expect=[0])
```

## Check Ruff version

The standalone Starlark tasks and Markdown tasks also check this minimum before formatting or checking code.

```starlark check-ruff tags=[tools,fix,ci] runnable
load("build/common.star", "mise_task_env", "mise_tool")
mise_task_env()
run(mise_tool("ruff"), "--version", expect=[0])
```

## Sort the spelling dictionary

Append words to the dictionary.
In fix mode, or with `kizz run sort-dictionary`, this task sorts the dictionary case-insensitively and removes duplicates.
In CI alone, it fails if entries are out of order or duplicated.

```starlark sort-dictionary tags=[fix,ci] runnable
load("build/common.star", "task_env")
task_env("PATH")
env.set("LC_ALL", "C")
dictionary = ".config/dictionaries/project.dic"
mode = ["--output", dictionary] if "fix" in task.selected or not task.selected else ["--check"]
run("sort", "--ignore-case", "--unique", mode, dictionary, expect=[0])
```

## Rust formatting

Nightly rustfmt is needed for the repository's formatting options.

```starlark rustfmt tags=[fix,ci] runnable
load("build/common.star", "task_env")
load("stdlib/language/rust.star", "cargo_fmt")
task_env("PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME")
cargo_fmt(check="fix" not in task.selected, toolchain="nightly")
```

## Starlark formatting

Ruff recursively discovers `*.star` through [ruff.toml](ruff.toml), including `build/`.
It excludes `target/`, `vendor/` and the generated `.rumdl_cache/`, `docs/public/` and `docs/static/rustdoc/`;
rumdl and cspell exclude the same generated directories in [.rumdl.toml](.rumdl.toml) and [cspell.json](cspell.json),
so a scan of the tree never reads another task's output.
It treats Starlark as Python-compatible syntax and formats it without Python lint rules.

```starlark format-starlark tags=[fix,ci] runnable
load("build/common.star", "mise_task_env", "mise_tool")
mise_task_env()
mode = [] if "fix" in task.selected else ["--check"]
run(mise_tool("ruff"), "format", mode, ".", stream=True, expect=[0])
```

## Markdown formatting

[.rumdl.toml](.rumdl.toml) delegates `starlark` blocks to Ruff for both formatting and formatting checks.
The same Ruff configuration formats standalone modules and Markdown code blocks.
Ruff is required; a missing formatter fails the Markdown check.
The Markdown tasks ignore rumdl's disposable `.rumdl_cache/`, which it reads and rewrites during checks.
Source files and configuration remain tracked.

```starlark format-markdown tags=[fix,ci] runnable
load("build/common.star", "mise_task_env", "mise_tool")
mise_task_env()
rumdl = mise_tool("rumdl")
ruff = mise_tool("ruff")
mode = ["--fix"] if "fix" in task.selected else []
run(
    rumdl,
    "check",
    mode,
    ".",
    ignore=[".rumdl_cache", ".rumdl_cache/**"],
    stream=True,
    expect=[0],
    env={"PATH": ruff.rpartition("/")[0] + ":" + env.get("PATH")},
)
```

## Lint Rust

Every task that runs Cargo or rustc passes `ignore=cargo_ignores()`,
through the Cargo helpers of [stdlib/language/rust.star](stdlib/language/rust.star), which run Cargo with these patterns,
`expect=[0]` and `stream=True` unless the task says otherwise.
The patterns cover what Cargo writes and reads again within one command,
for every profile and target triple under `CARGO_TARGET_DIR`: compiler probe caches, lock markers, `deps/`, `.fingerprint/`,
`incremental/`, build-script bookkeeping and `out/` directories, and every `*.rlib`, `*.rmeta` and `*.d` file.
They also ignore Cargo's global cache database under `CARGO_HOME`, which Cargo updates as it uses dependencies.
Source files, manifests, `Cargo.lock`, the toolchain files and final binaries such as `target/release/kizz` remain tracked,
so a task that uses a built binary still depends on the task that builds it.

Kizz denies network access to every traced command unless its `run` allows it.
Each command of this file that needs the network gets an allow-list of exactly the destinations it reaches, not `network=True`:
this file is the example of the principle that a command gets only the network access it needs.
The project's lists are in [build/common.star](build/common.star), and `allow(...)` adds the proxy of the task's `HTTPS_PROXY`,
`HTTP_PROXY` or `ALL_PROXY`, since a command behind a proxy connects to the proxy instead.
The Cargo tasks that resolve dependencies allow `CRATES_IO` of [stdlib/language/rust.star](stdlib/language/rust.star),
the crates.io sparse index and download hosts, since Cargo downloads any crate that `Cargo.lock` names and `CARGO_HOME` lacks;
with a filled `CARGO_HOME` they make no connection.
`cargo fmt` and `cargo metadata --no-deps` resolve no dependencies and need no network.

No rule names `github.com`, whose DNS answer rotates among many addresses,
so the command could resolve another address than kizz did.
`github()` in `build/common.star` instead allows GitHub's published address blocks, the `git` blocks on ports 22 and 443 for SSH
(port 443 is GitHub's SSH over the HTTPS port, `ssh.github.com`)
and the `web` blocks on port 443 for HTTPS,
from the GitHub Meta API through [stdlib/service/github.star](stdlib/service/github.star).
It keeps the answer in `target/stdlib/github-meta.json` and asks GitHub again at most once a day; when GitHub gives no answer,
and in an offline build, it uses the stored copy.

```starlark clippy tags=[ci] runnable
load("build/common.star", "allow", "task_env")
load("stdlib/language/rust.star", "CRATES_IO", "cargo_clippy")
task_env(
    "PATH",
    "HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_JOBS",
    "CARGO_NET_OFFLINE",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "RUSTFLAGS",
    "CC",
    "AR",
    "PKG_CONFIG_PATH",
)
cargo_clippy(
    "--workspace",
    "--all-targets",
    "--all-features",
    lints=["-D", "warnings"],
    network=allow(CRATES_IO),
)
```

## Test the workspace

Tests always use temporary kizz caches and explicit child environments.
The tracer and end-to-end tests need permission to use ptrace and seccomp.
They run with `untraced = True` because Linux permits only one ptrace tracer per process.
This command runs once per build and is never reused from another build; no test dependencies are inferred.
Kizz still captures output, checks the exit status, and cancels the command's process group.
The report explicitly records that dependency tracing was disabled.

```starlark test tags=[test,ci] runnable
load("build/common.star", "task_env")
load("stdlib/language/rust.star", "cargo_test")
task_env(
    "PATH",
    "HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_JOBS",
    "CARGO_NET_OFFLINE",
    "RUSTFLAGS",
    "CC",
    "AR",
    "PKG_CONFIG_PATH",
    "TMPDIR",
    "KIZZ_TEST_SKIP_BLOCKED_SYSCALLS",
)
cargo_test("--workspace", "--all-features", untraced=True)
```

## Build Rust documentation

Cargo generates the workspace API reference and the task exposes it to Zola under `docs/static/rustdoc`.
`cargo doc` allows `CRATES_IO` because it downloads the crates that `CARGO_HOME` lacks.

```starlark rustdoc tags=[docs,ci] runnable
load("build/docs.star", "build_rustdoc")
build_rustdoc()
```

## Check spelling

```starlark spelling tags=[ci] runnable
load("build/common.star", "mise_task_env", "mise_tool")
mise_task_env()
run(mise_tool("cspell"), "lint", "--config", "cspell.json", "--no-progress", ".", stream=True, expect=[0])
```

## Build the documentation site

Zola builds the site into the ignored `docs/public/` directory and checks its internal links.
It includes the workspace Rustdoc output under `rustdoc/`, linked from the Rust API appendix.
`kizz run site` builds Rustdoc too when the site task is run on its own.
GitHub sets `ZOLA_BASE_URL` to the Pages URL for release builds.
Local builds default to the URL in [docs/config.toml](docs/config.toml).

```starlark site tags=[docs,ci] runnable
load("build/common.star", "task_env")
load("build/docs.star", "build_rustdoc")
if not task.selected:
    build_rustdoc()
    env.clear()
task_env("PATH", "ZOLA_BASE_URL")
base_url = env.get("ZOLA_BASE_URL")
url_args = ["--base-url", base_url] if base_url else []
run("zola", "--root", "docs", "build", url_args, stream=True, expect=[0])
```

## Install cargo-deny

`kizz run install-cargo-deny` installs the pinned version used by the dependency checks.

```starlark install-cargo-deny runnable cache=never
load("build/common.star", "MISE_INSTALL", "allow", "github", "mise_task_env")
mise_task_env("HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY")
run("mise", "install", "cargo-deny", network=allow(MISE_INSTALL, github(https=True)), stream=True, expect=[0])
```

## Report dependency advisories

Advisory findings are informational and do not fail the build.
Always fetch current advisories, since network responses are not tracked file dependencies.
The check needs the network to fetch the [RustSec advisory database](https://github.com/rustsec/advisory-db) from GitHub,
the default since [deny.toml](deny.toml) sets no `db-urls`, and `CRATES_IO` for the crates that `CARGO_HOME` lacks.
The database is public, so the check fetches it over HTTPS and allows GitHub on port 443 only.
It ignores the machine's Git configuration, through `GIT_CONFIG_GLOBAL` and `GIT_CONFIG_NOSYSTEM`,
because a setting such as `url."git@github.com:".insteadOf` would turn the HTTPS URL into SSH,
which needs an SSH agent that the task's environment does not have.

```starlark advisories tags=[ci] runnable
load("build/common.star", "allow", "github", "mise_task_env", "mise_tool")
load("stdlib/language/rust.star", "CRATES_IO", "cargo_deny")
mise_task_env(
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
)
env.set("GIT_CONFIG_GLOBAL", "/dev/null")
env.set("GIT_CONFIG_NOSYSTEM", "1")
result = cargo_deny(
    mise_tool("cargo-deny"),
    "advisories",
    always=True,
    network=allow(github(https=True), CRATES_IO),
    expect=None,
)
if result.rc != 0:
    print("Advisory check did not succeed. Continuing with the required checks.")
```

## Check dependency policy

License, source and dependency bans are required checks.
The check allows `CRATES_IO` because cargo-deny has Cargo download the crates that `CARGO_HOME` lacks.

```starlark licenses tags=[ci] runnable
load("build/common.star", "allow", "mise_task_env", "mise_tool")
load("stdlib/language/rust.star", "CRATES_IO", "cargo_deny")
mise_task_env(
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
)
cargo_deny(mise_tool("cargo-deny"), "bans", "licenses", "sources", network=allow(CRATES_IO))
```

## Build release binaries

Build all workspace release binaries into Cargo's target directory.
`./bootstrap.sh` rebuilds and installs kizz with Cargo; it does not install this existing release artifact.
Because `cargo install` is not locked, bootstrap may resolve newer dependencies than the release task used.
The build allows `CRATES_IO` because Cargo downloads the crates that `CARGO_HOME` lacks.

```starlark build-release tags=[build,ci] runnable
load("build/common.star", "allow", "task_env")
load("stdlib/language/rust.star", "CRATES_IO", "cargo_build")
task_env(
    "PATH",
    "HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_JOBS",
    "CARGO_NET_OFFLINE",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "RUSTFLAGS",
    "CC",
    "AR",
    "PKG_CONFIG_PATH",
)
cargo_build("--workspace", "--release", network=allow(CRATES_IO))
```

## Trigger a release

`kizz run release` reads the `kizz` crate version with `crate_version` of [stdlib/language/rust.star](stdlib/language/rust.star),
then `github_release` of [stdlib/service/github.star](stdlib/service/github.star) tags the committed checkout as `v<version>`
and pushes that tag to `origin`.
Commit tracked changes before running it and make sure Git can authenticate to `origin`.
If the push fails, rerun the task from the same commit to retry the push.
The tag triggers the [GitHub release workflow](.github/workflows/release.yml).
The `git` commands that reach `origin`, `git@github.com:Sakura-Industries-LLC/kizz.git`, allow only GitHub's SSH blocks,
on port 22 and on port 443 for an SSH configuration that uses `ssh.github.com`, `github(ssh=True)`;
the other `git` commands are local.
`release_env()` of [build/common.star](build/common.star) lists the variables that Cargo and `git` use.

```starlark release runnable cache=never
load("build/common.star", "allow", "github", "release_env")
load("stdlib/language/rust.star", "crate_version")
load("stdlib/service/github.star", "github_release")
release_env()
github_release(crate_version("kizz"), network=allow(github(ssh=True)))
```

## Remove a failed release tag

After a failed workflow, `kizz run unrelease` reads the same crate version and removes its tag from `origin` and the local checkout,
with `github_unrelease` and the same network rules.
Run it before changing the crate version.
If the local and remote tags differ, the task stops so you can check which tag to keep.
Once GitHub has published a release, its release entry and assets are managed separately from the tag.

```starlark unrelease runnable cache=never
load("build/common.star", "allow", "github", "release_env")
load("stdlib/language/rust.star", "crate_version")
load("stdlib/service/github.star", "github_unrelease")
release_env()
github_unrelease(crate_version("kizz"), network=allow(github(ssh=True)))
```

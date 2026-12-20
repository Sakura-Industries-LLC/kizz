# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: Apache-2.0

"""Helpers for Rust projects built with Cargo.

Every command helper wraps `run()` with `ignore=cargo_ignores()` merged with any
caller-supplied `ignore` patterns, and defaults to `expect=[0]` and
`stream=True` (except `cargo_metadata()` and `crate_version()`, which default to
`stream=False`).

Callers remain in control of the task environment (`env.inherit()` / `env.set()`),
CLI arguments, `network` rules, and all other `run()` keyword options.

Example:
    ```starlark
    load("github://Sakura-Industries-LLC/kizz//stdlib/language/rust.star?ref=<tag>", "CRATES_IO", "cargo_clippy", "crate_version")

    env.inherit("PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME")
    cargo_clippy("--workspace", "--all-targets", lints=["-D", "warnings"], network=CRATES_IO)
    print(crate_version("my-crate"))
    ```
"""

# Network allow-list hosts for crates.io's sparse index and crate downloads.
# Suitable for projects that do not replace the default crates.io source in
# `.cargo/config.toml`.
CRATES_IO = ["index.crates.io", "static.crates.io"]


def cargo_ignores(target_dir=None, cargo_home=None):
    """Return `ignore` patterns for Cargo's internal bookkeeping and build intermediates.

    Covers Cargo's compiler probe files, lock markers, `deps/`, `.fingerprint/`,
    `incremental/`, build-script bookkeeping and `out/` directories, and
    `*.rlib`/`*.rmeta`/`*.d` intermediates across all profiles and target
    triples under `target_dir`, also when a command's `--target-dir` is a
    subdirectory of it, plus Cargo's `.global-cache` SQLite files and its
    `.package-cache` lock files under `cargo_home`.

    Final binaries in profile directories (such as `target/release/<name>`) do
    not match any ignore pattern and remain tracked as dependencies and outputs.

    Args:
        target_dir: Path to Cargo's target directory. Defaults to the task's
            `CARGO_TARGET_DIR` environment variable, or `"target"` if unset.
        cargo_home: Path to Cargo's home directory. Defaults to the task's
            `CARGO_HOME` environment variable, or `"$HOME/.cargo"` when `HOME`
            is set.

    Returns:
        A list of glob patterns to pass to `run(..., ignore=...)`.
    """
    if target_dir == None:
        target_dir = env.get("CARGO_TARGET_DIR", "target")
    patterns = [
        target_dir + suffix
        for suffix in [
            "/.rustc_info.json",
            "/.rustdoc_fingerprint.json",
            "/**/{.rustc_info.json,.rustdoc_fingerprint.json}",
            "/**/{.cargo-lock,.cargo-artifact-lock,.cargo-build-lock}",
            "/**/{.fingerprint,incremental,deps}",
            "/**/{.fingerprint,incremental,deps}/**",
            "/**/build/*/*/{fingerprint,run}",
            "/**/build/*/*/{fingerprint,run}/**",
            "/**/build/*/out",
            "/**/build/*/out/**",
            "/**/build/*/*/out",
            "/**/build/*/*/out/**",
            "/**/{debug,release}/*.d",
            "/**/*.{rlib,rmeta,d}",
        ]
    ]
    cargo_home = _cargo_home(cargo_home)
    if cargo_home:
        patterns.extend([cargo_home + "/.package-cache" + suffix for suffix in ["", "-mutate"]])
        patterns.extend([cargo_home + "/.global-cache" + suffix for suffix in ["", "-journal", "-shm", "-wal"]])
    return patterns


def cargo_registry_ignores(cargo_home=None):
    """Return `ignore` patterns for Cargo's registry cache under `cargo_home`.

    The registry cache holds the index, the downloaded `.crate` files, and the
    sources that Cargo unpacks from them. Cargo checks each download against
    the checksum in `Cargo.lock`, and unpacks a source again when it is missing,
    so for a build with `--locked` the cache is disposable: `Cargo.lock` is the
    tracked input that names every package. Without `--locked`, leave the
    registry tracked, since then the index can change what Cargo resolves.

    Not part of `cargo_ignores()`; add it to `ignore` explicitly:
    `cargo("build", "--locked", ignore=cargo_registry_ignores())`.

    Args:
        cargo_home: Path to Cargo's home directory. Defaults to the task's
            `CARGO_HOME` environment variable, or `"$HOME/.cargo"` when `HOME`
            is set.

    Returns:
        A list of glob patterns to pass to `run(..., ignore=...)`, empty when
        neither `cargo_home`, `CARGO_HOME` nor `HOME` is set.
    """
    cargo_home = _cargo_home(cargo_home)
    if not cargo_home:
        return []
    return [cargo_home + "/registry", cargo_home + "/registry/**"]


def _cargo_home(cargo_home):
    if cargo_home != None:
        return cargo_home
    if env.get("CARGO_HOME"):
        return env.get("CARGO_HOME")
    if env.get("HOME"):
        return env.get("HOME") + "/.cargo"
    return None


def cargo(*args, program="cargo", ignore=[], expect=[0], stream=True, **options):
    """Run Cargo (or a Cargo-adjacent tool) with `cargo_ignores()` applied.

    This is the base helper used by all other command wrappers in this module.

    Args:
        *args: Positional arguments passed to `program` (lists are flattened by
            `run()`).
        program: Executable name or path to invoke. Defaults to `"cargo"`.
        ignore: Additional ignore patterns appended to `cargo_ignores()`.
            Defaults to `[]`.
        expect: Accepted exit codes passed to `run()`. Defaults to `[0]`.
        stream: Whether to stream command output live. Defaults to `True`.
        **options: Additional keyword arguments forwarded directly to `run()`
            (such as `network`, `env`, `always`, or `untraced`).

    Returns:
        The `run_result` returned by `run()`.
    """
    return run(program, args, ignore=cargo_ignores() + ignore, expect=expect, stream=stream, **options)


def cargo_metadata(locked=False, stream=False, **options):
    """Run `cargo metadata --no-deps --format-version 1` and return the parsed JSON.

    Because `--no-deps` does not resolve external dependencies, this command
    does not require network access.

    Args:
        locked: Pass `--locked` to require an up-to-date `Cargo.lock`. Defaults
            to `False`.
        stream: Whether to stream stdout/stderr live. Defaults to `False`.
        **options: Additional keyword arguments forwarded to `cargo()`.

    Returns:
        The decoded metadata dictionary (`dict`).
    """
    locked_args = ["--locked"] if locked else []
    result = cargo("metadata", "--no-deps", "--format-version", "1", locked_args, stream=stream, **options)
    return json.decode(result.stdout)


def crate_version(package, locked=False, **options):
    """Look up the version string of a workspace package via `cargo_metadata()`.

    Args:
        package: Name of the Cargo package in the current workspace.
        locked: Pass `--locked` to `cargo metadata`. Defaults to `False`.
        **options: Additional keyword arguments forwarded to `cargo_metadata()`.

    Returns:
        The package's version string (for example, `"0.1.0"`).

    Fails:
        If `package` is not found in the workspace's Cargo metadata.
    """
    for entry in cargo_metadata(locked=locked, **options)["packages"]:
        if entry["name"] == package:
            return entry["version"]
    fail("crate_version: Cargo metadata did not include the package", repr(package))


def cargo_fmt(check=False, toolchain=None, **options):
    """Run `cargo fmt --all` to format or check Rust source files.

    Does not require network access.

    Args:
        check: If `True`, pass `-- --check` to verify formatting without
            modifying files. Defaults to `False`.
        toolchain: Optional rustup toolchain name (such as `"nightly"`), passed
            as `+<toolchain>` before `fmt`. Defaults to `None`.
        **options: Additional keyword arguments forwarded to `cargo()`.

    Returns:
        The `run_result` returned by `cargo()`.
    """
    toolchain_args = ["+" + toolchain] if toolchain else []
    check_args = ["--", "--check"] if check else []
    return cargo(toolchain_args, "fmt", "--all", check_args, **options)


def cargo_clippy(*args, lints=[], **options):
    """Run `cargo clippy` with optional rustc/clippy lint flags.

    Args:
        *args: Positional arguments passed to `cargo clippy` (such as
            `"--workspace"`, `"--all-targets"`).
        lints: Extra lint arguments appended after `--` (for example,
            `["-D", "warnings"]`). Defaults to `[]`.
        **options: Additional keyword arguments forwarded to `cargo()`.

    Returns:
        The `run_result` returned by `cargo()`.
    """
    lint_args = ["--"] + lints if lints else []
    return cargo("clippy", args, lint_args, **options)


def cargo_test(*args, **options):
    """Run `cargo test` with `cargo_ignores()` applied.

    Args:
        *args: Positional arguments passed to `cargo test`.
        **options: Additional keyword arguments forwarded to `cargo()`.

    Returns:
        The `run_result` returned by `cargo()`.
    """
    return cargo("test", args, **options)


def cargo_build(*args, **options):
    """Run `cargo build` with `cargo_ignores()` applied.

    Args:
        *args: Positional arguments passed to `cargo build`.
        **options: Additional keyword arguments forwarded to `cargo()`.

    Returns:
        The `run_result` returned by `cargo()`.
    """
    return cargo("build", args, **options)


def cargo_doc(*args, **options):
    """Run `cargo doc` with `cargo_ignores()` applied.

    Pass `env={"RUSTDOCFLAGS": "..."}` in `**options` to set rustdoc flags, or
    use `cargo_rustdoc()` for automatic `RUSTDOCFLAGS`, missing-output guards,
    and static-directory symlinking.

    Args:
        *args: Positional arguments passed to `cargo doc`.
        **options: Additional keyword arguments forwarded to `cargo()`.

    Returns:
        The `run_result` returned by `cargo()`.
    """
    return cargo("doc", args, **options)


def cargo_rustdoc(*args, static_dir=None, index_crate=None, rustdocflags="-D warnings", env=None, **options):
    """Build Rustdoc HTML with `cargo doc` and optionally symlink it for a site generator.

    Determines Cargo's output directory (`<target_directory>/doc`) from
    `cargo_metadata()`, runs `cargo doc`, and optionally creates or updates a
    symlink at `static_dir` pointing to that directory.

    Args:
        *args: Positional arguments passed to `cargo doc` (such as
            `"--workspace"`, `"--no-deps"`).
        static_dir: Optional path to create as a symlink to `<target_directory>/doc`
            (for example, `"docs/static/rustdoc"`). Replaced only if it does not
            already point to the doc directory. Defaults to `None`.
        index_crate: Optional crate module name (with underscores, such as
            `"kizz_core"`). If `<doc_dir>/<index_crate>/index.html` is missing,
            forces `always=True` so a stale cache hit cannot leave the generated
            docs absent. Defaults to `None`.
        rustdocflags: Value for `RUSTDOCFLAGS` merged over `env`, or `None` to
            leave `RUSTDOCFLAGS` unset. Defaults to `"-D warnings"`.
        env: Optional dict of per-command environment overrides. Defaults to
            `None`.
        **options: Additional keyword arguments forwarded to `cargo()`.

    Returns:
        The path to Cargo's generated doc directory (`<target_directory>/doc`).
    """
    doc_dir = cargo_metadata()["target_directory"] + "/doc"
    doc_env = dict(env or {})
    if rustdocflags != None:
        doc_env["RUSTDOCFLAGS"] = rustdocflags
    always = options.pop("always", False)
    if index_crate != None and not fs.exists(doc_dir + "/" + index_crate + "/index.html"):
        always = True
    cargo("doc", args, env=doc_env, always=always, **options)
    if static_dir != None:
        if run("readlink", "--", static_dir, expect=[0, 1]).stdout.strip() != doc_dir:
            run("ln", "-sfnT", "--", doc_dir, static_dir, expect=[0])
    return doc_dir


def cargo_deny(program, *checks, **options):
    """Run `cargo-deny` checks with `cargo_ignores()` applied.

    Args:
        program: Path or executable name of `cargo-deny` (resolved by the caller,
            for example via mise or `PATH`).
        *checks: One or more check names passed to `program check` (such as
            `"advisories"`, `"bans"`, `"licenses"`, `"sources"`).
        **options: Additional keyword arguments forwarded to `cargo()`.

    Returns:
        The `run_result` returned by `cargo()`.
    """
    return cargo("check", checks, program=program, **options)

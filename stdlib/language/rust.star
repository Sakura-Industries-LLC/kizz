# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: Apache-2.0

"""Helpers for Rust projects built with Cargo, built only on kizz's generic primitives.

Every helper runs Cargo, or a Cargo subcommand, with `run()` and passes
`ignore=cargo_ignores()` plus the caller's own patterns. The caller chooses the
task environment, the arguments, the `network` rules and every other option of
`run()`; the helpers only default `expect` to `[0]` and `stream` to `True`.
"""

# Cargo's sparse index and crate downloads, for a project whose `.cargo/config`
# replaces no crates.io source.
CRATES_IO = ["index.crates.io", "static.crates.io"]


def cargo_ignores(target_dir=None, cargo_home=None):
    """Return the patterns of Cargo's mutable bookkeeping and compiler intermediates.

    They cover, for every profile and target triple under `target_dir`, what
    Cargo writes and reads again within one command, and Cargo's global cache
    database under `cargo_home`. `target_dir` defaults to the task's
    `CARGO_TARGET_DIR`, else `target`; `cargo_home` to the task's `CARGO_HOME`,
    else `$HOME/.cargo` when the task has a `HOME`. Final binaries in a profile
    directory, such as `target/release/<name>`, match no pattern and stay tracked.
    """
    if target_dir == None:
        target_dir = env.get("CARGO_TARGET_DIR", "target")
    patterns = [
        target_dir + suffix
        for suffix in [
            "/.rustc_info.json",
            "/.rustdoc_fingerprint.json",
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
    if cargo_home == None:
        cargo_home = env.get("CARGO_HOME")
        if not cargo_home and env.get("HOME"):
            cargo_home = env.get("HOME") + "/.cargo"
    if cargo_home:
        patterns.extend([cargo_home + "/.global-cache" + suffix for suffix in ["", "-journal", "-shm", "-wal"]])
    return patterns


def cargo(*args, program="cargo", ignore=[], expect=[0], stream=True, **options):
    """Run `program` (Cargo by default) with `args`, ignoring `cargo_ignores()` and `ignore`.

    Every other keyword argument goes to `run()`, whose result it returns.
    """
    return run(program, args, ignore=cargo_ignores() + ignore, expect=expect, stream=stream, **options)


def cargo_metadata(locked=False, stream=False, **options):
    """Return the decoded output of `cargo metadata --no-deps --format-version 1`, with `--locked` when asked.

    It resolves no dependency and needs no network. It does not stream unless `stream=True`; every other keyword
    argument goes to `cargo()`.
    """
    locked_args = ["--locked"] if locked else []
    result = cargo("metadata", "--no-deps", "--format-version", "1", locked_args, stream=stream, **options)
    return json.decode(result.stdout)


def crate_version(package, locked=False, **options):
    """Return the version of the workspace package `package`, from `cargo_metadata()`.

    A workspace without that package fails the task and names it.
    """
    for entry in cargo_metadata(locked=locked, **options)["packages"]:
        if entry["name"] == package:
            return entry["version"]
    fail("crate_version: Cargo metadata did not include the package", repr(package))


def cargo_fmt(check=False, toolchain=None, **options):
    """Run `cargo fmt --all`, with `-- --check` when `check`, on `+toolchain` when given."""
    toolchain_args = ["+" + toolchain] if toolchain else []
    check_args = ["--", "--check"] if check else []
    return cargo(toolchain_args, "fmt", "--all", check_args, **options)


def cargo_clippy(*args, lints=[], **options):
    """Run `cargo clippy` with `args`, then `--` and `lints` when there are any, such as `["-D", "warnings"]`."""
    lint_args = ["--"] + lints if lints else []
    return cargo("clippy", args, lint_args, **options)


def cargo_test(*args, **options):
    """Run `cargo test` with `args`."""
    return cargo("test", args, **options)


def cargo_build(*args, **options):
    """Run `cargo build` with `args`."""
    return cargo("build", args, **options)


def cargo_doc(*args, **options):
    """Run `cargo doc` with `args`; pass `env={"RUSTDOCFLAGS": ...}` for rustdoc flags."""
    return cargo("doc", args, **options)


def cargo_rustdoc(*args, static_dir=None, index_crate=None, rustdocflags="-D warnings", env=None, **options):
    """Run `cargo doc` with `args` and return Cargo's doc directory, `<target_directory>/doc`.

    `rustdocflags`, unless `None`, is set as `RUSTDOCFLAGS` over the caller's `env`.
    With `index_crate`, the command runs with `always = True` while `<doc_dir>/<index_crate>/index.html` is missing,
    else with the caller's `always`.
    With `static_dir`, the path `static_dir` becomes a symbolic link to the doc directory, replaced only when it points elsewhere.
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
    """Run cargo-deny's `program check` with `checks`, such as `"bans"` or `"advisories"`.

    The caller resolves `program`, an executable path or name, as its own tooling dictates.
    """
    return cargo("check", checks, program=program, **options)

# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: AGPL-3.0-only

"""Build the workspace Rust API reference, the Starlark standard library appendix and the agent skill page for Zola."""

load("common.star", "allow", "task_env")
load("../stdlib/language/python.star", "PYTHON_IGNORES")
load("../stdlib/language/rust.star", "CRATES_IO", "cargo_rustdoc")


def build_rustdoc():
    """Generate workspace Rustdoc HTML and symlink it into `docs/static/rustdoc`."""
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
    cargo_rustdoc(
        "--workspace",
        "--no-deps",
        "--all-features",
        static_dir="docs/static/rustdoc",
        index_crate="kizz_core",
        network=allow(CRATES_IO),
    )


def build_stdlib_docs():
    """Generate the Standard Library Appendix pages under `docs/content/stdlib/`."""
    task_env("PATH")
    run(
        "python3",
        "-I",
        "build/gen_stdlib_docs.py",
        ignore=PYTHON_IGNORES,
        always=not fs.exists("docs/content/stdlib/_index.md"),
        stream=True,
        expect=[0],
    )


def build_skill_docs():
    """Generate the agent skill page `docs/content/skill/_index.md` from `crates/kizz/skill/SKILL.md`."""
    task_env("PATH")
    run(
        "python3",
        "-I",
        "build/gen_skill_docs.py",
        ignore=PYTHON_IGNORES,
        always=not fs.exists("docs/content/skill/_index.md"),
        stream=True,
        expect=[0],
    )

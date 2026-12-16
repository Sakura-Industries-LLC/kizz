# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: AGPL-3.0-only

"""Build the workspace Rust API reference and make it available to Zola."""

load("common.star", "allow", "task_env")
load("../stdlib/language/rust.star", "CRATES_IO", "cargo_rustdoc")


def build_rustdoc():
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

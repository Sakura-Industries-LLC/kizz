# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: AGPL-3.0-only

"""Record the terminal demo of the README and the documentation site."""

load("common.star", "mise_task_env")

# The asciinema web player that the documentation site loads, pinned by version and SHA-256.
ASCIINEMA_PLAYER = "https://cdn.jsdelivr.net/npm/asciinema-player@3.19.0/dist/bundle/"
ASCIINEMA_PLAYER_JS_SHA256 = "808731d0463da04f6426972a5f929f1030988e0a003444a83741d64a17a7f128"
ASCIINEMA_PLAYER_CSS_SHA256 = "356c78feca80075c9f976a9cc078acd0b9ed02b4dba97718cc97d435f5d906e0"


def record_demo():
    """Record `build/demo.sh` into `docs/static/demo/`, then fetch the web player.

    The recorded builds run every task of `ci`, so the session inherits what those tasks inherit.
    """
    mise_task_env(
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
        "TMPDIR",
        "KIZZ_TEST_SKIP_BLOCKED_SYSCALLS",
    )
    run("sh", "build/demo.sh", "docs/static/demo", untraced=True, stream=True, expect=[0])
    fetch(
        ASCIINEMA_PLAYER + "asciinema-player.min.js",
        "docs/static/asciinema-player/",
        sha256=ASCIINEMA_PLAYER_JS_SHA256,
    )
    fetch(
        ASCIINEMA_PLAYER + "asciinema-player.css",
        "docs/static/asciinema-player/",
        sha256=ASCIINEMA_PLAYER_CSS_SHA256,
    )

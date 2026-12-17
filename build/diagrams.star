# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: AGPL-3.0-only

"""Render Typst diagrams in `docs/diagrams/` to PNGs under `docs/static/diagrams/`."""

load("common.star", "mise_task_env", "mise_tool")


def build_diagrams():
    """Compile every diagram `.typ` file (excluding `theme.typ`) into `docs/static/diagrams/*.png`."""
    mise_task_env()
    typst = mise_tool("typst")
    if not fs.exists("docs/static/diagrams"):
        run("mkdir", "-p", "docs/static/diagrams", expect=[0])
    for source in fs.glob("docs/diagrams/*.typ"):
        name = source.rpartition("/")[2]
        if name == "theme.typ":
            continue
        stem = name.removesuffix(".typ")
        out = "docs/static/diagrams/" + stem + ".png"
        run(
            typst,
            "compile",
            "--root",
            ".",
            "--ppi",
            "220",
            source,
            out,
            always=not fs.exists(out),
            stream=True,
            expect=[0],
        )

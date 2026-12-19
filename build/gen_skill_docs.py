#!/usr/bin/env python3
# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: AGPL-3.0-only

"""Generate the Zola page of the agent skill from `crates/kizz/skill/SKILL.md`.

Writes `docs/content/skill/_index.md`: Zola front matter, a short fixed
introduction, and then the skill's body verbatim (everything after its
frontmatter), with the version placeholder replaced by the version of
`crates/kizz/Cargo.toml`. This is the text that `kizz skill` prints, without
its frontmatter.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import sys
import tomllib

REPO_ROOT = Path(__file__).resolve().parent.parent
SKILL_PATH = REPO_ROOT / "crates" / "kizz" / "skill" / "SKILL.md"
CARGO_TOML = REPO_ROOT / "crates" / "kizz" / "Cargo.toml"
OUT_DIR = REPO_ROOT / "docs" / "content" / "skill"

VERSION_PLACEHOLDER = "{{kizz_version}}"
FRONTMATTER_DELIMITER = "---\n"

HEADER = """+++
title = "Agent skill"
weight = 6
+++

<!-- Generated from crates/kizz/skill/SKILL.md by build/gen_skill_docs.py. Do not edit by hand. -->

This page shows the agent skill of kizz {version}: a short guide to `kizz.md` and kizz for AI coding agents.
`kizz skill` prints the skill of the installed kizz, with its frontmatter, to standard output.
`kizz skill --install <dir>` writes a small stub skill to `<dir>/kizz/SKILL.md`
that tells an agent to run `kizz skill` and follow its output.
"""


def fail(message: str) -> None:
    """Print `message` as an error and exit with status 1."""
    print(f"error: {message}", file=sys.stderr)
    sys.exit(1)


def read_version() -> str:
    """Return the `version` of the `[package]` table of `crates/kizz/Cargo.toml`."""
    with CARGO_TOML.open("rb") as file:
        manifest = tomllib.load(file)
    version = manifest.get("package", {}).get("version")
    if not isinstance(version, str):
        fail(f"{CARGO_TOML}: no string `version` in `[package]`")
    return version


def skill_body(source: str) -> str:
    """Return everything after the frontmatter of `source`."""
    if not source.startswith(FRONTMATTER_DELIMITER):
        fail(f"{SKILL_PATH}: the file does not start with frontmatter (`---`)")
    end = source.find("\n" + FRONTMATTER_DELIMITER, len(FRONTMATTER_DELIMITER) - 1)
    if end < 0:
        fail(f"{SKILL_PATH}: the frontmatter has no closing `---`")
    return source[end + 1 + len(FRONTMATTER_DELIMITER) :]


def render_page(source: str, version: str) -> str:
    """Render the page from the skill's source and the version of kizz."""
    body = skill_body(source)
    if VERSION_PLACEHOLDER not in body:
        fail(f"{SKILL_PATH}: the body has no version placeholder {VERSION_PLACEHOLDER}")
    return HEADER.format(version=version) + body.replace(VERSION_PLACEHOLDER, version)


def write_if_changed(path: Path, content: str) -> None:
    """Write `content` to `path` only when the file is missing or differs."""
    if path.exists() and path.read_text(encoding="utf-8") == content:
        return
    path.write_text(content, encoding="utf-8")


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate the Zola page of the agent skill.")
    parser.add_argument(
        "--out",
        type=Path,
        default=OUT_DIR,
        help="Output directory for the generated page (default: docs/content/skill).",
    )
    args = parser.parse_args()
    out_dir: Path = args.out

    page = render_page(SKILL_PATH.read_text(encoding="utf-8"), read_version())
    out_dir.mkdir(parents=True, exist_ok=True)
    write_if_changed(out_dir / "_index.md", page)


if __name__ == "__main__":
    main()

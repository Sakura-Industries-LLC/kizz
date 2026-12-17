#!/usr/bin/env python3
# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: AGPL-3.0-only

"""Generate the Zola Standard Library Appendix from `stdlib/**/*.star`.

Parses every `.star` module under `stdlib/` using Python's `ast` module and
writes Markdown pages into `docs/content/stdlib/`. Only module docstrings,
public constant definitions/comments, and public function signatures/docstrings
are emitted—function bodies are never included.
"""

from __future__ import annotations

import argparse
import ast
from dataclasses import dataclass
from pathlib import Path
import re
import textwrap

REPO_ROOT = Path(__file__).resolve().parent.parent
STDLIB_DIR = REPO_ROOT / "stdlib"
OUT_DIR = REPO_ROOT / "docs" / "content" / "stdlib"

SECTION_LABELS = {
    "Args": "Arguments",
    "Arguments": "Arguments",
    "Returns": "Returns",
    "Fails": "Fails",
    "Raises": "Fails",
    "Note": "Notes",
    "Notes": "Notes",
    "Example": "Example",
    "Examples": "Examples",
}

SECTION_HEADER_RE = re.compile(r"^(" + "|".join(SECTION_LABELS) + r"):\s*$")
ARG_LINE_RE = re.compile(r"^(\*{0,2}[A-Za-z_][A-Za-z0-9_]*):\s*(.*)$")


@dataclass
class ConstantDoc:
    name: str
    value: str
    doc: str


@dataclass
class FunctionDoc:
    name: str
    signature: str
    summary: str
    doc: str


@dataclass
class ModuleDoc:
    rel_path: str
    slug: str
    summary: str
    doc: str
    constants: list[ConstantDoc]
    functions: list[FunctionDoc]


def _extract_preceding_comment(lines: list[str], lineno: int) -> str:
    """Return the contiguous `#` comment block directly above 1-based `lineno`."""
    collected: list[str] = []
    idx = lineno - 2
    while idx >= 0:
        stripped = lines[idx].strip()
        if not stripped.startswith("#"):
            break
        if "Copyright (c)" in stripped or "SPDX-License-Identifier:" in stripped:
            break
        text = stripped[1:]
        if text.startswith(" "):
            text = text[1:]
        collected.append(text)
        idx -= 1
    collected.reverse()
    # Trim leading/trailing empty comment lines.
    while collected and not collected[0]:
        collected.pop(0)
    while collected and not collected[-1]:
        collected.pop()
    return "\n".join(collected)


def _expr_source(source: str, node: ast.expr) -> str:
    """Return the original source text for `node`, falling back to `ast.unparse`."""
    segment = ast.get_source_segment(source, node)
    return segment if segment is not None else ast.unparse(node)


def _format_signature(source: str, node: ast.FunctionDef) -> str:
    """Format a function's `def name(...)` signature without its body."""
    args = node.args
    parts: list[str] = []

    pos_args = list(args.posonlyargs) + list(args.args)
    num_defaults = len(args.defaults)
    default_offset = len(pos_args) - num_defaults

    for i, arg in enumerate(pos_args):
        text = arg.arg
        if i >= default_offset:
            default_expr = _expr_source(source, args.defaults[i - default_offset])
            text += f"={default_expr}"
        parts.append(text)
        if args.posonlyargs and i == len(args.posonlyargs) - 1:
            parts.append("/")

    if args.vararg:
        parts.append(f"*{args.vararg.arg}")
    elif args.kwonlyargs:
        parts.append("*")

    for kwarg, default in zip(args.kwonlyargs, args.kw_defaults):
        text = kwarg.arg
        if default is not None:
            text += f"={_expr_source(source, default)}"
        parts.append(text)

    if args.kwarg:
        parts.append(f"**{args.kwarg.arg}")

    one_line = f"def {node.name}({', '.join(parts)})"
    if len(one_line) <= 100 or not parts:
        return one_line
    indented = ",\n".join(f"    {part}" for part in parts)
    return f"def {node.name}(\n{indented},\n)"


def _format_constant_value(source: str, node: ast.expr) -> str:
    """Render a constant's value expression preserving original Starlark quotes."""
    return _expr_source(source, node)


def _first_paragraph(doc: str) -> str:
    """Return the first paragraph of `doc` joined onto a single line."""
    para: list[str] = []
    for line in doc.splitlines():
        stripped = line.strip()
        if not stripped:
            if para:
                break
            continue
        para.append(stripped)
    return " ".join(para)


def _render_args_section(body_lines: list[str]) -> str:
    """Parse Google-style `Args:` lines into a Markdown bullet list."""
    dedented = textwrap.dedent("\n".join(body_lines)).splitlines()
    items: list[tuple[str, list[str]]] = []

    for line in dedented:
        if not line.strip():
            continue
        if not line.startswith(" ") and not line.startswith("\t"):
            match = ARG_LINE_RE.match(line)
            if match:
                name, desc = match.group(1), match.group(2).strip()
                items.append((name, [desc] if desc else []))
                continue
        if items:
            items[-1][1].append(line.strip())

    rendered = []
    for name, desc_parts in items:
        desc = " ".join(desc_parts)
        rendered.append(f"* `{name}`: {desc}")
    return "\n".join(rendered)


def _render_docstring(doc: str) -> str:
    """Convert a Google/pydoc-style docstring into clean Markdown."""
    if not doc:
        return ""

    lines = doc.splitlines()
    intro_lines: list[str] = []
    sections: list[tuple[str, list[str]]] = []
    current_section: str | None = None
    current_body: list[str] = []

    in_fence = False
    for line in lines:
        if line.strip().startswith("```"):
            in_fence = not in_fence

        if not in_fence:
            match = SECTION_HEADER_RE.match(line.strip())
            if match and not line.startswith(" "):
                if current_section is not None:
                    sections.append((current_section, current_body))
                current_section = match.group(1)
                current_body = []
                continue

        if current_section is None:
            intro_lines.append(line)
        else:
            current_body.append(line)

    if current_section is not None:
        sections.append((current_section, current_body))

    out_parts: list[str] = []
    intro = "\n".join(intro_lines).strip()
    if intro:
        out_parts.append(intro)

    for key, body in sections:
        label = SECTION_LABELS[key]
        if key in ("Args", "Arguments"):
            rendered_args = _render_args_section(body)
            if rendered_args:
                out_parts.append(f"**{label}**\n\n{rendered_args}")
        else:
            dedented = textwrap.dedent("\n".join(body)).strip()
            if dedented:
                out_parts.append(f"**{label}**\n\n{dedented}")

    return "\n\n".join(out_parts)


def parse_module(path: Path) -> ModuleDoc:
    """Parse one `.star` file under `stdlib/` into a `ModuleDoc`."""
    source = path.read_text(encoding="utf-8")
    lines = source.splitlines()
    tree = ast.parse(source, filename=str(path))

    rel_path = path.relative_to(STDLIB_DIR).as_posix()
    slug = rel_path.removesuffix(".star").replace("/", "-")

    raw_doc = ast.get_docstring(tree) or ""
    summary = _first_paragraph(raw_doc)
    doc = _render_docstring(raw_doc)

    constants: list[ConstantDoc] = []
    functions: list[FunctionDoc] = []

    for node in tree.body:
        if isinstance(node, ast.Assign):
            for target in node.targets:
                if isinstance(target, ast.Name) and not target.id.startswith("_"):
                    constants.append(
                        ConstantDoc(
                            name=target.id,
                            value=_format_constant_value(source, node.value),
                            doc=_extract_preceding_comment(lines, node.lineno),
                        )
                    )
        elif isinstance(node, ast.FunctionDef) and not node.name.startswith("_"):
            fn_doc = ast.get_docstring(node) or ""
            functions.append(
                FunctionDoc(
                    name=node.name,
                    signature=_format_signature(source, node),
                    summary=_first_paragraph(fn_doc),
                    doc=_render_docstring(fn_doc),
                )
            )

    return ModuleDoc(
        rel_path=rel_path,
        slug=slug,
        summary=summary,
        doc=doc,
        constants=constants,
        functions=functions,
    )


def render_module_page(module: ModuleDoc, weight: int) -> str:
    """Render the Zola Markdown page for a single stdlib module."""
    out: list[str] = [
        "+++",
        f'title = "{module.rel_path}"',
        f"weight = {weight}",
        "+++",
        "",
        "<!-- Generated from stdlib/" + module.rel_path + " by build/gen_stdlib_docs.py. Do not edit by hand. -->",
        "",
    ]

    if module.doc:
        out.append(module.doc)
        out.append("")

    # Quick loading reference
    sample_symbols = [fn.name for fn in module.functions[:2]] or [c.name for c in module.constants[:2]]
    symbol_args = ", ".join(f'"{sym}"' for sym in sample_symbols)
    out.extend(
        [
            "## Loading",
            "",
            "```starlark",
            f'# Remote (pinned to a release tag or full commit SHA)',
            f'load("github://Sakura-Industries-LLC/kizz//stdlib/{module.rel_path}?ref=<tag>", {symbol_args})',
            "",
            "# Local copy inside your repository",
            f'load("stdlib/{module.rel_path}", {symbol_args})',
            "```",
            "",
        ]
    )

    # Summary table of exported symbols
    out.append("## Summary")
    out.append("")
    out.append("| Symbol | Kind | Description |")
    out.append("| --- | --- | --- |")
    for const in module.constants:
        first = _first_paragraph(const.doc)
        out.append(f"| [`{const.name}`](#{const.name.lower().replace('_', '-')}) | constant | {first} |")
    for fn in module.functions:
        out.append(f"| [`{fn.name}()`](#{fn.name.lower().replace('_', '-')}) | function | {fn.summary} |")
    out.append("")

    if module.constants:
        out.append("## Constants")
        out.append("")
        for const in module.constants:
            out.append(f"### `{const.name}`")
            out.append("")
            out.append("```starlark")
            out.append(f"{const.name} = {const.value}")
            out.append("```")
            out.append("")
            if const.doc:
                out.append(const.doc)
                out.append("")

    if module.functions:
        out.append("## Functions")
        out.append("")
        for fn in module.functions:
            out.append(f"### `{fn.name}`")
            out.append("")
            out.append("```starlark")
            out.append(fn.signature)
            out.append("```")
            out.append("")
            if fn.doc:
                out.append(fn.doc)
                out.append("")

    return "\n".join(out).rstrip() + "\n"


def render_index_page(modules: list[ModuleDoc]) -> str:
    """Render `docs/content/stdlib/_index.md`."""
    out: list[str] = [
        "+++",
        'title = "Standard library appendix"',
        "weight = 4",
        'sort_by = "weight"',
        "+++",
        "",
        "<!-- Generated from stdlib/**/*.star by build/gen_stdlib_docs.py. Do not edit by hand. -->",
        "",
        "This appendix documents every module, constant, and function in the kizz Starlark standard library (`stdlib/`).",
        "It is generated directly from the module docstrings and function documentation in `stdlib/`.",
        "",
        "For an overview of how the standard library works, how to pin remote module URLs, and usage patterns,",
        "see [The standard library](@/guide/stdlib.md).",
        "All files under `stdlib/` are licensed under **Apache-2.0**, so you can load or vendor them into any project",
        "without taking on AGPL obligations.",
        "",
        "## Modules",
        "",
    ]

    for module in modules:
        out.append(f"### [`stdlib/{module.rel_path}`](@/stdlib/{module.slug}.md)")
        out.append("")
        if module.summary:
            out.append(module.summary)
            out.append("")
        symbols: list[str] = []
        for const in module.constants:
            symbols.append(f"[`{const.name}`](@/stdlib/{module.slug}.md#{const.name.lower().replace('_', '-')})")
        for fn in module.functions:
            symbols.append(f"[`{fn.name}()`](@/stdlib/{module.slug}.md#{fn.name.lower().replace('_', '-')})")
        if symbols:
            out.append("Exports: " + ", ".join(symbols))
            out.append("")

    return "\n".join(out).rstrip() + "\n"


def write_if_changed(path: Path, content: str) -> None:
    """Write `content` to `path` only when the file is missing or differs."""
    if path.exists() and path.read_text(encoding="utf-8") == content:
        return
    path.write_text(content, encoding="utf-8")


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate the Zola Standard Library Appendix.")
    parser.add_argument(
        "--out",
        type=Path,
        default=OUT_DIR,
        help="Output directory for generated Markdown pages (default: docs/content/stdlib).",
    )
    args = parser.parse_args()
    out_dir: Path = args.out

    star_files = sorted(STDLIB_DIR.rglob("*.star"))
    modules = [parse_module(path) for path in star_files]

    out_dir.mkdir(parents=True, exist_ok=True)

    expected_files: set[Path] = set()

    index_path = out_dir / "_index.md"
    write_if_changed(index_path, render_index_page(modules))
    expected_files.add(index_path)

    for weight, module in enumerate(modules, start=1):
        page_path = out_dir / f"{module.slug}.md"
        write_if_changed(page_path, render_module_page(module, weight=weight))
        expected_files.add(page_path)

    # Remove stale generated pages if a module was deleted or renamed.
    for existing in out_dir.glob("*.md"):
        if existing not in expected_files:
            existing.unlink()


if __name__ == "__main__":
    main()

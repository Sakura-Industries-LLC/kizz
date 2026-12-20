# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: Apache-2.0

"""Helpers for projects that pin their tools with mise.

Checks, or fixes, the version pins in the `[tools]` table of a project's
`mise.toml` against a reference `mise.toml`, such as the one that a
development container image ships. The project's file keeps its own backend
options (`os`, `bin_path`, and so on): only the version literals change.

The helper runs Python 3.11 or later (for `tomllib`) and nothing else.
Callers remain in control of the task environment (`env.inherit()` /
`env.set()`) and of when the check applies, for example only inside the
container whose reference file it reads.

Example:
    ```starlark
    load("github://Sakura-Industries-LLC/kizz//stdlib/tool/mise.star?ref=<tag>", "mise_pins")

    env.inherit("PATH")
    if fs.exists("/toolchain/mise.toml"):
        mise_pins("/toolchain/mise.toml", fix="fix" in task.selected)
    ```
"""

load("../language/python.star", "PYTHON_IGNORES")

# Compare and rewrite the [tools] pins of argv[1] against argv[2]; argv[3] is
# "check" or "fix". Exit 1 on any finding that remains.
# cspell:ignore keepends lstrip splitlines
_PINS_SCRIPT = r"""
import json, re, sys, tomllib

STRING = r'''(?:"(?:[^"\\\n]|\\.)*"|'[^'\n]*')'''
ASSIGNMENT = re.compile(rf"^[ \t]*(?P<key>{STRING}|[\w-]+)[ \t]*=[ \t]*(?P<value>.*)$")
INLINE_VERSION = re.compile(rf"(?:^|[,{{])[ \t]*version[ \t]*=[ \t]*(?P<pin>{STRING})")


def pin(value):
    if isinstance(value, dict):
        value = value.get("version")
    if not isinstance(value, str):
        raise ValueError("expected a version string or a table with a version string")
    return value


def rewrite(source, patches):
    pending = dict(patches)
    lines = source.splitlines(keepends=True)
    in_tools = False
    for index, line in enumerate(lines):
        if line.lstrip().startswith("["):
            in_tools = line.split("#", 1)[0].strip() == "[tools]"
        entry = ASSIGNMENT.match(line) if in_tools else None
        if not entry:
            continue
        name = next(iter(tomllib.loads(entry["key"] + " = 0")))
        if name not in pending:
            continue
        old, new = pending[name]
        value = entry["value"]
        if value.startswith("{"):
            match = INLINE_VERSION.search(value)
            span = match.span("pin") if match else None
        else:
            match = re.match(STRING, value)
            span = match.span() if match else None
        if span is None:
            continue
        start, end = (entry.start("value") + offset for offset in span)
        if tomllib.loads("v = " + line[start:end])["v"] == old:
            lines[index] = line[:start] + json.dumps(new, ensure_ascii=False) + line[end:]
            del pending[name]
    if pending:
        raise ValueError("cannot safely rewrite versions for: " + ", ".join(pending))
    return "".join(lines)


def sync(config_path, reference_path, fix):
    with open(config_path, encoding="utf-8") as file:
        source = file.read()
    config = tomllib.loads(source)
    tools = config.get("tools", {})
    with open(reference_path, "rb") as file:
        reference = tomllib.load(file).get("tools", {})
    patches = {}
    errors = False
    for name, value in tools.items():
        if name not in reference:
            print(f"{name}: the reference {reference_path} does not pin this tool", file=sys.stderr)
            errors = True
            continue
        try:
            actual, expected = pin(value), pin(reference[name])
        except ValueError as exc:
            print(f"{name}: {exc}", file=sys.stderr)
            errors = True
            continue
        if actual != expected:
            print(f"{name}: {config_path} pins {actual}; {reference_path} pins {expected}", file=sys.stderr)
            patches[name] = (actual, expected)
    if fix and patches:
        updated = rewrite(source, patches)
        for name, (_, expected) in patches.items():
            if isinstance(tools[name], dict):
                tools[name]["version"] = expected
            else:
                tools[name] = expected
        if tomllib.loads(updated) != config:
            raise ValueError("the version rewrite would change other TOML settings")
        with open(config_path, "w", encoding="utf-8") as file:
            file.write(updated)
    return int(errors or (bool(patches) and not fix))


try:
    sys.exit(sync(sys.argv[1], sys.argv[2], sys.argv[3] == "fix"))
except (OSError, KeyError, ValueError) as exc:
    print(f"cannot sync the mise pins: {exc}", file=sys.stderr)
    sys.exit(1)
"""


def mise_pins(reference, config="mise.toml", fix=False, python="python3", ignore=[], expect=[0], stream=True, **options):
    """Check or fix the `[tools]` version pins of `config` against `reference`.

    Every tool in `config` must also be pinned in `reference`, and to the same
    version. A pin is the plain version string or the `version` key of an
    inline table; other keys of an inline table are left alone. Each finding is
    reported on standard error, and the step fails when any remains.

    With `fix=True`, mismatched versions are rewritten in place, editing only
    the version literals of the flat `[tools]` table, and the step fails only
    for a tool that `reference` lacks or a pin it cannot read. The rewrite is
    refused when it would change anything else that the TOML file means.

    Args:
        reference: Path to the reference `mise.toml`.
        config: Path to the project's `mise.toml`. Defaults to `"mise.toml"`.
        fix: Whether to rewrite mismatched versions. Defaults to `False`.
        python: Python 3.11 or later executable name or path (resolved via
            `PATH` if bare). Defaults to `"python3"`.
        ignore: Additional ignore patterns appended to `PYTHON_IGNORES`.
            Defaults to `[]`.
        expect: Accepted exit codes passed to `run()`. Defaults to `[0]`.
        stream: Whether to stream command output live. Defaults to `True`.
        **options: Additional keyword arguments forwarded directly to `run()`.

    Returns:
        The `run_result` returned by `run()`.
    """
    mode = "fix" if fix else "check"
    return run(
        python,
        "-I",
        "-c",
        _PINS_SCRIPT,
        config,
        reference,
        mode,
        ignore=PYTHON_IGNORES + ignore,
        expect=expect,
        stream=stream,
        **options,
    )

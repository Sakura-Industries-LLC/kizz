# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: Apache-2.0

"""Helpers for Python projects and scripts.

Provides ignore patterns for Python bytecode caches, a runner for scripts on
the installed interpreter, a `uv run` wrapper for isolated script execution,
and a helper for reading `[project].version` from `pyproject.toml`.

Callers remain in control of the task environment (`env.inherit()` / `env.set()`),
`network` rules, and all other `run()` keyword options. Command helpers default
to `expect=[0]` and `stream=True`.

Example:
    ```starlark
    load("github://Sakura-Industries-LLC/kizz//stdlib/language/python.star?ref=<tag>", "pyproject_version", "uv_run")

    env.inherit("PATH", "HOME")
    uv_run("scripts/generate.py", "--check")
    print(pyproject_version())
    ```
"""

# Ignore patterns for Python's transient bytecode caches.
#
# The first pattern ignores every `__pycache__` directory and its contents.
# The second ignores directory listings of package directories under
# `lib/python<version>` (paths without a dot in any component), where
# `__pycache__` subdirectories appear and disappear during execution. Individual
# module files (`*.py`, `*.so`) remain tracked as inputs.
PYTHON_IGNORES = [
    "re:/__pycache__(/|$)",
    "re:/lib/python[0-9.]+(/[^/.]+)*$",
]

# Print `[project].version` from the pyproject file named by argv[1], or exit 3.
_VERSION_SCRIPT = """
import sys, tomllib
with open(sys.argv[1], "rb") as file:
    version = tomllib.load(file).get("project", {}).get("version")
if not isinstance(version, str):
    sys.exit(3)
print(version)
"""


def python_run(script, *args, python="python3", ignore=[], expect=[0], stream=True, **options):
    """Run a Python script with the installed interpreter.

    Executes `<python> <script> <args>` with `PYTHON_IGNORES` merged into
    `ignore`, so the interpreter's bytecode caches never become inputs or
    outputs of the step. Unlike `uv_run()`, it needs nothing but Python, and
    the script's own directory stays on `sys.path`, so a script can import the
    modules beside it.

    Args:
        script: Path to the Python script to execute.
        *args: Positional arguments forwarded to `script`.
        python: Python executable name or path (resolved via `PATH` if bare).
            Defaults to `"python3"`.
        ignore: Additional ignore patterns appended to `PYTHON_IGNORES`.
            Defaults to `[]`.
        expect: Accepted exit codes passed to `run()`. Defaults to `[0]`.
        stream: Whether to stream command output live. Defaults to `True`.
        **options: Additional keyword arguments forwarded directly to `run()`.

    Returns:
        The `run_result` returned by `run()`.
    """
    return run(python, script, args, ignore=PYTHON_IGNORES + ignore, expect=expect, stream=stream, **options)


def uv_run(script, *args, ignore=[], expect=[0], stream=True, **options):
    """Run a Python script with `uv run` in isolated, cache-free mode.

    Executes `uv run --no-project --no-python-downloads --no-cache <script> <args>`
    with `PYTHON_IGNORES` merged into `ignore`.

    Args:
        script: Path to the Python script to execute.
        *args: Positional arguments forwarded to `script`.
        ignore: Additional ignore patterns appended to `PYTHON_IGNORES`.
            Defaults to `[]`.
        expect: Accepted exit codes passed to `run()`. Defaults to `[0]`.
        stream: Whether to stream command output live. Defaults to `True`.
        **options: Additional keyword arguments forwarded directly to `run()`.

    Returns:
        The `run_result` returned by `run()`.
    """
    return run(
        "uv",
        "run",
        "--no-project",
        "--no-python-downloads",
        "--no-cache",
        script,
        args,
        ignore=PYTHON_IGNORES + ignore,
        expect=expect,
        stream=stream,
        **options,
    )


def pyproject_version(path="pyproject.toml", python="python3", ignore=[], expect=[0], **options):
    """Read `[project].version` from a `pyproject.toml` file.

    Runs `python -I` using the standard-library `tomllib` module (requires
    Python 3.11 or later) with `PYTHON_IGNORES` applied.

    Args:
        path: Path to the `pyproject.toml` file. Defaults to `"pyproject.toml"`.
        python: Python executable name or path (resolved via `PATH` if bare).
            Defaults to `"python3"`.
        ignore: Additional ignore patterns appended to `PYTHON_IGNORES`.
            Defaults to `[]`.
        expect: Accepted exit codes passed to `run()`. Exit code `3` (used
            internally to signal a missing version) is automatically added
            unless `expect` is `None`. Defaults to `[0]`.
        **options: Additional keyword arguments forwarded directly to `run()`.

    Returns:
        The trimmed version string from `[project].version`.

    Fails:
        If `path` does not contain a string `[project].version` field, or if the
        Python process exits with an unexpected status.
    """
    run_expect = None if expect == None else list(expect) + [3]
    result = run(python, "-I", "-c", _VERSION_SCRIPT, path, ignore=PYTHON_IGNORES + ignore, expect=run_expect, **options)
    if result.rc == 3:
        fail("pyproject_version: the file", repr(path), "has no string [project].version")
    return result.stdout.strip()

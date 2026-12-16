# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: Apache-2.0

"""Helpers for Python projects, built only on kizz's generic primitives.

The caller chooses the task environment, the `network` rules and every other
option of `run()`; the helpers only default `expect` to `[0]` and `stream` to `True`.
"""

# Python's bytecode caches are transient: the interpreter rebuilds them by itself,
# so they are neither inputs nor outputs of the build.
# The first pattern leaves out every `__pycache__` directory and its content.
# The second leaves out the entry lists of the directories of a Python library, where a `__pycache__` appears and
# disappears: it matches only paths below `lib/python<version>` without a dot in any component, which are its package
# directories. The modules themselves (`*.py`, `*.so`) stay inputs.
PYTHON_IGNORES = [
    "re:/__pycache__(/|$)",
    "re:/lib/python[0-9.]+(/[^/.]+)*$",
]

# Print `[project].version` of the pyproject file named by the first argument, or exit with 3.
_VERSION_SCRIPT = """
import sys, tomllib
with open(sys.argv[1], "rb") as file:
    version = tomllib.load(file).get("project", {}).get("version")
if not isinstance(version, str):
    sys.exit(3)
print(version)
"""


def uv_run(script, *args, ignore=[], expect=[0], stream=True, **options):
    """Run `script` with `args` through `uv run --no-project --no-python-downloads --no-cache`.

    It ignores `PYTHON_IGNORES` and `ignore`; every other keyword argument goes to `run()`, whose result it returns.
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
    """Return `[project].version` of the pyproject file `path`, read by `python`'s `tomllib` (Python 3.11 or later).

    A file without a string version fails the task and names the file. The helper adds exit code 3 (no version) to
    `expect` unless it is `None`; every other keyword argument goes to `run()`.
    """
    run_expect = None if expect == None else list(expect) + [3]
    result = run(python, "-I", "-c", _VERSION_SCRIPT, path, ignore=PYTHON_IGNORES + ignore, expect=run_expect, **options)
    if result.rc == 3:
        fail("pyproject_version: the file", repr(path), "has no string [project].version")
    return result.stdout.strip()

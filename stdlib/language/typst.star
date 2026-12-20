# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: Apache-2.0

"""Helpers for documents written in Typst.

Typst downloads the packages that a document imports from its package
registry into its own cache, and can download them again by itself. An import
names the exact version of its package, so the cache is neither an input nor an
output of the build: `typst_ignores()` leaves it out of the step's record, and
`TYPST_PACKAGES` is the host to allow for the downloads.

Callers remain in control of the task environment (`env.inherit()` /
`env.set()`), `network` rules, and all other `run()` keyword options. Command
helpers default to `expect=[0]` and `stream=True`.

Example:
    ```starlark
    load("github://Sakura-Industries-LLC/kizz//stdlib/language/typst.star?ref=<tag>", "TYPST_PACKAGES", "typst_compile")

    env.inherit("PATH", "HOME", "XDG_CACHE_HOME")
    typst_compile("main.typ", "_book/main.pdf", network=TYPST_PACKAGES)
    ```
"""

# Network allow-list rules for Typst's package registry, from which `typst`
# downloads the `@preview` packages that a document imports. Typst's release
# binaries are linked with musl, whose `getaddrinfo` sorts the addresses of a
# name by connecting a UDP socket to port 65535 of each, which sends nothing;
# the second rule allows that probe.
TYPST_PACKAGES = ["packages.typst.org", "UDP:packages.typst.org:65535"]


def typst_ignores(cache_dir=None):
    """Return `ignore` patterns for Typst's package cache.

    Args:
        cache_dir: Path to Typst's package cache. Defaults to `typst` in the
            task's `XDG_CACHE_HOME` when that is absolute, or else to
            `"$HOME/.cache/typst"` when `HOME` is set.

    Returns:
        A list of glob patterns to pass to `run(..., ignore=...)`, empty when
        no cache directory is known.
    """
    if cache_dir == None:
        cache_home = env.get("XDG_CACHE_HOME", "")
        if cache_home.startswith("/"):
            cache_dir = cache_home + "/typst"
        elif env.get("HOME"):
            cache_dir = env.get("HOME") + "/.cache/typst"
    if not cache_dir:
        return []
    return [cache_dir, cache_dir + "/**"]


def typst_compile(source, output, root=None, inputs={}, program="typst", ignore=[], expect=[0], stream=True, **options):
    """Compile a Typst document with `typst compile`, ignoring its package cache.

    Runs `<program> compile [--root <root>] [--input key=value ...] <source>
    <output>` with `typst_ignores()` merged into `ignore`. The output format
    follows the extension of `output`, as with `typst` itself. Give
    `network=TYPST_PACKAGES` when the document imports packages that may be
    missing from the cache.

    Args:
        source: Path to the main `.typ` file.
        output: Path of the file to write, such as `"_book/main.pdf"`.
        root: Optional project root passed as `--root`, which bounds the files
            that the document can read. Defaults to `None` (Typst's default,
            the directory of `source`).
        inputs: Optional dict of `sys.inputs` values passed as `--input
            key=value`, in sorted key order. Defaults to `{}`.
        program: Executable name or path of Typst. Defaults to `"typst"`.
        ignore: Additional ignore patterns appended to `typst_ignores()`.
            Defaults to `[]`.
        expect: Accepted exit codes passed to `run()`. Defaults to `[0]`.
        stream: Whether to stream command output live. Defaults to `True`.
        **options: Additional keyword arguments forwarded directly to `run()`.

    Returns:
        The `run_result` returned by `run()`.
    """
    root_args = ["--root", root] if root != None else []
    input_args = []
    for key in sorted(inputs.keys()):
        input_args.extend(["--input", key + "=" + inputs[key]])
    return run(
        program,
        "compile",
        root_args,
        input_args,
        source,
        output,
        ignore=typst_ignores() + ignore,
        expect=expect,
        stream=stream,
        **options,
    )

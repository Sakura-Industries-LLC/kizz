# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: Apache-2.0

"""Helpers for tasks that run kizz itself.

A task can start a nested `kizz build`, `kizz why` or other kizz command,
directly or in a container, for example to run the project's build in a pinned
development image. The nested kizz runs untraced, because Linux allows only
one `ptrace` tracer per process, and the outer kizz holds a lock on its own
cache, so a nested kizz on the same machine needs another cache directory.

Callers remain in control of the task environment (`env.inherit()` /
`env.set()`): the nested kizz sees only what the task inherits, so inherit
what the nested build's tasks need, such as `PATH` and `HOME`.

Example:
    ```starlark
    load("github://Sakura-Industries-LLC/kizz//stdlib/tool/kizz.star?ref=<tag>", "container_kizz", "nested_kizz")

    env.inherit("PATH", "HOME")
    if env.caller("IN_DEV_CONTAINER") == "1":
        nested_kizz("build", "fix", "ci")
    else:
        container_kizz("ghcr.io/example/dev:latest", "build", "fix", "ci")
    ```
"""

load("container.star", "container_run")


def kizz_cache_dir():
    """Return the cache directory of the kizz that runs this task.

    That is the caller's `KIZZ_CACHE_DIR`, or else `kizz` in the caller's
    `XDG_CACHE_HOME` when that is absolute, or else `$HOME/.cache/kizz`, the
    order in which kizz itself chooses its cache.

    Returns:
        The absolute path of the cache directory.

    Fails:
        If none of `KIZZ_CACHE_DIR`, an absolute `XDG_CACHE_HOME`, and `HOME`
        is set.
    """
    cache = env.caller("KIZZ_CACHE_DIR", "")
    if cache:
        return cache
    cache_home = env.caller("XDG_CACHE_HOME", "")
    if not cache_home.startswith("/"):
        home = env.caller("HOME", "")
        if not home:
            fail("kizz_cache_dir: none of KIZZ_CACHE_DIR, XDG_CACHE_HOME and HOME is set")
        cache_home = home + "/.cache"
    return cache_home + "/kizz"


def nested_kizz(*args, cache=None, subdir="nested", program="kizz", env=None, expect=[0], stream=True, **options):
    """Run a nested kizz command, untraced, with its own cache.

    Runs `<program> <args>` with `untraced=True` and `KIZZ_CACHE_DIR` set to
    `cache`, merged over `env`. The nested kizz takes the lock of that cache,
    so it must differ from the cache of the kizz that runs the task, which
    holds its own lock until the build ends.

    Args:
        *args: Arguments of kizz, such as `"build", "fix", "ci"` (lists are
            flattened by `run()`).
        cache: Cache directory of the nested kizz. Defaults to `subdir` in
            `kizz_cache_dir()`.
        subdir: Name of the default cache's subdirectory. Defaults to
            `"nested"`.
        program: Executable name or path of kizz. Defaults to `"kizz"`.
        env: Optional dict of per-command environment overrides. Defaults to
            `None`.
        expect: Accepted exit codes passed to `run()`. Defaults to `[0]`.
        stream: Whether to stream command output live. Defaults to `True`.
        **options: Additional keyword arguments forwarded directly to `run()`.

    Returns:
        The `run_result` returned by `run()`.
    """
    variables = dict(env or {})
    variables["KIZZ_CACHE_DIR"] = cache if cache != None else kizz_cache_dir() + "/" + subdir
    return run(program, args, env=variables, untraced=True, expect=expect, stream=stream, **options)


def container_kizz(
    image,
    *args,
    project=None,
    mount="/repo",
    cache=".cache/kizz/container",
    environment={},
    volumes=[],
    program="kizz",
    **options,
):
    """Run a kizz command in a container, on the project mounted read-write.

    Mounts `project` at `mount`, works there, and points the container's
    `KIZZ_CACHE_DIR` at `cache` below `mount`, so the cache lives in the
    project and later containers reuse it. Keep `cache` in a Git-ignored
    directory, and give the container a fixed `hostname` so that the cached
    records of one container stay valid in the next. The step runs untraced.

    Relative `load()` paths that leave `project` do not resolve inside the
    container, since only `project` is mounted; load such modules by URL.

    Args:
        image: Image reference that has kizz and the build's tools.
        *args: Arguments of kizz, such as `"build", "ci"`.
        project: Directory to mount. Defaults to the task directory.
        mount: Where `project` is mounted in the container. Defaults to
            `"/repo"`.
        cache: The container's cache directory, relative to `mount`. Defaults
            to `".cache/kizz/container"`.
        environment: Further variables for the container, as for
            `container_run()`. Defaults to `{}`.
        volumes: Further `-v` values. Defaults to `[]`.
        program: Executable name or path of kizz in the container. Defaults
            to `"kizz"`.
        **options: Additional keyword arguments forwarded to
            `container_run()`, such as `runtime`, `hostname` and `extra`.

    Returns:
        The `run_result` returned by `run()`.
    """
    variables = {"KIZZ_CACHE_DIR": mount + "/" + cache}
    variables.update(environment)
    return container_run(
        image,
        program,
        args,
        workdir=mount,
        volumes=[(project if project != None else task.dir) + ":" + mount + ":rw"] + volumes,
        environment=variables,
        untraced=True,
        **options,
    )

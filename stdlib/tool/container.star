# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: Apache-2.0

"""Helpers for running commands in an OCI container with Podman or Docker.

`container_run()` builds one `<runtime> run --rm ...` command from keyword
arguments, and `ssh_agent_args()` returns the arguments that hand the caller's
SSH agent to the container.

A container runtime talks to its own service or user namespace, which kizz
cannot trace into, so a step that starts a container usually passes
`untraced=True`, and its task is `cache=never` or the build inside the
container is cached on its own.

Callers remain in control of the task environment (`env.inherit()` /
`env.set()`): the runtime itself needs `PATH`, and often `HOME`,
`XDG_RUNTIME_DIR` and its own variables, such as `CONTAINER_HOST` or
`DOCKER_HOST`.

Example:
    ```starlark
    load("github://Sakura-Industries-LLC/kizz//stdlib/tool/container.star?ref=<tag>", "container_run")

    env.inherit("PATH", "HOME", "XDG_RUNTIME_DIR")
    container_run(
        "docker.io/library/alpine:3",
        "ls",
        "/src",
        volumes=[task.dir + ":/src:ro"],
        untraced=True,
    )
    ```
"""

# Where `ssh_agent_args()` mounts the caller's SSH agent socket in the container.
SSH_AGENT_SOCKET = "/run/ssh-agent.sock"


def container_run(
    image,
    *command,
    runtime="podman",
    hostname=None,
    workdir=None,
    volumes=[],
    environment={},
    extra=[],
    interactive=False,
    expect=[0],
    stream=True,
    **options,
):
    """Run `command` in a new container of `image`, removed when it exits.

    Runs `<runtime> run --rm [-it] [--hostname <hostname>] [-v <volume> ...]
    [-w <workdir>] [-e ...] <extra> <image> <command>`.

    Args:
        image: Image reference, such as `"docker.io/library/alpine:3"`.
        *command: The command and its arguments inside the container (lists are
            flattened by `run()`). Empty runs the image's default command.
        runtime: Container runtime executable, such as `"podman"` or
            `"docker"`. Defaults to `"podman"`.
        hostname: Optional host name of the container. A fixed name keeps
            tools that record the host name, such as a kizz cache, stable
            across containers. Defaults to `None`.
        workdir: Optional working directory inside the container. Defaults to
            `None` (the image's own).
        volumes: List of `-v` values, such as `"/src:/repo:rw"`. Defaults to
            `[]`.
        environment: Dict of variables to set in the container. A string value
            is passed as `-e NAME=value`; a value of `None` as `-e NAME`, which
            copies the runtime's own value of `NAME`, so the task must inherit
            it. Passed in sorted key order. Defaults to `{}`.
        extra: Further arguments for `<runtime> run`, placed before `image`.
            Defaults to `[]`.
        interactive: Whether to pass `-it` and run the command with
            `interactive=True`, so that it takes the terminal. Only an
            interactive task can do this. Defaults to `False`.
        expect: Accepted exit codes passed to `run()`. Defaults to `[0]`.
        stream: Whether to stream command output live. Defaults to `True`.
        **options: Additional keyword arguments forwarded directly to `run()`,
            such as `untraced`.

    Returns:
        The `run_result` returned by `run()`.
    """
    args = ["run", "--rm"]
    if interactive:
        args.append("-it")
    if hostname != None:
        args.extend(["--hostname", hostname])
    for volume in volumes:
        args.extend(["-v", volume])
    if workdir != None:
        args.extend(["-w", workdir])
    for name in sorted(environment.keys()):
        value = environment[name]
        args.extend(["-e", name if value == None else name + "=" + value])
    if interactive:
        options["interactive"] = True
    return run(runtime, args, extra, image, command, expect=expect, stream=stream, **options)


def ssh_agent_args(known_hosts=True):
    """Return `container_run()` arguments that hand the caller's SSH agent to the container.

    When the caller environment sets `SSH_AUTH_SOCK` to an absolute path, the
    socket is mounted at `SSH_AGENT_SOCKET` and the container's
    `SSH_AUTH_SOCK` names it. With `known_hosts`, the caller's
    `~/.ssh/known_hosts`, or else the system's `/etc/ssh/ssh_known_hosts`, is
    mounted read-only at `/etc/ssh/ssh_known_hosts`, where OpenSSH reads the
    global known hosts, so that host keys are checked inside the container.

    Args:
        known_hosts: Whether to mount a known-hosts file as well. Defaults to
            `True`.

    Returns:
        A list of arguments to pass as `extra`, empty when `SSH_AUTH_SOCK` is
        unset or relative.
    """
    agent = env.caller("SSH_AUTH_SOCK", "")
    if not agent.startswith("/"):
        return []
    args = ["-v", agent + ":" + SSH_AGENT_SOCKET, "-e", "SSH_AUTH_SOCK=" + SSH_AGENT_SOCKET]
    if known_hosts:
        home = env.caller("HOME", "")
        user_hosts = home + "/.ssh/known_hosts" if home.startswith("/") else ""
        if user_hosts and fs.exists(user_hosts):
            args.extend(["-v", user_hosts + ":/etc/ssh/ssh_known_hosts:ro"])
        elif fs.exists("/etc/ssh/ssh_known_hosts"):
            args.extend(["-v", "/etc/ssh/ssh_known_hosts:/etc/ssh/ssh_known_hosts:ro"])
    return args

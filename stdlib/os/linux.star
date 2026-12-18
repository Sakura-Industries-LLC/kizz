# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: Apache-2.0

"""Unix socket patterns for common Linux services.

Kizz refuses every connection to a Unix socket softly unless the command's
`sockets` option allows it. This module returns ready-made `sockets` patterns
for Linux services that build tools commonly need: the system's name
resolvers and the SSH agent.

Example:
    ```starlark
    load("github://Sakura-Industries-LLC/kizz//stdlib/os/linux.star?ref=<tag>", "ssh_agent_sockets")

    env.inherit("PATH", "HOME", "SSH_AUTH_SOCK")
    run("git", "ls-remote", "git@example.com:repo.git", network=True, sockets=ssh_agent_sockets(), expect=[0])
    ```
"""

# The sockets through which glibc looks names up outside DNS: the varlink
# socket of `systemd-resolved`, which `nss-resolve` uses, and the socket of
# `nscd`, each under `/run` and under `/var/run`.
_RESOLVER_SOCKETS = [
    "/run/systemd/resolve/io.systemd.Resolve",
    "/var/run/systemd/resolve/io.systemd.Resolve",
    "/run/nscd/socket",
    "/var/run/nscd/socket",
]

# The usual places of an SSH agent's socket: the agent of systemd's user
# session, the sockets that `ssh-agent` creates, and the SSH socket of
# `gpg-agent`.
_SSH_AGENT_GLOBS = [
    "/run/user/*/ssh-agent.socket",
    "/tmp/ssh-*/agent.*",
    "/run/user/*/gnupg/S.gpg-agent.ssh",
]

# The characters that a `sockets` path pattern treats as glob syntax. The
# backslash comes first, so that `_escape_glob()` does not escape its own
# escapes.
_GLOB_CHARACTERS = ["\\", "*", "?", "[", "]", "{", "}"]


def _escape_glob(path):
    for character in _GLOB_CHARACTERS:
        path = path.replace(character, "\\" + character)
    return path


def resolver_sockets():
    """Return the `sockets` patterns of the system's name resolver services.

    The patterns are the varlink socket of `systemd-resolved`
    (`/run/systemd/resolve/io.systemd.Resolve`), which glibc's `nss-resolve`
    uses, and the socket of `nscd` (`/run/nscd/socket`), each also under
    `/var/run`.

    Under the default `sockets=False`, kizz refuses these sockets like any
    other Unix socket, so glibc falls back to `/etc/hosts` and plain DNS, which
    kizz intercepts and records. Allowing them lets the command's lookups
    bypass kizz's DNS interception: under a list of `network` rules, the
    command's connections are still checked, through kizz's warm name cache;
    under `network=True`, those lookups are not recorded.

    Kizz matches patterns against the resolved socket path, so where
    `/var/run` is a link to `/run`, the `/run` patterns match both spellings.

    Returns:
        A list of four `sockets` path patterns.
    """
    return list(_RESOLVER_SOCKETS)


def ssh_agent_sockets():
    """Return the `sockets` patterns of an SSH agent.

    When the caller environment sets `SSH_AUTH_SOCK` to an absolute path,
    that value comes first, with its glob characters (`\\`, `*`, `?`, `[`,
    `]`, `{` and `}`) escaped so that they match literally. A relative or
    empty value is left out, because a `sockets` pattern must be absolute;
    the list then holds the usual places alone.

    Kizz matches the value as written against the socket path that it
    resolves, with every symbolic link and `..` resolved. So the value allows
    the agent only when it already names the socket's resolved path. When
    `SSH_AUTH_SOCK` is a symbolic link, passes through one, or holds `..`,
    append the resolved path, for example
    `ssh_agent_sockets() + ["/path/to/agent.sock"]`.

    The usual places of an agent's
    socket follow: `/run/user/*/ssh-agent.socket` (systemd's user agent),
    `/tmp/ssh-*/agent.*` (`ssh-agent`) and
    `/run/user/*/gnupg/S.gpg-agent.ssh` (`gpg-agent`).

    The command still needs `SSH_AUTH_SOCK` in its own environment, for
    example from `env.inherit("SSH_AUTH_SOCK")`.

    Returns:
        A list of `sockets` path patterns.
    """
    patterns = []
    agent = env.caller("SSH_AUTH_SOCK")
    if agent and agent.startswith("/"):
        patterns.append(_escape_glob(agent))
    return patterns + _SSH_AGENT_GLOBS

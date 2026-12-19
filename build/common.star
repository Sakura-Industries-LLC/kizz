# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: AGPL-3.0-only

"""Explicit task environment overrides and tool version checks for kizz's build."""


def task_env(*names):
    """Inherit only named variables, with matching .env entries taking precedence."""
    env.inherit(*names)
    if fs.exists(".env"):
        overrides = env.read(".env")
        for name in names:
            if name in overrides:
                env.set(name, overrides[name])


def mise_task_env(*names):
    """Use the same mise installation locations for install and lookup."""
    task_env(
        "PATH",
        "HOME",
        "MISE_DATA_DIR",
        "MISE_CACHE_DIR",
        "MISE_STATE_DIR",
        "MISE_CONFIG_DIR",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "XDG_CONFIG_HOME",
        *names,
    )


def version_parts(version):
    """Return the numeric components of a stable version, or None."""
    parts = version.split("+")[0].split(".")
    if "-" in version.split("+")[0] or len(parts) != 3 or not all([part.isdigit() for part in parts]):
        return None
    return [int(part) for part in parts]


def release_env():
    """Inherit what `git` needs to read the crate version and reach `origin` for the release tasks."""
    task_env(
        "PATH",
        "HOME",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "XDG_CONFIG_HOME",
        "SSH_AUTH_SOCK",
        "SSH_ASKPASS",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
        "GIT_ASKPASS",
        "GPG_TTY",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
    )


# Hosts contacted by `mise install` for tools in `mise.toml` (in addition to `github(https=True)`):
# mise's version index, GitHub release assets, the Sigstore trust root for release attestations,
# and (for cspell's npm backend) the npm registry, JSR, and the OSV vulnerability database.
MISE_INSTALL = [
    "mise-versions.jdx.dev",
    "release-assets.githubusercontent.com",
    "tuf-repo-cdn.sigstore.dev",
    "registry.npmjs.org",
    "npm.jsr.io",
    "api.osv.dev",
]


def github(ssh=False, https=False, lfs=False):
    """Return hostname-based allow-list rules for GitHub.

    `https` allows `github.com` and `api.github.com` on port 443; `ssh` allows `github.com` on port 22 and
    `ssh.github.com` on port 443; `lfs` allows `lfs.github.com` and `github-cloud.githubusercontent.com` on port 443
    for Git LFS `pre-push` hooks. Because kizz intercepts the command's DNS lookups and serves addresses from
    its own cache, connections stay aligned with the allow-list even as GitHub's DNS answers rotate.
    """
    rules = []
    if https:
        rules += ["github.com", "api.github.com"]
    if ssh:
        rules += ["TCP:github.com:22", "TCP:ssh.github.com:443"]
    if lfs:
        rules += ["TCP:lfs.github.com:443", "TCP:github-cloud.githubusercontent.com:443"]
    return rules


def proxy_rules():
    """Return `network` rules for any proxy configured via `HTTPS_PROXY`, `HTTP_PROXY`, or `ALL_PROXY`.

    Parses proxy URLs such as `http://user:secret@proxy:3128` into `TCP:proxy:3128`.
    When no port is specified, defaults depend on scheme: `https://` uses 443, SOCKS schemes use 1080,
    and `http://` or bare hostnames allow both 80 (reqwest clients like mise) and 1080 (libcurl clients like Cargo and Git).
    """
    rules = []
    for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"]:
        value = env.get(name, "").strip()
        if not value:
            continue
        scheme, _, authority = value.partition("://") if "://" in value else ("", "", value)
        scheme = scheme.lower()
        authority = authority.partition("/")[0].rpartition("@")[2]
        if authority.startswith("["):
            host, _, port = authority.partition("]")
            host = host + "]"
            port = port[1:] if port.startswith(":") else port
        elif ":" in authority:
            host, _, port = authority.partition(":")
        else:
            host, port = authority, ""
        if port:
            ports = [port]
        elif scheme == "https":
            ports = ["443"]
        elif scheme in ["socks4", "socks4a", "socks5", "socks5h"]:
            ports = ["1080"]
        else:
            ports = ["80", "1080"]
        for default in ports:
            rule = "TCP:" + host + ":" + default
            if rule not in rules:
                rules.append(rule)
    return rules


def allow(*rules):
    """Return a `network` allow-list of the given rules and lists of rules, and the task's proxies."""
    result = []
    for rule in rules:
        result.extend(rule if type(rule) == "list" else [rule])
    return result + proxy_rules()


def which(tool):
    """Return the first `dir/tool` in a directory of `PATH` that is an executable regular file, or `None`.

    Walks `PATH` with `fs.executable()` instead of running `sh -c 'command -v'`, so no shell starts. Like
    `command -v`, it skips a candidate that is a directory or a file without an execute bit and goes on to the next
    directory. Unlike `command -v`, it skips empty `PATH` entries instead of reading them as the current directory.
    """
    for directory in env.get("PATH", "").split(":"):
        if directory:
            candidate = directory + "/" + tool
            if fs.executable(candidate):
                return candidate
    return None


def mise_tool(tool):
    """Use a suitable executable on PATH, or resolve the pinned mise install offline.

    The executable on `PATH` comes from `which()`, a lookup through `fs.executable()`,
    rather than a shell's `command -v`: kizz's own build starts no inline shell. It wins when its `--version` run
    succeeds and reports at least the version pinned in `mise.toml`; when `which()` finds none, or the one it
    finds is older or reports no version, the pinned mise install is used.
    """
    pin = run("mise", "config", "get", "--file", "mise.toml", "tools." + tool, expect=[0]).stdout.strip()
    minimum = version_parts(pin)
    if minimum == None:
        fail("Expected an exact stable version for {} in mise.toml, got {}".format(tool, pin))

    executable = which(tool)
    if executable != None:
        version = run(executable, "--version")
        installed = None
        for word in version.stdout.split():
            parts = version_parts(word)
            if parts != None:
                installed = parts
                break
        if version.rc == 0 and installed != None and installed >= minimum:
            return executable

    return run("mise", "which", tool, "--tool=" + tool + "@" + pin, env={"MISE_OFFLINE": "1"}, expect=[0]).stdout.strip()

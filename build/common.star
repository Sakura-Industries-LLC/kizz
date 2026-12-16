# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: AGPL-3.0-only

"""Explicit task environment overrides and tool version checks for kizz's build."""

load("../stdlib/service/github.star", "github_meta", "github_network")

# Where `github()` keeps GitHub's Meta API answer; `/target` is ignored by Git. Relative to the task directory.
GITHUB_META = "target/stdlib/github-meta.json"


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


# What `mise install` reaches for the tools of mise.toml, besides GitHub (`github(https=True)`): mise's version
# index, the download host of GitHub releases, the Sigstore trust root for release attestations, and, for cspell's
# npm backend, the npm registry, JSR and the OSV vulnerability database.
MISE_INSTALL = [
    "mise-versions.jdx.dev",
    "release-assets.githubusercontent.com",
    "tuf-repo-cdn.sigstore.dev",
    "registry.npmjs.org",
    "npm.jsr.io",
    "api.osv.dev",
]


def github(ssh=False, https=False):
    """Return the stdlib's `github_network` rules, with GitHub's Meta API answer kept in `GITHUB_META`.

    The answer is refreshed at most once a day; an offline build uses the stored copy.
    """
    return github_network(github_meta(GITHUB_META), ssh=ssh, https=https)


def proxy_rules():
    """Allow the proxies named by the task's proxy variables, which the command connects to instead.

    A variable holds a URL such as `http://user:secret@proxy:3128`; the rule is `TCP:proxy:3128`.
    Without a port, the clients' defaults differ by scheme: `https://` gives 443, a SOCKS scheme gives 1080, and
    `http://` or no scheme gives both 80 (reqwest clients, such as mise) and 1080 (libcurl: Cargo and Git).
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


def mise_tool(tool):
    """Use a suitable executable on PATH, or resolve the pinned mise install."""
    pin = run("mise", "config", "get", "--file", "mise.toml", "tools." + tool, expect=[0]).stdout.strip()
    minimum = version_parts(pin)
    if minimum == None:
        fail("Expected an exact stable version for {} in mise.toml, got {}".format(tool, pin))

    found = run("sh", "-c", 'command -v "$1"', "sh", tool)
    if found.rc == 0:
        executable = found.stdout.strip()
        version = run(executable, "--version")
        words = version.stdout.split()
        installed = version_parts(words[-1]) if words else None
        if version.rc == 0 and installed != None and installed >= minimum:
            return executable

    return run("mise", "which", tool, "--tool=" + tool + "@" + pin, expect=[0]).stdout.strip()

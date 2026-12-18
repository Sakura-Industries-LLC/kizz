# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: Apache-2.0

"""Helpers for GitHub network allow-lists and release tags.

Kizz itself has no built-in knowledge of GitHub. This module builds on kizz's
generic primitives (`fetch()`, `fs.read_json()`, and `run()`) to fetch GitHub's
published IP address ranges from the Meta API, convert them into `network`
allow-list rules, and manage Git release tags.

Because kizz intercepts plain DNS lookups and answers them from its own cache,
hostname rules like `"github.com"` work reliably for most tools even as
GitHub's IPs rotate. Tools that use DNS over HTTPS exclusively bypass port-53
interception and can still resolve an IP outside kizz's cache; for those tools,
use `github_meta()` with `github_network()` or `github_rules()` to allow
GitHub's published CIDR blocks instead.

Example:
    ```starlark
    load("github://Sakura-Industries-LLC/kizz//stdlib/service/github.star?ref=<tag>", "github_meta", "github_network")

    env.inherit("PATH", "HOME")
    meta = github_meta("target/stdlib/github-meta.json")
    run("git", "fetch", "origin", network=github_network(meta, ssh=True), expect=[0])
    ```
"""

# Default GitHub Meta API endpoint used by `github_meta()`.
META_URL = "https://api.github.com/meta"

# Ports used by GitHub's SSH service: 22 for standard SSH, and 443 for SSH over
# HTTPS (`ssh.github.com`), which is often used when port 22 is blocked.
SSH_PORTS = [22, 443]

# Port used by GitHub's HTTPS service.
HTTPS_PORT = 443


def github_meta(to, url=META_URL, ttl=86400, on_failure="warn", headers=None):
    """Fetch GitHub's Meta API JSON to a local file and return the parsed dict.

    Downloads the Meta API document with `fetch()` and parses it with
    `fs.read_json()`. Because task programs evaluate on every build (even when
    every command is cached), the default 24-hour TTL avoids hitting GitHub's
    anonymous rate limit on repeated builds.

    Under `kizz build --offline`, the cached copy is reused without contacting
    GitHub.

    Args:
        to: Destination file path, relative to the task directory unless
            absolute. Choose a path inside a Git-ignored directory such as
            `target/stdlib/github-meta.json`.
        url: Meta API endpoint URL. Override for GitHub Enterprise Server or a
            local test server. Defaults to `META_URL`.
        ttl: Seconds before re-checking upstream, passed to `fetch()`. Defaults
            to `86400` (one day).
        on_failure: Failure handling mode passed to `fetch()`. Defaults to
            `"warn"`, which falls back to the cached copy with a warning if
            GitHub is unreachable (and fails if no cached copy exists).
        headers: Optional dict of HTTP request headers passed to `fetch()`,
            such as an `Authorization` header to raise rate limits.

    Returns:
        The decoded JSON object (`dict`) returned by the Meta API.
    """
    got = fetch(url, to, ttl=ttl, on_failure=on_failure, headers=headers)
    return fs.read_json(got.path)


def github_cidrs(meta, keys):
    """Extract deduplicated CIDR strings from one or more keys of a Meta API dict.

    Preserves the order in which keys and CIDR blocks appear.

    Args:
        meta: Decoded Meta API dictionary, as returned by `github_meta()`.
        keys: List of top-level keys to read from `meta` (for example,
            `["git"]` or `["web", "api"]`).

    Returns:
        A list of unique CIDR strings in order of first appearance.

    Fails:
        If `meta` is not a dict, any requested key is missing, or a key's value
        is not a list of strings.
    """
    seen = {}
    blocks = []
    for key in keys:
        if type(meta) != "dict" or key not in meta:
            fail("github_cidrs: the GitHub meta data has no key", repr(key))
        values = meta[key]
        if type(values) != "list":
            fail("github_cidrs: the key", repr(key), "does not hold a list of strings")
        for value in values:
            if type(value) != "string":
                fail("github_cidrs: the key", repr(key), "does not hold a list of strings")
            if value not in seen:
                seen[value] = True
                blocks.append(value)
    return blocks


def github_rules(meta, keys, port=443, protocol="TCP"):
    """Build kizz `network` allow-list rules from GitHub Meta API CIDR blocks.

    Formats IPv4 blocks as `PROTOCOL:a.b.c.d/n:PORT` and IPv6 blocks as
    `PROTOCOL:[x::/n]:PORT`. Because a step's `network` list is not part of its
    cache key, upstream CIDR updates do not invalidate cached steps.

    Args:
        meta: Decoded Meta API dictionary, as returned by `github_meta()`.
        keys: List of Meta API keys to include (for example, `["git"]` or
            `["web", "api"]`).
        port: Destination port number. Defaults to `443`.
        protocol: Transport protocol (`"TCP"` or `"UDP"`). Defaults to `"TCP"`.

    Returns:
        A list of `network` rule strings suitable for `run(..., network=...)`.

    Fails:
        If any key is missing or invalid in `meta` (see `github_cidrs()`).
    """
    rules = []
    for block in github_cidrs(meta, keys):
        if ":" in block:
            rules.append("{}:[{}]:{}".format(protocol, block, port))
        else:
            rules.append("{}:{}:{}".format(protocol, block, port))
    return rules


def github_network(meta, ssh=False, https=False):
    """Build kizz `network` rules for reaching GitHub over SSH and/or HTTPS.

    Uses GitHub's published CIDR blocks rather than `github.com` so rotating DNS
    addresses do not cause denials for tools that use DNS over HTTPS exclusively.
    When `ssh=True`, allows the `git` blocks on every port in `SSH_PORTS`
    (22 and 443). When `https=True`, allows the `web` blocks on `HTTPS_PORT`
    (443).

    Args:
        meta: Decoded Meta API dictionary, as returned by `github_meta()`.
        ssh: Include TCP rules for Git over SSH (`git` blocks on `SSH_PORTS`).
            Defaults to `False`.
        https: Include TCP rules for HTTPS (`web` blocks on `HTTPS_PORT`).
            Defaults to `False`.

    Returns:
        A list of `network` rule strings. Returns an empty list if both `ssh`
        and `https` are `False`.
    """
    rules = []
    if ssh:
        for port in SSH_PORTS:
            rules.extend(github_rules(meta, ["git"], port=port))
    if https:
        rules.extend(github_rules(meta, ["web"], port=HTTPS_PORT))
    return rules


def _release_network(meta, network):
    if network != None:
        return network
    if meta != None:
        return github_network(meta, ssh=True, https=True)
    return False


def _release_sockets(sockets):
    return sockets if sockets != None else False


def _local_oid(ref):
    result = run("git", "rev-parse", "--verify", "--quiet", ref, expect=[0, 1])
    return result.stdout.strip() if result.rc == 0 else None


def github_release(version, meta=None, remote="origin", prefix="v", network=None, sockets=None):
    """Tag the current `HEAD` commit as `prefix + version` and push it to `remote`.

    Creates a lightweight tag on `HEAD` if it does not already exist, or keeps
    it if it already points to `HEAD` (so rerunning after a failed push retries
    cleanly). Pushes only `refs/tags/<tag>` with `--no-follow-tags`. All other
    `git` commands run locally without network access or Unix sockets.

    Args:
        version: Version string (for example, from `crate_version()` or
            `pyproject_version()`).
        meta: Optional decoded Meta API dictionary from `github_meta()`. Used to
            allow both SSH and HTTPS access to GitHub when `network` is `None`.
        remote: Git remote name or URL to push to. Defaults to `"origin"`.
        prefix: Prefix prepended to `version` to form the tag name. Defaults to
            `"v"`.
        network: Explicit `network` policy for `git push`. If `None`, defaults
            to `github_network(meta, ssh=True, https=True)` when `meta` is
            provided, or `False` (no network, suitable for local path or
            `file://` remotes) otherwise.
        sockets: Explicit `sockets` policy for `git push`, for example
            `ssh_agent_sockets()` from `stdlib/os/linux.star` for an SSH agent.
            If `None`, defaults to `False` (no Unix sockets).

    Returns:
        The created or pushed tag name (`prefix + version`).

    Fails:
        If tracked files have uncommitted changes, if the local tag already
        exists on a different commit, or if any `git` command fails.
    """
    tag = prefix + version
    ref = "refs/tags/" + tag
    if run("git", "status", "--porcelain", "--untracked-files=no", expect=[0]).stdout:
        fail("Commit tracked changes before releasing " + tag)

    head = run("git", "rev-parse", "--verify", "HEAD", expect=[0]).stdout.strip()
    if _local_oid(ref) == None:
        run("git", "tag", tag, head, stream=True, expect=[0])
    elif run("git", "rev-parse", "--verify", ref + "^{commit}", expect=[0]).stdout.strip() != head:
        fail("Local tag {} points to another commit".format(tag))

    run(
        "git",
        "push",
        "--no-follow-tags",
        remote,
        ref + ":" + ref,
        network=_release_network(meta, network),
        sockets=_release_sockets(sockets),
        stream=True,
        expect=[0],
    )
    return tag


def github_unrelease(version, meta=None, remote="origin", prefix="v", network=None, sockets=None):
    """Delete the release tag `prefix + version` from `remote` and locally.

    Checks the remote tag with `git ls-remote`, deletes it with
    `--force-with-lease` against the observed object ID, and then removes the
    local tag with `git update-ref -d`. Succeeds without error if the tag does
    not exist in either location.

    Args:
        version: Version string matching the tag to remove.
        meta: Optional decoded Meta API dictionary from `github_meta()`. Used to
            allow both SSH and HTTPS access to GitHub when `network` is `None`.
        remote: Git remote name or URL. Defaults to `"origin"`.
        prefix: Prefix prepended to `version` to form the tag name. Defaults to
            `"v"`.
        network: Explicit `network` policy for `git ls-remote` and `git push`.
            Follows the same default rules as `github_release()`.
        sockets: Explicit `sockets` policy for `git ls-remote` and `git push`.
            Follows the same default rules as `github_release()`.

    Returns:
        The removed tag name (`prefix + version`).

    Fails:
        If both the local and remote tags exist and point to different Git
        objects (making no changes in that case), or if a `git` command fails.
    """
    tag = prefix + version
    ref = "refs/tags/" + tag
    local = _local_oid(ref)
    network = _release_network(meta, network)
    sockets = _release_sockets(sockets)
    found = run(
        "git",
        "ls-remote",
        "--refs",
        "--exit-code",
        remote,
        ref,
        network=network,
        sockets=sockets,
        expect=[0, 2],
    )
    if found.rc == 0:
        oid = found.stdout.partition("\t")[0]
        if local != None and local != oid:
            fail("Local and remote tags differ for " + tag)
        run(
            "git",
            "push",
            "--no-follow-tags",
            "--force-with-lease=" + ref + ":" + oid,
            remote,
            ":" + ref,
            network=network,
            sockets=sockets,
            stream=True,
            expect=[0],
        )
    if local != None:
        run("git", "update-ref", "-d", ref, local, expect=[0])
    return tag

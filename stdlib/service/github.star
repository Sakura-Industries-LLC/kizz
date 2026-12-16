# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: Apache-2.0

"""Helpers for GitHub, built only on kizz's generic primitives.

`github_meta` fetches GitHub's Meta API with `fetch()` and reads it with
`fs.read_json()`; `github_cidrs` and `github_rules` turn its address blocks into
CIDR strings and `network` rules, and `github_network` gives the rules for
reaching GitHub over SSH and HTTPS. `github_release` and `github_unrelease`
push and remove the Git tag of a release with `git`. Kizz itself knows nothing
about GitHub.
"""

META_URL = "https://api.github.com/meta"

# The ports of GitHub's SSH service: 22, and 443 for SSH over the HTTPS port
# (`ssh.github.com`), which an SSH configuration may select where port 22 is blocked.
SSH_PORTS = [22, 443]

# The port of GitHub's HTTPS service.
HTTPS_PORT = 443


def github_meta(to, url=META_URL, ttl=86400, on_failure="warn", headers=None):
    """Fetch GitHub's Meta API to the file `to` and return its JSON value.

    `to` is a file path that the caller chooses, in a directory that the
    project's Git ignores. `url` names another server, such as a GitHub
    Enterprise server or a test's. `ttl` and `on_failure` are those of
    `fetch()`: the defaults ask GitHub at most once a day and use the stored
    copy, with a warning, when GitHub gives no answer.
    """
    got = fetch(url, to, ttl=ttl, on_failure=on_failure, headers=headers)
    return fs.read_json(got.path)


def github_cidrs(meta, keys):
    """Return the CIDR blocks under `keys` of `meta`, in order, without duplicates.

    A key that is missing, or that does not hold a list of strings, fails the task
    and names the key.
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
    """Return the `network` rules of the blocks under `keys` of `meta`.

    An IPv4 block is written `PROTOCOL:a.b.c.d/n:PORT`, and an IPv6 block
    `PROTOCOL:[x::/n]:PORT`.
    """
    rules = []
    for block in github_cidrs(meta, keys):
        if ":" in block:
            rules.append("{}:[{}]:{}".format(protocol, block, port))
        else:
            rules.append("{}:{}:{}".format(protocol, block, port))
    return rules


def github_network(meta, ssh=False, https=False):
    """Return the `network` rules for reaching GitHub, from the Meta API answer `meta`.

    `github.com` rotates its addresses, so no rule names it: `ssh` allows the
    `git` blocks on each of `SSH_PORTS`, and `https` the `web` blocks on
    `HTTPS_PORT`, all over TCP. Neither gives no rules.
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


def _local_oid(ref):
    result = run("git", "rev-parse", "--verify", "--quiet", ref, expect=[0, 1])
    return result.stdout.strip() if result.rc == 0 else None


def github_release(version, meta=None, remote="origin", prefix="v", network=None):
    """Tag the committed `HEAD` as `prefix + version` and push exactly that tag to `remote`; return the tag.

    It fails when tracked files have changes, or when the local tag exists on
    another commit; an existing tag on `HEAD` is kept, so a rerun retries the
    push. The push uses `--no-follow-tags`. `network` is the push's rules; by
    default `github_network(meta, ssh=True, https=True)` when `meta` is given,
    and no network otherwise. Every other `git` command is local.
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
        stream=True,
        expect=[0],
    )
    return tag


def github_unrelease(version, meta=None, remote="origin", prefix="v", network=None):
    """Remove the tag `prefix + version` from `remote` and from the local repository; return the tag.

    It fails, and changes nothing, when the local and remote tags name
    different objects. The remote deletion uses `--force-with-lease` on the
    object that `git ls-remote` saw. A tag that exists in neither place is no
    error. `meta` and `network` are as in `github_release`, for both commands
    that reach `remote`.
    """
    tag = prefix + version
    ref = "refs/tags/" + tag
    local = _local_oid(ref)
    network = _release_network(meta, network)
    found = run("git", "ls-remote", "--refs", "--exit-code", remote, ref, network=network, expect=[0, 2])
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
            stream=True,
            expect=[0],
        )
    if local != None:
        run("git", "update-ref", "-d", ref, local, expect=[0])
    return tag

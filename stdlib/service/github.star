# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: AGPL-3.0-only

"""Helpers for GitHub, built only on kizz's generic primitives.

`github_meta` fetches GitHub's Meta API with `fetch()` and reads it with
`fs.read_json()`; `github_cidrs` and `github_rules` turn its address blocks into
CIDR strings and `network` rules. Kizz itself knows nothing about GitHub.
"""

META_URL = "https://api.github.com/meta"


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

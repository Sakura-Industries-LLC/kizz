// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The nameservers of a `resolv.conf` text.

use std::net::IpAddr;

/// The addresses of the `nameserver` lines of `text`, a `resolv.conf`, in order and
/// without duplicates.
///
/// A line whose first non-blank character is `#` or `;` is a comment, and so is the
/// rest of a line from a `#` or `;`. A scope (`fe80::1%eth0`) is dropped, as rules
/// cannot name one. A line whose address does not parse is skipped, as the C
/// library skips it. A text that names no server gives an empty list.
#[must_use]
pub fn nameservers(text: &str) -> Vec<IpAddr> {
    let mut servers = Vec::new();
    for line in text.lines() {
        let line = line.split(['#', ';']).next().unwrap_or_default();
        let mut words = line.split_ascii_whitespace();
        if words.next() != Some("nameserver") {
            continue;
        }
        let Some(word) = words.next() else {
            continue;
        };
        let address = word.split('%').next().unwrap_or_default();
        if let Ok(address) = address.parse::<IpAddr>()
            && !servers.contains(&address)
        {
            servers.push(address);
        }
    }
    servers
}

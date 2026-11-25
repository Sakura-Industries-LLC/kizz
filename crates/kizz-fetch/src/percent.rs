// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Percent-encoding of URL path text.
//!
//! The path inside a repository and an S3 key are percent-decoded from the URL,
//! and a path that kizz builds into a URL, such as a relative module path, is
//! percent-encoded segment by segment.

/// Decode the `%XX` escapes of `text`.
///
/// Returns `None` when a `%` is not followed by two hexadecimal digits or when
/// the decoded bytes are not UTF-8.
pub(crate) fn decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        if byte == b'%' {
            let high = hex_value(rest.next()?)?;
            let low = hex_value(rest.next()?)?;
            bytes.push(high.checked_mul(16)?.checked_add(low)?);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

/// Encode one path segment: every byte other than an unreserved character or a
/// sub-delimiter allowed in a path becomes a `%XX` escape, `/`, `%`, `?` and `#`
/// included.
pub(crate) fn encode_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(hex_digit(byte.checked_shr(4).unwrap_or(0)));
            encoded.push(hex_digit(byte & 0x0F));
        }
    }
    encoded
}

/// The value of the hexadecimal digit `byte`, or `None` when it is not one.
const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => byte.checked_sub(b'0'),
        b'a'..=b'f' => {
            match byte.checked_sub(b'a') {
                Some(value) => value.checked_add(10),
                None => None,
            }
        },
        b'A'..=b'F' => {
            match byte.checked_sub(b'A') {
                Some(value) => value.checked_add(10),
                None => None,
            }
        },
        _ => None,
    }
}

/// The upper-case hexadecimal digit of `nibble`, which is below 16.
fn hex_digit(nibble: u8) -> char {
    b"0123456789ABCDEF"
        .get(usize::from(nibble))
        .map_or('0', |&digit| char::from(digit))
}

/// Unit tests for percent-encoding.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use super::{decode, encode_segment};

    /// Escapes decode in either case, and plain text is kept.
    #[test]
    fn decodes_escapes() {
        assert_eq!(decode("b%20c.txt").as_deref(), Some("b c.txt"));
        assert_eq!(decode("%2f%2F").as_deref(), Some("//"));
        assert_eq!(decode("plain").as_deref(), Some("plain"));
        assert_eq!(decode("%C3%A9").as_deref(), Some("\u{e9}"));
    }

    /// A malformed escape or bytes that are not UTF-8 do not decode.
    #[test]
    fn rejects_malformed_escapes() {
        assert_eq!(decode("%"), None);
        assert_eq!(decode("%2"), None);
        assert_eq!(decode("%zz"), None);
        assert_eq!(decode("%ff"), None);
    }

    /// Encoding escapes the characters that would change a URL's meaning, and
    /// decoding gives the segment back.
    #[test]
    fn encodes_and_round_trips() {
        assert_eq!(encode_segment("lib#1 x?.star"), "lib%231%20x%3F.star");
        assert_eq!(encode_segment("a/b%"), "a%2Fb%25");
        assert_eq!(encode_segment("${A}&b=c"), "$%7BA%7D&b=c");
        for segment in ["lib#1 x?.star", "\u{e9}t\u{e9}", "100%"] {
            assert_eq!(decode(&encode_segment(segment)).as_deref(), Some(segment));
        }
    }
}

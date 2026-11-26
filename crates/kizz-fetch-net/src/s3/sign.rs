// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! AWS Signature Version 4 for the requests of the S3 fetcher.
//!
//! A signed request carries `x-amz-date`, `x-amz-content-sha256` (the hash of the
//! empty body: every request of the fetcher is a `GET`), `x-amz-security-token` when
//! a session token is set, and `Authorization`, whose signature covers the method,
//! the path, the query, those headers and `host`. The secret key is used only to
//! derive the signing key: it is never sent and never part of a header.

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest as _, Sha256};

/// The algorithm of a signature.
const ALGORITHM: &str = "AWS4-HMAC-SHA256";

/// The service that a signature is scoped to.
const SERVICE: &str = "s3";

/// The SHA-256 of the empty body, in hexadecimal: the payload hash of a `GET`.
pub(crate) const EMPTY_PAYLOAD: &str =
    // cspell:disable-next-line
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// The static keys that sign the requests. Its `Debug` form is not derived, so no
/// key is ever printed.
#[derive(Clone)]
pub(crate) struct Credentials {
    /// The access key ID.
    pub(crate) access_key: String,
    /// The secret access key, which only derives the signing key.
    pub(crate) secret: String,
    /// The session token, sent as `x-amz-security-token`, when one is set.
    pub(crate) token: Option<String>,
}

/// One request to sign.
pub(crate) struct Unsigned<'request> {
    /// The method, such as `GET`.
    pub(crate) method: &'request str,
    /// The value of the `host` header, with the port when it is not the scheme's
    /// default.
    pub(crate) host: &'request str,
    /// The path, already encoded as it is sent: each byte that is not unreserved is
    /// a `%XX` escape, and `/` is kept.
    pub(crate) path: &'request str,
    /// The query as it is sent, already canonical: the parameters sorted by name,
    /// names and values encoded by [`encode`] with `/` escaped.
    pub(crate) query: &'request str,
    /// Further headers to sign and send, such as `range`.
    pub(crate) headers: &'request [(&'request str, &'request str)],
}

/// The headers that sign `request` with `credentials` for `region` at `seconds`
/// after the Unix epoch: `x-amz-date`, `x-amz-content-sha256`, the session token
/// when there is one, and `Authorization`. `host` and the further headers of
/// `request` are signed and are not among them. `None` when the time cannot be
/// written as a date or the key cannot be used, which no real time or key causes.
pub(crate) fn sign(
    request: &Unsigned<'_>,
    credentials: &Credentials,
    region: &str,
    seconds: u64,
) -> Option<Vec<(String, String)>> {
    let (date, stamp) = amz_date(seconds)?;
    let mut signed: Vec<(String, String)> = vec![
        ("host".to_owned(), request.host.trim().to_owned()),
        ("x-amz-content-sha256".to_owned(), EMPTY_PAYLOAD.to_owned()),
        ("x-amz-date".to_owned(), stamp.clone()),
    ];
    if let Some(token) = &credentials.token {
        signed.push(("x-amz-security-token".to_owned(), token.trim().to_owned()));
    }
    for (name, value) in request.headers {
        signed.push((name.to_ascii_lowercase(), value.trim().to_owned()));
    }
    signed.sort();
    let names = signed
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let mut canonical_headers = String::new();
    for (name, value) in &signed {
        canonical_headers.push_str(name);
        canonical_headers.push(':');
        canonical_headers.push_str(value);
        canonical_headers.push('\n');
    }
    let canonical = format!(
        "{}\n{}\n{}\n{canonical_headers}\n{names}\n{EMPTY_PAYLOAD}",
        request.method, request.path, request.query
    );
    let scope = format!("{date}/{region}/{SERVICE}/aws4_request");
    let to_sign = format!(
        "{ALGORITHM}\n{stamp}\n{scope}\n{}",
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let key = signing_key(&credentials.secret, &date, region)?;
    let signature = hex(&hmac(&key, to_sign.as_bytes())?);
    let mut headers = vec![
        ("x-amz-content-sha256".to_owned(), EMPTY_PAYLOAD.to_owned()),
        ("x-amz-date".to_owned(), stamp),
    ];
    if let Some(token) = &credentials.token {
        headers.push(("x-amz-security-token".to_owned(), token.trim().to_owned()));
    }
    headers.push((
        "Authorization".to_owned(),
        format!(
            "{ALGORITHM} Credential={}/{scope}, SignedHeaders={names}, Signature={signature}",
            credentials.access_key
        ),
    ));
    Some(headers)
}

/// The signing key of `secret` for `date`, such as `20130524`, and `region`.
fn signing_key(
    secret: &str,
    date: &str,
    region: &str,
) -> Option<[u8; 32]> {
    let dated = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes())?;
    let regional = hmac(&dated, region.as_bytes())?;
    let service = hmac(&regional, SERVICE.as_bytes())?;
    hmac(&service, b"aws4_request")
}

/// The HMAC-SHA256 of `data` with `key`.
fn hmac(
    key: &[u8],
    data: &[u8],
) -> Option<[u8; 32]> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).ok()?;
    mac.update(data);
    Some(mac.finalize().into_bytes().into())
}

/// `bytes` in lower-case hexadecimal.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        for nibble in [byte.checked_shr(4).unwrap_or(0), byte & 0x0F] {
            text.push(
                DIGITS
                    .get(usize::from(nibble))
                    .map_or('0', |&digit| char::from(digit)),
            );
        }
    }
    text
}

/// Encode `text` as Signature Version 4 asks: every byte but an ASCII letter or digit,
/// `-`, `.`, `_` and `~` is a `%XX` escape with upper-case digits; `/` is kept when
/// `keep_slash` is set, as in a path, and escaped otherwise, as in a query value.
pub(crate) fn encode(
    text: &str,
    keep_slash: bool,
) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~')
            || (keep_slash && byte == b'/')
        {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            for nibble in [byte.checked_shr(4).unwrap_or(0), byte & 0x0F] {
                encoded.push(
                    DIGITS
                        .get(usize::from(nibble))
                        .map_or('0', |&digit| char::from(digit)),
                );
            }
        }
    }
    encoded
}

/// The date and the time stamp of `seconds` after the Unix epoch, in UTC, as
/// Signature Version 4 writes them, such as `20130524` and `20130524T000000Z`;
/// `None` when a step of the conversion overflows.
pub(crate) fn amz_date(seconds: u64) -> Option<(String, String)> {
    let days = seconds.checked_div(86_400)?;
    let second_of_day = seconds.checked_rem(86_400)?;
    // Days since the epoch to a civil date, for days on or after 1970-01-01.
    let shifted = days.checked_add(719_468)?;
    let era = shifted.checked_div(146_097)?;
    let day_of_era = shifted.checked_rem(146_097)?;
    let year_of_era = day_of_era
        .checked_sub(day_of_era.checked_div(1_460)?)?
        .checked_add(day_of_era.checked_div(36_524)?)?
        .checked_sub(day_of_era.checked_div(146_096)?)?
        .checked_div(365)?;
    let day_of_year = day_of_era.checked_sub(
        year_of_era
            .checked_mul(365)?
            .checked_add(year_of_era.checked_div(4)?)?
            .checked_sub(year_of_era.checked_div(100)?)?,
    )?;
    let shifted_month = day_of_year
        .checked_mul(5)?
        .checked_add(2)?
        .checked_div(153)?;
    let day = day_of_year
        .checked_sub(
            shifted_month
                .checked_mul(153)?
                .checked_add(2)?
                .checked_div(5)?,
        )?
        .checked_add(1)?;
    let month = if shifted_month < 10 {
        shifted_month.checked_add(3)?
    } else {
        shifted_month.checked_sub(9)?
    };
    let year = year_of_era
        .checked_add(era.checked_mul(400)?)?
        .checked_add(u64::from(month <= 2))?;
    let hour = second_of_day.checked_div(3_600)?;
    let minute = second_of_day.checked_rem(3_600)?.checked_div(60)?;
    let second = second_of_day.checked_rem(60)?;
    let date = format!("{year:04}{month:02}{day:02}");
    let stamp = format!("{date}T{hour:02}{minute:02}{second:02}Z");
    Some((date, stamp))
}

// The examples' keys, signatures and hashes are not words.
// cspell:disable
/// Unit tests for the signature, against the known-answer examples of the Amazon
/// S3 documentation ("Signature calculations for the Authorization header",
/// "Examples of signature calculations").
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use super::{Credentials, Unsigned, amz_date, encode, sign};

    /// The documentation's example keys.
    fn example_keys() -> Credentials {
        Credentials {
            access_key: "AKIAIOSFODNN7EXAMPLE".to_owned(),
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned(),
            token: None,
        }
    }

    /// 2013-05-24T00:00:00Z, the time of the documentation's examples.
    const EXAMPLE_TIME: u64 = 1_369_353_600;

    /// The value of the header `name` of `headers`.
    fn header<'headers>(
        headers: &'headers [(String, String)],
        name: &str,
    ) -> Option<&'headers str> {
        headers
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value.as_str())
    }

    /// The example "GET Object": `GET /test.txt` with `Range: bytes=0-9`.
    #[test]
    fn get_object_matches_the_documented_signature() {
        let headers = sign(
            &Unsigned {
                method: "GET",
                host: "examplebucket.s3.amazonaws.com",
                path: "/test.txt",
                query: "",
                headers: &[("Range", "bytes=0-9")],
            },
            &example_keys(),
            "us-east-1",
            EXAMPLE_TIME,
        )
        .unwrap();
        assert_eq!(
            header(&headers, "Authorization"),
            Some(
                "AWS4-HMAC-SHA256 \
                 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
                 SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
                 Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
            )
        );
        assert_eq!(header(&headers, "x-amz-date"), Some("20130524T000000Z"));
        assert_eq!(
            header(&headers, "x-amz-content-sha256"),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(header(&headers, "x-amz-security-token"), None);
    }

    /// The example "GET Bucket (List Objects)": `GET /?max-keys=2&prefix=J`.
    #[test]
    fn list_objects_matches_the_documented_signature() {
        let headers = sign(
            &Unsigned {
                method: "GET",
                host: "examplebucket.s3.amazonaws.com",
                path: "/",
                query: "max-keys=2&prefix=J",
                headers: &[],
            },
            &example_keys(),
            "us-east-1",
            EXAMPLE_TIME,
        )
        .unwrap();
        assert_eq!(
            header(&headers, "Authorization"),
            Some(
                "AWS4-HMAC-SHA256 \
                 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
                 SignedHeaders=host;x-amz-content-sha256;x-amz-date, \
                 Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
            )
        );
    }

    /// A session token is sent as `x-amz-security-token` and is signed; the secret
    /// key is in no header.
    #[test]
    fn a_session_token_is_sent_and_signed() {
        let mut keys = example_keys();
        keys.token = Some("session-token".to_owned());
        let headers = sign(
            &Unsigned {
                method: "GET",
                host: "examplebucket.s3.amazonaws.com",
                path: "/test.txt",
                query: "",
                headers: &[],
            },
            &keys,
            "us-east-1",
            EXAMPLE_TIME,
        )
        .unwrap();
        assert_eq!(
            header(&headers, "x-amz-security-token"),
            Some("session-token")
        );
        let authorization = header(&headers, "Authorization").unwrap();
        assert!(
            authorization.contains(
                "SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
            ),
            "{authorization}"
        );
        for (_, value) in &headers {
            assert!(!value.contains(&keys.secret), "{value}");
        }
    }

    /// Times are written in UTC, the date first.
    #[test]
    fn dates_are_utc() {
        assert_eq!(
            amz_date(EXAMPLE_TIME),
            Some(("20130524".to_owned(), "20130524T000000Z".to_owned()))
        );
        assert_eq!(
            amz_date(1_709_251_199),
            Some(("20240229".to_owned(), "20240229T235959Z".to_owned()))
        );
        assert_eq!(
            amz_date(0),
            Some(("19700101".to_owned(), "19700101T000000Z".to_owned()))
        );
    }

    /// Paths keep their `/`, query values escape it, and everything that is not
    /// unreserved is escaped with upper-case digits.
    #[test]
    fn text_is_encoded_as_sigv4_asks() {
        assert_eq!(encode("a b/c+d~e.txt", true), "a%20b/c%2Bd~e.txt");
        assert_eq!(encode("a b/c", false), "a%20b%2Fc");
        assert_eq!(encode("é?#%", true), "%C3%A9%3F%23%25");
    }
}
// cspell:enable

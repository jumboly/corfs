//! AWS Signature Version 4 for a GET without a query string or a body, in the
//! `Authorization` header:
//! <https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sig-v4-header-based-auth.html>

use super::S3Credentials;
use ring::{digest, hmac};
use std::fmt::Write;

/// SHA-256 of nothing: the hash of the body of a GET.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Adds to `headers` (lowercase names, `host` included) what S3 needs besides them, and
/// last the `authorization` that signs them all. `path` is as sent, already encoded.
pub(super) fn sign(
    headers: &mut Vec<(&'static str, String)>,
    path: &str,
    region: &str,
    credentials: &S3Credentials,
    unix_time: u64,
) {
    headers.push(("x-amz-content-sha256", EMPTY_SHA256.into()));
    headers.push(("x-amz-date", amz_date(unix_time)));
    if let Some(token) = &credentials.session_token {
        headers.push(("x-amz-security-token", token.clone()));
    }
    let all: Vec<_> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
    let value = authorization(&all, path, region, credentials, &amz_date(unix_time));
    headers.push(("authorization", value));
}

/// The `Authorization` value for a request with exactly these headers.
pub(super) fn authorization(
    headers: &[(&str, &str)],
    path: &str,
    region: &str,
    credentials: &S3Credentials,
    amz_date: &str,
) -> String {
    let mut headers = headers.to_vec();
    headers.sort_unstable();
    let names: Vec<_> = headers.iter().map(|(n, _)| *n).collect();
    let names = names.join(";");
    let mut request = format!("GET\n{path}\n\n");
    for (name, value) in &headers {
        request += &format!("{name}:{}\n", value.trim());
    }
    request += &format!("\n{names}\n{EMPTY_SHA256}");

    let day = amz_date.split('T').next().unwrap_or_default();
    let scope = format!("{day}/{region}/s3/aws4_request");
    let hash = hex(digest::digest(&digest::SHA256, request.as_bytes()).as_ref());
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{hash}");
    let mut key = format!("AWS4{}", credentials.secret_access_key).into_bytes();
    for part in [day, region, "s3", "aws4_request", &to_sign] {
        let k = hmac::Key::new(hmac::HMAC_SHA256, &key);
        key = hmac::sign(&k, part.as_bytes()).as_ref().to_vec();
    }
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={names},Signature={}",
        credentials.access_key_id,
        hex(&key)
    )
}

/// Percent-encodes a key for the path, by the rules of the signature: everything but
/// unreserved characters and the slash, byte by byte. S3 decodes this once.
pub(super) fn encode_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for b in key.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b.into());
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// `YYYYMMDDTHHMMSSZ`.
fn amz_date(unix_time: u64) -> String {
    let (days, secs) = (unix_time / 86_400, unix_time % 86_400);
    // Gregorian calendar, counting years from March so that a leap day ends its year:
    // 146,097 days in 400 years, and month lengths that repeat over 153 days.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    format!("{year:04}{month:02}{day:02}T{h:02}{m:02}{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "Example: GET Object" of
    /// <https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sig-v4-header-based-auth.html>
    /// (the credentials are the page's, not real ones).
    #[test]
    fn the_example_published_by_aws() {
        let credentials = S3Credentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let mut headers = vec![
            ("range", "bytes=0-9".into()),
            ("host", "examplebucket.s3.amazonaws.com".into()),
        ];
        // 2013-05-24T00:00:00Z
        let time = 1_369_353_600;
        sign(&mut headers, "/test.txt", "us-east-1", &credentials, time);
        assert_eq!(headers[3], ("x-amz-date", "20130524T000000Z".into()));
        let expected = "AWS4-HMAC-SHA256 \
            Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,\
            SignedHeaders=host;range;x-amz-content-sha256;x-amz-date,\
            Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41";
        assert_eq!(headers[4], ("authorization", expected.into()));
    }

    #[test]
    fn dates() {
        for (time, date) in [
            (0, "19700101T000000Z"),
            (951_782_399, "20000228T235959Z"),
            (951_782_400, "20000229T000000Z"),
            (951_868_800, "20000301T000000Z"),
            (1_735_689_599, "20241231T235959Z"),
            (1_735_689_600, "20250101T000000Z"),
            (4_107_542_400, "21000301T000000Z"),
        ] {
            assert_eq!(amz_date(time), date);
        }
    }

    #[test]
    fn keys_are_encoded_once_and_not_normalized() {
        for (key, path) in [
            ("a/B-9._~", "a/B-9._~"),
            ("50%+ x?#&=", "50%25%2B%20x%3F%23%26%3D"),
            ("a%20b", "a%2520b"),
            ("日", "%E6%97%A5"),
            ("a//b/../c/./", "a//b/../c/./"),
        ] {
            assert_eq!(encode_key(key), path);
        }
    }
}

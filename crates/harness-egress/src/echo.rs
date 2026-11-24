//! The forms a swapped credential can come back in. An upstream that reflects a request (an echo service, an error
//! page quoting the URL, a JSON body repeating a header) may return the key escaped or encoded; the proxy scrubs every
//! form listed here from the response, not only the raw bytes (R0b review).
//!
//! Base64 is matched at all three alignments: inside a longer encoded blob the key's own characters depend on how many
//! bytes came before it, so each alignment contributes the characters that depend on the key alone.

/// Shortest form worth scrubbing: below this a match is more likely an accident than an echo.
const MIN_FORM: usize = 8;

const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64(data: &[u8], table: &[u8; 64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let chars = chunk.len() + 1;
        for i in 0..4 {
            out.push(if i < chars { table[((n >> (18 - 6 * i)) & 63) as usize] } else { b'=' });
        }
    }
    out
}

/// The base64 characters that depend only on `secret` when it sits `offset` bytes into an encoded stream.
fn base64_aligned(secret: &[u8], offset: usize, table: &[u8; 64]) -> Vec<u8> {
    let mut padded = vec![0u8; offset];
    padded.extend_from_slice(secret);
    let encoded = base64(&padded, table);
    let first = (8 * offset).div_ceil(6);
    let last = (8 * (offset + secret.len())) / 6;
    encoded.get(first..last.min(encoded.len())).map(<[u8]>::to_vec).unwrap_or_default()
}

fn json_escaped(secret: &[u8], escape_slash: bool) -> Vec<u8> {
    let text = String::from_utf8_lossy(secret);
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '/' if escape_slash => out.push_str("\\/"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.into_bytes()
}

fn percent(secret: &[u8], upper: bool, plus_for_space: bool) -> Vec<u8> {
    percent_with(secret, upper, plus_for_space, b"-._~")
}

/// Percent-encoding that keeps letters, digits and `keep`; some encoders also escape the unreserved `-._~`.
fn percent_with(secret: &[u8], upper: bool, plus_for_space: bool, keep: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &b in secret {
        if b.is_ascii_alphanumeric() || keep.contains(&b) {
            out.push(b);
        } else if b == b' ' && plus_for_space {
            out.push(b'+');
        } else if upper {
            out.extend_from_slice(format!("%{b:02X}").as_bytes());
        } else {
            out.extend_from_slice(format!("%{b:02x}").as_bytes());
        }
    }
    out
}

/// Every form of `secret` to scrub from a response, longest first, without duplicates.
pub fn echo_forms(secret: &[u8]) -> Vec<Vec<u8>> {
    let mut forms = vec![secret.to_vec(), json_escaped(secret, false), json_escaped(secret, true)];
    for upper in [true, false] {
        for plus in [false, true] {
            forms.push(percent(secret, upper, plus));
            forms.push(percent_with(secret, upper, plus, b""));
        }
    }
    for table in [STD, URL] {
        let whole = base64(secret, table);
        forms.push(whole.iter().copied().filter(|c| *c != b'=').collect());
        forms.push(whole);
        for offset in 0..3 {
            forms.push(base64_aligned(secret, offset, table));
        }
    }
    forms.retain(|f| f.len() >= MIN_FORM);
    forms.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    forms.dedup();
    forms
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scrubbed(text: &[u8], secret: &[u8]) -> bool {
        let forms = echo_forms(secret);
        !forms.iter().any(|f| text.windows(f.len()).any(|w| w == f.as_slice()))
    }

    #[test]
    fn every_encoding_of_the_key_is_a_form() {
        let key = b"sk-live-AbC/def+ghi=jkl \"q\"";
        let json = serde_json::to_string(&String::from_utf8_lossy(key)).unwrap();
        assert!(!scrubbed(json.as_bytes(), key), "JSON-escaped");
        assert!(!scrubbed(percent(key, true, false).as_slice(), key), "percent-encoded");
        assert!(!scrubbed(percent(key, false, true).as_slice(), key), "form-encoded");
        // Inside a longer base64 blob, at every alignment.
        for prefix in ["", "a", "ab", "abc", "abcd"] {
            let mut blob = prefix.as_bytes().to_vec();
            blob.extend_from_slice(key);
            blob.extend_from_slice(b"-trailer");
            assert!(!scrubbed(&base64(&blob, STD), key), "base64 with {} bytes before", prefix.len());
            assert!(!scrubbed(&base64(&blob, URL), key), "url-safe base64 with {} bytes before", prefix.len());
        }
        assert!(echo_forms(b"short").is_empty() || echo_forms(b"short").iter().all(|f| f.len() >= MIN_FORM));
    }

    #[test]
    fn base64_matches_the_standard_alphabet() {
        assert_eq!(base64(b"Man", STD), b"TWFu");
        assert_eq!(base64(b"Ma", STD), b"TWE=");
        assert_eq!(base64(b"\xfb\xff", URL), b"-_8=");
    }
}

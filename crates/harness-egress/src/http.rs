//! The little HTTP/1.1 the proxy needs: a request or response head, never a body parser beyond Content-Length and
//! chunked. Strict on purpose: a bare LF, a control byte or an oversized head is refused (smuggling guard).

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};

pub const MAX_HEAD: usize = 32 * 1024;

/// Read up to and including the blank line. Returns the head text (without the blank line) and any bytes read past it.
pub async fn read_head<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<(String, Vec<u8>)> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            let rest = buf.split_off(pos + 4);
            buf.truncate(pos);
            let head = String::from_utf8(buf).map_err(|_| bad("head is not UTF-8"))?;
            return Ok((head, rest));
        }
        if buf.len() > MAX_HEAD {
            return Err(bad("head too large"));
        }
        let n = r.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed before the head ended"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

pub fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// A parsed head: the first line and the headers in order.
#[derive(Debug, Clone)]
pub struct Head {
    pub start: String,
    pub headers: Vec<(String, String)>,
}

impl Head {
    pub fn parse(text: &str) -> io::Result<Head> {
        if text.bytes().any(|b| b == 0 || (b < 0x20 && b != b'\r' && b != b'\n' && b != b'\t')) {
            return Err(bad("control byte in head"));
        }
        let mut lines = text.split("\r\n");
        let start = lines.next().unwrap_or("").to_string();
        if start.is_empty() || start.contains(['\r', '\n']) {
            return Err(bad("bad start line"));
        }
        let mut headers = Vec::new();
        for line in lines {
            if line.contains(['\r', '\n']) || line.starts_with([' ', '\t']) {
                return Err(bad("bare line break or folded header"));
            }
            let (name, value) = line.split_once(':').ok_or_else(|| bad("header without a colon"))?;
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)) {
                return Err(bad("bad header name"));
            }
            headers.push((name.to_string(), value.trim().to_string()));
        }
        Ok(Head { start, headers })
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn count(&self, name: &str) -> usize {
        self.headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name)).count()
    }
}

/// Split `host:port` / `[v6]:port` / `host` (default port when none).
pub fn split_authority(auth: &str, default_port: Option<u16>) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = auth.strip_prefix('[') {
        let (h, after) = rest.split_once(']')?;
        (h.to_string(), after.strip_prefix(':').map(str::to_string))
    } else {
        match auth.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h.to_string(), Some(p.to_string())),
            Some(_) => return None,
            None => (auth.to_string(), None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port = match port {
        Some(p) => p.parse::<u16>().ok().filter(|p| *p != 0)?,
        None => default_port?,
    };
    Some((host, port))
}

/// Undo `Transfer-Encoding: chunked` on a complete body. `None` when malformed or truncated.
pub fn dechunk(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = find(data, b"\r\n")?;
        let size_text = std::str::from_utf8(&data[..eol]).ok()?.split(';').next()?.trim();
        let size = usize::from_str_radix(size_text, 16).ok()?;
        data = &data[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        if data.len() < size + 2 || &data[size..size + 2] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
}

/// Replace every occurrence of `needle` in `data`.
pub fn replace_all(data: &[u8], needle: &[u8], with: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i..].starts_with(needle) {
            out.extend_from_slice(with);
            i += needle.len();
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads_are_strict() {
        assert!(Head::parse("GET / HTTP/1.1\r\nHost: a").is_ok());
        assert!(Head::parse("GET / HTTP/1.1\r\nHost: a\nX: b").is_err(), "bare LF");
        assert!(Head::parse("GET / HTTP/1.1\r\n folded: a").is_err());
        assert!(Head::parse("GET / HTTP/1.1\r\nBad Name: a").is_err());
        assert!(Head::parse("GET / HTTP/1.1\r\nX: a\0b").is_err());
    }

    #[test]
    fn authority_and_chunks() {
        assert_eq!(split_authority("a.com:443", None), Some(("a.com".into(), 443)));
        assert_eq!(split_authority("[::1]:80", None), Some(("::1".into(), 80)));
        assert_eq!(split_authority("a.com", Some(443)), Some(("a.com".into(), 443)));
        assert_eq!(split_authority("a.com", None), None);
        assert_eq!(split_authority("a.com:0", None), None);
        assert_eq!(dechunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"), Some(b"abcde".to_vec()));
        assert_eq!(dechunk(b"3\r\nab"), None);
        assert_eq!(replace_all(b"xSECRETySECRET", b"SECRET", b"P"), b"xPyP");
    }
}

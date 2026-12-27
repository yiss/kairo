//! Minimal HTTP/1.1 header parsing and framing helpers.
//!
//! The console speaks a slightly relaxed dialect of HTTP over TCP/9295:
//! responses are `HTTP/1.1 <code> <text>\r\n` followed by `Key: Value`
//! lines, and registration responses carry another header block as body.

use kairo_core::{Error, Result};

/// Parsed HTTP response head.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HttpResponse {
    pub code: u16,
    /// Headers in the order they appeared.
    pub headers: Vec<(String, String)>,
}

impl HttpResponse {
    /// Case-insensitive header lookup (first match).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Case-sensitive header lookup (some protocol fields are case-sensitive
    /// in chiaki; prefer [`Self::header`] unless you need exact matching).
    pub fn header_exact(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Locate the end of an HTTP header block.
///
/// Returns the number of bytes up to and including the terminating blank
/// line (`\r\n\r\n` or `\n\n`).
pub fn find_header_end(buf: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < buf.len() {
        if buf[i] == b'\n' {
            if i + 1 < buf.len() && buf[i + 1] == b'\n' {
                return Some(i + 2);
            }
            if i + 2 < buf.len() && buf[i + 1] == b'\r' && buf[i + 2] == b'\n' {
                return Some(i + 3);
            }
        }
        i += 1;
    }
    None
}

/// Parse a block of `Key: Value` lines (no status line).
///
/// Lines are separated by `\r\n` or `\n`; a leading space after the colon is
/// skipped. Parsing stops at the first NUL byte or blank line.
pub fn parse_header_lines(buf: &[u8]) -> Result<Vec<(String, String)>> {
    let mut headers = Vec::new();
    let text_end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let text = std::str::from_utf8(&buf[..text_end]).map_err(|_| Error::InvalidData)?;
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let Some(colon) = line.find(':') else {
            return Err(Error::InvalidData);
        };
        if colon == 0 {
            return Err(Error::InvalidData);
        }
        let key = &line[..colon];
        let value = line[colon + 1..]
            .strip_prefix(' ')
            .unwrap_or(&line[colon + 1..]);
        if value.is_empty() {
            // chiaki rejects empty values; be tolerant and keep them, callers
            // validate the fields they need.
            headers.push((key.to_string(), String::new()));
        } else {
            headers.push((key.to_string(), value.to_string()));
        }
    }
    Ok(headers)
}

/// Parse an HTTP response head (status line + headers).
///
/// Returns the parsed response and the offset of the first body byte.
pub fn parse_response(buf: &[u8]) -> Result<(HttpResponse, usize)> {
    const PREFIX: &[u8] = b"HTTP/1.1 ";
    if buf.len() < PREFIX.len() || &buf[..PREFIX.len()] != PREFIX {
        return Err(Error::InvalidData);
    }
    let line_end = buf[PREFIX.len()..]
        .iter()
        .position(|&b| b == b'\n')
        .map(|p| p + PREFIX.len())
        .ok_or(Error::InvalidData)?;
    let mut status_line = &buf[PREFIX.len()..line_end];
    if let Some(stripped) = status_line.strip_suffix(b"\r") {
        status_line = stripped;
    }
    let status_text = std::str::from_utf8(status_line).map_err(|_| Error::InvalidData)?;
    let code_str = status_text
        .split_whitespace()
        .next()
        .ok_or(Error::InvalidData)?;
    let code: u16 = code_str.parse().map_err(|_| Error::InvalidData)?;
    if code == 0 {
        return Err(Error::InvalidData);
    }

    // The header block extends to the first blank line (or end of buffer).
    let rest = &buf[line_end + 1..];
    let (header_block, consumed) = match find_header_end(rest) {
        Some(end) => (&rest[..end], line_end + 1 + end),
        None => (rest, buf.len()),
    };
    let headers = parse_header_lines(header_block)?;
    Ok((HttpResponse { code, headers }, consumed))
}

/// Parse a registration response body: a header block with no status line.
pub fn parse_header_block(buf: &[u8]) -> Result<Vec<(String, String)>> {
    parse_header_lines(buf)
}

/// Read from `reader` until a complete HTTP header block is buffered.
///
/// `buf` may already contain data; new bytes are appended. Returns the number
/// of bytes belonging to the header (bytes after it in `buf` are body data).
/// The caller is responsible for setting a read timeout on the underlying
/// stream.
pub fn read_http_header<R: std::io::Read>(reader: &mut R, buf: &mut Vec<u8>) -> Result<usize> {
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = find_header_end(buf) {
            return Ok(end);
        }
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            return Err(Error::Disconnected);
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 64 * 1024 {
            return Err(Error::InvalidResponse);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_simple_response() {
        let raw = b"HTTP/1.1 200 OK\r\nRP-Nonce: AQIDBAUGBwgJCgsMDQ4PEA==\r\nRP-Version: 10.0\r\nContent-Length: 0\r\n\r\n";
        let (resp, consumed) = parse_response(raw).unwrap();
        assert_eq!(resp.code, 200);
        assert_eq!(consumed, raw.len());
        assert_eq!(resp.header("rp-nonce"), Some("AQIDBAUGBwgJCgsMDQ4PEA=="));
        assert_eq!(resp.header("RP-Version"), Some("10.0"));
        assert_eq!(resp.header("missing"), None);
    }

    #[test]
    fn parse_response_with_body() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        let (resp, consumed) = parse_response(raw).unwrap();
        assert_eq!(resp.code, 200);
        assert_eq!(&raw[consumed..], b"hello");
    }

    #[test]
    fn parse_error_response() {
        let raw = b"HTTP/1.1 403 Forbidden\r\nRP-Application-Reason: 0x80108b10\r\nRP-Version: 10.0\r\n\r\n";
        let (resp, _) = parse_response(raw).unwrap();
        assert_eq!(resp.code, 403);
        assert_eq!(resp.header("RP-Application-Reason"), Some("0x80108b10"));
    }

    #[test]
    fn parse_header_block_lines() {
        let raw = b"PS4-RegistKey: 00112233445566778899aabbccddeeff\r\nRP-Key: ffeeddccbbaa99887766554433221100\r\nPS4-Mac: 001122334455\r\nPS4-Nickname: Living Room\r\n";
        let headers = parse_header_block(raw).unwrap();
        assert_eq!(headers.len(), 4);
        assert_eq!(headers[0].0, "PS4-RegistKey");
        assert_eq!(headers[3].1, "Living Room");
    }

    #[test]
    fn rejects_non_http() {
        assert!(parse_response(b"RP 103 OK\r\n\r\n").is_err());
    }
}

//! Minimal HTTP/1.1 client for the hub's REST API.
//!
//! The hub speaks plain HTTP on the LAN and closes the connection after every API answer
//! (Harmony-NG `docs/API.md`, "Time limits"), so one request per connection is all we need.

use futures_lite::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::HubError;

/// Largest response we accept. The hub's biggest answers are a few KB.
const MAX_RESPONSE: usize = 1 << 20;

pub struct Request<'a> {
    pub method: &'a str,
    /// Value of the `Host` header, `host:port`.
    pub host: &'a str,
    pub path: &'a str,
    pub bearer: Option<&'a str>,
    /// JSON request body. The activity routes take JSON only.
    pub json_body: Option<&'a str>,
}

impl Request<'_> {
    pub fn encode(&self) -> Vec<u8> {
        let mut s = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n",
            self.method, self.path, self.host
        );
        if let Some(token) = self.bearer {
            s.push_str("Authorization: Bearer ");
            s.push_str(token);
            s.push_str("\r\n");
        }
        if let Some(body) = self.json_body {
            s.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        s.push_str("\r\n");
        if let Some(body) = self.json_body {
            s.push_str(body);
        }
        s.into_bytes()
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub struct Head {
    pub status: u16,
    /// Header names in lower case.
    pub headers: Vec<(String, String)>,
    /// Number of bytes the head takes, including the empty line.
    pub len: usize,
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

fn bad(msg: &str) -> HubError {
    HubError::Protocol(msg.to_string())
}

/// Parses the status line and headers once they are complete.
pub fn parse_head(buf: &[u8]) -> Result<Option<Head>, HubError> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&buf[..end]).map_err(|_| bad("response head is not UTF-8"))?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(bad("not an HTTP/1.x response"));
    }
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| bad("bad status line"))?;
    let mut headers = Vec::new();
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(|| bad("bad header line"))?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    Ok(Some(Head {
        status,
        headers,
        len: end + 4,
    }))
}

/// Parses a response from the bytes received so far. `Ok(None)` means more bytes are needed.
/// `eof` says the peer has closed the connection.
pub fn parse_response(buf: &[u8], eof: bool) -> Result<Option<Response>, HubError> {
    let Some(head) = parse_head(buf)? else {
        return if eof {
            Err(bad("connection closed before the response head"))
        } else {
            Ok(None)
        };
    };
    let rest = &buf[head.len..];
    let chunked = head
        .header("transfer-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
    let body = if chunked {
        match decode_chunked(rest)? {
            Some(body) => body,
            None if eof => return Err(bad("connection closed inside a chunked body")),
            None => return Ok(None),
        }
    } else if let Some(len) = head.header("content-length") {
        let len: usize = len.parse().map_err(|_| bad("bad Content-Length"))?;
        if len > MAX_RESPONSE {
            return Err(bad("response too large"));
        }
        if rest.len() >= len {
            rest[..len].to_vec()
        } else if eof {
            return Err(bad("connection closed inside the body"));
        } else {
            return Ok(None);
        }
    } else if eof {
        rest.to_vec()
    } else {
        return Ok(None);
    };
    Ok(Some(Response {
        status: head.status,
        body,
    }))
}

fn decode_chunked(mut rest: &[u8]) -> Result<Option<Vec<u8>>, HubError> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = rest.windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let line = std::str::from_utf8(&rest[..line_end]).map_err(|_| bad("bad chunk size"))?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| bad("bad chunk size"))?;
        if size > MAX_RESPONSE || out.len() + size > MAX_RESPONSE {
            return Err(bad("response too large"));
        }
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Ok(Some(out));
        }
        if rest.len() < size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

/// Sends one request on a fresh connection and reads its response.
pub async fn roundtrip<S>(stream: &mut S, request: &Request<'_>) -> Result<Response, HubError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream.write_all(&request.encode()).await?;
    stream.flush().await?;
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    loop {
        let n = stream.read(&mut chunk).await?;
        buf.extend_from_slice(&chunk[..n]);
        if let Some(response) = parse_response(&buf, n == 0)? {
            return Ok(response);
        }
        if buf.len() > MAX_RESPONSE + 8192 {
            return Err(bad("response too large"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_get_with_bearer() {
        let req = Request {
            method: "GET",
            host: "10.0.0.1:8089",
            path: "/api/activities",
            bearer: Some("pat_test"),
            json_body: None,
        };
        let text = String::from_utf8(req.encode()).unwrap();
        assert!(text.starts_with("GET /api/activities HTTP/1.1\r\nHost: 10.0.0.1:8089\r\n"));
        assert!(text.contains("\r\nAuthorization: Bearer pat_test\r\n"));
        assert!(text.ends_with("\r\n\r\n"));
        assert!(!text.contains("Content-Length"));
    }

    #[test]
    fn encodes_post_with_json_body() {
        let req = Request {
            method: "POST",
            host: "h:1",
            path: "/api/activity",
            bearer: None,
            json_body: Some(r#"{"activity":"2"}"#),
        };
        let text = String::from_utf8(req.encode()).unwrap();
        assert!(text.contains("\r\nContent-Type: application/json\r\nContent-Length: 16\r\n"));
        assert!(text.ends_with("\r\n\r\n{\"activity\":\"2\"}"));
        assert!(!text.contains("Authorization"));
    }

    #[test]
    fn parses_content_length_response_incrementally() {
        let full = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
        for cut in 0..full.len() {
            assert!(
                parse_response(&full[..cut], false).unwrap().is_none(),
                "cut {cut}"
            );
        }
        let r = parse_response(full, false).unwrap().unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, &b"hello"[..]));
    }

    #[test]
    fn truncated_body_is_an_error() {
        let part = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhel";
        assert!(parse_response(part, true).is_err());
    }

    #[test]
    fn body_without_length_ends_at_eof() {
        let full = b"HTTP/1.0 401 Unauthorized\r\n\r\nno";
        assert!(parse_response(full, false).unwrap().is_none());
        let r = parse_response(full, true).unwrap().unwrap();
        assert_eq!((r.status, r.body.as_slice()), (401, &b"no"[..]));
    }

    #[test]
    fn parses_chunked_body() {
        let full = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        let r = parse_response(full, false).unwrap().unwrap();
        assert_eq!(r.body, b"abcde");
        assert!(
            parse_response(&full[..full.len() - 6], false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_response(b"SSH-2.0-dropbear\r\n\r\n", false).is_err());
    }
}

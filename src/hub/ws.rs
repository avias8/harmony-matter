//! Minimal WebSocket client (RFC 6455) for the hub's `/ws` event stream.
//!
//! Text messages only, no extensions. Pings are answered, fragmented messages are joined.

use std::hash::{BuildHasher, Hasher};

use futures_lite::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::HubError;
use super::http::parse_head;

/// Largest message we accept. The hub's snapshot frame "can exceed 4 KB"; this leaves room.
const MAX_MESSAGE: usize = 1 << 20;

const OP_CONTINUATION: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

#[derive(Debug, PartialEq)]
pub struct Frame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Vec<u8>,
}

fn bad(msg: &str) -> HubError {
    HubError::Protocol(msg.to_string())
}

/// Random bytes without a dependency: every `RandomState` is seeded differently by std.
/// Good enough for frame masks and the handshake nonce, which are not secrets.
fn random_u64() -> u64 {
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Decodes one frame from the start of `buf`. `Ok(None)` means more bytes are needed;
/// otherwise the frame and the number of bytes it took.
pub fn decode_frame(buf: &[u8]) -> Result<Option<(Frame, usize)>, HubError> {
    if buf.len() < 2 {
        return Ok(None);
    }
    if buf[0] & 0x70 != 0 {
        return Err(bad("WebSocket frame uses an extension we did not ask for"));
    }
    let fin = buf[0] & 0x80 != 0;
    let opcode = buf[0] & 0x0F;
    let masked = buf[1] & 0x80 != 0;
    let (len, mut pos) = match buf[1] & 0x7F {
        126 => {
            if buf.len() < 4 {
                return Ok(None);
            }
            (u64::from(u16::from_be_bytes([buf[2], buf[3]])), 4)
        }
        127 => {
            if buf.len() < 10 {
                return Ok(None);
            }
            (u64::from_be_bytes(buf[2..10].try_into().unwrap()), 10)
        }
        n => (u64::from(n), 2),
    };
    if len > MAX_MESSAGE as u64 {
        return Err(bad("WebSocket frame too large"));
    }
    let len = len as usize;
    let mask = if masked {
        if buf.len() < pos + 4 {
            return Ok(None);
        }
        let m = [buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]];
        pos += 4;
        Some(m)
    } else {
        None
    };
    if buf.len() < pos + len {
        return Ok(None);
    }
    let mut payload = buf[pos..pos + len].to_vec();
    if let Some(mask) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Ok(Some((
        Frame {
            fin,
            opcode,
            payload,
        },
        pos + len,
    )))
}

/// Encodes one final frame. Frames from a client must be masked.
pub fn encode_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | opcode);
    match payload.len() {
        n if n < 126 => out.push(0x80 | n as u8),
        n if n <= 0xFFFF => {
            out.push(0x80 | 126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(0x80 | 127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(&mask);
    out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    out
}

/// An open WebSocket connection.
///
/// `next_text` keeps all partial state in `self`, so dropping its future (for example when a
/// timeout wins a race) and calling it again loses no received data.
pub struct WebSocket<S> {
    stream: S,
    buf: Vec<u8>,
    /// Payload of a fragmented message received so far.
    partial: Option<Vec<u8>>,
    /// Frames received so far, of any kind (pings included).
    frames: u64,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WebSocket<S> {
    /// Performs the opening handshake. `host` is the `Host` header value; `bearer` is sent as
    /// `Authorization: Bearer`, which the hub accepts on the upgrade (API.md 11.4), so the
    /// token never appears in a URL.
    pub async fn connect(
        mut stream: S,
        host: &str,
        path: &str,
        bearer: Option<&str>,
    ) -> Result<Self, HubError> {
        let mut nonce = [0u8; 16];
        nonce[..8].copy_from_slice(&random_u64().to_be_bytes());
        nonce[8..].copy_from_slice(&random_u64().to_be_bytes());
        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n",
            base64(&nonce)
        );
        if let Some(token) = bearer {
            req.push_str("Authorization: Bearer ");
            req.push_str(token);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;

        let mut buf = Vec::with_capacity(4096);
        let mut chunk = [0u8; 2048];
        let head = loop {
            if let Some(head) = parse_head(&buf)? {
                break head;
            }
            if buf.len() > 16 * 1024 {
                return Err(bad("WebSocket handshake answer too large"));
            }
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                // The hub closes without an answer when it refuses an Origin (API.md intro).
                return Err(bad("connection closed during the WebSocket handshake"));
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        if head.status != 101 {
            return Err(HubError::Api {
                status: head.status,
                message: "WebSocket upgrade refused".to_string(),
            });
        }
        let upgraded = head
            .header("upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
        if !upgraded {
            return Err(bad("101 answer without Upgrade: websocket"));
        }
        buf.drain(..head.len);
        Ok(Self {
            stream,
            buf,
            partial: None,
            frames: 0,
        })
    }

    /// How many frames have arrived, pings included: proof that the peer is alive even
    /// when it has nothing to say.
    pub fn frames_received(&self) -> u64 {
        self.frames
    }

    async fn send(&mut self, opcode: u8, payload: &[u8]) -> Result<(), HubError> {
        let mask = (random_u64() as u32).to_be_bytes();
        self.stream
            .write_all(&encode_frame(opcode, payload, mask))
            .await?;
        self.stream.flush().await?;
        Ok(())
    }

    /// Waits for the next text message. `Ok(None)` means the peer closed the connection
    /// with a close frame.
    pub async fn next_text(&mut self) -> Result<Option<String>, HubError> {
        loop {
            let Some((frame, used)) = decode_frame(&self.buf)? else {
                let mut chunk = [0u8; 4096];
                let n = self.stream.read(&mut chunk).await?;
                if n == 0 {
                    return Err(HubError::Io(std::io::ErrorKind::UnexpectedEof.into()));
                }
                self.buf.extend_from_slice(&chunk[..n]);
                continue;
            };
            self.buf.drain(..used);
            self.frames += 1;
            match frame.opcode {
                OP_PING => self.send(OP_PONG, &frame.payload).await?,
                OP_PONG => {}
                OP_CLOSE => {
                    // Best effort: the peer may already be gone.
                    let _ = self.send(OP_CLOSE, &frame.payload).await;
                    return Ok(None);
                }
                OP_TEXT | OP_BINARY | OP_CONTINUATION => {
                    let mut payload = match (frame.opcode, self.partial.take()) {
                        (OP_CONTINUATION, Some(mut start)) => {
                            start.extend_from_slice(&frame.payload);
                            start
                        }
                        (OP_CONTINUATION, None) => return Err(bad("continuation without a start")),
                        (_, Some(_)) => return Err(bad("new message inside a fragmented one")),
                        (_, None) => frame.payload,
                    };
                    if payload.len() > MAX_MESSAGE {
                        return Err(bad("WebSocket message too large"));
                    }
                    if !frame.fin {
                        self.partial = Some(std::mem::take(&mut payload));
                        continue;
                    }
                    return String::from_utf8(payload)
                        .map(Some)
                        .map_err(|_| bad("WebSocket message is not UTF-8"));
                }
                _ => return Err(bad("unknown WebSocket opcode")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testutil::MockStream;
    use futures_lite::future::block_on;

    fn server_frame(first: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![first];
        if payload.len() < 126 {
            out.push(payload.len() as u8);
        } else {
            out.push(126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        out.extend_from_slice(payload);
        out
    }

    const ACCEPT: &[u8] =
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: x\r\n\r\n";

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }

    #[test]
    fn frame_roundtrip_with_mask() {
        for len in [0usize, 5, 125, 126, 300, 70_000] {
            let payload: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let bytes = encode_frame(OP_TEXT, &payload, [1, 2, 3, 4]);
            assert!(decode_frame(&bytes[..bytes.len() - 1]).unwrap().is_none() || len == 0);
            let (frame, used) = decode_frame(&bytes).unwrap().unwrap();
            assert_eq!(used, bytes.len());
            assert_eq!(
                frame,
                Frame {
                    fin: true,
                    opcode: OP_TEXT,
                    payload
                }
            );
        }
    }

    #[test]
    fn masks_like_rfc6455_example() {
        // RFC 6455 section 5.7: a single-frame masked text message "Hello".
        let bytes = encode_frame(OP_TEXT, b"Hello", [0x37, 0xfa, 0x21, 0x3d]);
        assert_eq!(
            bytes,
            [
                0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58
            ]
        );
    }

    #[test]
    fn handshake_sends_bearer_and_reads_messages() {
        let mut input = ACCEPT.to_vec();
        input.extend(server_frame(0x81, br#"{"type":"snapshot"}"#));
        input.extend(server_frame(0x89, b"hi")); // ping
        input.extend(server_frame(0x01, b"ab")); // fragmented text
        input.extend(server_frame(0x80, b"cd"));
        input.extend(server_frame(0x88, &[0x03, 0xF0])); // close 1008
        let mut stream = MockStream::new(input);
        block_on(async {
            let mut ws = WebSocket::connect(&mut stream, "h:8089", "/ws", Some("pat_test"))
                .await
                .unwrap();
            assert_eq!(
                ws.next_text().await.unwrap().as_deref(),
                Some(r#"{"type":"snapshot"}"#)
            );
            assert_eq!(ws.frames_received(), 1);
            assert_eq!(ws.next_text().await.unwrap().as_deref(), Some("abcd"));
            assert_eq!(ws.frames_received(), 4, "the ping counts as a sign of life");
            assert_eq!(ws.next_text().await.unwrap(), None);
        });
        let written = stream.written;
        let head_end = written.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = std::str::from_utf8(&written[..head_end]).unwrap();
        assert!(head.starts_with("GET /ws HTTP/1.1\r\nHost: h:8089\r\n"));
        assert!(head.contains("\r\nAuthorization: Bearer pat_test\r\n"));
        assert!(head.contains("\r\nSec-WebSocket-Version: 13\r\n"));
        // After the handshake: a masked pong echoing the ping payload, then our close.
        let (pong, used) = decode_frame(&written[head_end..]).unwrap().unwrap();
        assert_eq!(
            pong,
            Frame {
                fin: true,
                opcode: OP_PONG,
                payload: b"hi".to_vec()
            }
        );
        assert_eq!(
            written[head_end + 1] & 0x80,
            0x80,
            "client frames must be masked"
        );
        let (close, _) = decode_frame(&written[head_end + used..]).unwrap().unwrap();
        assert_eq!(close.opcode, OP_CLOSE);
    }

    #[test]
    fn refused_upgrade_reports_the_status() {
        let mut stream = MockStream::new(
            b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"Harmony Hub\"\r\n\r\n"
                .to_vec(),
        );
        let err = block_on(WebSocket::connect(&mut stream, "h", "/ws", None))
            .err()
            .unwrap();
        assert!(matches!(err, HubError::Api { status: 401, .. }));
    }

    #[test]
    fn end_of_stream_without_close_is_an_error() {
        let mut stream = MockStream::new(ACCEPT.to_vec());
        block_on(async {
            let mut ws = WebSocket::connect(&mut stream, "h", "/ws", None)
                .await
                .unwrap();
            assert!(matches!(ws.next_text().await, Err(HubError::Io(_))));
        });
    }
}

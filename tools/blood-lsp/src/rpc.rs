//! LSP base protocol framing (`Content-Length` headers) on top of serde_json.

use serde_json::Value;
use std::io::{self, BufRead, Write};

/// Reads one JSON-RPC message. Returns `Ok(None)` on a clean EOF between
/// messages and an error when a frame is truncated or malformed.
pub fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            if content_length.is_none() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "eof inside headers",
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse::<usize>().ok();
            }
        }
    }
    let length = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
    })?;
    let mut buf = vec![0u8; length];
    reader.read_exact(&mut buf)?;
    let value: Value = serde_json::from_slice(&buf).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid JSON-RPC payload: {e}"),
        )
    })?;
    Ok(Some(value))
}

/// Writes one JSON-RPC message preceded by its `Content-Length` header and flushes.
pub fn write_message<W: Write>(writer: &mut W, msg: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

/// Parses a raw frame from a byte slice (used by tests and by transports that
/// hand us whole frames).
#[cfg(test)]
pub fn parse_frames(bytes: &[u8]) -> Vec<Value> {
    let mut cursor = io::Cursor::new(bytes);
    let mut out = Vec::new();
    while let Ok(Some(msg)) = read_message(&mut cursor) {
        out.push(msg);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_messages() {
        let mut buf: Vec<u8> = Vec::new();
        let a = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"x": "ğ"}});
        let b = json!({"jsonrpc": "2.0", "id": "srv-1", "result": null});
        write_message(&mut buf, &a).unwrap();
        write_message(&mut buf, &b).unwrap();
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("Content-Length: "));
        assert!(text.contains("\r\n\r\n"));
        assert_eq!(parse_frames(&buf), vec![a, b]);
    }

    #[test]
    fn accepts_extra_headers_and_odd_casing() {
        let body = br#"{"jsonrpc":"2.0","id":7,"result":{}}"#;
        let frame = format!(
            "content-length: {}\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n",
            body.len()
        );
        let mut data = frame.into_bytes();
        data.extend_from_slice(body);
        let msgs = parse_frames(&data);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["id"], 7);
    }

    #[test]
    fn clean_eof_is_none() {
        let mut cursor = io::Cursor::new(Vec::new());
        assert!(read_message(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn truncated_payload_is_an_error() {
        let mut cursor = io::Cursor::new(b"Content-Length: 50\r\n\r\n{}".to_vec());
        assert!(read_message(&mut cursor).is_err());
    }

    #[test]
    fn missing_content_length_is_an_error() {
        let mut cursor = io::Cursor::new(b"X-Other: 1\r\n\r\n{}".to_vec());
        assert!(read_message(&mut cursor).is_err());
    }
}

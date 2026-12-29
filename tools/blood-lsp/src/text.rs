//! Position/offset conversion (UTF-16 code units, as negotiated by `blood lsp`),
//! line indexing and `file://` URI helpers.

use std::path::{Path, PathBuf};

/// Maps between byte offsets and LSP `(line, character)` positions.
pub struct LineIndex {
    starts: Vec<usize>,
    len: usize,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut starts = vec![0usize];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i + 1);
            }
        }
        Self {
            starts,
            len: text.len(),
        }
    }

    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    pub fn line_start(&self, line: usize) -> usize {
        self.starts.get(line).copied().unwrap_or(self.len)
    }

    /// Byte offset of the start of the line after `line` (or `text.len()`).
    fn line_end(&self, line: usize) -> usize {
        self.starts.get(line + 1).copied().unwrap_or(self.len)
    }

    pub fn line_of(&self, offset: usize) -> usize {
        let offset = offset.min(self.len);
        match self.starts.binary_search(&offset) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
    }

    /// Position of a byte offset. Offsets inside a multi-byte character are
    /// rounded down to the character boundary.
    pub fn position(&self, text: &str, mut offset: usize) -> (u32, u32) {
        offset = offset.min(text.len());
        while offset > 0 && !text.is_char_boundary(offset) {
            offset -= 1;
        }
        let line = self.line_of(offset);
        let start = self.line_start(line);
        let col = text[start..offset].encode_utf16().count();
        (line as u32, col as u32)
    }

    /// Byte offset of an LSP position; positions past the end of the line are
    /// clamped to the end of that line (excluding its line terminator).
    pub fn offset(&self, text: &str, line: u32, character: u32) -> usize {
        let line = line as usize;
        if line >= self.starts.len() {
            return text.len();
        }
        let start = self.line_start(line);
        let mut end = self.line_end(line);
        while end > start && matches!(text.as_bytes()[end - 1], b'\n' | b'\r') {
            end -= 1;
        }
        let mut units = 0u32;
        for (rel, ch) in text[start..end].char_indices() {
            let w = ch.len_utf16() as u32;
            if units + w > character {
                return start + rel;
            }
            units += w;
        }
        end
    }
}

/// Converts a `file://` URI into a local path. Returns `None` for other schemes.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // Strip an optional authority (`file://localhost/path`).
    let path_part = if let Some(after) = rest.strip_prefix("localhost/") {
        format!("/{after}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        // Windows style `file:///C:/x` or `file://C:/x`.
        rest.to_string()
    };
    let decoded = percent_decode(&path_part);
    if decoded.is_empty() {
        return None;
    }
    // `/C:/dir` -> `C:/dir` on Windows-style URIs.
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        return Some(PathBuf::from(&decoded[1..]));
    }
    Some(PathBuf::from(decoded))
}

#[allow(dead_code)] // inverse of `uri_to_path`; exercised by tests
pub fn path_to_uri(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !s.starts_with('/') {
        out.push('/');
    }
    for &b in s.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b'-'
                    | b'.'
                    | b'_'
                    | b'~'
                    | b':'
                    | b'@'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
            );
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hi = (b[i + 1] as char).to_digit(16);
            let lo = (b[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_round_trip_with_utf16() {
        let text = "let x = 1\r\nlet s = \"ğüş\"\nson\n";
        let idx = LineIndex::new(text);
        assert_eq!(idx.line_count(), 4);
        let off = text.find("son").unwrap();
        let (line, ch) = idx.position(text, off);
        assert_eq!((line, ch), (2, 0));
        assert_eq!(idx.offset(text, line, ch), off);

        // The emoji is one UTF-16 surrogate pair (2 units).
        let t2 = "a😀b";
        let i2 = LineIndex::new(t2);
        assert_eq!(i2.position(t2, 5), (0, 3));
        assert_eq!(i2.offset(t2, 0, 3), 5);
        assert_eq!(i2.offset(t2, 0, 1), 1);
        assert_eq!(i2.offset(t2, 0, 99), t2.len());
        assert_eq!(i2.offset(t2, 5, 0), t2.len());
    }

    #[test]
    fn uris_round_trip() {
        assert_eq!(
            uri_to_path("file:///tmp/a%20b/x.blood"),
            Some(PathBuf::from("/tmp/a b/x.blood"))
        );
        assert_eq!(
            uri_to_path("file:///C:/Users/x.blood"),
            Some(PathBuf::from("C:/Users/x.blood"))
        );
        assert_eq!(uri_to_path("untitled:Untitled-1"), None);
        assert_eq!(
            path_to_uri(Path::new("/tmp/a b/x.blood")),
            "file:///tmp/a%20b/x.blood"
        );
    }
}

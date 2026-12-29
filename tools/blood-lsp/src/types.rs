//! LSP value types shared by the feature modules.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::text::LineIndex;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

impl Range {
    pub fn new(line: u32, start_char: u32, end_char: u32) -> Self {
        Self {
            start: Position {
                line,
                character: start_char,
            },
            end: Position {
                line,
                character: end_char,
            },
        }
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// Byte offsets of this range in `text`; the result is ordered.
    pub fn byte_span(&self, text: &str, idx: &LineIndex) -> (usize, usize) {
        let a = idx.offset(text, self.start.line, self.start.character);
        let b = idx.offset(text, self.end.line, self.end.character);
        if a <= b {
            (a, b)
        } else {
            (b, a)
        }
    }

    pub fn to_value(self) -> Value {
        json!({
            "start": {"line": self.start.line, "character": self.start.character},
            "end": {"line": self.end.line, "character": self.end.character},
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TextEdit {
    pub range: Range,
    #[serde(rename = "newText")]
    pub new_text: String,
}

impl TextEdit {
    pub fn to_value(&self) -> Value {
        json!({"range": self.range.to_value(), "newText": self.new_text})
    }
}

/// Parses a `Range` out of a JSON value, returning `None` when malformed.
pub fn parse_range(v: &Value) -> Option<Range> {
    serde_json::from_value::<Range>(v.clone()).ok()
}

/// Parses a `{line, character}` position out of a JSON value.
pub fn parse_position(v: &Value) -> Option<Position> {
    serde_json::from_value::<Position>(v.clone()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_span_orders_and_converts() {
        let text = "ab\ncd\n";
        let idx = LineIndex::new(text);
        let r = Range {
            start: Position {
                line: 1,
                character: 1,
            },
            end: Position {
                line: 0,
                character: 1,
            },
        };
        assert_eq!(r.byte_span(text, &idx), (1, 4));
        let r2 = Range::new(1, 0, 2);
        assert_eq!(r2.byte_span(text, &idx), (3, 5));
        assert!(!r2.is_empty());
        assert!(Range::new(0, 0, 0).is_empty());
    }

    #[test]
    fn parses_and_serializes() {
        let v = json!({"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}});
        let r = parse_range(&v).unwrap();
        assert_eq!(r, Range::new(1, 2, 5));
        assert_eq!(parse_range(&json!({"start": 1})), None);
        assert_eq!(
            parse_position(&json!({"line": 3, "character": 4})),
            Some(Position {
                line: 3,
                character: 4
            })
        );
        assert_eq!(parse_position(&json!("x")), None);
        assert_eq!(r.to_value(), v);
        let e = TextEdit {
            range: r,
            new_text: "hi".into(),
        };
        assert_eq!(e.to_value(), json!({"range": v, "newText": "hi"}));
    }
}

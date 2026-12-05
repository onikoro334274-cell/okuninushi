//! A minimal JSON parser and serializer, hand-written on top of `std`
//! (the crate keeps its zero-dependency rule).
//!
//! Used by the query layer for three things: reading `attrs` documents
//! (field access such as `attrs.priority`, partial-update merges, and
//! full-text search), parsing JSON-API queries, and rendering values
//! back to JSON text.

use crate::error::{Error, Result};
use crate::value::Value;

/// A parsed JSON value. Objects keep insertion order.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    /// Parse JSON text. Trailing non-whitespace is an error.
    pub fn parse(text: &str) -> Result<JsonValue> {
        let mut p = Parser {
            chars: text.chars().collect(),
            pos: 0,
        };
        p.skip_ws();
        let v = p.value()?;
        p.skip_ws();
        if p.pos != p.chars.len() {
            return Err(Error::Parse(format!(
                "trailing characters after JSON value at position {}",
                p.pos
            )));
        }
        Ok(v)
    }

    /// Serialize back to JSON text.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            JsonValue::Null => out.push_str("null"),
            JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            JsonValue::Num(n) => out.push_str(&format_num(*n)),
            JsonValue::Str(s) => write_json_string(out, s),
            JsonValue::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            JsonValue::Object(pairs) => {
                out.push('{');
                for (i, (k, v)) in pairs.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(out, k);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }

    /// Look up a key in an object value.
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            JsonValue::Object(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Follow a path of object keys (`attrs.a.b` -> `["a", "b"]`).
    pub fn get_path(&self, path: &[String]) -> Option<&JsonValue> {
        let mut cur = self;
        for key in path {
            cur = cur.get(key)?;
        }
        Some(cur)
    }

    /// Convert to a database `Value`. Numbers that are integral become
    /// `Int`; arrays of numbers become `Vector`; anything else compound
    /// becomes `Json` (its serialized text).
    pub fn to_value(&self) -> Value {
        match self {
            JsonValue::Null => Value::Null,
            JsonValue::Bool(b) => Value::Bool(*b),
            JsonValue::Num(n) => num_to_value(*n),
            JsonValue::Str(s) => Value::Text(s.clone()),
            JsonValue::Array(items) => {
                if !items.is_empty()
                    && items.iter().all(|i| matches!(i, JsonValue::Num(_)))
                {
                    Value::Vector(
                        items
                            .iter()
                            .map(|i| match i {
                                JsonValue::Num(n) => *n as f32,
                                _ => unreachable!(),
                            })
                            .collect(),
                    )
                } else {
                    Value::Json(self.to_json())
                }
            }
            JsonValue::Object(_) => Value::Json(self.to_json()),
        }
    }
}

/// Convert a JSON number to `Int` when it is integral and in range,
/// otherwise `Float`.
pub fn num_to_value(n: f64) -> Value {
    if n.is_finite() && n.fract() == 0.0 && n >= i64::MIN as f64 && n <= i64::MAX as f64 {
        Value::Int(n as i64)
    } else {
        Value::Float(n)
    }
}

fn format_num(n: f64) -> String {
    if n.is_finite() && n.fract() == 0.0 && n.abs() <= 9.0e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, c: char) -> Result<()> {
        if self.bump() == Some(c) {
            Ok(())
        } else {
            Err(Error::Parse(format!(
                "expected '{c}' at position {}",
                self.pos
            )))
        }
    }

    fn value(&mut self) -> Result<JsonValue> {
        match self.peek() {
            Some('{') => {
                self.pos += 1;
                let mut pairs = Vec::new();
                self.skip_ws();
                if self.peek() == Some('}') {
                    self.pos += 1;
                    return Ok(JsonValue::Object(pairs));
                }
                loop {
                    self.skip_ws();
                    let key = match self.value()? {
                        JsonValue::Str(s) => s,
                        _ => {
                            return Err(Error::Parse(format!(
                                "object key must be a string at position {}",
                                self.pos
                            )))
                        }
                    };
                    self.skip_ws();
                    self.expect(':')?;
                    self.skip_ws();
                    let val = self.value()?;
                    pairs.push((key, val));
                    self.skip_ws();
                    match self.bump() {
                        Some(',') => continue,
                        Some('}') => break,
                        other => {
                            return Err(Error::Parse(format!(
                                "expected ',' or '}}' in object, got {other:?}"
                            )))
                        }
                    }
                }
                Ok(JsonValue::Object(pairs))
            }
            Some('[') => {
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_ws();
                if self.peek() == Some(']') {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                loop {
                    self.skip_ws();
                    items.push(self.value()?);
                    self.skip_ws();
                    match self.bump() {
                        Some(',') => continue,
                        Some(']') => break,
                        other => {
                            return Err(Error::Parse(format!(
                                "expected ',' or ']' in array, got {other:?}"
                            )))
                        }
                    }
                }
                Ok(JsonValue::Array(items))
            }
            Some('"') => Ok(JsonValue::Str(self.string()?)),
            Some('t') => {
                self.keyword("true")?;
                Ok(JsonValue::Bool(true))
            }
            Some('f') => {
                self.keyword("false")?;
                Ok(JsonValue::Bool(false))
            }
            Some('n') => {
                self.keyword("null")?;
                Ok(JsonValue::Null)
            }
            Some(c) if c == '-' || c.is_ascii_digit() => self.number(),
            other => Err(Error::Parse(format!(
                "unexpected character {other:?} at position {}",
                self.pos
            ))),
        }
    }

    fn keyword(&mut self, kw: &str) -> Result<()> {
        for c in kw.chars() {
            if self.bump() != Some(c) {
                return Err(Error::Parse(format!("invalid literal, expected {kw}")));
            }
        }
        Ok(())
    }

    fn number(&mut self) -> Result<JsonValue> {
        let start = self.pos;
        if self.peek() == Some('-') {
            self.pos += 1;
        }
        while matches!(self.peek(), Some(c) if c.is_ascii_digit() || c == '.' || c == 'e' || c == 'E' || c == '+' || c == '-') {
            self.pos += 1;
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        text.parse::<f64>()
            .map(JsonValue::Num)
            .map_err(|_| Error::Parse(format!("invalid number: {text}")))
    }

    fn string(&mut self) -> Result<String> {
        self.expect('"')?;
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(Error::Parse("unterminated string".into())),
                Some('"') => break,
                Some('\\') => match self.bump() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('/') => out.push('/'),
                    Some('b') => out.push('\u{0008}'),
                    Some('f') => out.push('\u{000C}'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('u') => {
                        let hi = self.hex4()?;
                        if (0xD800..0xDC00).contains(&hi) {
                            // High surrogate: try to pair with a low one.
                            if self.bump() == Some('\\') && self.bump() == Some('u') {
                                let lo = self.hex4()?;
                                if (0xDC00..0xE000).contains(&lo) {
                                    let cp = 0x10000
                                        + (((hi - 0xD800) as u32) << 10)
                                        + (lo - 0xDC00) as u32;
                                    out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                } else {
                                    out.push('\u{FFFD}');
                                }
                            } else {
                                out.push('\u{FFFD}');
                            }
                        } else {
                            out.push(char::from_u32(hi as u32).unwrap_or('\u{FFFD}'));
                        }
                    }
                    other => {
                        return Err(Error::Parse(format!("invalid escape: {other:?}")))
                    }
                },
                Some(c) => out.push(c),
            }
        }
        Ok(out)
    }

    fn hex4(&mut self) -> Result<u16> {
        let mut v: u16 = 0;
        for _ in 0..4 {
            let c = self
                .bump()
                .ok_or_else(|| Error::Parse("truncated \\u escape".into()))?;
            let d = c
                .to_digit(16)
                .ok_or_else(|| Error::Parse(format!("invalid hex digit: {c}")))?;
            v = v * 16 + d as u16;
        }
        Ok(v)
    }
}

/// Shallow-merge `patch` (a JSON object text) into `base` (a JSON
/// object text) and return the merged object text. A patch key whose
/// value is JSON `null` removes that key from the result.
pub fn merge_objects(base: &str, patch: &str) -> Result<String> {
    let base_v = JsonValue::parse(base)?;
    let patch_v = JsonValue::parse(patch)?;
    let mut pairs = match base_v {
        JsonValue::Object(pairs) => pairs,
        _ => {
            return Err(Error::Query(
                "existing attrs is not a JSON object; cannot merge".into(),
            ))
        }
    };
    let patch_pairs = match patch_v {
        JsonValue::Object(pairs) => pairs,
        _ => return Err(Error::Query("merge patch is not a JSON object".into())),
    };
    for (k, v) in patch_pairs {
        if v == JsonValue::Null {
            pairs.retain(|(ek, _)| *ek != k);
        } else if let Some(slot) = pairs.iter_mut().find(|(ek, _)| *ek == k) {
            slot.1 = v;
        } else {
            pairs.push((k, v));
        }
    }
    Ok(JsonValue::Object(pairs).to_json())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_roundtrip() {
        let v = JsonValue::parse(r#"{"a":1,"b":[true,null,"x"],"c":{"d":1.5}}"#).unwrap();
        assert_eq!(v.get("a"), Some(&JsonValue::Num(1.0)));
        assert_eq!(v.to_json(), r#"{"a":1,"b":[true,null,"x"],"c":{"d":1.5}}"#);
        assert_eq!(
            v.get_path(&["c".to_string(), "d".to_string()]),
            Some(&JsonValue::Num(1.5))
        );
    }

    #[test]
    fn merge_semantics() {
        let merged = merge_objects(r#"{"a":1,"b":2}"#, r#"{"b":3,"c":null,"d":"x"}"#).unwrap();
        assert_eq!(merged, r#"{"a":1,"b":3,"d":"x"}"#);
    }
}

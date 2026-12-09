//! The JSON parser: RFC 8259, refusing duplicate keys, out-of-range numbers
//! and lone surrogates.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use super::{Finite, Int, ParseError, Value};

const MAX_DEPTH: usize = 256;

/// Parses JSON bytes into a [`Value`].
pub fn from_slice(bytes: &[u8]) -> Result<Value, ParseError> {
    if let Err(e) = std::str::from_utf8(bytes) {
        return Err(ParseError::Syntax {
            offset: e.valid_up_to(),
        });
    }
    let mut p = Parser {
        b: bytes,
        i: 0,
        depth: 0,
    };
    p.ws();
    let v = p.value()?;
    p.ws();
    if p.i != p.b.len() {
        return Err(p.syntax());
    }
    Ok(v)
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    depth: usize,
}

impl Parser<'_> {
    fn syntax(&self) -> ParseError {
        ParseError::Syntax { offset: self.i }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn literal(&mut self, lit: &[u8]) -> Result<(), ParseError> {
        let b = self.b;
        if b[self.i..].starts_with(lit) {
            self.i += lit.len();
            Ok(())
        } else {
            Err(self.syntax())
        }
    }

    fn enter(&mut self) -> Result<(), ParseError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err(ParseError::TooDeep)
        } else {
            Ok(())
        }
    }

    fn value(&mut self) -> Result<Value, ParseError> {
        match self.peek() {
            Some(b'n') => self.literal(b"null").map(|()| Value::Null),
            Some(b't') => self.literal(b"true").map(|()| Value::Bool(true)),
            Some(b'f') => self.literal(b"false").map(|()| Value::Bool(false)),
            Some(b'"') => self.string().map(Value::String),
            Some(b'[') => self.array(),
            Some(b'{') => self.object(),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(self.syntax()),
        }
    }

    fn array(&mut self) -> Result<Value, ParseError> {
        self.enter()?;
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            self.depth -= 1;
            return Ok(Value::Array(items));
        }
        loop {
            self.ws();
            items.push(self.value()?);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    break;
                }
                _ => return Err(self.syntax()),
            }
        }
        self.depth -= 1;
        Ok(Value::Array(items))
    }

    fn object(&mut self) -> Result<Value, ParseError> {
        self.enter()?;
        self.i += 1;
        let mut map = BTreeMap::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            self.depth -= 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(self.syntax());
            }
            let key = self.string()?;
            self.ws();
            if self.peek() != Some(b':') {
                return Err(self.syntax());
            }
            self.i += 1;
            self.ws();
            let v = self.value()?;
            match map.entry(key) {
                Entry::Occupied(e) => return Err(ParseError::DuplicateKey(e.key().clone())),
                Entry::Vacant(e) => {
                    e.insert(v);
                }
            }
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                _ => return Err(self.syntax()),
            }
        }
        self.depth -= 1;
        Ok(Value::Object(map))
    }

    fn digits(&mut self) -> usize {
        let start = self.i;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        self.i - start
    }

    fn number(&mut self) -> Result<Value, ParseError> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return Err(self.syntax()),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.i += 1;
            if self.digits() == 0 {
                return Err(self.syntax());
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if self.digits() == 0 {
                return Err(self.syntax());
            }
        }
        let b = self.b;
        let text = std::str::from_utf8(&b[start..self.i])
            .map_err(|_| ParseError::Syntax { offset: start })?;
        if is_float {
            let x: f64 = text
                .parse()
                .map_err(|_| ParseError::Syntax { offset: start })?;
            Finite::new(x)
                .map(Value::Float)
                .ok_or(ParseError::FloatOutOfRange)
        } else {
            if text.trim_start_matches('-').len() > 20 {
                return Err(ParseError::IntOutOfRange);
            }
            let n: i128 = text.parse().map_err(|_| ParseError::IntOutOfRange)?;
            Int::new(n).map(Value::Int).ok_or(ParseError::IntOutOfRange)
        }
    }

    fn string(&mut self) -> Result<String, ParseError> {
        let b = self.b;
        self.i += 1;
        let mut out = String::new();
        loop {
            let start = self.i;
            while let Some(c) = self.peek() {
                if c == b'"' || c == b'\\' || c < 0x20 {
                    break;
                }
                self.i += 1;
            }
            // The whole input is valid UTF-8 and we only stop at ASCII bytes,
            // so this slice is on character boundaries.
            let chunk = std::str::from_utf8(&b[start..self.i])
                .map_err(|_| ParseError::Syntax { offset: start })?;
            out.push_str(chunk);
            match self.peek() {
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.i += 1;
                    self.escape(&mut out)?;
                }
                _ => return Err(self.syntax()),
            }
        }
    }

    fn escape(&mut self, out: &mut String) -> Result<(), ParseError> {
        let c = self.peek().ok_or_else(|| self.syntax())?;
        self.i += 1;
        let ch = match c {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let hi = self.hex4()?;
                let code = if (0xD800..=0xDBFF).contains(&hi) {
                    if self.peek() != Some(b'\\') {
                        return Err(ParseError::LoneSurrogate);
                    }
                    self.i += 1;
                    if self.peek() != Some(b'u') {
                        return Err(ParseError::LoneSurrogate);
                    }
                    self.i += 1;
                    let lo = self.hex4()?;
                    if !(0xDC00..=0xDFFF).contains(&lo) {
                        return Err(ParseError::LoneSurrogate);
                    }
                    0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                } else if (0xDC00..=0xDFFF).contains(&hi) {
                    return Err(ParseError::LoneSurrogate);
                } else {
                    hi
                };
                char::from_u32(code).ok_or(ParseError::LoneSurrogate)?
            }
            _ => return Err(ParseError::Syntax { offset: self.i - 1 }),
        };
        out.push(ch);
        Ok(())
    }

    fn hex4(&mut self) -> Result<u32, ParseError> {
        let b = self.b;
        let end = self.i + 4;
        let s = b.get(self.i..end).ok_or_else(|| self.syntax())?;
        let mut v = 0u32;
        for &c in s {
            let d = char::from(c)
                .to_digit(16)
                .ok_or(ParseError::Syntax { offset: self.i })?;
            v = v * 16 + d;
        }
        self.i = end;
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_rfc8259() {
        let v =
            from_slice(br#" { "a" : [1, -2.5e3, "x\u00e9\ud83c\udfb5", null, false] } "#).unwrap();
        let a = v.get("a").and_then(Value::as_array).unwrap();
        assert_eq!(a[0].as_u64(), Some(1));
        assert_eq!(a[1].as_f64(), Some(-2500.0));
        assert_eq!(a[2].as_str(), Some("xé🎵"));
    }

    #[test]
    fn refusals() {
        assert_eq!(
            from_slice(br#"{"a":1,"a":2}"#),
            Err(ParseError::DuplicateKey("a".into()))
        );
        assert_eq!(from_slice(br#""\ud800""#), Err(ParseError::LoneSurrogate));
        assert_eq!(from_slice(br#""\udc00x""#), Err(ParseError::LoneSurrogate));
        assert_eq!(from_slice(b"1e400"), Err(ParseError::FloatOutOfRange));
        assert!(matches!(from_slice(b"01"), Err(ParseError::Syntax { .. })));
        assert!(matches!(from_slice(b"1."), Err(ParseError::Syntax { .. })));
        assert!(matches!(
            from_slice(b"[1,]"),
            Err(ParseError::Syntax { .. })
        ));
        assert!(matches!(
            from_slice(b"\"a\nb\""),
            Err(ParseError::Syntax { .. })
        ));
        assert!(matches!(from_slice(b"NaN"), Err(ParseError::Syntax { .. })));
        assert!(matches!(
            from_slice(&[b'"', 0xff, b'"']),
            Err(ParseError::Syntax { offset: 1 })
        ));
        let deep = "[".repeat(300) + &"]".repeat(300);
        assert_eq!(from_slice(deep.as_bytes()), Err(ParseError::TooDeep));
    }
}

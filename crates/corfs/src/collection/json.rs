//! A strict JSON parser (RFC 8259) for the collection manifest, with the extra rules of
//! spec/collection.md §3: no BOM, no duplicate member names, strings of Unicode
//! scalar values. Numbers are kept as their text, so the manifest's integer rule
//! (`0|[1-9][0-9]*`) can be checked on what was written, not on a converted value.
//!
//! Hand-written rather than a dependency: the manifest is a small fixed shape, the
//! extra rules are not what general parsers enforce by default, and the base crate's
//! dependencies are kept few. Every input yields a value or an error, never a panic
//! (the `manifest` fuzz target checks this).

/// A parsed JSON value. Object members keep their order of appearance.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    /// The number's text as written (validated against the JSON grammar).
    Num(String),
    Str(String),
    Arr(Vec<Value>),
    Obj(Vec<(String, Value)>),
}

/// A syntax error and the byte offset it was found at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyntaxError {
    pub at: usize,
    pub what: &'static str,
}

/// Deeper input is refused instead of recursing further, so that a hostile manifest
/// cannot exhaust the stack. A version 1 manifest nests 3 deep.
const MAX_DEPTH: usize = 64;

pub(crate) fn parse(text: &[u8]) -> Result<Value, SyntaxError> {
    if text.starts_with(b"\xEF\xBB\xBF") {
        return Err(SyntaxError {
            at: 0,
            what: "starts with a byte order mark",
        });
    }
    // Validated once up front, so strings can be copied out byte by byte below.
    if let Err(e) = std::str::from_utf8(text) {
        return Err(SyntaxError {
            at: e.valid_up_to(),
            what: "not UTF-8",
        });
    }
    let mut p = Parser { s: text, i: 0 };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != text.len() {
        return Err(p.err("text after the JSON value"));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn err(&self, what: &'static str) -> SyntaxError {
        SyntaxError { at: self.i, what }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn eat(&mut self, b: u8, what: &'static str) -> Result<(), SyntaxError> {
        if self.peek() != Some(b) {
            return Err(self.err(what));
        }
        self.i += 1;
        Ok(())
    }

    fn value(&mut self, depth: usize) -> Result<Value, SyntaxError> {
        match self.peek() {
            Some(b'{') => self.object(depth + 1),
            Some(b'[') => self.array(depth + 1),
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b't') => self.literal(b"true", Value::Bool(true)),
            Some(b'f') => self.literal(b"false", Value::Bool(false)),
            Some(b'n') => self.literal(b"null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.err("expected a JSON value")),
            None => Err(self.err("unexpected end of text")),
        }
    }

    fn literal(&mut self, word: &[u8], v: Value) -> Result<Value, SyntaxError> {
        if self.s.get(self.i..self.i + word.len()) != Some(word) {
            return Err(self.err("expected a JSON value"));
        }
        self.i += word.len();
        Ok(v)
    }

    fn object(&mut self, depth: usize) -> Result<Value, SyntaxError> {
        if depth > MAX_DEPTH {
            return Err(self.err("nested too deeply"));
        }
        let start = self.i;
        self.i += 1;
        let mut members: Vec<(String, Value)> = Vec::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Value::Obj(members));
        }
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected a member name"));
            }
            let name = self.string()?;
            self.ws();
            self.eat(b':', "expected ':' after a member name")?;
            self.ws();
            let v = self.value(depth)?;
            members.push((name, v));
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                _ => return Err(self.err("expected ',' or '}' in an object")),
            }
        }
        // Sorted copies of the names, so that a large object costs O(n log n) here
        // rather than O(n^2).
        let mut names: Vec<&str> = members.iter().map(|(n, _)| n.as_str()).collect();
        names.sort_unstable();
        if names.windows(2).any(|w| w.first() == w.get(1)) {
            return Err(SyntaxError {
                at: start,
                what: "an object has two members of the same name",
            });
        }
        Ok(Value::Obj(members))
    }

    fn array(&mut self, depth: usize) -> Result<Value, SyntaxError> {
        if depth > MAX_DEPTH {
            return Err(self.err("nested too deeply"));
        }
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Value::Arr(items));
        }
        loop {
            self.ws();
            items.push(self.value(depth)?);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Value::Arr(items));
                }
                _ => return Err(self.err("expected ',' or ']' in an array")),
            }
        }
    }

    /// `-? (0 | [1-9][0-9]*) (. [0-9]+)? ([eE] [+-]? [0-9]+)?`
    fn number(&mut self) -> Result<Value, SyntaxError> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => self.digits(),
            _ => return Err(self.err("expected a digit")),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("expected a digit after '.'"));
            }
            self.digits();
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("expected a digit in the exponent"));
            }
            self.digits();
        }
        // ASCII only, so this is a valid str slice.
        let text = self.s.get(start..self.i).unwrap_or_default();
        Ok(Value::Num(String::from_utf8_lossy(text).into_owned()))
    }

    fn digits(&mut self) {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
    }

    fn string(&mut self) -> Result<String, SyntaxError> {
        self.i += 1; // the opening quote
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(b) = self.peek() else {
                return Err(self.err("unterminated string"));
            };
            match b {
                b'"' => {
                    self.i += 1;
                    // Raw bytes come from text validated as UTF-8 and are copied in
                    // whole sequences (a sequence never contains '"', '\\' or a
                    // control byte); escapes push whole chars. So this cannot fail.
                    return String::from_utf8(out).map_err(|_| self.err("not UTF-8"));
                }
                b'\\' => {
                    self.i += 1;
                    let c = self.escape()?;
                    let mut buf = [0; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                0x00..=0x1F => return Err(self.err("control character in a string")),
                _ => {
                    out.push(b);
                    self.i += 1;
                }
            }
        }
    }

    /// The escape after a backslash (the backslash already consumed).
    fn escape(&mut self) -> Result<char, SyntaxError> {
        let Some(b) = self.peek() else {
            return Err(self.err("unterminated string"));
        };
        self.i += 1;
        Ok(match b {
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
                let code = match hi {
                    0xD800..=0xDBFF => {
                        if self.s.get(self.i..self.i + 2) != Some(b"\\u") {
                            return Err(self.err("unpaired surrogate escape"));
                        }
                        self.i += 2;
                        let lo = self.hex4()?;
                        if !(0xDC00..=0xDFFF).contains(&lo) {
                            return Err(self.err("unpaired surrogate escape"));
                        }
                        0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                    }
                    0xDC00..=0xDFFF => return Err(self.err("unpaired surrogate escape")),
                    _ => hi,
                };
                char::from_u32(code).ok_or_else(|| self.err("invalid escape"))?
            }
            _ => return Err(self.err("invalid escape")),
        })
    }

    fn hex4(&mut self) -> Result<u32, SyntaxError> {
        let mut v = 0;
        for _ in 0..4 {
            let d = match self.peek() {
                Some(c @ b'0'..=b'9') => c - b'0',
                Some(c @ b'a'..=b'f') => c - b'a' + 10,
                Some(c @ b'A'..=b'F') => c - b'A' + 10,
                _ => return Err(self.err("expected 4 hex digits in \\u escape")),
            };
            v = v * 16 + u32::from(d);
            self.i += 1;
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> Value {
        parse(s.as_bytes()).unwrap_or_else(|e| panic!("{s:?}: {e:?}"))
    }

    fn bad(s: &[u8]) -> SyntaxError {
        parse(s).expect_err(&String::from_utf8_lossy(s))
    }

    #[test]
    fn values() {
        assert_eq!(ok(" null "), Value::Null);
        assert_eq!(
            ok("[true,false]"),
            Value::Arr(vec![Value::Bool(true), Value::Bool(false)])
        );
        assert_eq!(ok("-1.5e+3"), Value::Num("-1.5e+3".into()));
        assert_eq!(ok("0"), Value::Num("0".into()));
        assert_eq!(
            ok(r#"{"a":{},"b":[]}"#),
            Value::Obj(vec![
                ("a".into(), Value::Obj(vec![])),
                ("b".into(), Value::Arr(vec![]))
            ])
        );
        assert_eq!(
            ok(r#""\"\\\/\b\f\n\r\t\u00e9\ud83d\ude00日本""#),
            Value::Str("\"\\/\u{8}\u{c}\n\r\té😀日本".into())
        );
    }

    #[test]
    fn rejects() {
        for s in [
            &b""[..],
            b" ",
            b"\xEF\xBB\xBF{}",
            b"{} {}",
            b"01",
            b"1.",
            b".5",
            b"+1",
            b"1e",
            b"-",
            b"tru",
            b"nul",
            b"[1,]",
            b"{\"a\":1,}",
            b"{\"a\" 1}",
            b"{a:1}",
            b"{\"a\":1,\"a\":2}",
            b"\"\\ud800\"",
            b"\"\\udc00\"",
            b"\"\\ud800\\u0041\"",
            b"\"\\x\"",
            b"\"\\u12g4\"",
            b"\"a\nb\"",
            b"\"unterminated",
            b"\"\xff\"",
            b"[",
            b"{",
        ] {
            bad(s);
        }
        // Escaped names count as the names they spell.
        bad(br#"{"a":1,"\u0061":2}"#);
    }

    #[test]
    fn depth_is_bounded() {
        let deep = "[".repeat(MAX_DEPTH) + &"]".repeat(MAX_DEPTH);
        ok(&deep);
        let deeper = "[".repeat(MAX_DEPTH + 1) + &"]".repeat(MAX_DEPTH + 1);
        assert_eq!(bad(deeper.as_bytes()).what, "nested too deeply");
        // Far beyond the bound fails just as cleanly (no stack overflow).
        bad("[".repeat(1 << 20).as_bytes());
    }
}

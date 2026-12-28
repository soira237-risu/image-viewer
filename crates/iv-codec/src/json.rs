//! A small JSON reader and pretty-printer for the metadata AI image generators embed (NovelAI's
//! `Comment`, ComfyUI's graphs). Objects keep their members in file order (shown as written)
//! and numbers keep their text, so a 64-bit seed is never rounded through `f64`. Depth and size
//! are limited; malformed input is `None`, never a panic.

/// A parsed JSON value.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// The number as written (valid JSON number syntax).
    Number(String),
    String(String),
    Array(Vec<Json>),
    /// Members in file order (a repeated key keeps every copy; [`Json::get`] finds the first).
    Object(Vec<(String, Json)>),
}

/// Deepest nesting parsed: real metadata nests a handful of levels.
const MAX_DEPTH: usize = 128;

impl Json {
    /// Parses `s` as one JSON value (whitespace around it allowed).
    pub fn parse(s: &str) -> Option<Json> {
        let mut p = Parser { s: s.as_bytes(), pos: 0 };
        let v = p.value(0)?;
        p.ws();
        (p.pos == p.s.len()).then_some(v)
    }

    /// The member `key` of an object.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Follows `path` through nested objects.
    pub fn path(&self, path: &[&str]) -> Option<&Json> {
        path.iter().try_fold(self, |v, k| v.get(k))
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Number(n) => n.parse().ok().filter(|v: &f64| v.is_finite()),
            // some writers quote numbers
            Json::String(s) => s.trim().parse().ok().filter(|v: &f64| v.is_finite()),
            _ => None,
        }
    }

    /// A whole, non-negative number (a seed, a step count), exactly as written when it is an
    /// integer, or a float that is one (`28.0`).
    pub fn as_u64(&self) -> Option<u64> {
        let text = match self {
            Json::Number(n) => n.as_str(),
            Json::String(s) => s.trim(),
            _ => return None,
        };
        text.parse::<u64>().ok().or_else(|| {
            let v: f64 = text.parse().ok()?;
            (v.is_finite() && v >= 0.0 && v.fract() == 0.0 && v < 1.8e19).then_some(v as u64)
        })
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Json::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&[(String, Json)]> {
        match self {
            Json::Object(m) => Some(m),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Json::Null)
    }

    /// The value as JSON text, two spaces a level, one member a line; empty objects and arrays
    /// stay on one line.
    pub fn pretty(&self) -> String {
        let mut out = String::with_capacity(self.len_hint());
        self.write(&mut out, 0);
        out
    }

    fn len_hint(&self) -> usize {
        match self {
            Json::Null => 4,
            Json::Bool(b) => {
                if *b {
                    4
                } else {
                    5
                }
            }
            Json::Number(n) => n.len(),
            Json::String(s) => s.len() + 2,
            Json::Array(a) => 2 + a.iter().map(|v| v.len_hint() + 4).sum::<usize>(),
            Json::Object(m) => 2 + m.iter().map(|(k, v)| k.len() + 6 + v.len_hint()).sum::<usize>(),
        }
    }

    fn write(&self, out: &mut String, depth: usize) {
        const INDENT: &str = "                                                                ";
        let newline = |out: &mut String, depth: usize| {
            out.push('\n');
            let n = depth * 2;
            if n <= INDENT.len() {
                out.push_str(&INDENT[..n]);
            } else {
                out.extend(std::iter::repeat_n(' ', n));
            }
        };
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Number(n) => out.push_str(n),
            Json::String(s) => quote(s, out),
            Json::Array(a) if a.is_empty() => out.push_str("[]"),
            Json::Object(m) if m.is_empty() => out.push_str("{}"),
            Json::Array(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, depth + 1);
                    v.write(out, depth + 1);
                }
                newline(out, depth);
                out.push(']');
            }
            Json::Object(m) => {
                out.push('{');
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, depth + 1);
                    quote(k, out);
                    out.push_str(": ");
                    v.write(out, depth + 1);
                }
                newline(out, depth);
                out.push('}');
            }
        }
    }
}

/// `s` as a JSON string literal; non-ASCII text is kept as is (readable prompts).
fn quote(s: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let escaped = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0..=0x1f => "",
            _ => continue,
        };
        if start < i {
            out.push_str(&s[start..i]);
        }
        if b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t') {
            out.push_str("\\u00");
            out.push(HEX[usize::from(b >> 4)] as char);
            out.push(HEX[usize::from(b & 0x0f)] as char);
        } else {
            out.push_str(escaped);
        }
        start = i + 1;
    }
    if start < s.len() {
        out.push_str(&s[start..]);
    }
    out.push('"');
}

/// `s` re-indented as JSON when it is a JSON object or array; `None` otherwise.
pub fn pretty_json(s: &str) -> Option<String> {
    let t = s.trim();
    if !(t.starts_with('{') || t.starts_with('[')) {
        return None;
    }
    Json::parse(t).map(|v| v.pretty())
}

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.s.get(self.pos).is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, b: u8) -> bool {
        if self.s.get(self.pos) == Some(&b) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn literal(&mut self, word: &[u8], v: Json) -> Option<Json> {
        if self.s.get(self.pos..self.pos + word.len()) == Some(word) {
            self.pos += word.len();
            Some(v)
        } else {
            None
        }
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.ws();
        match *self.s.get(self.pos)? {
            b'n' => self.literal(b"null", Json::Null),
            b't' => self.literal(b"true", Json::Bool(true)),
            b'f' => self.literal(b"false", Json::Bool(false)),
            b'"' => self.string().map(Json::String),
            b'[' => {
                self.pos += 1;
                let mut items = Vec::new();
                self.ws();
                if self.eat(b']') {
                    return Some(Json::Array(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    self.ws();
                    if self.eat(b']') {
                        return Some(Json::Array(items));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            b'{' => {
                self.pos += 1;
                let mut members = Vec::new();
                self.ws();
                if self.eat(b'}') {
                    return Some(Json::Object(members));
                }
                loop {
                    self.ws();
                    let key = self.string()?;
                    self.ws();
                    if !self.eat(b':') {
                        return None;
                    }
                    members.push((key, self.value(depth + 1)?));
                    self.ws();
                    if self.eat(b'}') {
                        return Some(Json::Object(members));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn number(&mut self) -> Option<Json> {
        let start = self.pos;
        self.eat(b'-');
        let digits = |p: &mut Self| {
            let from = p.pos;
            while p.s.get(p.pos).is_some_and(u8::is_ascii_digit) {
                p.pos += 1;
            }
            p.pos > from
        };
        if self.eat(b'0') {
            // no leading zeros
        } else if !digits(self) {
            return None;
        }
        if self.eat(b'.') && !digits(self) {
            return None;
        }
        if self.eat(b'e') || self.eat(b'E') {
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            if !digits(self) {
                return None;
            }
        }
        let text = std::str::from_utf8(&self.s[start..self.pos]).ok()?;
        Some(Json::Number(text.to_string()))
    }

    fn hex4(&mut self) -> Option<u32> {
        let h = self.s.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        u32::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        if !self.eat(b'"') {
            return None;
        }
        let start = self.pos;
        // fast path: no escapes, just find the closing quote and copy the slice once
        if let Some(rel) = self.s[start..].iter().position(|&b| b == b'"' || b == b'\\') {
            self.pos = start + rel;
            if self.s[self.pos] == b'"' {
                let end = self.pos;
                self.pos += 1;
                return std::str::from_utf8(&self.s[start..end]).ok().map(str::to_string);
            }
        } else {
            self.pos = self.s.len();
        }
        let mut out = Vec::with_capacity(self.pos - start + 16);
        out.extend_from_slice(&self.s[start..self.pos]);
        loop {
            let b = *self.s.get(self.pos)?;
            self.pos += 1;
            match b {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = *self.s.get(self.pos)?;
                    self.pos += 1;
                    let c = match e {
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
                            let code = if (0xD800..0xDC00).contains(&hi) {
                                // a surrogate pair; a lone half becomes U+FFFD
                                if self.s.get(self.pos..self.pos + 2) == Some(b"\\u") {
                                    let save = self.pos;
                                    self.pos += 2;
                                    let lo = self.hex4()?;
                                    if (0xDC00..0xE000).contains(&lo) {
                                        0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                                    } else {
                                        self.pos = save;
                                        0xFFFD
                                    }
                                } else {
                                    0xFFFD
                                }
                            } else {
                                hi
                            };
                            char::from_u32(code).unwrap_or('\u{FFFD}')
                        }
                        _ => return None,
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                // raw control characters are not allowed in JSON strings, but some writers
                // leave newlines in: keep them rather than lose the whole document
                _ => out.push(b),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_novelai_like_documents_and_keeps_seeds_exact() {
        let doc = r#"{"prompt": "1girl, {best quality}, \"q\", 한글 é😀", "steps": 28, "scale": 5.0,
            "seed": 18446744073709551615, "uc": "", "sm": false, "skip_cfg_above_sigma": null,
            "v4_prompt": {"caption": {"char_captions": [{"char_caption": "a", "centers": [{"x": 0.3, "y": 0.5}]}]}},
            "l": [1, -2.5e3, true]}"#;
        let v = Json::parse(doc).unwrap();
        assert_eq!(v.get("prompt").unwrap().as_str().unwrap(), "1girl, {best quality}, \"q\", 한글 é😀");
        assert_eq!(v.get("seed").unwrap().as_u64(), Some(u64::MAX));
        assert_eq!(v.get("steps").unwrap().as_u64(), Some(28));
        assert_eq!(v.get("scale").unwrap().as_f64(), Some(5.0));
        assert_eq!(v.get("sm").unwrap().as_bool(), Some(false));
        assert!(v.get("skip_cfg_above_sigma").unwrap().is_null());
        let center = &v.path(&["v4_prompt", "caption", "char_captions"]).unwrap().as_array().unwrap()[0];
        assert_eq!(center.get("centers").unwrap().as_array().unwrap()[0].get("x").unwrap().as_f64(), Some(0.3));
        // pretty-printing keeps the order, the numbers' text and is a fixed point
        let pretty = v.pretty();
        assert!(pretty.starts_with("{\n  \"prompt\": \"1girl"), "{pretty}");
        assert!(pretty.contains("\"seed\": 18446744073709551615"));
        assert!(pretty.contains("\"uc\": \"\""));
        assert_eq!(Json::parse(&pretty).unwrap(), v);
        assert_eq!(pretty_json(&pretty).unwrap(), pretty);
        assert_eq!(pretty_json(" {} ").unwrap(), "{}");
        assert_eq!(pretty_json("[1,2]").unwrap(), "[\n  1,\n  2\n]");
    }

    #[test]
    fn quote_and_parse_round_trip_escapes_controls_and_unicode() {
        let all_controls: String = (0u32..=0x1f).map(|c| char::from_u32(c).unwrap()).collect();
        for s in [
            String::new(),
            "plain ASCII string without escapes".to_string(),
            "\"starts with a quote".to_string(),
            "ends with a backslash \\".to_string(),
            "tab\t newline\n return\r quote\" slash\\ 한글 😀".to_string(),
            all_controls,
            "line one\nline two\t\\\"\"".to_string(),
        ] {
            let v = Json::String(s);
            let pretty = v.pretty();
            assert_eq!(Json::parse(&pretty).unwrap(), v);
        }
        // exact escaping spelling for controls (as the metadata view has always shown them)
        let v = Json::String("\u{0}\u{8}\t\n\u{b}\u{c}\r\u{1f}\"/\\é".to_string());
        assert_eq!(v.pretty(), r#""\u0000\u0008\t\n\u000b\u000c\r\u001f\"/\\é""#);
        // escaped surrogate pairs and lone halves
        assert_eq!(Json::parse(r#""\uD83D\uDE00""#).unwrap(), Json::String("😀".to_string()));
        assert_eq!(Json::parse(r#""\uD83D""#).unwrap(), Json::String("\u{FFFD}".to_string()));
        assert_eq!(Json::parse(r#""\uDE00""#).unwrap(), Json::String("\u{FFFD}".to_string()));
        assert_eq!(Json::parse(r#""\uD83Dx""#).unwrap(), Json::String("\u{FFFD}x".to_string()));
        assert_eq!(Json::parse(r#""\u12G4""#), None);
        // raw control characters written by sloppy generators are kept, then escaped back
        let raw = Json::parse("\"line one\nline two\t\\\"\"").unwrap();
        assert_eq!(raw, Json::String("line one\nline two\t\"".to_string()));
        assert_eq!(Json::parse(&raw.pretty()).unwrap(), raw);
        // fast path (no escapes) and slow path (escape anywhere)
        assert_eq!(Json::parse(r#""""#).unwrap(), Json::String(String::new()));
        assert_eq!(Json::parse("\"\\\"\"").unwrap(), Json::String("\"".to_string()));
        assert_eq!(Json::parse(r#""\n""#).unwrap(), Json::String("\n".to_string()));
        assert_eq!(Json::parse(r#""a\"b""#).unwrap(), Json::String("a\"b".to_string()));
        assert_eq!(Json::parse(r#""ab\n""#).unwrap(), Json::String("ab\n".to_string()));
        assert_eq!(Json::parse(r#""a\\b""#).unwrap(), Json::String("a\\b".to_string()));
        assert_eq!(Json::parse("\""), None);
        assert_eq!(Json::parse("\"unterminated"), None);
        assert_eq!(Json::parse("\"bad\\"), None);
    }

    #[test]
    fn pretty_keeps_order_and_round_trips_deep_and_empty_values() {
        let doc = Json::Object(vec![
            ("z".into(), Json::Array(vec![])),
            ("a".into(), Json::Object(vec![])),
            (
                "esc\"key".into(),
                Json::Array(vec![Json::Null, Json::Bool(true), Json::Bool(false), Json::Number("-1.5e2".into())]),
            ),
            ("한글".into(), Json::String("v".into())),
        ]);
        let pretty = doc.pretty();
        assert_eq!(pretty.lines().next(), Some("{"));
        assert!(pretty.contains("  \"z\": [],"));
        assert!(pretty.contains("  \"a\": {},"));
        assert!(pretty.contains("  \"esc\\\"key\": ["));
        assert_eq!(Json::parse(&pretty).unwrap(), doc);
        assert_eq!(pretty_json(&pretty).unwrap(), pretty);
        // nesting deep enough to exceed the fixed indent buffer still round-trips
        let mut deep = Json::Number("1".into());
        for _ in 0..80 {
            deep = Json::Array(vec![deep]);
        }
        let pretty = deep.pretty();
        assert!(pretty.lines().any(|l| l.trim() == "1"));
        assert_eq!(Json::parse(&pretty).unwrap(), deep);
    }

    #[test]
    fn rejects_what_is_not_json() {
        for bad in [
            "masterpiece, 1girl",
            "{best quality}",
            "{\"a\": 1",
            "{\"a\": 1}}",
            "{\"a\": 1} {\"b\": 2}",
            "[\"open string]",
            "{\"a\": NaN}",
            "{\"a\": tru}",
            "[1, 2}",
            "01",
            "1.",
            "-",
            "\"bad \\x escape\"",
            "",
        ] {
            assert_eq!(Json::parse(bad), None, "{bad:?}");
        }
        assert_eq!(pretty_json("plain text"), None);
        // nesting deeper than the limit is refused instead of overflowing the stack
        let deep = "[".repeat(10_000) + &"]".repeat(10_000);
        assert_eq!(Json::parse(&deep), None);
    }
}

// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::HashMap;
use std::fmt::Write;

const MAX_DEPTH: usize = 64;

#[derive(Debug)]
pub(super) enum Error {
    Depth,
    Syntax {
        message: &'static str,
        consumed: usize,
    },
}

impl Error {
    pub(super) fn message(self, input: &[u8]) -> String {
        match self {
            Self::Depth => {
                format!("ERR JSON document exceeds ReRu's {MAX_DEPTH}-container depth limit")
            }
            Self::Syntax { message, consumed } => {
                let prefix = &input[..consumed];
                let line = prefix.iter().filter(|&&byte| byte == b'\n').count() + 1;
                let column = prefix
                    .iter()
                    .rev()
                    .take_while(|&&byte| byte != b'\n')
                    .count();
                format!("{message} at line {line} column {column}")
            }
        }
    }
}

enum Value<'a> {
    Literal(&'a str),
    Float(f64),
    String(String),
    Array(Vec<Value<'a>>),
    Object(Vec<(String, Value<'a>)>),
}

pub(super) fn compact(input: &str) -> Result<String, Error> {
    let mut parser = Parser { input, at: 0 };
    let value = parser.value(0)?;
    parser.whitespace();
    if parser.peek().is_some() {
        return Err(parser.at_next("trailing characters"));
    }
    let mut output = String::new();
    value.write(&mut output);
    Ok(output)
}

struct Parser<'a> {
    input: &'a str,
    at: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.at).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.at += 1;
        Some(byte)
    }

    fn take(&mut self, byte: u8) -> bool {
        if self.peek() != Some(byte) {
            return false;
        }
        self.at += 1;
        true
    }

    fn whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.at += 1;
        }
    }

    fn error(&self, message: &'static str) -> Error {
        Error::Syntax {
            message,
            consumed: self.at,
        }
    }

    fn at_next(&self, message: &'static str) -> Error {
        Error::Syntax {
            message,
            consumed: self.at + usize::from(self.peek().is_some()),
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        self.whitespace();
        match self.peek() {
            Some(b'[' | b'{') if depth == MAX_DEPTH => Err(Error::Depth),
            Some(b'[') => self.array(depth + 1),
            Some(b'{') => self.object(depth + 1),
            Some(b'"') => self.string().map(Value::String),
            Some(b'n') => self.literal("null"),
            Some(b't') => self.literal("true"),
            Some(b'f') => self.literal("false"),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.at_next("expected value")),
            None => Err(self.error("EOF while parsing a value")),
        }
    }

    fn literal(&mut self, expected: &'static str) -> Result<Value<'a>, Error> {
        for byte in expected.bytes() {
            match self.next() {
                Some(actual) if actual == byte => {}
                Some(_) => return Err(self.error("expected ident")),
                None => return Err(self.error("EOF while parsing a value")),
            }
        }
        Ok(Value::Literal(expected))
    }

    fn array(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        self.at += 1;
        self.whitespace();
        let mut values = Vec::new();
        if self.take(b']') {
            return Ok(Value::Array(values));
        }
        if self.peek().is_none() {
            return Err(self.error("EOF while parsing a list"));
        }
        loop {
            values.push(self.value(depth)?);
            self.whitespace();
            match self.next() {
                Some(b']') => return Ok(Value::Array(values)),
                Some(b',') => {
                    self.whitespace();
                    if self.peek() == Some(b']') {
                        return Err(self.at_next("trailing comma"));
                    }
                }
                Some(_) => return Err(self.error("expected `,` or `]`")),
                None => return Err(self.error("EOF while parsing a list")),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        self.at += 1;
        self.whitespace();
        let mut members: Vec<(String, Value<'a>)> = Vec::new();
        if self.take(b'}') {
            return Ok(Value::Object(members));
        }
        if self.peek().is_none() {
            return Err(self.error("EOF while parsing an object"));
        }
        let mut positions: HashMap<String, usize> = HashMap::new();
        loop {
            if self.peek() != Some(b'"') {
                return Err(self.at_next("key must be a string"));
            }
            let key = self.string()?;
            self.whitespace();
            match self.next() {
                Some(b':') => {}
                Some(_) => return Err(self.error("expected `:`")),
                None => return Err(self.error("EOF while parsing an object")),
            }
            let value = self.value(depth)?;
            // The last value wins while the first occurrence keeps its position.
            if let Some(&position) = positions.get(&key) {
                members[position].1 = value;
            } else {
                positions.insert(key.clone(), members.len());
                members.push((key, value));
            }
            self.whitespace();
            match self.next() {
                Some(b'}') => return Ok(Value::Object(members)),
                Some(b',') => {
                    self.whitespace();
                    match self.peek() {
                        Some(b'}') => return Err(self.at_next("trailing comma")),
                        None => return Err(self.error("EOF while parsing a value")),
                        _ => {}
                    }
                }
                Some(_) => return Err(self.error("expected `,` or `}`")),
                None => return Err(self.error("EOF while parsing an object")),
            }
        }
    }

    fn string(&mut self) -> Result<String, Error> {
        self.at += 1;
        let mut start = self.at;
        let mut decoded = String::new();
        while let Some(byte) = self.next() {
            // The input is UTF-8. ASCII quote and backslash bytes always end
            // spans at a character boundary, even after multibyte characters.
            match byte {
                b'"' => {
                    decoded.push_str(&self.input[start..self.at - 1]);
                    return Ok(decoded);
                }
                b'\\' => {
                    decoded.push_str(&self.input[start..self.at - 1]);
                    decoded.push(self.escape()?);
                    start = self.at;
                }
                0..=31 => {
                    return Err(self.error(
                        "control character (\\u0000-\\u001F) found while parsing a string",
                    ));
                }
                _ => {}
            }
        }
        Err(self.error("EOF while parsing a string"))
    }

    fn escape(&mut self) -> Result<char, Error> {
        match self.next() {
            Some(b'"') => Ok('"'),
            Some(b'\\') => Ok('\\'),
            Some(b'/') => Ok('/'),
            Some(b'b') => Ok('\u{08}'),
            Some(b'f') => Ok('\u{0c}'),
            Some(b'n') => Ok('\n'),
            Some(b'r') => Ok('\r'),
            Some(b't') => Ok('\t'),
            Some(b'u') => self.unicode_escape(),
            Some(_) => Err(self.error("invalid escape")),
            None => Err(self.error("EOF while parsing a string")),
        }
    }

    fn hex_quad(&mut self) -> Result<u32, Error> {
        let end = self.at + 4;
        let Some(bytes) = self.input.as_bytes().get(self.at..end) else {
            self.at = self.input.len();
            return Err(self.error("EOF while parsing a string"));
        };
        self.at = end;
        let mut result = 0;
        for &byte in bytes {
            let Some(digit) = char::from(byte).to_digit(16) else {
                return Err(self.error("invalid escape"));
            };
            result = (result << 4) | digit;
        }
        Ok(result)
    }

    fn unicode_escape(&mut self) -> Result<char, Error> {
        let first = self.hex_quad()?;
        let code = if (0xd800..=0xdbff).contains(&first) {
            if self.next() != Some(b'\\') || self.next() != Some(b'u') {
                return Err(self.error("unexpected end of hex escape"));
            }
            let second = self.hex_quad()?;
            if !(0xdc00..=0xdfff).contains(&second) {
                return Err(self.error("lone leading surrogate in hex escape"));
            }
            0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
        } else {
            first
        };
        char::from_u32(code).ok_or_else(|| self.error("lone leading surrogate in hex escape"))
    }

    fn digits(&mut self) -> Result<(), Error> {
        let start = self.at;
        while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
            self.at += 1;
        }
        if self.at == start {
            return Err(if self.peek().is_some() {
                self.at_next("invalid number")
            } else {
                self.error("EOF while parsing a value")
            });
        }
        Ok(())
    }

    fn number(&mut self) -> Result<Value<'a>, Error> {
        let start = self.at;
        self.take(b'-');
        if self.take(b'0') {
            if self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
                return Err(self.at_next("invalid number"));
            }
        } else {
            self.digits()?;
        }
        let fraction = self.take(b'.');
        if fraction {
            self.digits()?;
        }
        let exponent = self.take(b'e') || self.take(b'E');
        if exponent {
            if !self.take(b'-') {
                self.take(b'+');
            }
            self.digits()?;
        }
        let text = &self.input[start..self.at];
        if !fraction && !exponent && text != "-0" {
            let integer = if text.starts_with('-') {
                text.parse::<i64>().is_ok()
            } else {
                text.parse::<u64>().is_ok()
            };
            if integer {
                return Ok(Value::Literal(text));
            }
        }
        text.parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .map(Value::Float)
            .ok_or_else(|| self.error("number out of range"))
    }
}

impl Value<'_> {
    fn write(&self, output: &mut String) {
        match self {
            Self::Literal(text) => output.push_str(text),
            Self::Float(value) => {
                // Match the reference's fixed notation from 1e-5 up to 1e16.
                let magnitude = value.abs();
                if magnitude != 0.0 && !(1e-5..1e16).contains(&magnitude) {
                    write!(output, "{value:e}").unwrap();
                } else {
                    write!(output, "{value}").unwrap();
                    if value.fract() == 0.0 {
                        output.push_str(".0");
                    }
                }
            }
            Self::String(text) => write_string(output, text),
            Self::Array(values) => {
                output.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        output.push(',');
                    }
                    value.write(output);
                }
                output.push(']');
            }
            Self::Object(members) => {
                output.push('{');
                for (index, (key, value)) in members.iter().enumerate() {
                    if index > 0 {
                        output.push(',');
                    }
                    write_string(output, key);
                    output.push(':');
                    value.write(output);
                }
                output.push('}');
            }
        }
    }
}

fn write_string(output: &mut String, text: &str) {
    output.push('"');
    for character in text.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\u{08}' => output.push_str("\\b"),
            '\u{0c}' => output.push_str("\\f"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '\0'..='\u{1f}' => write!(output, "\\u{:04x}", u32::from(character)).unwrap(),
            _ => output.push(character),
        }
    }
    output.push('"');
}

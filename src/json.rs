//! Minimal streaming JSON reader (no dependencies), used for the node directory and the
//! GitHub releases API.

use std::io::{BufReader, Read};


#[derive(Debug, PartialEq)]
pub enum J {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    pub fn get(&self, k: &str) -> Option<&J> {
        match self {
            J::Obj(v) => v.iter().find(|(a, _)| a == k).map(|(_, b)| b),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            J::Str(s) => Some(s),
            _ => None,
        }
    }
    /// Numbers may arrive as JSON numbers or as strings.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            J::Num(n) => Some(*n),
            J::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}

pub struct Parser<R: Read> {
    r: BufReader<R>,
    peeked: Option<u8>,
}

impl<R: Read> Parser<R> {
    pub fn new(r: R) -> Self {
        Parser { r: BufReader::with_capacity(64 * 1024, r), peeked: None }
    }
    pub fn next(&mut self) -> Option<u8> {
        if let Some(b) = self.peeked.take() {
            return Some(b);
        }
        let mut b = [0u8];
        match self.r.read(&mut b) {
            Ok(1) => Some(b[0]),
            _ => None,
        }
    }
    pub fn peek(&mut self) -> Option<u8> {
        if self.peeked.is_none() {
            self.peeked = self.next();
        }
        self.peeked
    }
    pub fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.peeked = None;
        }
    }
    pub fn expect(&mut self, c: u8) -> Result<(), String> {
        self.ws();
        match self.next() {
            Some(b) if b == c => Ok(()),
            Some(b) => Err(format!("expected '{}' but found '{}'", c as char, b as char)),
            None => Err(format!("expected '{}' but the data ended", c as char)),
        }
    }
    fn hex4(&mut self) -> Result<u32, String> {
        let mut v = 0;
        for _ in 0..4 {
            let d = self.next().and_then(|c| (c as char).to_digit(16)).ok_or("bad \\u escape")?;
            v = v * 16 + d;
        }
        Ok(v)
    }
    pub fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out: Vec<u8> = Vec::new();
        loop {
            match self.next().ok_or("unterminated string")? {
                b'"' => return Ok(String::from_utf8_lossy(&out).into_owned()),
                b'\\' => {
                    let ch = match self.next().ok_or("bad escape")? {
                        b'n' => '\n',
                        b't' => '\t',
                        b'r' => '\r',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'u' => {
                            let mut c = self.hex4()?;
                            if (0xD800..0xDC00).contains(&c) {
                                // surrogate pair (e.g. emoji in node names)
                                if self.next() == Some(b'\\') && self.next() == Some(b'u') {
                                    let lo = self.hex4()?;
                                    c = 0x10000 + ((c - 0xD800) << 10) + (lo.wrapping_sub(0xDC00) & 0x3FF);
                                }
                            }
                            char::from_u32(c).unwrap_or('\u{fffd}')
                        }
                        other => other as char, // \" \\ \/
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                b => out.push(b),
            }
        }
    }
    pub fn value(&mut self) -> Result<J, String> {
        self.ws();
        match self.peek().ok_or("unexpected end of data")? {
            b'"' => self.string().map(J::Str),
            b'{' => {
                self.peeked = None;
                let mut v = Vec::new();
                self.ws();
                if self.peek() == Some(b'}') {
                    self.peeked = None;
                    return Ok(J::Obj(v));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    self.expect(b':')?;
                    v.push((k, self.value()?));
                    self.ws();
                    match self.next() {
                        Some(b',') => continue,
                        Some(b'}') => return Ok(J::Obj(v)),
                        _ => return Err("bad object".into()),
                    }
                }
            }
            b'[' => {
                self.peeked = None;
                let mut v = Vec::new();
                self.ws();
                if self.peek() == Some(b']') {
                    self.peeked = None;
                    return Ok(J::Arr(v));
                }
                loop {
                    v.push(self.value()?);
                    self.ws();
                    match self.next() {
                        Some(b',') => continue,
                        Some(b']') => return Ok(J::Arr(v)),
                        _ => return Err("bad array".into()),
                    }
                }
            }
            b't' | b'f' | b'n' => {
                let mut w = String::new();
                while matches!(self.peek(), Some(b'a'..=b'z')) {
                    w.push(self.next().unwrap() as char);
                }
                match w.as_str() {
                    "true" => Ok(J::Bool(true)),
                    "false" => Ok(J::Bool(false)),
                    "null" => Ok(J::Null),
                    _ => Err(format!("unexpected '{w}'")),
                }
            }
            _ => {
                let mut s = String::new();
                while matches!(self.peek(), Some(b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')) {
                    s.push(self.next().unwrap() as char);
                }
                s.parse().map(J::Num).map_err(|_| format!("bad number '{s}'"))
            }
        }
    }
}


impl J {
    pub fn as_arr(&self) -> &[J] {
        match self {
            J::Arr(v) => v,
            _ => &[],
        }
    }
}

/// Parse one complete JSON document.
pub fn parse(r: impl Read) -> Result<J, String> {
    Parser::new(r).value()
}

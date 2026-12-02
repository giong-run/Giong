//! The tokens of a `.proto` file.

use super::{Error, Pos};

/// A token and where it starts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    Ident(String),
    /// An integer literal without sign, which may not fit in 64 bits.
    Int(Option<u64>),
    Float(f64),
    /// A string literal, escapes decoded; adjacent literals are joined by
    /// the parser.
    Str(Vec<u8>),
    /// One of `;,.=()[]{}<>:/+-`.
    Sym(char),
}

impl std::fmt::Display for Tok {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tok::Ident(s) => write!(f, "'{s}'"),
            Tok::Int(Some(n)) => write!(f, "'{n}'"),
            Tok::Int(None) => f.write_str("an integer"),
            Tok::Float(x) => write!(f, "'{x}'"),
            Tok::Str(_) => f.write_str("a string"),
            Tok::Sym(c) => write!(f, "'{c}'"),
        }
    }
}

/// Splits `src` into tokens, comments dropped.
pub(crate) fn tokens(file: &str, src: &str) -> Result<Vec<(Tok, Pos)>, Error> {
    let mut lx = Lexer {
        file,
        src: src.as_bytes(),
        at: 0,
        line: 1,
        col: 1,
    };
    let mut out = Vec::new();
    while let Some(t) = lx.next()? {
        out.push(t);
    }
    Ok(out)
}

struct Lexer<'a> {
    file: &'a str,
    src: &'a [u8],
    at: usize,
    line: u32,
    col: u32,
}

impl Lexer<'_> {
    fn pos(&self) -> Pos {
        Pos {
            line: self.line,
            col: self.col,
        }
    }

    fn err(&self, pos: Pos, msg: impl Into<String>) -> Error {
        Error::at(self.file, pos, msg)
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.at).copied()
    }

    fn peek2(&self) -> Option<u8> {
        self.src.get(self.at + 1).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.at += 1;
        if c == b'\n' {
            self.line += 1;
            self.col = 1;
        } else if c & 0xc0 != 0x80 {
            // A column per character, not per byte of UTF-8.
            self.col += 1;
        }
        Some(c)
    }

    fn next(&mut self) -> Result<Option<(Tok, Pos)>, Error> {
        loop {
            match self.peek() {
                None => return Ok(None),
                Some(b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c) => {
                    self.bump();
                }
                Some(b'/') if self.peek2() == Some(b'/') => {
                    while !matches!(self.peek(), None | Some(b'\n')) {
                        self.bump();
                    }
                }
                Some(b'/') if self.peek2() == Some(b'*') => {
                    let start = self.pos();
                    self.bump();
                    self.bump();
                    loop {
                        match self.bump() {
                            None => return Err(self.err(start, "unterminated block comment")),
                            Some(b'*') if self.peek() == Some(b'/') => {
                                self.bump();
                                break;
                            }
                            Some(_) => {}
                        }
                    }
                }
                Some(_) => break,
            }
        }
        let pos = self.pos();
        let c = self.peek().unwrap();
        let tok = match c {
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = self.at;
                while matches!(
                    self.peek(),
                    Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_')
                ) {
                    self.bump();
                }
                Tok::Ident(String::from_utf8(self.src[start..self.at].to_vec()).unwrap())
            }
            b'0'..=b'9' => self.number(pos)?,
            b'.' if matches!(self.peek2(), Some(b'0'..=b'9')) => self.number(pos)?,
            b'"' | b'\'' => Tok::Str(self.string(pos)?),
            b';' | b',' | b'.' | b'=' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'<' | b'>'
            | b':' | b'/' | b'+' | b'-' => {
                self.bump();
                Tok::Sym(c as char)
            }
            _ => {
                let ch = std::str::from_utf8(&self.src[self.at..])
                    .ok()
                    .and_then(|s| s.chars().next())
                    .map_or_else(|| format!("byte 0x{c:02x}"), |ch| format!("'{ch}'"));
                return Err(self.err(pos, format!("unexpected character {ch}")));
            }
        };
        Ok(Some((tok, pos)))
    }

    /// An integer (decimal, octal from a leading 0, hex from 0x) or a
    /// floating-point literal.
    fn number(&mut self, pos: Pos) -> Result<Tok, Error> {
        let start = self.at;
        let digits = |lx: &mut Self| {
            while matches!(lx.peek(), Some(b'0'..=b'9')) {
                lx.bump();
            }
        };
        if self.peek() == Some(b'0') && matches!(self.peek2(), Some(b'x' | b'X')) {
            self.bump();
            self.bump();
            let hex = self.at;
            while matches!(self.peek(), Some(b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F')) {
                self.bump();
            }
            if self.at == hex {
                return Err(self.err(pos, "a hexadecimal number needs at least one digit"));
            }
            self.no_trailing_letter(pos)?;
            let text = std::str::from_utf8(&self.src[hex..self.at]).unwrap();
            return Ok(Tok::Int(u64::from_str_radix(text, 16).ok()));
        }
        digits(self);
        let mut float = false;
        if self.peek() == Some(b'.') {
            float = true;
            self.bump();
            digits(self);
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            float = true;
            self.bump();
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.bump();
            }
            let exp = self.at;
            digits(self);
            if self.at == exp {
                return Err(self.err(pos, "an exponent needs at least one digit"));
            }
        }
        self.no_trailing_letter(pos)?;
        let text = std::str::from_utf8(&self.src[start..self.at]).unwrap();
        if float {
            return Ok(Tok::Float(
                text.parse()
                    .map_err(|_| self.err(pos, format!("invalid number '{text}'")))?,
            ));
        }
        if text.len() > 1 && text.starts_with('0') {
            if !text.bytes().all(|b| matches!(b, b'0'..=b'7')) {
                return Err(self.err(pos, format!("invalid octal number '{text}'")));
            }
            return Ok(Tok::Int(u64::from_str_radix(&text[1..], 8).ok()));
        }
        Ok(Tok::Int(text.parse().ok()))
    }

    fn no_trailing_letter(&self, pos: Pos) -> Result<(), Error> {
        if matches!(
            self.peek(),
            Some(b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'0'..=b'9' | b'.')
        ) {
            return Err(self.err(pos, "invalid number: a letter or '.' follows it directly"));
        }
        Ok(())
    }

    fn string(&mut self, pos: Pos) -> Result<Vec<u8>, Error> {
        let quote = self.bump().unwrap();
        let mut out = Vec::new();
        loop {
            let at = self.pos();
            match self.bump() {
                None | Some(b'\n') => return Err(self.err(pos, "unterminated string")),
                Some(c) if c == quote => return Ok(out),
                Some(b'\\') => self.escape(at, &mut out)?,
                Some(c) => out.push(c),
            }
        }
    }

    fn escape(&mut self, at: Pos, out: &mut Vec<u8>) -> Result<(), Error> {
        let Some(c) = self.bump() else {
            return Err(self.err(at, "unterminated string"));
        };
        let hex = |c: u8| (c as char).to_digit(16);
        match c {
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(0x0b),
            b'\\' | b'\'' | b'"' | b'?' => out.push(c),
            b'0'..=b'7' => {
                let mut v = u32::from(c - b'0');
                for _ in 0..2 {
                    match self.peek() {
                        Some(d @ b'0'..=b'7') => {
                            self.bump();
                            v = v * 8 + u32::from(d - b'0');
                        }
                        _ => break,
                    }
                }
                if v > 0xff {
                    return Err(self.err(at, "octal escape out of range"));
                }
                out.push(v as u8);
            }
            b'x' | b'X' => {
                let mut v = 0;
                let mut n = 0;
                while n < 2 {
                    match self.peek().and_then(hex) {
                        Some(d) => {
                            self.bump();
                            v = v * 16 + d;
                            n += 1;
                        }
                        None => break,
                    }
                }
                if n == 0 {
                    return Err(self.err(at, "a '\\x' escape needs a hexadecimal digit"));
                }
                out.push(v as u8);
            }
            b'u' | b'U' => {
                let len = if c == b'u' { 4 } else { 8 };
                let mut v = 0u32;
                for _ in 0..len {
                    match self.peek().and_then(hex) {
                        Some(d) => {
                            self.bump();
                            v = v * 16 + d;
                        }
                        None => {
                            return Err(self.err(
                                at,
                                format!(
                                    "a '\\{}' escape needs {len} hexadecimal digits",
                                    c as char
                                ),
                            ))
                        }
                    }
                }
                let ch = char::from_u32(v)
                    .ok_or_else(|| self.err(at, "the escape is not a Unicode scalar value"))?;
                let mut buf = [0; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
            _ => {
                return Err(self.err(at, format!("invalid escape '\\{}'", c as char)));
            }
        }
        Ok(())
    }
}

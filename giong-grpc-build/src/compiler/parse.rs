//! A `.proto` file to a `FileDescriptorProto`, as `protoc` makes it before
//! names are resolved: type names as written, options uninterpreted, the
//! messages of map fields and groups and the oneofs of proto3 `optional`
//! fields added.

use std::collections::HashMap;

use prost_types::descriptor_proto::{ExtensionRange, ReservedRange};
use prost_types::enum_descriptor_proto::EnumReservedRange;
use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::uninterpreted_option::NamePart;
use prost_types::{
    DescriptorProto, EnumDescriptorProto, EnumOptions, EnumValueDescriptorProto, EnumValueOptions,
    ExtensionRangeOptions, FieldDescriptorProto, FieldOptions, FileDescriptorProto, FileOptions,
    MessageOptions, MethodDescriptorProto, MethodOptions, OneofDescriptorProto, OneofOptions,
    ServiceDescriptorProto, ServiceOptions, UninterpretedOption,
};

use super::lex::{self, Tok};
use super::{tag, Error, Pos};

/// The largest field number.
pub(crate) const MAX_FIELD: i32 = 536_870_911;

/// A text-format value, the value of an option of message type.
#[derive(Debug, Clone)]
pub(crate) enum TextValue {
    /// An identifier, with a `-` in front for `-inf` and the like.
    Ident(bool, String, Pos),
    Int(bool, Option<u64>, Pos),
    Float(f64, Pos),
    Str(Vec<u8>, Pos),
    List(Vec<TextValue>, Pos),
    Message(Vec<TextField>, Pos),
}

impl TextValue {
    pub(crate) fn pos(&self) -> Pos {
        match self {
            TextValue::Ident(_, _, p)
            | TextValue::Int(_, _, p)
            | TextValue::Float(_, p)
            | TextValue::Str(_, p)
            | TextValue::List(_, p)
            | TextValue::Message(_, p) => *p,
        }
    }
}

/// A field of a text-format message.
#[derive(Debug, Clone)]
pub(crate) struct TextField {
    /// The field's name, or an extension's full name (`[a.b.c]`), or an
    /// `Any`'s type URL.
    pub(crate) name: TextName,
    pub(crate) value: TextValue,
    pub(crate) pos: Pos,
}

#[derive(Debug, Clone)]
pub(crate) enum TextName {
    Field(String),
    Extension(String),
    AnyUrl(String),
}

/// A parsed file: its descriptor, the positions of what later checks
/// report on (by descriptor path, as in `SourceCodeInfo`), and the values
/// of options of message type (by the path of their uninterpreted option).
pub(crate) struct Parsed {
    pub(crate) file: FileDescriptorProto,
    pub(crate) spans: HashMap<Vec<i32>, Pos>,
    pub(crate) aggregates: HashMap<Vec<i32>, TextValue>,
    pub(crate) proto3: bool,
}

pub(crate) fn parse(name: &str, src: &str) -> Result<Parsed, Error> {
    let toks = lex::tokens(name, src)?;
    let mut p = Parser {
        file: name,
        toks,
        at: 0,
        proto3: false,
        path: Vec::new(),
        spans: HashMap::new(),
        aggregates: HashMap::new(),
        end: Pos {
            line: src.lines().count() as u32 + 1,
            col: 1,
        },
        depth: 0,
    };
    let file = p.file()?;
    Ok(Parsed {
        file,
        spans: p.spans,
        aggregates: p.aggregates,
        proto3: p.proto3,
    })
}

/// Where a field is declared, which decides what it may be.
#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Message,
    Oneof,
    Extend,
}

/// A field declaration's options before the pseudo-options (`default`,
/// `json_name`) are taken out.
struct OptionEntry {
    opt: UninterpretedOption,
    pos: Pos,
    value_pos: Pos,
    aggregate: Option<TextValue>,
}

struct Parser<'a> {
    file: &'a str,
    toks: Vec<(Tok, Pos)>,
    at: usize,
    proto3: bool,
    path: Vec<i32>,
    spans: HashMap<Vec<i32>, Pos>,
    aggregates: HashMap<Vec<i32>, TextValue>,
    end: Pos,
    /// How many messages (or text-format messages) deep the parser is.
    depth: u32,
}

/// How deep messages, and the text-format messages of option values, may
/// nest (as deep as `protoc` reads text format).
const MAX_DEPTH: u32 = 100;

impl Parser<'_> {
    // ------------------------------------------------------------ tokens

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.at).map(|(t, _)| t)
    }

    fn peek_at(&self, n: usize) -> Option<&Tok> {
        self.toks.get(self.at + n).map(|(t, _)| t)
    }

    fn pos(&self) -> Pos {
        self.toks.get(self.at).map_or(self.end, |(_, p)| *p)
    }

    fn err(&self, pos: Pos, msg: impl Into<String>) -> Error {
        Error::at(self.file, pos, msg)
    }

    fn unexpected(&self, expected: &str) -> Error {
        match self.peek() {
            Some(t) => self.err(self.pos(), format!("expected {expected}, found {t}")),
            None => self.err(
                self.pos(),
                format!("expected {expected}, found the end of the file"),
            ),
        }
    }

    fn is_sym(&self, c: char) -> bool {
        self.peek() == Some(&Tok::Sym(c))
    }

    fn is_word(&self, w: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(s)) if s == w)
    }

    fn eat_sym(&mut self, c: char) -> bool {
        if self.is_sym(c) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn eat_word(&mut self, w: &str) -> bool {
        if self.is_word(w) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn sym(&mut self, c: char) -> Result<Pos, Error> {
        let pos = self.pos();
        if self.eat_sym(c) {
            Ok(pos)
        } else {
            Err(self.unexpected(&format!("'{c}'")))
        }
    }

    fn word(&mut self, w: &str) -> Result<(), Error> {
        if self.eat_word(w) {
            Ok(())
        } else {
            Err(self.unexpected(&format!("'{w}'")))
        }
    }

    fn ident(&mut self) -> Result<(String, Pos), Error> {
        let pos = self.pos();
        match self.peek() {
            Some(Tok::Ident(s)) => {
                let s = s.clone();
                self.at += 1;
                Ok((s, pos))
            }
            _ => Err(self.unexpected("an identifier")),
        }
    }

    /// `a.b.c`.
    fn full_ident(&mut self) -> Result<(String, Pos), Error> {
        let (mut name, pos) = self.ident()?;
        while self.is_sym('.') {
            self.at += 1;
            name.push('.');
            name.push_str(&self.ident()?.0);
        }
        Ok((name, pos))
    }

    /// `a.b.C` or `.a.b.C`.
    fn type_name(&mut self) -> Result<(String, Pos), Error> {
        let pos = self.pos();
        let dot = self.eat_sym('.');
        let (name, _) = self.full_ident()?;
        Ok((if dot { format!(".{name}") } else { name }, pos))
    }

    /// One or more adjacent string literals, joined.
    fn string(&mut self) -> Result<(Vec<u8>, Pos), Error> {
        let pos = self.pos();
        let mut out = match self.peek() {
            Some(Tok::Str(s)) => s.clone(),
            _ => return Err(self.unexpected("a string")),
        };
        self.at += 1;
        while let Some(Tok::Str(s)) = self.peek() {
            out.extend_from_slice(s);
            self.at += 1;
        }
        Ok((out, pos))
    }

    fn utf8(&self, bytes: Vec<u8>, pos: Pos) -> Result<String, Error> {
        String::from_utf8(bytes).map_err(|_| self.err(pos, "the string is not valid UTF-8"))
    }

    /// An integer with an optional `-`: (negative, value).
    fn int(&mut self) -> Result<(bool, Option<u64>, Pos), Error> {
        let pos = self.pos();
        let neg = self.eat_sym('-');
        match self.peek() {
            Some(Tok::Int(v)) => {
                let v = *v;
                self.at += 1;
                Ok((neg, v, pos))
            }
            _ => Err(self.unexpected("an integer")),
        }
    }

    fn mark(&mut self, extra: &[i32], pos: Pos) {
        let mut p = self.path.clone();
        p.extend_from_slice(extra);
        self.spans.insert(p, pos);
    }

    // -------------------------------------------------------------- file

    fn file(&mut self) -> Result<FileDescriptorProto, Error> {
        let mut file = FileDescriptorProto {
            name: Some(self.file.to_owned()),
            ..Default::default()
        };
        let mut options = Vec::new();
        if self.is_word("syntax") {
            self.at += 1;
            self.sym('=')?;
            let (s, pos) = self.string()?;
            match s.as_slice() {
                b"proto2" => {}
                b"proto3" => {
                    self.proto3 = true;
                    file.syntax = Some("proto3".to_owned());
                }
                other => {
                    return Err(self.err(
                        pos,
                        format!(
                        "unknown syntax \"{}\": giong-grpc-build reads \"proto2\" and \"proto3\"",
                        String::from_utf8_lossy(other)
                    ),
                    ))
                }
            }
            self.sym(';')?;
        } else if self.is_word("edition") {
            return Err(self.err(
                self.pos(),
                "editions are not supported: giong-grpc-build reads \"proto2\" and \"proto3\"",
            ));
        }
        let mut seen_package = false;
        while self.peek().is_some() {
            let pos = self.pos();
            if self.eat_sym(';') {
                continue;
            }
            let (kw, _) = self.ident()?;
            match kw.as_str() {
                "package" => {
                    if seen_package {
                        return Err(self.err(pos, "a file has at most one package"));
                    }
                    seen_package = true;
                    let (pkg, ppos) = self.full_ident()?;
                    self.mark(&[tag::file::PACKAGE], ppos);
                    file.package = Some(pkg);
                    self.sym(';')?;
                }
                "import" => {
                    let kind = if self.eat_word("public") {
                        1
                    } else if self.eat_word("weak") {
                        2
                    } else {
                        0
                    };
                    let (s, spos) = self.string()?;
                    let s = self.utf8(s, spos)?;
                    let index = file.dependency.len() as i32;
                    self.mark(&[tag::file::DEPENDENCY, index], spos);
                    file.dependency.push(s);
                    match kind {
                        1 => file.public_dependency.push(index),
                        2 => file.weak_dependency.push(index),
                        _ => {}
                    }
                    self.sym(';')?;
                }
                "option" => {
                    let i = options.len();
                    let o = self.option_statement(&[tag::file::OPTIONS], i)?;
                    options.push(o);
                }
                "message" => {
                    let i = file.message_type.len() as i32;
                    self.path.extend([tag::file::MESSAGE_TYPE, i]);
                    let m = self.message()?;
                    self.path.truncate(self.path.len() - 2);
                    file.message_type.push(m);
                }
                "enum" => {
                    let i = file.enum_type.len() as i32;
                    self.path.extend([tag::file::ENUM_TYPE, i]);
                    let e = self.enumeration()?;
                    self.path.truncate(self.path.len() - 2);
                    file.enum_type.push(e);
                }
                "service" => {
                    let i = file.service.len() as i32;
                    self.path.extend([tag::file::SERVICE, i]);
                    let s = self.service()?;
                    self.path.truncate(self.path.len() - 2);
                    file.service.push(s);
                }
                "extend" => {
                    self.extend(
                        tag::file::EXTENSION,
                        &mut file.extension,
                        tag::file::MESSAGE_TYPE,
                        &mut file.message_type,
                    )?;
                }
                _ => {
                    return Err(self.err(
                        pos,
                        format!(
                            "expected 'message', 'enum', 'service', 'extend', 'import', \
                             'package', 'option' or ';', found '{kw}'"
                        ),
                    ))
                }
            }
        }
        if !options.is_empty() {
            file.options = Some(FileOptions {
                uninterpreted_option: options,
                ..Default::default()
            });
        }
        Ok(file)
    }

    // ----------------------------------------------------------- options

    /// `option name = value;`, the keyword read. `path` is where the
    /// options message sits, relative to the current element; `index` the
    /// option's position among them.
    fn option_statement(
        &mut self,
        path: &[i32],
        index: usize,
    ) -> Result<UninterpretedOption, Error> {
        let e = self.option_body()?;
        self.sym(';')?;
        Ok(self.place_option(path, index, e))
    }

    fn place_option(&mut self, path: &[i32], index: usize, e: OptionEntry) -> UninterpretedOption {
        let mut p = path.to_vec();
        p.extend([tag::UNINTERPRETED_OPTION, index as i32]);
        self.mark(&p, e.pos);
        if let Some(agg) = e.aggregate {
            let mut full = self.path.clone();
            full.extend_from_slice(&p);
            self.aggregates.insert(full, agg);
        }
        e.opt
    }

    /// `name = value`.
    fn option_body(&mut self) -> Result<OptionEntry, Error> {
        let pos = self.pos();
        let mut name = Vec::new();
        loop {
            if self.eat_sym('(') {
                let (n, _) = self.type_name()?;
                self.sym(')')?;
                name.push(NamePart {
                    name_part: n,
                    is_extension: true,
                });
            } else {
                let (n, _) = self.ident()?;
                name.push(NamePart {
                    name_part: n,
                    is_extension: false,
                });
            }
            if !self.eat_sym('.') {
                break;
            }
        }
        self.sym('=')?;
        let value_pos = self.pos();
        let mut opt = UninterpretedOption {
            name,
            ..Default::default()
        };
        let mut aggregate = None;
        let neg = self.eat_sym('-');
        match self.peek().cloned() {
            Some(Tok::Ident(s)) => {
                self.at += 1;
                if neg {
                    // Only a default may be `-inf` or `-nan`; kept for it.
                    opt.identifier_value = Some(format!("-{s}"));
                } else {
                    opt.identifier_value = Some(s);
                }
            }
            Some(Tok::Int(v)) => {
                self.at += 1;
                let Some(v) = v else {
                    return Err(self.err(value_pos, "integer too large for 64 bits"));
                };
                if neg {
                    if v > 1 << 63 {
                        return Err(self.err(value_pos, "integer too small for 64 bits"));
                    }
                    opt.negative_int_value = Some((v as i64).wrapping_neg());
                } else {
                    opt.positive_int_value = Some(v);
                }
            }
            Some(Tok::Float(x)) => {
                self.at += 1;
                opt.double_value = Some(if neg { -x } else { x });
            }
            Some(Tok::Str(_)) if !neg => {
                opt.string_value = Some(self.string()?.0);
            }
            Some(Tok::Sym('{')) if !neg => {
                self.at += 1;
                let fields = self.text_fields('}')?;
                self.sym('}')?;
                aggregate = Some(TextValue::Message(fields, value_pos));
                opt.aggregate_value = Some(String::new());
            }
            _ => return Err(self.unexpected("a constant")),
        }
        Ok(OptionEntry {
            opt,
            pos,
            value_pos,
            aggregate,
        })
    }

    /// `[a = 1, (b) = 2]`, if there.
    fn option_list(&mut self) -> Result<Vec<OptionEntry>, Error> {
        let mut out = Vec::new();
        if self.eat_sym('[') {
            loop {
                out.push(self.option_body()?);
                if self.eat_sym(']') {
                    break;
                }
                self.sym(',')?;
            }
        }
        Ok(out)
    }

    fn place_list(&mut self, path: &[i32], list: Vec<OptionEntry>) -> Vec<UninterpretedOption> {
        let mut out = Vec::with_capacity(list.len());
        for e in list {
            let i = out.len();
            out.push(self.place_option(path, i, e));
        }
        out
    }

    // -------------------------------------------------------- text format

    /// Fields up to `close`, not consumed.
    fn text_fields(&mut self, close: char) -> Result<Vec<TextField>, Error> {
        let mut out = Vec::new();
        while !self.is_sym(close) {
            if self.peek().is_none() {
                return Err(self.unexpected(&format!("'{close}'")));
            }
            let pos = self.pos();
            let name = if self.eat_sym('[') {
                let (mut n, _) = self.full_ident()?;
                let name = if self.eat_sym('/') {
                    n.push('/');
                    n.push_str(&self.full_ident()?.0);
                    TextName::AnyUrl(n)
                } else {
                    TextName::Extension(n)
                };
                self.sym(']')?;
                name
            } else {
                TextName::Field(self.ident()?.0)
            };
            let colon = self.eat_sym(':');
            let value = if self.is_sym('{') || self.is_sym('<') {
                self.text_message()?
            } else if !colon {
                return Err(self.unexpected("':'"));
            } else if self.is_sym('[') {
                let lpos = self.pos();
                self.at += 1;
                let mut items = Vec::new();
                if !self.eat_sym(']') {
                    loop {
                        items.push(if self.is_sym('{') || self.is_sym('<') {
                            self.text_message()?
                        } else {
                            self.text_scalar()?
                        });
                        if self.eat_sym(']') {
                            break;
                        }
                        self.sym(',')?;
                    }
                }
                TextValue::List(items, lpos)
            } else {
                self.text_scalar()?
            };
            out.push(TextField { name, value, pos });
            if !self.eat_sym(',') {
                self.eat_sym(';');
            }
        }
        Ok(out)
    }

    fn text_message(&mut self) -> Result<TextValue, Error> {
        let pos = self.pos();
        let close = if self.eat_sym('{') {
            '}'
        } else {
            self.sym('<')?;
            '>'
        };
        self.enter(pos)?;
        let fields = self.text_fields(close)?;
        self.sym(close)?;
        self.depth -= 1;
        Ok(TextValue::Message(fields, pos))
    }

    /// One level deeper, if that is allowed.
    fn enter(&mut self, pos: Pos) -> Result<(), Error> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.err(pos, format!("nested more than {MAX_DEPTH} deep")));
        }
        Ok(())
    }

    fn text_scalar(&mut self) -> Result<TextValue, Error> {
        let pos = self.pos();
        let neg = self.eat_sym('-');
        match self.peek().cloned() {
            Some(Tok::Ident(s)) => {
                self.at += 1;
                Ok(TextValue::Ident(neg, s, pos))
            }
            Some(Tok::Int(v)) => {
                self.at += 1;
                Ok(TextValue::Int(neg, v, pos))
            }
            Some(Tok::Float(x)) => {
                self.at += 1;
                Ok(TextValue::Float(if neg { -x } else { x }, pos))
            }
            Some(Tok::Str(_)) if !neg => Ok(TextValue::Str(self.string()?.0, pos)),
            _ => Err(self.unexpected("a value")),
        }
    }

    // ---------------------------------------------------------- messages

    /// `message Name { ... }`, the keyword read.
    fn message(&mut self) -> Result<DescriptorProto, Error> {
        let (name, pos) = self.ident()?;
        self.mark(&[tag::message::NAME], pos);
        self.sym('{')?;
        let mut m = self.message_body()?;
        m.name = Some(name);
        Ok(m)
    }

    /// From the opening `{` read to the closing `}`, consumed.
    fn message_body(&mut self) -> Result<DescriptorProto, Error> {
        self.enter(self.pos())?;
        let m = self.message_items()?;
        self.depth -= 1;
        Ok(m)
    }

    fn message_items(&mut self) -> Result<DescriptorProto, Error> {
        let mut m = DescriptorProto::default();
        let mut options = Vec::new();
        let mut reserved: Vec<(Vec<RangeAst>, Pos)> = Vec::new();
        let mut extensions: Vec<(Vec<RangeAst>, Vec<OptionEntry>)> = Vec::new();
        // Real oneofs come before the synthetic ones of proto3 optional
        // fields: count them first.
        let real_oneofs = self.count_oneofs();
        m.oneof_decl = vec![OneofDescriptorProto::default(); real_oneofs];
        let mut oneof_index = 0;
        loop {
            if self.eat_sym('}') {
                break;
            }
            if self.peek().is_none() {
                return Err(self.unexpected("'}'"));
            }
            if self.eat_sym(';') {
                continue;
            }
            if self.is_word("message") && matches!(self.peek_at(1), Some(Tok::Ident(_))) {
                self.at += 1;
                let i = m.nested_type.len() as i32;
                self.path.extend([tag::message::NESTED_TYPE, i]);
                let nm = self.message()?;
                self.path.truncate(self.path.len() - 2);
                m.nested_type.push(nm);
            } else if self.is_word("enum") && matches!(self.peek_at(1), Some(Tok::Ident(_))) {
                self.at += 1;
                let i = m.enum_type.len() as i32;
                self.path.extend([tag::message::ENUM_TYPE, i]);
                let e = self.enumeration()?;
                self.path.truncate(self.path.len() - 2);
                m.enum_type.push(e);
            } else if self.is_word("extend") && self.starts_type_at(1) {
                self.at += 1;
                self.extend(
                    tag::message::EXTENSION,
                    &mut m.extension,
                    tag::message::NESTED_TYPE,
                    &mut m.nested_type,
                )?;
            } else if self.is_word("option")
                && matches!(self.peek_at(1), Some(Tok::Ident(_)) | Some(Tok::Sym('(')))
            {
                self.at += 1;
                let i = options.len();
                let o = self.option_statement(&[tag::message::OPTIONS], i)?;
                options.push(o);
            } else if self.is_word("oneof") && matches!(self.peek_at(1), Some(Tok::Ident(_))) {
                self.at += 1;
                let o = self.oneof(oneof_index, &mut m)?;
                m.oneof_decl[oneof_index] = o;
                oneof_index += 1;
            } else if self.is_word("reserved")
                && !matches!(self.peek_at(1), Some(Tok::Ident(_)) | Some(Tok::Sym('.')))
            {
                let pos = self.pos();
                self.at += 1;
                if matches!(self.peek(), Some(Tok::Str(_))) {
                    loop {
                        let (n, npos) = self.string()?;
                        let n = self.utf8(n, npos)?;
                        if !is_ident(&n) {
                            return Err(self.err(npos, format!("'{n}' is not a valid identifier")));
                        }
                        m.reserved_name.push(n);
                        if !self.eat_sym(',') {
                            break;
                        }
                    }
                } else {
                    reserved.push((self.ranges()?, pos));
                }
                self.sym(';')?;
            } else if self.is_word("extensions")
                && !matches!(self.peek_at(1), Some(Tok::Ident(_)) | Some(Tok::Sym('.')))
            {
                self.at += 1;
                let ranges = self.ranges()?;
                let opts = self.option_list()?;
                self.sym(';')?;
                extensions.push((ranges, opts));
            } else {
                let i = m.field.len();
                let f = self.field(
                    Scope::Message,
                    i,
                    tag::message::FIELD,
                    tag::message::NESTED_TYPE,
                    &mut m.nested_type,
                    Some(&mut m.oneof_decl),
                )?;
                m.field.push(f);
            }
        }
        let message_set = options.iter().any(|o: &UninterpretedOption| {
            o.name.len() == 1
                && !o.name[0].is_extension
                && o.name[0].name_part == "message_set_wire_format"
                && o.identifier_value.as_deref() == Some("true")
        });
        let max = if message_set { i32::MAX - 1 } else { MAX_FIELD };
        for (ranges, _) in reserved {
            for r in ranges {
                let (start, end) = self.field_range(&r, max)?;
                m.reserved_range.push(ReservedRange {
                    start: Some(start),
                    end: Some(end + 1),
                });
            }
        }
        for (ranges, opts) in extensions {
            for r in ranges {
                let (start, end) = self.field_range(&r, max)?;
                let i = m.extension_range.len() as i32;
                let path = [
                    tag::message::EXTENSION_RANGE,
                    i,
                    tag::message::extension_range::OPTIONS,
                ];
                let list: Vec<OptionEntry> = opts
                    .iter()
                    .map(|e| OptionEntry {
                        opt: e.opt.clone(),
                        pos: e.pos,
                        value_pos: e.value_pos,
                        aggregate: e.aggregate.clone(),
                    })
                    .collect();
                let uo = self.place_list(&path, list);
                m.extension_range.push(ExtensionRange {
                    start: Some(start),
                    end: Some(end + 1),
                    options: (!uo.is_empty()).then_some(ExtensionRangeOptions {
                        uninterpreted_option: uo,
                    }),
                });
            }
        }
        if !options.is_empty() {
            m.options = Some(MessageOptions {
                uninterpreted_option: options,
                ..Default::default()
            });
        }
        Ok(m)
    }

    /// Whether a type name starts `n` tokens ahead.
    fn starts_type_at(&self, n: usize) -> bool {
        matches!(self.peek_at(n), Some(Tok::Ident(_)) | Some(Tok::Sym('.')))
    }

    /// The `oneof` blocks directly in the body that starts here.
    fn count_oneofs(&self) -> usize {
        let mut depth = 0usize;
        let mut count = 0;
        let mut i = self.at;
        while let Some((t, _)) = self.toks.get(i) {
            match t {
                Tok::Sym('{') => depth += 1,
                Tok::Sym('}') => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                Tok::Ident(s) if depth == 0 && s == "oneof" => {
                    // `oneof Name {` (a field of a type named `oneof` has
                    // `=` after its name).
                    if matches!(self.toks.get(i + 1), Some((Tok::Ident(_), _)))
                        && matches!(self.toks.get(i + 2), Some((Tok::Sym('{'), _)))
                        && is_statement_start(&self.toks, i)
                    {
                        count += 1;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        count
    }

    /// `1, 2 to 5, 10 to max`.
    fn ranges(&mut self) -> Result<Vec<RangeAst>, Error> {
        let mut out = Vec::new();
        loop {
            let (neg, start, pos) = self.int()?;
            let end = if self.eat_word("to") {
                if self.eat_word("max") {
                    RangeEnd::Max
                } else {
                    let (n, v, p) = self.int()?;
                    RangeEnd::Int(n, v, p)
                }
            } else {
                RangeEnd::None
            };
            out.push(RangeAst {
                start: (neg, start, pos),
                end,
            });
            if !self.eat_sym(',') {
                break;
            }
        }
        Ok(out)
    }

    fn field_number(&self, (neg, v, pos): (bool, Option<u64>, Pos)) -> Result<i32, Error> {
        match v {
            Some(v) if !neg && (1..=MAX_FIELD as u64).contains(&v) => Ok(v as i32),
            _ => Err(self.err(pos, format!("field numbers must be from 1 to {MAX_FIELD}"))),
        }
    }

    fn field_range(&self, r: &RangeAst, max: i32) -> Result<(i32, i32), Error> {
        let start = self.field_number(r.start)?;
        let end = match r.end {
            RangeEnd::None => start,
            RangeEnd::Max => max,
            RangeEnd::Int(n, v, p) => self.field_number((n, v, p))?,
        };
        if end < start {
            return Err(self.err(r.start.2, "a range's end is before its start"));
        }
        Ok((start, end))
    }

    fn enum_number(&self, (neg, v, pos): (bool, Option<u64>, Pos)) -> Result<i32, Error> {
        let v = v
            .and_then(|v| i64::try_from(v).ok())
            .map(|v| if neg { -v } else { v });
        match v.and_then(|v| i32::try_from(v).ok()) {
            Some(v) => Ok(v),
            None => Err(self.err(pos, "enum numbers must fit in 32 bits")),
        }
    }

    // ------------------------------------------------------------ fields

    /// A field, a map field or a group, at the current token.
    #[allow(clippy::too_many_arguments)]
    fn field(
        &mut self,
        scope: Scope,
        index: usize,
        field_tag: i32,
        message_tag: i32,
        messages: &mut Vec<DescriptorProto>,
        oneofs: Option<&mut Vec<OneofDescriptorProto>>,
    ) -> Result<FieldDescriptorProto, Error> {
        let start = self.pos();
        self.path.extend([field_tag, index as i32]);
        let label =
            if self.is_word("optional") || self.is_word("required") || self.is_word("repeated") {
                // `optional` may also name a type: then a name follows it.
                if self.starts_type_at(1) || matches!(self.peek_at(1), Some(Tok::Ident(_))) {
                    let (l, p) = self.ident()?;
                    Some((l, p))
                } else {
                    None
                }
            } else {
                None
            };
        let mut f = FieldDescriptorProto::default();

        let is_map = self.is_word("map") && self.peek_at(1) == Some(&Tok::Sym('<'));
        let is_group = self.is_word("group")
            && matches!(self.peek_at(1), Some(Tok::Ident(_)))
            && self.peek_at(2) == Some(&Tok::Sym('='));

        // Labels.
        match (&label, scope) {
            (Some((_, p)), Scope::Oneof) => {
                return Err(self.err(*p, "fields in a oneof take no label"))
            }
            (Some((l, p)), Scope::Extend) if l == "required" => {
                return Err(self.err(*p, "an extension cannot be required"))
            }
            (Some((l, p)), _) if l == "required" && self.proto3 => {
                return Err(self.err(*p, "proto3 has no required fields"))
            }
            (Some((_, p)), Scope::Message) if is_map => {
                return Err(self.err(*p, "a map field takes no label"))
            }
            (None, Scope::Message | Scope::Extend) if !self.proto3 && !is_map => {
                return Err(self.err(
                    start,
                    "a proto2 field needs a label: 'optional', 'required' or 'repeated'",
                ))
            }
            _ => {}
        }
        f.label = Some(match label.as_ref().map(|(l, _)| l.as_str()) {
            Some("required") => Label::Required,
            Some("repeated") => Label::Repeated,
            _ => Label::Optional,
        } as i32);

        if is_map {
            if scope != Scope::Message {
                return Err(self.err(
                    start,
                    if scope == Scope::Oneof {
                        "a oneof cannot hold a map field"
                    } else {
                        "an extension cannot be a map field"
                    },
                ));
            }
            self.at += 2;
            let kpos = self.pos();
            let (key, _) = self.type_name()?;
            let key_ty = scalar(&key);
            if !matches!(
                key_ty,
                Some(
                    Type::Int32
                        | Type::Int64
                        | Type::Uint32
                        | Type::Uint64
                        | Type::Sint32
                        | Type::Sint64
                        | Type::Fixed32
                        | Type::Fixed64
                        | Type::Sfixed32
                        | Type::Sfixed64
                        | Type::Bool
                        | Type::String
                )
            ) {
                return Err(self.err(kpos, "a map key must be an integer, bool or string type"));
            }
            self.sym(',')?;
            let (value, vpos) = self.type_name()?;
            self.sym('>')?;
            let (name, npos) = self.ident()?;
            self.mark(&[tag::field::NAME], npos);
            self.sym('=')?;
            let number = self.int()?;
            self.mark(&[tag::field::NUMBER], number.2);
            let number = self.field_number(number)?;
            let opts = self.option_list()?;
            self.sym(';')?;
            let entry = format!("{}Entry", pascal(&name));
            f.name = Some(name);
            f.number = Some(number);
            f.label = Some(Label::Repeated as i32);
            f.r#type = Some(Type::Message as i32);
            f.type_name = Some(entry.clone());
            let mut value_field = FieldDescriptorProto {
                name: Some("value".to_owned()),
                json_name: Some("value".to_owned()),
                label: Some(Label::Optional as i32),
                number: Some(2),
                ..Default::default()
            };
            match scalar(&value) {
                Some(t) => value_field.r#type = Some(t as i32),
                None => value_field.type_name = Some(value),
            }
            // The entry's value type is resolved where the entry is.
            let entry_index = messages.len() as i32;
            let mut entry_path = self.path[..self.path.len() - 2].to_vec();
            entry_path.extend([
                message_tag,
                entry_index,
                tag::message::FIELD,
                1,
                tag::field::TYPE_NAME,
            ]);
            self.spans.insert(entry_path, vpos);
            messages.push(DescriptorProto {
                name: Some(entry),
                field: vec![
                    FieldDescriptorProto {
                        name: Some("key".to_owned()),
                        json_name: Some("key".to_owned()),
                        label: Some(Label::Optional as i32),
                        number: Some(1),
                        r#type: key_ty.map(|t| t as i32),
                        ..Default::default()
                    },
                    value_field,
                ],
                options: Some(MessageOptions {
                    map_entry: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            });
            self.field_options(&mut f, opts, true)?;
            self.path.truncate(self.path.len() - 2);
            return Ok(f);
        }

        if is_group {
            self.at += 1;
            if self.proto3 {
                return Err(self.err(start, "proto3 has no groups: use a message field"));
            }
            let (name, npos) = self.ident()?;
            if !name.starts_with(|c: char| c.is_ascii_uppercase()) {
                return Err(self.err(npos, "a group's name must start with a capital letter"));
            }
            self.mark(&[tag::field::NAME], npos);
            self.sym('=')?;
            let number = self.int()?;
            self.mark(&[tag::field::NUMBER], number.2);
            let number = self.field_number(number)?;
            let opts = self.option_list()?;
            if let Some(o) = opts.iter().find(|o| is_plain(&o.opt, "default")) {
                return Err(self.err(o.pos, "a group cannot have a default value"));
            }
            self.sym('{')?;
            f.name = Some(name.to_ascii_lowercase());
            f.number = Some(number);
            f.r#type = Some(Type::Group as i32);
            f.type_name = Some(name.clone());
            let group_index = messages.len() as i32;
            let saved = std::mem::take(&mut self.path);
            let mut gpath = saved[..saved.len() - 2].to_vec();
            gpath.extend([message_tag, group_index]);
            self.path = gpath;
            self.mark(&[tag::message::NAME], npos);
            let mut body = self.message_body()?;
            self.path = saved;
            body.name = Some(name);
            messages.push(body);
            self.oneof_for_optional(&mut f, &label, scope, oneofs);
            self.field_options(&mut f, opts, false)?;
            self.path.truncate(self.path.len() - 2);
            return Ok(f);
        }

        let (ty, tpos) = self.type_name()?;
        let (name, npos) = self.ident()?;
        self.mark(&[tag::field::NAME], npos);
        self.sym('=')?;
        let number = self.int()?;
        self.mark(&[tag::field::NUMBER], number.2);
        let number = self.field_number(number)?;
        let opts = self.option_list()?;
        self.sym(';')?;
        f.name = Some(name);
        f.number = Some(number);
        match scalar(&ty) {
            Some(t) => f.r#type = Some(t as i32),
            None => {
                self.mark(&[tag::field::TYPE_NAME], tpos);
                f.type_name = Some(ty);
            }
        }
        self.oneof_for_optional(&mut f, &label, scope, oneofs);
        self.field_options(&mut f, opts, false)?;
        self.path.truncate(self.path.len() - 2);
        Ok(f)
    }

    /// A proto3 `optional` field gets a oneof of its own.
    fn oneof_for_optional(
        &mut self,
        f: &mut FieldDescriptorProto,
        label: &Option<(String, Pos)>,
        _scope: Scope,
        oneofs: Option<&mut Vec<OneofDescriptorProto>>,
    ) {
        if !self.proto3 || !matches!(label, Some((l, _)) if l == "optional") {
            return;
        }
        f.proto3_optional = Some(true);
        if let Some(oneofs) = oneofs {
            let name = f.name();
            let oneof = if name.starts_with('_') {
                format!("X{name}")
            } else {
                format!("_{name}")
            };
            f.oneof_index = Some(oneofs.len() as i32);
            oneofs.push(OneofDescriptorProto {
                name: Some(oneof),
                options: None,
            });
        }
    }

    /// Takes `default` and `json_name` out of `opts`; the rest become the
    /// field's options.
    fn field_options(
        &mut self,
        f: &mut FieldDescriptorProto,
        mut opts: Vec<OptionEntry>,
        map: bool,
    ) -> Result<(), Error> {
        if let Some(i) = opts.iter().position(|o| is_plain(&o.opt, "default")) {
            let o = opts.remove(i);
            if map {
                return Err(self.err(o.pos, "a map field cannot have a default value"));
            }
            if f.label() == Label::Repeated {
                return Err(self.err(o.pos, "a repeated field cannot have a default value"));
            }
            if self.proto3 {
                return Err(self.err(o.pos, "proto3 has no default values"));
            }
            if opts.iter().any(|x| is_plain(&x.opt, "default")) {
                return Err(self.err(o.pos, "the option 'default' is set twice"));
            }
            self.mark(&[tag::field::DEFAULT_VALUE], o.value_pos);
            f.default_value = Some(self.default_value(f, &o)?);
        }
        if let Some(i) = opts.iter().position(|o| is_plain(&o.opt, "json_name")) {
            let o = opts.remove(i);
            if opts.iter().any(|x| is_plain(&x.opt, "json_name")) {
                return Err(self.err(o.pos, "the option 'json_name' is set twice"));
            }
            let Some(s) = o.opt.string_value.clone() else {
                return Err(self.err(o.value_pos, "json_name takes a string"));
            };
            self.mark(&[tag::field::JSON_NAME], o.value_pos);
            f.json_name = Some(self.utf8(s, o.value_pos)?);
        }
        let uo = self.place_list(&[tag::field::OPTIONS], opts);
        if !uo.is_empty() {
            f.options = Some(FieldOptions {
                uninterpreted_option: uo,
                ..Default::default()
            });
        }
        Ok(())
    }

    /// A `default` as `FieldDescriptorProto.default_value` keeps it: the
    /// number as Rust prints it, a string as is, bytes C-escaped, an enum
    /// value's name.
    fn default_value(&self, f: &FieldDescriptorProto, o: &OptionEntry) -> Result<String, Error> {
        let v = &o.opt;
        let pos = o.value_pos;
        let bad = |what: &str| self.err(pos, format!("the default of this field must be {what}"));
        if f.type_name.is_some() {
            // An enum value (checked once the type is known).
            return match (
                &v.identifier_value,
                v.positive_int_value,
                v.negative_int_value,
            ) {
                (Some(s), _, _) => Ok(s.clone()),
                (_, Some(n), _) => Ok(n.to_string()),
                (_, _, Some(n)) => Ok(n.to_string()),
                _ => match (&v.double_value, &v.string_value) {
                    (Some(x), _) => Ok(x.to_string()),
                    (_, Some(s)) => Ok(String::from_utf8_lossy(s).into_owned()),
                    _ => Err(bad("an enum value")),
                },
            };
        }
        let int = |v: &UninterpretedOption| -> Option<i128> {
            v.positive_int_value
                .map(i128::from)
                .or(v.negative_int_value.map(i128::from))
        };
        let ranged = |lo: i128, hi: i128, what: &str| -> Result<String, Error> {
            match int(v) {
                Some(n) if (lo..=hi).contains(&n) => Ok(n.to_string()),
                Some(_) => Err(self.err(pos, format!("the default is out of range for {what}"))),
                None => Err(bad("an integer")),
            }
        };
        match f.r#type() {
            Type::Double | Type::Float => {
                let x = match (&v.identifier_value, v.double_value, int(v)) {
                    (Some(s), _, _) => match s.as_str() {
                        "inf" => f64::INFINITY,
                        "-inf" => f64::NEG_INFINITY,
                        "nan" | "-nan" => f64::NAN,
                        _ => return Err(bad("a floating-point number")),
                    },
                    (_, Some(x), _) => x,
                    (_, _, Some(n)) => n as f64,
                    _ => return Err(bad("a floating-point number")),
                };
                Ok(x.to_string().to_ascii_lowercase())
            }
            Type::Int32 | Type::Sint32 | Type::Sfixed32 => {
                ranged(i32::MIN.into(), i32::MAX.into(), "a signed 32-bit integer")
            }
            Type::Int64 | Type::Sint64 | Type::Sfixed64 => {
                ranged(i64::MIN.into(), i64::MAX.into(), "a signed 64-bit integer")
            }
            Type::Uint32 | Type::Fixed32 => {
                ranged(0, u32::MAX.into(), "an unsigned 32-bit integer")
            }
            Type::Uint64 | Type::Fixed64 => {
                ranged(0, u64::MAX.into(), "an unsigned 64-bit integer")
            }
            Type::Bool => match v.identifier_value.as_deref() {
                Some(b @ ("true" | "false")) => Ok(b.to_owned()),
                _ => Err(bad("'true' or 'false'")),
            },
            Type::String => match &v.string_value {
                Some(s) => self.utf8(s.clone(), pos),
                None => Err(bad("a string")),
            },
            Type::Bytes => match &v.string_value {
                Some(s) => Ok(c_escape(s)),
                None => Err(bad("a string")),
            },
            Type::Group | Type::Message | Type::Enum => Err(bad("a scalar")),
        }
    }

    // ------------------------------------------------------------ oneofs

    fn oneof(
        &mut self,
        index: usize,
        m: &mut DescriptorProto,
    ) -> Result<OneofDescriptorProto, Error> {
        let (name, npos) = self.ident()?;
        self.path.extend([tag::message::ONEOF_DECL, index as i32]);
        self.mark(&[tag::oneof::NAME], npos);
        self.path.truncate(self.path.len() - 2);
        self.sym('{')?;
        let mut options = Vec::new();
        let mut any = false;
        loop {
            if self.eat_sym('}') {
                break;
            }
            if self.eat_sym(';') {
                continue;
            }
            if self.peek().is_none() {
                return Err(self.unexpected("'}'"));
            }
            if self.is_word("option")
                && matches!(self.peek_at(1), Some(Tok::Ident(_)) | Some(Tok::Sym('(')))
            {
                self.at += 1;
                self.path.extend([tag::message::ONEOF_DECL, index as i32]);
                let i = options.len();
                let o = self.option_statement(&[tag::oneof::OPTIONS], i);
                self.path.truncate(self.path.len() - 2);
                options.push(o?);
                continue;
            }
            let i = m.field.len();
            let mut f = self.field(
                Scope::Oneof,
                i,
                tag::message::FIELD,
                tag::message::NESTED_TYPE,
                &mut m.nested_type,
                None,
            )?;
            f.oneof_index = Some(index as i32);
            m.field.push(f);
            any = true;
        }
        if !any {
            return Err(self.err(npos, "a oneof needs at least one field"));
        }
        Ok(OneofDescriptorProto {
            name: Some(name),
            options: (!options.is_empty()).then_some(OneofOptions {
                uninterpreted_option: options,
            }),
        })
    }

    // ------------------------------------------------------------ extend

    fn extend(
        &mut self,
        ext_tag: i32,
        exts: &mut Vec<FieldDescriptorProto>,
        message_tag: i32,
        messages: &mut Vec<DescriptorProto>,
    ) -> Result<(), Error> {
        let (extendee, epos) = self.type_name()?;
        self.sym('{')?;
        let mut any = false;
        loop {
            if self.eat_sym('}') {
                break;
            }
            if self.eat_sym(';') {
                continue;
            }
            if self.peek().is_none() {
                return Err(self.unexpected("'}'"));
            }
            let i = exts.len();
            self.mark(&[ext_tag, i as i32, tag::field::EXTENDEE], epos);
            let mut f = self.field(Scope::Extend, i, ext_tag, message_tag, messages, None)?;
            f.extendee = Some(extendee.clone());
            exts.push(f);
            any = true;
        }
        if !any {
            return Err(self.err(epos, "an extend block needs at least one field"));
        }
        Ok(())
    }

    // ------------------------------------------------------------- enums

    fn enumeration(&mut self) -> Result<EnumDescriptorProto, Error> {
        let (name, npos) = self.ident()?;
        self.mark(&[tag::enumeration::NAME], npos);
        self.sym('{')?;
        let mut e = EnumDescriptorProto {
            name: Some(name),
            ..Default::default()
        };
        let mut options = Vec::new();
        loop {
            if self.eat_sym('}') {
                break;
            }
            if self.eat_sym(';') {
                continue;
            }
            if self.peek().is_none() {
                return Err(self.unexpected("'}'"));
            }
            if self.is_word("option")
                && matches!(self.peek_at(1), Some(Tok::Ident(_)) | Some(Tok::Sym('(')))
            {
                self.at += 1;
                let i = options.len();
                let o = self.option_statement(&[tag::enumeration::OPTIONS], i)?;
                options.push(o);
            } else if self.is_word("reserved") && self.peek_at(1) != Some(&Tok::Sym('=')) {
                self.at += 1;
                if matches!(self.peek(), Some(Tok::Str(_))) {
                    loop {
                        let (n, npos) = self.string()?;
                        let n = self.utf8(n, npos)?;
                        if !is_ident(&n) {
                            return Err(self.err(npos, format!("'{n}' is not a valid identifier")));
                        }
                        e.reserved_name.push(n);
                        if !self.eat_sym(',') {
                            break;
                        }
                    }
                } else {
                    for r in self.ranges()? {
                        let start = self.enum_number(r.start)?;
                        let end = match r.end {
                            RangeEnd::None => start,
                            RangeEnd::Max => i32::MAX,
                            RangeEnd::Int(n, v, p) => self.enum_number((n, v, p))?,
                        };
                        if end < start {
                            return Err(self.err(r.start.2, "a range's end is before its start"));
                        }
                        e.reserved_range.push(EnumReservedRange {
                            start: Some(start),
                            end: Some(end),
                        });
                    }
                }
                self.sym(';')?;
            } else {
                let i = e.value.len() as i32;
                self.path.extend([tag::enumeration::VALUE, i]);
                let (vname, vpos) = self.ident()?;
                self.mark(&[tag::enum_value::NAME], vpos);
                self.sym('=')?;
                let n = self.int()?;
                self.mark(&[tag::enum_value::NUMBER], n.2);
                let number = self.enum_number(n)?;
                let opts = self.option_list()?;
                self.sym(';')?;
                let uo = self.place_list(&[tag::enum_value::OPTIONS], opts);
                self.path.truncate(self.path.len() - 2);
                e.value.push(EnumValueDescriptorProto {
                    name: Some(vname),
                    number: Some(number),
                    options: (!uo.is_empty()).then(|| EnumValueOptions {
                        uninterpreted_option: uo,
                        ..Default::default()
                    }),
                });
            }
        }
        if e.value.is_empty() {
            return Err(self.err(npos, "an enum needs at least one value"));
        }
        if !options.is_empty() {
            e.options = Some(EnumOptions {
                uninterpreted_option: options,
                ..Default::default()
            });
        }
        Ok(e)
    }

    // ---------------------------------------------------------- services

    fn service(&mut self) -> Result<ServiceDescriptorProto, Error> {
        let (name, npos) = self.ident()?;
        self.mark(&[tag::service::NAME], npos);
        self.sym('{')?;
        let mut s = ServiceDescriptorProto {
            name: Some(name),
            ..Default::default()
        };
        let mut options = Vec::new();
        loop {
            if self.eat_sym('}') {
                break;
            }
            if self.eat_sym(';') {
                continue;
            }
            if self.peek().is_none() {
                return Err(self.unexpected("'}'"));
            }
            let pos = self.pos();
            let (kw, _) = self.ident()?;
            match kw.as_str() {
                "option" => {
                    let i = options.len();
                    let o = self.option_statement(&[tag::service::OPTIONS], i)?;
                    options.push(o);
                }
                "rpc" => {
                    let i = s.method.len() as i32;
                    self.path.extend([tag::service::METHOD, i]);
                    let m = self.method();
                    self.path.truncate(self.path.len() - 2);
                    s.method.push(m?);
                }
                _ => return Err(self.err(pos, format!("expected 'rpc' or 'option', found '{kw}'"))),
            }
        }
        if !options.is_empty() {
            s.options = Some(ServiceOptions {
                uninterpreted_option: options,
                ..Default::default()
            });
        }
        Ok(s)
    }

    fn method(&mut self) -> Result<MethodDescriptorProto, Error> {
        let (name, npos) = self.ident()?;
        self.mark(&[tag::method::NAME], npos);
        let stream_type = |p: &mut Self, which: i32| -> Result<(bool, String), Error> {
            p.sym('(')?;
            let stream = p.is_word("stream") && p.starts_type_at(1);
            if stream {
                p.at += 1;
            }
            let (ty, tpos) = p.type_name()?;
            p.mark(&[which], tpos);
            p.sym(')')?;
            Ok((stream, ty))
        };
        let (cs, input) = stream_type(self, tag::method::INPUT_TYPE)?;
        self.word("returns")?;
        let (ss, output) = stream_type(self, tag::method::OUTPUT_TYPE)?;
        let mut options = Vec::new();
        if self.eat_sym('{') {
            loop {
                if self.eat_sym('}') {
                    break;
                }
                if self.eat_sym(';') {
                    continue;
                }
                self.word("option")?;
                let i = options.len();
                let o = self.option_statement(&[tag::method::OPTIONS], i)?;
                options.push(o);
            }
        } else {
            self.sym(';')?;
        }
        Ok(MethodDescriptorProto {
            name: Some(name),
            input_type: Some(input),
            output_type: Some(output),
            options: (!options.is_empty()).then(|| MethodOptions {
                uninterpreted_option: options,
                ..Default::default()
            }),
            client_streaming: cs.then_some(true),
            server_streaming: ss.then_some(true),
        })
    }
}

/// Whether the token at `i` starts a statement (follows `{`, `}` or `;`).
fn is_statement_start(toks: &[(Tok, Pos)], i: usize) -> bool {
    i == 0 || matches!(toks[i - 1].0, Tok::Sym('{') | Tok::Sym('}') | Tok::Sym(';'))
}

#[derive(Clone, Copy)]
enum RangeEnd {
    None,
    Max,
    Int(bool, Option<u64>, Pos),
}

struct RangeAst {
    start: (bool, Option<u64>, Pos),
    end: RangeEnd,
}

fn is_plain(o: &UninterpretedOption, name: &str) -> bool {
    o.name.len() == 1 && !o.name[0].is_extension && o.name[0].name_part == name
}

fn is_ident(s: &str) -> bool {
    let mut b = s.bytes();
    matches!(b.next(), Some(b'a'..=b'z' | b'A'..=b'Z' | b'_'))
        && b.all(|c| matches!(c, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_'))
}

/// The type of a scalar type keyword.
pub(crate) fn scalar(name: &str) -> Option<Type> {
    Some(match name {
        "double" => Type::Double,
        "float" => Type::Float,
        "int32" => Type::Int32,
        "int64" => Type::Int64,
        "uint32" => Type::Uint32,
        "uint64" => Type::Uint64,
        "sint32" => Type::Sint32,
        "sint64" => Type::Sint64,
        "fixed32" => Type::Fixed32,
        "fixed64" => Type::Fixed64,
        "sfixed32" => Type::Sfixed32,
        "sfixed64" => Type::Sfixed64,
        "bool" => Type::Bool,
        "string" => Type::String,
        "bytes" => Type::Bytes,
        _ => return None,
    })
}

/// `foo_bar` as `FooBar`, for a map entry's name.
fn pascal(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut up = true;
    for c in name.chars() {
        if c == '_' {
            up = true;
        } else if up {
            out.push(c.to_ascii_uppercase());
            up = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// Bytes as protoc's `CEscape` writes them.
fn c_escape(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b'"' => out.push_str("\\\""),
            b'\'' => out.push_str("\\'"),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(b as char),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\{b:03o}");
            }
        }
    }
    out
}

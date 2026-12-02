//! Parsed files to the descriptors `protoc` makes: names resolved to full
//! names, every field's JSON name filled in, the files checked against
//! each other and options interpreted against `descriptor.proto`.
//!
//! Files are linked one at a time, each after the files it imports, as
//! `protoc` builds them: a file sees its own names, the names of the files
//! it imports and of the files those import publicly.

use std::collections::{HashMap, HashSet};

use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{
    DescriptorProto, EnumDescriptorProto, EnumOptions, EnumValueOptions, ExtensionRangeOptions,
    FieldDescriptorProto, FieldOptions, FileDescriptorProto, FileDescriptorSet, FileOptions,
    MessageOptions, MethodOptions, OneofOptions, ServiceOptions, UninterpretedOption,
};

use super::parse::{self, Parsed, TextField, TextName, TextValue};
use super::{span, tag, Error, Pos};

/// Links `files`, given each after the files it imports.
pub(crate) fn link(files: Vec<Parsed>) -> Result<FileDescriptorSet, Error> {
    let mut l = Linker::default();
    let mut out = Vec::with_capacity(files.len());
    for mut p in files {
        l.add_file(&mut p)?;
        out.push(p.file);
    }
    Ok(FileDescriptorSet { file: out })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Message,
    Enum,
    EnumValue,
    Field,
    Oneof,
    Extension,
    Service,
    Method,
}

impl Kind {
    fn is_type(self) -> bool {
        matches!(self, Kind::Message | Kind::Enum)
    }

    /// Whether names can be looked up inside it.
    fn is_aggregate(self) -> bool {
        matches!(self, Kind::Message | Kind::Enum | Kind::Service)
    }
}

/// What a full name stands for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Found {
    Package,
    Sym(Kind),
}

impl Found {
    fn is_type(self) -> bool {
        matches!(self, Found::Sym(k) if k.is_type())
    }

    fn is_aggregate(self) -> bool {
        match self {
            Found::Package => true,
            Found::Sym(k) => k.is_aggregate(),
        }
    }
}

struct Sym {
    kind: Kind,
    file: usize,
}

/// A field as option values and text-format values need it.
#[derive(Clone, Debug)]
struct FieldInfo {
    name: String,
    number: i32,
    label: Label,
    ty: Type,
    /// The full name of the message or enum type, with no leading dot.
    type_name: String,
    /// For an extension: the full name of the message it extends.
    extendee: String,
}

#[derive(Debug, Default)]
struct MsgInfo {
    name: String,
    fields: Vec<FieldInfo>,
    /// Start (inclusive) and end (exclusive).
    ext_ranges: Vec<(i32, i32)>,
}

#[derive(Debug, Default)]
struct EnumInfo {
    values: Vec<(String, i32)>,
    /// Declared in a proto2 file.
    closed: bool,
}

#[derive(Default)]
struct Types {
    msgs: HashMap<String, MsgInfo>,
    enums: HashMap<String, EnumInfo>,
    exts: HashMap<String, FieldInfo>,
}

#[derive(Default)]
struct Linker {
    names: Vec<String>,
    by_name: HashMap<String, usize>,
    /// For each file, the files whose names it sees (itself included).
    visible: Vec<HashSet<usize>>,
    public: Vec<Vec<usize>>,
    syms: HashMap<String, Sym>,
    /// Package names (each prefix of each package) and the files that
    /// declare them.
    packages: HashMap<String, Vec<usize>>,
    types: Types,
    /// Extension numbers in use, by extended message.
    ext_numbers: HashMap<(String, i32), String>,
    /// The option messages of the built-in `descriptor.proto`, for files
    /// that do not import it.
    builtin: Option<Box<Types>>,
}

/// The file being linked: its index, name and positions.
struct Ctx<'a> {
    fi: usize,
    name: &'a str,
    spans: &'a HashMap<Vec<i32>, Pos>,
    aggregates: &'a HashMap<Vec<i32>, TextValue>,
    proto3: bool,
}

impl Ctx<'_> {
    fn err(&self, path: &[i32], msg: impl Into<String>) -> Error {
        Error::at(self.name, span(self.spans, path), msg)
    }

    fn err_at(&self, pos: Pos, msg: impl Into<String>) -> Error {
        Error::at(self.name, pos, msg)
    }
}

fn join(scope: &str, name: &str) -> String {
    if scope.is_empty() {
        name.to_owned()
    } else {
        format!("{scope}.{name}")
    }
}

fn with(path: &[i32], extra: &[i32]) -> Vec<i32> {
    let mut p = path.to_vec();
    p.extend_from_slice(extra);
    p
}

/// `foo_bar` as JSON names it: `fooBar`.
fn json_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = false;
    for c in name.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            out.push(c.to_ascii_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

impl Linker {
    fn add_file(&mut self, p: &mut Parsed) -> Result<(), Error> {
        let fi = self.names.len();
        let name = p.file.name().to_owned();
        let mut deps = Vec::new();
        for d in &p.file.dependency {
            deps.push(self.by_name[d.as_str()]);
        }
        let mut visible = HashSet::from([fi]);
        for &d in &deps {
            self.add_public(d, &mut visible);
        }
        let public = p
            .file
            .public_dependency
            .iter()
            .map(|&i| deps[i as usize])
            .collect();
        self.names.push(name.clone());
        self.by_name.insert(name.clone(), fi);
        self.visible.push(visible);
        self.public.push(public);

        let Parsed {
            file,
            spans,
            aggregates,
            proto3,
        } = p;
        let cx = Ctx {
            fi,
            name: &name,
            spans,
            aggregates,
            proto3: *proto3,
        };
        self.register(&cx, file)?;
        self.resolve(&cx, file)?;
        self.record(&cx, file);
        self.options(&cx, file)?;
        self.check(&cx, file)
    }

    fn add_public(&self, f: usize, into: &mut HashSet<usize>) {
        if into.insert(f) {
            for &p in &self.public[f] {
                self.add_public(p, into);
            }
        }
    }

    // ---------------------------------------------------------- symbols

    fn define(&mut self, cx: &Ctx<'_>, full: String, kind: Kind, at: &[i32]) -> Result<(), Error> {
        let other = self
            .syms
            .get(&full)
            .map(|s| s.file)
            .or_else(|| self.packages.get(&full).map(|f| f[0]));
        if let Some(other) = other {
            let (scope, name) = match full.rfind('.') {
                Some(i) => (&full[..i], &full[i + 1..]),
                None => ("", full.as_str()),
            };
            let mut msg = if scope.is_empty() {
                format!("'{name}' is already defined")
            } else {
                format!("'{name}' is already defined in '{scope}'")
            };
            if other != cx.fi {
                msg.push_str(&format!(" (by '{}')", self.names[other]));
            }
            if kind == Kind::EnumValue {
                msg.push_str(
                    ": enum values are siblings of their enum, so a value's name must be \
                     unique in the scope that holds the enum",
                );
            }
            return Err(cx.err(&with(at, &[1]), msg));
        }
        self.syms.insert(full, Sym { kind, file: cx.fi });
        Ok(())
    }

    fn register(&mut self, cx: &Ctx<'_>, file: &FileDescriptorProto) -> Result<(), Error> {
        let pkg = file.package().to_owned();
        if !pkg.is_empty() {
            let mut prefix = String::new();
            for part in pkg.split('.') {
                prefix = join(&prefix, part);
                if let Some(s) = self.syms.get(&prefix) {
                    return Err(cx.err(
                        &[tag::file::PACKAGE],
                        format!(
                            "the package '{pkg}' clashes with '{prefix}', defined in '{}'",
                            self.names[s.file]
                        ),
                    ));
                }
                let files = self.packages.entry(prefix.clone()).or_default();
                if !files.contains(&cx.fi) {
                    files.push(cx.fi);
                }
            }
        }
        for (i, m) in file.message_type.iter().enumerate() {
            self.register_message(cx, &pkg, m, &[tag::file::MESSAGE_TYPE, i as i32])?;
        }
        for (i, e) in file.enum_type.iter().enumerate() {
            self.register_enum(cx, &pkg, e, &[tag::file::ENUM_TYPE, i as i32])?;
        }
        for (i, f) in file.extension.iter().enumerate() {
            let at = [tag::file::EXTENSION, i as i32];
            self.define(cx, join(&pkg, f.name()), Kind::Extension, &at)?;
        }
        for (i, s) in file.service.iter().enumerate() {
            let at = [tag::file::SERVICE, i as i32];
            let full = join(&pkg, s.name());
            self.define(cx, full.clone(), Kind::Service, &at)?;
            for (j, m) in s.method.iter().enumerate() {
                let at = with(&at, &[tag::service::METHOD, j as i32]);
                self.define(cx, join(&full, m.name()), Kind::Method, &at)?;
            }
        }
        Ok(())
    }

    fn register_message(
        &mut self,
        cx: &Ctx<'_>,
        scope: &str,
        m: &DescriptorProto,
        at: &[i32],
    ) -> Result<(), Error> {
        let full = join(scope, m.name());
        self.define(cx, full.clone(), Kind::Message, at)?;
        for (i, f) in m.field.iter().enumerate() {
            let at = with(at, &[tag::message::FIELD, i as i32]);
            self.define(cx, join(&full, f.name()), Kind::Field, &at)?;
        }
        for (i, o) in m.oneof_decl.iter().enumerate() {
            let at = with(at, &[tag::message::ONEOF_DECL, i as i32]);
            self.define(cx, join(&full, o.name()), Kind::Oneof, &at)?;
        }
        for (i, f) in m.extension.iter().enumerate() {
            let at = with(at, &[tag::message::EXTENSION, i as i32]);
            self.define(cx, join(&full, f.name()), Kind::Extension, &at)?;
        }
        for (i, n) in m.nested_type.iter().enumerate() {
            let at = with(at, &[tag::message::NESTED_TYPE, i as i32]);
            self.register_message(cx, &full, n, &at)?;
        }
        for (i, e) in m.enum_type.iter().enumerate() {
            let at = with(at, &[tag::message::ENUM_TYPE, i as i32]);
            self.register_enum(cx, &full, e, &at)?;
        }
        Ok(())
    }

    fn register_enum(
        &mut self,
        cx: &Ctx<'_>,
        scope: &str,
        e: &EnumDescriptorProto,
        at: &[i32],
    ) -> Result<(), Error> {
        self.define(cx, join(scope, e.name()), Kind::Enum, at)?;
        for (i, v) in e.value.iter().enumerate() {
            let at = with(at, &[tag::enumeration::VALUE, i as i32]);
            self.define(cx, join(scope, v.name()), Kind::EnumValue, &at)?;
        }
        Ok(())
    }

    /// What `full` names, as file `fi` sees it.
    fn find(&self, fi: usize, full: &str, hidden: &mut Option<usize>) -> Option<Found> {
        let visible = &self.visible[fi];
        if let Some(s) = self.syms.get(full) {
            if visible.contains(&s.file) {
                return Some(Found::Sym(s.kind));
            }
            hidden.get_or_insert(s.file);
            return None;
        }
        if let Some(files) = self.packages.get(full) {
            if files.iter().any(|f| visible.contains(f)) {
                return Some(Found::Package);
            }
        }
        None
    }

    /// Looks `name` up as `protoc` does from inside `relative_to` (a full
    /// name): in the scope around it, then each scope further out. A name
    /// with dots is found by its first part, and the rest is then looked
    /// up inside what that found.
    fn lookup(
        &self,
        cx: &Ctx<'_>,
        relative_to: &str,
        name: &str,
        types_only: bool,
    ) -> Result<(String, Found), String> {
        let mut hidden = None;
        let not_found = |hidden: Option<usize>, linker: &Self| match hidden {
            Some(f) => format!(
                "'{name}' is defined in '{}', which '{}' does not import: add the import",
                linker.names[f], cx.name
            ),
            None => format!("'{name}' is not defined"),
        };
        if let Some(full) = name.strip_prefix('.') {
            return match self.find(cx.fi, full, &mut hidden) {
                Some(f) => Ok((full.to_owned(), f)),
                None => Err(not_found(hidden, self)),
            };
        }
        let (first, rest) = match name.find('.') {
            Some(i) => (&name[..i], Some(&name[i..])),
            None => (name, None),
        };
        let mut scope = relative_to;
        while let Some(dot) = scope.rfind('.') {
            scope = &scope[..dot];
            let candidate = join(scope, first);
            if let Some(found) = self.find(cx.fi, &candidate, &mut hidden) {
                match rest {
                    Some(rest) if found.is_aggregate() => {
                        let full = format!("{candidate}{rest}");
                        return match self.find(cx.fi, &full, &mut hidden) {
                            Some(f) => Ok((full, f)),
                            None => Err(not_found(hidden, self)),
                        };
                    }
                    Some(_) => {}
                    None if types_only && !found.is_type() => {}
                    None => return Ok((candidate, found)),
                }
            }
        }
        match self.find(cx.fi, name, &mut hidden) {
            Some(f) => Ok((name.to_owned(), f)),
            None => Err(not_found(hidden, self)),
        }
    }

    // ------------------------------------------------------- resolution

    fn resolve(&mut self, cx: &Ctx<'_>, file: &mut FileDescriptorProto) -> Result<(), Error> {
        let pkg = file.package().to_owned();
        for (i, m) in file.message_type.iter_mut().enumerate() {
            self.resolve_message(cx, &pkg, m, &[tag::file::MESSAGE_TYPE, i as i32])?;
        }
        for (i, f) in file.extension.iter_mut().enumerate() {
            self.resolve_field(cx, &pkg, f, &[tag::file::EXTENSION, i as i32])?;
        }
        for (i, s) in file.service.iter_mut().enumerate() {
            let full = join(&pkg, s.name());
            for (j, m) in s.method.iter_mut().enumerate() {
                let at = [tag::file::SERVICE, i as i32, tag::service::METHOD, j as i32];
                let relative = join(&full, m.name());
                for (t, slot) in [
                    (tag::method::INPUT_TYPE, &mut m.input_type),
                    (tag::method::OUTPUT_TYPE, &mut m.output_type),
                ] {
                    let name = slot.clone().unwrap_or_default();
                    let path = with(&at, &[t]);
                    let (full, found) = self
                        .lookup(cx, &relative, &name, true)
                        .map_err(|e| cx.err(&path, e))?;
                    if found != Found::Sym(Kind::Message) {
                        return Err(cx.err(&path, format!("'{name}' is not a message type")));
                    }
                    *slot = Some(format!(".{full}"));
                }
            }
        }
        Ok(())
    }

    fn resolve_message(
        &mut self,
        cx: &Ctx<'_>,
        scope: &str,
        m: &mut DescriptorProto,
        at: &[i32],
    ) -> Result<(), Error> {
        let full = join(scope, m.name());
        for (i, f) in m.field.iter_mut().enumerate() {
            self.resolve_field(cx, &full, f, &with(at, &[tag::message::FIELD, i as i32]))?;
        }
        for (i, f) in m.extension.iter_mut().enumerate() {
            self.resolve_field(
                cx,
                &full,
                f,
                &with(at, &[tag::message::EXTENSION, i as i32]),
            )?;
        }
        for (i, n) in m.nested_type.iter_mut().enumerate() {
            self.resolve_message(
                cx,
                &full,
                n,
                &with(at, &[tag::message::NESTED_TYPE, i as i32]),
            )?;
        }
        Ok(())
    }

    fn resolve_field(
        &mut self,
        cx: &Ctx<'_>,
        scope: &str,
        f: &mut FieldDescriptorProto,
        at: &[i32],
    ) -> Result<(), Error> {
        let relative = join(scope, f.name());
        if let Some(name) = f.type_name.clone() {
            let path = with(at, &[tag::field::TYPE_NAME]);
            let (full, found) = self
                .lookup(cx, &relative, &name, true)
                .map_err(|e| cx.err(&path, e))?;
            match (found, f.r#type) {
                (Found::Sym(Kind::Message), None) => f.r#type = Some(Type::Message as i32),
                (Found::Sym(Kind::Enum), None) => f.r#type = Some(Type::Enum as i32),
                (Found::Sym(Kind::Message), Some(_)) => {}
                _ => return Err(cx.err(&path, format!("'{name}' is not a type"))),
            }
            f.type_name = Some(format!(".{full}"));
        }
        if let Some(name) = f.extendee.clone() {
            let path = with(at, &[tag::field::EXTENDEE]);
            let (full, found) = self
                .lookup(cx, &relative, &name, true)
                .map_err(|e| cx.err(&path, e))?;
            if found != Found::Sym(Kind::Message) {
                return Err(cx.err(&path, format!("'{name}' is not a message type")));
            }
            f.extendee = Some(format!(".{full}"));
        }
        if f.json_name.is_none() {
            f.json_name = Some(json_name(f.name()));
        }
        Ok(())
    }

    // ---------------------------------------------------- type records

    fn record(&mut self, cx: &Ctx<'_>, file: &FileDescriptorProto) {
        let pkg = file.package();
        for m in &file.message_type {
            self.record_message(cx, pkg, m);
        }
        for e in &file.enum_type {
            self.record_enum(cx, pkg, e);
        }
        for f in &file.extension {
            self.types.exts.insert(join(pkg, f.name()), field_info(f));
        }
    }

    fn record_message(&mut self, cx: &Ctx<'_>, scope: &str, m: &DescriptorProto) {
        let full = join(scope, m.name());
        let info = MsgInfo {
            name: m.name().to_owned(),
            fields: m.field.iter().map(field_info).collect(),
            ext_ranges: m
                .extension_range
                .iter()
                .map(|r| (r.start(), r.end()))
                .collect(),
        };
        for f in &m.extension {
            self.types.exts.insert(join(&full, f.name()), field_info(f));
        }
        for n in &m.nested_type {
            self.record_message(cx, &full, n);
        }
        for e in &m.enum_type {
            self.record_enum(cx, &full, e);
        }
        self.types.msgs.insert(full, info);
    }

    fn record_enum(&mut self, cx: &Ctx<'_>, scope: &str, e: &EnumDescriptorProto) {
        let info = EnumInfo {
            values: e
                .value
                .iter()
                .map(|v| (v.name().to_owned(), v.number()))
                .collect(),
            closed: !cx.proto3,
        };
        self.types.enums.insert(join(scope, e.name()), info);
    }

    fn msg(&self, full: &str) -> Option<&MsgInfo> {
        self.types
            .msgs
            .get(full)
            .or_else(|| self.builtin.as_ref()?.msgs.get(full))
    }

    fn enumeration(&self, full: &str) -> Option<&EnumInfo> {
        self.types
            .enums
            .get(full)
            .or_else(|| self.builtin.as_ref()?.enums.get(full))
    }

    // ---------------------------------------------------------- options

    fn options(&mut self, cx: &Ctx<'_>, file: &mut FileDescriptorProto) -> Result<(), Error> {
        if !self.types.msgs.contains_key("google.protobuf.FileOptions") && self.builtin.is_none() {
            let src = super::builtin("google/protobuf/descriptor.proto").unwrap_or_default();
            let mut p = parse::parse("google/protobuf/descriptor.proto", src)?;
            let mut inner = Linker::default();
            inner.add_file(&mut p)?;
            self.builtin = Some(Box::new(inner.types));
        }
        let pkg = file.package().to_owned();
        let file_scope = join(&pkg, "-");
        let o = Opts { cx, linker: self };
        o.apply(
            &mut file.options,
            "FileOptions",
            &file_scope,
            &[tag::file::OPTIONS],
        )?;
        for (i, m) in file.message_type.iter_mut().enumerate() {
            o.message(&pkg, m, &[tag::file::MESSAGE_TYPE, i as i32])?;
        }
        for (i, e) in file.enum_type.iter_mut().enumerate() {
            o.enumeration(&pkg, e, &[tag::file::ENUM_TYPE, i as i32])?;
        }
        for (i, f) in file.extension.iter_mut().enumerate() {
            let at = [tag::file::EXTENSION, i as i32, tag::field::OPTIONS];
            let name = join(&pkg, f.name());
            o.apply(&mut f.options, "FieldOptions", &name, &at)?;
        }
        for (i, s) in file.service.iter_mut().enumerate() {
            let at = [tag::file::SERVICE, i as i32];
            let full = join(&pkg, s.name());
            o.apply(
                &mut s.options,
                "ServiceOptions",
                &full,
                &with(&at, &[tag::service::OPTIONS]),
            )?;
            for (j, m) in s.method.iter_mut().enumerate() {
                let at = with(&at, &[tag::service::METHOD, j as i32, tag::method::OPTIONS]);
                let name = join(&full, m.name());
                o.apply(&mut m.options, "MethodOptions", &name, &at)?;
            }
        }
        Ok(())
    }

    // ----------------------------------------------------------- checks

    fn check(&mut self, cx: &Ctx<'_>, file: &FileDescriptorProto) -> Result<(), Error> {
        let pkg = file.package();
        for (i, m) in file.message_type.iter().enumerate() {
            self.check_message(cx, pkg, m, &[tag::file::MESSAGE_TYPE, i as i32])?;
        }
        for (i, e) in file.enum_type.iter().enumerate() {
            check_enum(cx, e, &[tag::file::ENUM_TYPE, i as i32])?;
        }
        for (i, f) in file.extension.iter().enumerate() {
            self.check_extension(cx, pkg, f, &[tag::file::EXTENSION, i as i32])?;
        }
        Ok(())
    }

    fn check_message(
        &mut self,
        cx: &Ctx<'_>,
        scope: &str,
        m: &DescriptorProto,
        at: &[i32],
    ) -> Result<(), Error> {
        let full = join(scope, m.name());
        let name_at = with(at, &[tag::message::NAME]);
        if cx.proto3 && !m.extension_range.is_empty() {
            return Err(cx.err(&name_at, "proto3 messages have no extension ranges"));
        }
        // Ranges may not overlap.
        let mut ranges: Vec<(i32, i32, &str)> = m
            .reserved_range
            .iter()
            .map(|r| (r.start(), r.end(), "reserved"))
            .chain(
                m.extension_range
                    .iter()
                    .map(|r| (r.start(), r.end(), "extension")),
            )
            .collect();
        ranges.sort_unstable();
        for w in ranges.windows(2) {
            if w[1].0 < w[0].1 {
                return Err(cx.err(
                    &name_at,
                    format!(
                        "in '{full}', the {} range {} to {} overlaps the {} range {} to {}",
                        w[1].2,
                        w[1].0,
                        w[1].1 - 1,
                        w[0].2,
                        w[0].0,
                        w[0].1 - 1
                    ),
                ));
            }
        }
        let mut reserved_names = HashSet::new();
        for n in &m.reserved_name {
            if !reserved_names.insert(n.as_str()) {
                return Err(cx.err(&name_at, format!("'{n}' is reserved twice in '{full}'")));
            }
        }
        let mut numbers: HashMap<i32, &str> = HashMap::new();
        let mut json: HashMap<String, &str> = HashMap::new();
        for (i, f) in m.field.iter().enumerate() {
            let fat = with(at, &[tag::message::FIELD, i as i32]);
            let n = f.number();
            if let Some(other) = numbers.insert(n, f.name()) {
                return Err(cx.err(
                    &with(&fat, &[tag::field::NUMBER]),
                    format!("field number {n} is already used in '{full}' by field '{other}'"),
                ));
            }
            if (19000..=19999).contains(&n) {
                return Err(cx.err(
                    &with(&fat, &[tag::field::NUMBER]),
                    "field numbers 19000 to 19999 are reserved for the protocol buffer library",
                ));
            }
            if m.reserved_range
                .iter()
                .any(|r| (r.start()..r.end()).contains(&n))
            {
                return Err(cx.err(
                    &with(&fat, &[tag::field::NUMBER]),
                    format!("field '{}' uses reserved number {n}", f.name()),
                ));
            }
            if m.extension_range
                .iter()
                .any(|r| (r.start()..r.end()).contains(&n))
            {
                return Err(cx.err(
                    &with(&fat, &[tag::field::NUMBER]),
                    format!(
                        "field '{}' uses number {n}, which is in an extension range",
                        f.name()
                    ),
                ));
            }
            if reserved_names.contains(f.name()) {
                return Err(cx.err(
                    &with(&fat, &[tag::field::NAME]),
                    format!("field name '{}' is reserved", f.name()),
                ));
            }
            // JSON names must differ: in proto3 the default ones, and
            // every name set by hand.
            let default = json_name(f.name());
            let custom = f.json_name() != default;
            if cx.proto3 || custom {
                if let Some(other) = json.insert(f.json_name().to_owned(), f.name()) {
                    return Err(cx.err(
                        &with(&fat, &[tag::field::NAME]),
                        format!(
                            "the JSON name '{}' of field '{}' is also the JSON name of field '{other}'",
                            f.json_name(),
                            f.name()
                        ),
                    ));
                }
            }
            self.check_field(cx, f, &fat)?;
        }
        for (i, f) in m.extension.iter().enumerate() {
            self.check_extension(
                cx,
                &full,
                f,
                &with(at, &[tag::message::EXTENSION, i as i32]),
            )?;
        }
        for (i, n) in m.nested_type.iter().enumerate() {
            self.check_message(
                cx,
                &full,
                n,
                &with(at, &[tag::message::NESTED_TYPE, i as i32]),
            )?;
        }
        for (i, e) in m.enum_type.iter().enumerate() {
            check_enum(cx, e, &with(at, &[tag::message::ENUM_TYPE, i as i32]))?;
        }
        Ok(())
    }

    fn check_field(&self, cx: &Ctx<'_>, f: &FieldDescriptorProto, at: &[i32]) -> Result<(), Error> {
        let ty = f.r#type();
        if f.default_value.is_some() && matches!(ty, Type::Message | Type::Group) {
            return Err(cx.err(
                &with(at, &[tag::field::DEFAULT_VALUE]),
                "a message field cannot have a default value",
            ));
        }
        if ty == Type::Enum {
            let name = &f.type_name()[1..];
            let info = self.enumeration(name);
            if let (Some(d), Some(info)) = (&f.default_value, info) {
                if !info.values.iter().any(|(v, _)| v == d) {
                    return Err(cx.err(
                        &with(at, &[tag::field::DEFAULT_VALUE]),
                        format!("the enum '{name}' has no value named '{d}'"),
                    ));
                }
            }
            if cx.proto3 && info.is_some_and(|i| i.closed) {
                return Err(cx.err(
                    &with(at, &[tag::field::TYPE_NAME]),
                    format!(
                        "'{name}' is a proto2 enum, which a proto3 message cannot use: \
                         unknown numbers would be lost"
                    ),
                ));
            }
        }
        if let Some(o) = &f.options {
            if o.packed.is_some() {
                let scalar =
                    !matches!(ty, Type::String | Type::Bytes | Type::Message | Type::Group);
                if f.label() != Label::Repeated || !scalar {
                    return Err(cx.err(
                        &with(at, &[tag::field::NAME]),
                        "packed can only be set on repeated fields of number, bool or enum type",
                    ));
                }
            }
        }
        Ok(())
    }

    fn check_extension(
        &mut self,
        cx: &Ctx<'_>,
        scope: &str,
        f: &FieldDescriptorProto,
        at: &[i32],
    ) -> Result<(), Error> {
        self.check_field(cx, f, at)?;
        let extendee = &f.extendee()[1..];
        let n = f.number();
        let full = join(scope, f.name());
        if cx.proto3 && !(extendee.starts_with("google.protobuf.") && extendee.ends_with("Options"))
        {
            return Err(cx.err(
                &with(at, &[tag::field::EXTENDEE]),
                "proto3 extensions may only define custom options",
            ));
        }
        let ranges = self
            .msg(extendee)
            .map(|m| m.ext_ranges.clone())
            .unwrap_or_default();
        if !ranges.iter().any(|&(s, e)| (s..e).contains(&n)) {
            return Err(cx.err(
                &with(at, &[tag::field::NUMBER]),
                format!("'{extendee}' does not declare {n} as an extension number"),
            ));
        }
        if let Some(other) = self
            .ext_numbers
            .insert((extendee.to_owned(), n), full.clone())
        {
            return Err(cx.err(
                &with(at, &[tag::field::NUMBER]),
                format!("extension number {n} of '{extendee}' is already used by '{other}'"),
            ));
        }
        Ok(())
    }
}

fn check_enum(cx: &Ctx<'_>, e: &EnumDescriptorProto, at: &[i32]) -> Result<(), Error> {
    let name_at = with(at, &[tag::enumeration::NAME]);
    if cx.proto3 && e.value.first().is_some_and(|v| v.number() != 0) {
        return Err(cx.err(
            &with(at, &[tag::enumeration::VALUE, 0, tag::enum_value::NUMBER]),
            "the first value of a proto3 enum must be zero",
        ));
    }
    let alias = e
        .options
        .as_ref()
        .and_then(|o| o.allow_alias)
        .unwrap_or(false);
    let mut numbers: HashMap<i32, &str> = HashMap::new();
    let mut aliased = false;
    for (i, v) in e.value.iter().enumerate() {
        let vat = with(at, &[tag::enumeration::VALUE, i as i32]);
        let n = v.number();
        if let Some(other) = numbers.insert(n, v.name()) {
            if !alias {
                return Err(cx.err(
                    &with(&vat, &[tag::enum_value::NUMBER]),
                    format!(
                        "'{}' has the same number as '{other}': if that is meant, set \
                         'option allow_alias = true;' in the enum",
                        v.name()
                    ),
                ));
            }
            aliased = true;
        }
        if e.reserved_range
            .iter()
            .any(|r| (r.start()..=r.end()).contains(&n))
        {
            return Err(cx.err(
                &with(&vat, &[tag::enum_value::NUMBER]),
                format!("enum value '{}' uses reserved number {n}", v.name()),
            ));
        }
        if e.reserved_name.iter().any(|r| r == v.name()) {
            return Err(cx.err(
                &with(&vat, &[tag::enum_value::NAME]),
                format!("enum value name '{}' is reserved", v.name()),
            ));
        }
    }
    if alias && !aliased {
        return Err(cx.err(
            &name_at,
            format!(
                "'{}' sets 'allow_alias = true' but no two values share a number",
                e.name()
            ),
        ));
    }
    Ok(())
}

fn field_info(f: &FieldDescriptorProto) -> FieldInfo {
    FieldInfo {
        name: f.name().to_owned(),
        number: f.number(),
        label: f.label(),
        ty: f.r#type(),
        type_name: f.type_name().trim_start_matches('.').to_owned(),
        extendee: f.extendee().trim_start_matches('.').to_owned(),
    }
}

// --------------------------------------------------------------- options

/// The options messages: where their uninterpreted options are.
trait OptionsMessage: prost::Message + Sized {
    fn uninterpreted(&mut self) -> &mut Vec<UninterpretedOption>;
}

macro_rules! options_message {
    ($($t:ty),*) => {
        $(impl OptionsMessage for $t {
            fn uninterpreted(&mut self) -> &mut Vec<UninterpretedOption> {
                &mut self.uninterpreted_option
            }
        })*
    };
}

options_message!(
    FileOptions,
    MessageOptions,
    FieldOptions,
    OneofOptions,
    EnumOptions,
    EnumValueOptions,
    ServiceOptions,
    MethodOptions,
    ExtensionRangeOptions
);

struct Opts<'a, 'b> {
    cx: &'a Ctx<'b>,
    linker: &'a Linker,
}

/// Protobuf wire types.
const VARINT: u32 = 0;
const FIXED64: u32 = 1;
const LEN: u32 = 2;
const GROUP_START: u32 = 3;
const GROUP_END: u32 = 4;
const FIXED32: u32 = 5;

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_key(out: &mut Vec<u8>, number: i32, wire: u32) {
    put_varint(out, (u64::from(number as u32) << 3) | u64::from(wire));
}

/// `body` as field `f`: length-delimited, or between group markers.
fn put_message(out: &mut Vec<u8>, f: &FieldInfo, body: &[u8]) {
    if f.ty == Type::Group {
        put_key(out, f.number, GROUP_START);
        out.extend_from_slice(body);
        put_key(out, f.number, GROUP_END);
    } else {
        put_key(out, f.number, LEN);
        put_varint(out, body.len() as u64);
        out.extend_from_slice(body);
    }
}

/// A scalar value, checked against its field's type.
enum Scalar {
    Int(i128),
    Float(f64),
    Bool(bool),
    Bytes(Vec<u8>),
}

fn put_scalar(out: &mut Vec<u8>, f: &FieldInfo, v: Scalar) {
    match (f.ty, v) {
        (Type::Double, Scalar::Float(x)) => {
            put_key(out, f.number, FIXED64);
            out.extend_from_slice(&x.to_le_bytes());
        }
        (Type::Float, Scalar::Float(x)) => {
            put_key(out, f.number, FIXED32);
            out.extend_from_slice(&(x as f32).to_le_bytes());
        }
        (Type::Fixed64 | Type::Sfixed64, Scalar::Int(n)) => {
            put_key(out, f.number, FIXED64);
            out.extend_from_slice(&(n as u64).to_le_bytes());
        }
        (Type::Fixed32 | Type::Sfixed32, Scalar::Int(n)) => {
            put_key(out, f.number, FIXED32);
            out.extend_from_slice(&(n as u32).to_le_bytes());
        }
        (Type::Sint32, Scalar::Int(n)) => {
            put_key(out, f.number, VARINT);
            let n = n as i32;
            put_varint(out, u64::from(((n << 1) ^ (n >> 31)) as u32));
        }
        (Type::Sint64, Scalar::Int(n)) => {
            put_key(out, f.number, VARINT);
            let n = n as i64;
            put_varint(out, ((n << 1) ^ (n >> 63)) as u64);
        }
        (Type::Bool, Scalar::Bool(b)) => {
            put_key(out, f.number, VARINT);
            put_varint(out, u64::from(b));
        }
        (Type::String | Type::Bytes, Scalar::Bytes(b)) => {
            put_key(out, f.number, LEN);
            put_varint(out, b.len() as u64);
            out.extend_from_slice(&b);
        }
        (Type::Uint32 | Type::Uint64, Scalar::Int(n)) => {
            put_key(out, f.number, VARINT);
            put_varint(out, n as u64);
        }
        (_, Scalar::Int(n)) => {
            // int32, int64 and enums: negatives as 64-bit two's complement.
            put_key(out, f.number, VARINT);
            put_varint(out, n as i64 as u64);
        }
        _ => unreachable!("scalars are checked against their field's type"),
    }
}

/// The range of an integer field type, and its name for messages.
fn int_range(ty: Type) -> Option<(i128, i128, &'static str)> {
    Some(match ty {
        Type::Int32 | Type::Sint32 | Type::Sfixed32 => (i32::MIN.into(), i32::MAX.into(), "int32"),
        Type::Int64 | Type::Sint64 | Type::Sfixed64 => (i64::MIN.into(), i64::MAX.into(), "int64"),
        Type::Uint32 | Type::Fixed32 => (0, u32::MAX.into(), "uint32"),
        Type::Uint64 | Type::Fixed64 => (0, u64::MAX.into(), "uint64"),
        _ => return None,
    })
}

impl Opts<'_, '_> {
    fn message(&self, scope: &str, m: &mut DescriptorProto, at: &[i32]) -> Result<(), Error> {
        let full = join(scope, m.name());
        self.apply(
            &mut m.options,
            "MessageOptions",
            &full,
            &with(at, &[tag::message::OPTIONS]),
        )?;
        for (i, f) in m.field.iter_mut().enumerate() {
            let fat = with(at, &[tag::message::FIELD, i as i32, tag::field::OPTIONS]);
            let name = join(&full, f.name());
            self.apply(&mut f.options, "FieldOptions", &name, &fat)?;
        }
        for (i, o) in m.oneof_decl.iter_mut().enumerate() {
            let oat = with(
                at,
                &[tag::message::ONEOF_DECL, i as i32, tag::oneof::OPTIONS],
            );
            let name = join(&full, o.name());
            self.apply(&mut o.options, "OneofOptions", &name, &oat)?;
        }
        for (i, r) in m.extension_range.iter_mut().enumerate() {
            let rat = with(
                at,
                &[
                    tag::message::EXTENSION_RANGE,
                    i as i32,
                    tag::message::extension_range::OPTIONS,
                ],
            );
            self.apply(&mut r.options, "ExtensionRangeOptions", &full, &rat)?;
        }
        for (i, f) in m.extension.iter_mut().enumerate() {
            let fat = with(
                at,
                &[tag::message::EXTENSION, i as i32, tag::field::OPTIONS],
            );
            let name = join(&full, f.name());
            self.apply(&mut f.options, "FieldOptions", &name, &fat)?;
        }
        for (i, n) in m.nested_type.iter_mut().enumerate() {
            self.message(&full, n, &with(at, &[tag::message::NESTED_TYPE, i as i32]))?;
        }
        for (i, e) in m.enum_type.iter_mut().enumerate() {
            self.enumeration(&full, e, &with(at, &[tag::message::ENUM_TYPE, i as i32]))?;
        }
        Ok(())
    }

    fn enumeration(
        &self,
        scope: &str,
        e: &mut EnumDescriptorProto,
        at: &[i32],
    ) -> Result<(), Error> {
        let full = join(scope, e.name());
        self.apply(
            &mut e.options,
            "EnumOptions",
            &full,
            &with(at, &[tag::enumeration::OPTIONS]),
        )?;
        for (i, v) in e.value.iter_mut().enumerate() {
            let vat = with(
                at,
                &[tag::enumeration::VALUE, i as i32, tag::enum_value::OPTIONS],
            );
            let name = join(&full, v.name());
            self.apply(&mut v.options, "EnumValueOptions", &name, &vat)?;
        }
        Ok(())
    }

    /// Interprets the uninterpreted options of `opts` (a `ty`, at `at`)
    /// and merges their values in, looking custom options up from
    /// `scope` (the full name of what the options belong to).
    fn apply<T: OptionsMessage>(
        &self,
        opts: &mut Option<T>,
        ty: &str,
        scope: &str,
        at: &[i32],
    ) -> Result<(), Error> {
        let Some(o) = opts else {
            return Ok(());
        };
        let list = std::mem::take(o.uninterpreted());
        if list.is_empty() {
            return Ok(());
        }
        let ty = format!("google.protobuf.{ty}");
        let mut bytes = Vec::new();
        let mut set = HashSet::new();
        for (i, u) in list.iter().enumerate() {
            let path = with(at, &[tag::UNINTERPRETED_OPTION, i as i32]);
            self.option(&ty, scope, u, &path, &mut set, &mut bytes)?;
        }
        o.merge(bytes.as_slice())
            .map_err(|e| self.cx.err(at, format!("the options do not decode: {e}")))
    }

    fn option(
        &self,
        ty: &str,
        scope: &str,
        u: &UninterpretedOption,
        path: &[i32],
        set: &mut HashSet<Vec<i32>>,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let cx = self.cx;
        let shown: Vec<String> = u
            .name
            .iter()
            .map(|p| {
                if p.is_extension {
                    format!("({})", p.name_part)
                } else {
                    p.name_part.clone()
                }
            })
            .collect();
        let shown = shown.join(".");
        if ty == "google.protobuf.MessageOptions"
            && u.name.len() == 1
            && !u.name[0].is_extension
            && u.name[0].name_part == "map_entry"
        {
            return Err(cx.err(
                path,
                "map_entry is not set by hand: write map<KeyType, ValueType>",
            ));
        }
        let mut chain: Vec<FieldInfo> = Vec::with_capacity(u.name.len());
        let mut msg_ty = ty.to_owned();
        for (i, part) in u.name.iter().enumerate() {
            let Some(msg) = self.linker.msg(&msg_ty) else {
                return Err(cx.err(path, format!("the message '{msg_ty}' is not defined")));
            };
            let f = if part.is_extension {
                let (full, found) = self
                    .linker
                    .lookup(cx, scope, &part.name_part, false)
                    .map_err(|e| cx.err(path, e))?;
                let ext = match found {
                    Found::Sym(Kind::Extension) => self.linker.types.exts.get(&full),
                    _ => None,
                };
                let Some(ext) = ext else {
                    return Err(cx.err(path, format!("'{}' is not an extension", part.name_part)));
                };
                if ext.extendee != msg_ty {
                    return Err(cx.err(
                        path,
                        format!("'{full}' extends '{}', not '{msg_ty}'", ext.extendee),
                    ));
                }
                ext.clone()
            } else {
                match msg.fields.iter().find(|f| f.name == part.name_part) {
                    Some(f) => f.clone(),
                    None => {
                        return Err(cx.err(
                            path,
                            format!("'{msg_ty}' has no option named '{}'", part.name_part),
                        ))
                    }
                }
            };
            if i + 1 < u.name.len() {
                if !matches!(f.ty, Type::Message | Type::Group) {
                    return Err(cx.err(
                        path,
                        format!("in option '{shown}', '{}' is not a message", part.name_part),
                    ));
                }
                if f.label == Label::Repeated {
                    return Err(cx.err(
                        path,
                        format!(
                            "in option '{shown}', '{}' is repeated: set it with an aggregate value \
                             ({} = {{ ... }})",
                            part.name_part, part.name_part
                        ),
                    ));
                }
                msg_ty = f.type_name.clone();
            }
            chain.push(f);
        }
        let leaf = chain.last().expect("an option name has at least one part");
        if leaf.label != Label::Repeated {
            let key: Vec<i32> = chain.iter().map(|f| f.number).collect();
            if !set.insert(key) {
                return Err(cx.err(path, format!("the option '{shown}' is set twice")));
            }
        }
        let mut body = Vec::new();
        self.value(leaf, u, &shown, path, &mut body)?;
        for f in chain[..chain.len() - 1].iter().rev() {
            let mut outer = Vec::new();
            put_message(&mut outer, f, &body);
            body = outer;
        }
        out.extend_from_slice(&body);
        Ok(())
    }

    /// The value of an option statement, as field `f`.
    fn value(
        &self,
        f: &FieldInfo,
        u: &UninterpretedOption,
        shown: &str,
        path: &[i32],
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let cx = self.cx;
        let err = |msg: String| Err(cx.err(path, msg));
        let int = u
            .positive_int_value
            .map(i128::from)
            .or(u.negative_int_value.map(i128::from));
        match f.ty {
            Type::Message | Type::Group => {
                if u.aggregate_value.is_none() {
                    return err(format!(
                        "the option '{shown}' is a message: set it with {shown} = {{ ... }}, \
                         or set its fields with {shown}.field = value"
                    ));
                }
                let Some(TextValue::Message(fields, _)) = cx.aggregates.get(path) else {
                    return err(format!("the value of option '{shown}' is missing"));
                };
                let body = self.text_message(&f.type_name, fields)?;
                put_message(out, f, &body);
            }
            Type::Enum => {
                let Some(id) = &u.identifier_value else {
                    return err(format!("the option '{shown}' takes an enum value name"));
                };
                let n = self.enum_value(&f.type_name, id).ok_or_else(|| {
                    cx.err(
                        path,
                        format!("the enum '{}' has no value named '{id}'", f.type_name),
                    )
                })?;
                put_scalar(out, f, Scalar::Int(n.into()));
            }
            Type::Bool => match u.identifier_value.as_deref() {
                Some("true") => put_scalar(out, f, Scalar::Bool(true)),
                Some("false") => put_scalar(out, f, Scalar::Bool(false)),
                _ => return err(format!("the option '{shown}' takes true or false")),
            },
            Type::String => match &u.string_value {
                Some(s) if std::str::from_utf8(s).is_ok() => {
                    put_scalar(out, f, Scalar::Bytes(s.clone()))
                }
                Some(_) => return err(format!("the value of option '{shown}' is not UTF-8")),
                None => return err(format!("the option '{shown}' takes a string")),
            },
            Type::Bytes => match &u.string_value {
                Some(s) => put_scalar(out, f, Scalar::Bytes(s.clone())),
                None => return err(format!("the option '{shown}' takes a string")),
            },
            Type::Double | Type::Float => {
                let x = match (u.double_value, int, u.identifier_value.as_deref()) {
                    (Some(x), _, _) => x,
                    (_, Some(n), _) => n as f64,
                    (_, _, Some("inf")) => f64::INFINITY,
                    (_, _, Some("-inf")) => f64::NEG_INFINITY,
                    (_, _, Some("nan" | "-nan")) => f64::NAN,
                    _ => return err(format!("the option '{shown}' takes a number")),
                };
                put_scalar(out, f, Scalar::Float(x));
            }
            ty => {
                let (lo, hi, name) = int_range(ty).expect("the other types are integers");
                match int {
                    Some(n) if (lo..=hi).contains(&n) => put_scalar(out, f, Scalar::Int(n)),
                    Some(_) => {
                        return err(format!(
                            "the value of {name} option '{shown}' is out of range"
                        ))
                    }
                    None => return err(format!("the {name} option '{shown}' takes an integer")),
                }
            }
        }
        Ok(())
    }

    fn enum_value(&self, enum_ty: &str, name: &str) -> Option<i32> {
        let info = self.linker.enumeration(enum_ty)?;
        info.values.iter().find(|(v, _)| v == name).map(|(_, n)| *n)
    }

    /// A text-format message of type `ty`, encoded.
    fn text_message(&self, ty: &str, fields: &[TextField]) -> Result<Vec<u8>, Error> {
        let cx = self.cx;
        let Some(msg) = self.linker.msg(ty) else {
            return Err(cx.err_at(
                fields.first().map(|f| f.pos).unwrap_or_default(),
                format!("the message '{ty}' is not defined"),
            ));
        };
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for tf in fields {
            let f = match &tf.name {
                TextName::Field(n) => {
                    let mut f = msg.fields.iter().find(|f| &f.name == n);
                    if f.is_none() {
                        let lower = n.to_ascii_lowercase();
                        f = msg
                            .fields
                            .iter()
                            .find(|f| f.name == lower && f.ty == Type::Group);
                    }
                    let f = f.filter(|f| {
                        f.ty != Type::Group
                            || self.linker.msg(&f.type_name).is_some_and(|g| &g.name == n)
                    });
                    match f {
                        Some(f) => f.clone(),
                        None => {
                            return Err(cx.err_at(
                                tf.pos,
                                format!("the message '{ty}' has no field named '{n}'"),
                            ))
                        }
                    }
                }
                TextName::Extension(n) => {
                    let mut hidden = None;
                    let full = n.trim_start_matches('.');
                    let ext = match self.linker.find(cx.fi, full, &mut hidden) {
                        Some(Found::Sym(Kind::Extension)) => self.linker.types.exts.get(full),
                        _ => None,
                    };
                    match ext {
                        Some(e) if e.extendee == ty => e.clone(),
                        Some(_) => {
                            return Err(cx.err_at(
                                tf.pos,
                                format!("the extension '{full}' does not extend '{ty}'"),
                            ))
                        }
                        None => {
                            return Err(cx.err_at(
                                tf.pos,
                                format!("'{full}' is not an extension this file can see"),
                            ))
                        }
                    }
                }
                TextName::AnyUrl(url) => {
                    if ty != "google.protobuf.Any" {
                        return Err(cx.err_at(
                            tf.pos,
                            format!("a type URL can only be given in a google.protobuf.Any, not in '{ty}'"),
                        ));
                    }
                    let inner = url.rsplit('/').next().unwrap_or_default();
                    let TextValue::Message(body, _) = &tf.value else {
                        return Err(cx.err_at(tf.pos, "the value of an Any is a message"));
                    };
                    if !seen.insert(1) {
                        return Err(cx.err_at(tf.pos, "an Any holds one value"));
                    }
                    let bytes = self.text_message(inner, body)?;
                    let url_field = FieldInfo {
                        name: "type_url".into(),
                        number: 1,
                        label: Label::Optional,
                        ty: Type::String,
                        type_name: String::new(),
                        extendee: String::new(),
                    };
                    put_scalar(&mut out, &url_field, Scalar::Bytes(url.as_bytes().to_vec()));
                    let value_field = FieldInfo {
                        name: "value".into(),
                        number: 2,
                        ty: Type::Bytes,
                        ..url_field
                    };
                    put_scalar(&mut out, &value_field, Scalar::Bytes(bytes));
                    continue;
                }
            };
            if f.label != Label::Repeated && !seen.insert(f.number) {
                return Err(cx.err_at(tf.pos, format!("the field '{}' is set twice", f.name)));
            }
            match &tf.value {
                TextValue::List(items, pos) => {
                    if f.label != Label::Repeated {
                        return Err(cx.err_at(
                            *pos,
                            format!("the field '{}' is not repeated: it takes one value", f.name),
                        ));
                    }
                    for item in items {
                        self.text_value(&f, item, &mut out)?;
                    }
                }
                v => self.text_value(&f, v, &mut out)?,
            }
        }
        Ok(out)
    }

    fn text_value(&self, f: &FieldInfo, v: &TextValue, out: &mut Vec<u8>) -> Result<(), Error> {
        let cx = self.cx;
        let pos = v.pos();
        let bad = |what: &str| Err(cx.err_at(pos, format!("the field '{}' takes {what}", f.name)));
        match (f.ty, v) {
            (Type::Message | Type::Group, TextValue::Message(fields, _)) => {
                let body = self.text_message(&f.type_name, fields)?;
                put_message(out, f, &body);
            }
            (Type::Message | Type::Group, _) => return bad("a message"),
            (_, TextValue::Message(..) | TextValue::List(..)) => return bad("a single value"),
            (Type::Enum, TextValue::Ident(false, id, _)) => match self.enum_value(&f.type_name, id)
            {
                Some(n) => put_scalar(out, f, Scalar::Int(n.into())),
                None => {
                    return Err(cx.err_at(
                        pos,
                        format!("the enum '{}' has no value named '{id}'", f.type_name),
                    ))
                }
            },
            (Type::Enum, TextValue::Int(neg, Some(n), _)) => {
                let n = if *neg {
                    -i128::from(*n)
                } else {
                    i128::from(*n)
                };
                if !(i128::from(i32::MIN)..=i128::from(i32::MAX)).contains(&n) {
                    return bad("an enum value");
                }
                put_scalar(out, f, Scalar::Int(n));
            }
            (Type::Enum, _) => return bad("an enum value"),
            (Type::Bool, TextValue::Ident(false, id, _)) => match id.as_str() {
                "true" | "True" | "t" => put_scalar(out, f, Scalar::Bool(true)),
                "false" | "False" | "f" => put_scalar(out, f, Scalar::Bool(false)),
                _ => return bad("true or false"),
            },
            (Type::Bool, TextValue::Int(false, Some(n @ (0 | 1)), _)) => {
                put_scalar(out, f, Scalar::Bool(*n == 1))
            }
            (Type::Bool, _) => return bad("true or false"),
            (Type::String, TextValue::Str(s, _)) => {
                if std::str::from_utf8(s).is_err() {
                    return bad("UTF-8 text");
                }
                put_scalar(out, f, Scalar::Bytes(s.clone()));
            }
            (Type::Bytes, TextValue::Str(s, _)) => put_scalar(out, f, Scalar::Bytes(s.clone())),
            (Type::String | Type::Bytes, _) => return bad("a string"),
            (Type::Double | Type::Float, v) => {
                let x = match v {
                    TextValue::Float(x, _) => *x,
                    TextValue::Int(neg, Some(n), _) => {
                        let x = *n as f64;
                        if *neg {
                            -x
                        } else {
                            x
                        }
                    }
                    TextValue::Ident(neg, id, _) => {
                        let x = match id.to_ascii_lowercase().as_str() {
                            "inf" | "infinity" => f64::INFINITY,
                            "nan" => f64::NAN,
                            _ => return bad("a number"),
                        };
                        if *neg {
                            -x
                        } else {
                            x
                        }
                    }
                    _ => return bad("a number"),
                };
                put_scalar(out, f, Scalar::Float(x));
            }
            (ty, TextValue::Int(neg, Some(n), _)) => {
                let (lo, hi, name) = int_range(ty).expect("the other types are integers");
                let n = if *neg {
                    -i128::from(*n)
                } else {
                    i128::from(*n)
                };
                if !(lo..=hi).contains(&n) {
                    return Err(cx.err_at(pos, format!("the value is out of range for {name}")));
                }
                put_scalar(out, f, Scalar::Int(n));
            }
            _ => return bad("an integer"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::json_name;

    #[test]
    fn json_names_are_camel_case() {
        assert_eq!(json_name("foo_bar_baz"), "fooBarBaz");
        assert_eq!(json_name("_foo"), "Foo");
        assert_eq!(json_name("foo__bar"), "fooBar");
        assert_eq!(json_name("foo_"), "foo");
        assert_eq!(json_name("Foo3_bar"), "Foo3Bar");
    }
}

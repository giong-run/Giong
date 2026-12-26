//! Resources: what a client can read by its URI.

use std::time::Duration;

use giong_json::{json, Map, Value};

use crate::text::base64;
use crate::tool::{invalid, names, texts_only};

/// Something clients can read by its URI, such as a file or a report.
///
/// ```
/// use std::time::Duration;
/// use giong_mcp_server::Resource;
///
/// let resource = Resource::new("shop://catalog", "catalog")
///     .description("Everything on sale")
///     .mime("application/json")
///     .cache_public(Duration::from_secs(60));
/// # let _ = resource;
/// ```
#[must_use = "a Resource does nothing until Mcp::resource gets it"]
pub struct Resource {
    pub(crate) uri: String,
    about: About,
}

/// Many resources of one kind, whose URIs have a part that varies.
///
/// `{name}` in the pattern stands for one segment, a text without `/`;
/// `{+name}`, which comes last, for the whole rest. Each is an argument of
/// the handler (see [`Mcp::template`](crate::Mcp::template)).
///
/// ```
/// use giong_mcp_server::Template;
///
/// let template = Template::new("shop://orders/{id}", "order")
///     .description("One order")
///     .mime("application/json");
/// # let _ = template;
/// ```
///
/// A variable ends where the text that follows it in the pattern is first
/// found; the last one takes all up to the text the pattern ends with. Its
/// value is percent-decoded, and is never empty. A URI that would lead out of
/// a directory names nothing: one with a `.` or `..` segment, a NUL, an
/// encoded `/` in a `{name}`, or a value that is an absolute path. On Windows
/// also one with a `:`, with a `\` in a `{name}`, with a segment that ends in
/// `.` or a space, or with the name of a device (`nul.txt`) or a short name
/// (`SECRE~1.TXT`), which open something else there.
#[must_use = "a Template does nothing until Mcp::template gets it"]
pub struct Template {
    pub(crate) uri: String,
    pub(crate) pattern: Pattern,
    about: About,
}

struct About {
    name: String,
    description: Option<String>,
    mime: Option<String>,
    cache: Cache,
}

/// How long, and by whom, an answer may be kept.
#[derive(Clone, Copy)]
pub(crate) struct Cache {
    ttl: Duration,
    public: bool,
}

impl Cache {
    /// Adds what MCP 2026-07-28 has in the result.
    pub(crate) fn mark(self, result: &mut Value) {
        let ttl = u64::try_from(self.ttl.as_millis()).unwrap_or(u64::MAX);
        // What a client in JavaScript reads exactly.
        result["ttlMs"] = ttl.min((1 << 53) - 1).into();
        result["cacheScope"] = if self.public { "public" } else { "private" }.into();
    }
}

impl About {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            description: None,
            mime: None,
            cache: Cache {
                ttl: Duration::ZERO,
                public: false,
            },
        }
    }

    fn listed(&self, key: &str, uri: &str) -> Value {
        let mut listed = json!({ "name": self.name.as_str() });
        listed[key] = uri.into();
        if let Some(text) = &self.description {
            listed["description"] = text.as_str().into();
        }
        if let Some(mime) = &self.mime {
            listed["mimeType"] = mime.as_str().into();
        }
        listed
    }
}

/// What the server keeps of either.
pub(crate) struct Declared {
    /// Its entry in the list.
    pub(crate) listed: Value,
    pub(crate) mime: Option<String>,
    pub(crate) cache: Cache,
}

macro_rules! about {
    () => {
        /// What it holds, for the model that decides whether to read it.
        pub fn description(mut self, text: &str) -> Self {
            self.about.description = Some(text.to_owned());
            self
        }

        /// The media type of its contents, such as `text/markdown`, unless
        /// [`Contents::mime`] says another.
        pub fn mime(mut self, mime: &str) -> Self {
            self.about.mime = Some(mime.to_owned());
            self
        }

        /// Lets clients and proxies between keep what they read for `time`,
        /// and give it to anyone. Without this nothing is kept.
        ///
        /// Not for a resource that depends on who reads it.
        pub fn cache_public(mut self, time: Duration) -> Self {
            self.about.cache = Cache {
                ttl: time,
                public: true,
            };
            self
        }

        /// Lets the client that read it keep it for `time`, for the same
        /// caller only.
        pub fn cache_private(mut self, time: Duration) -> Self {
            self.about.cache = Cache {
                ttl: time,
                public: false,
            };
            self
        }
    };
}

/// Whether `uri` begins with a scheme and holds nothing a URI cannot.
fn is_uri(uri: &str) -> bool {
    let scheme = uri.split_once(':').map_or("", |(scheme, _)| scheme);
    scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
        && uri.bytes().all(|b| b.is_ascii_graphic())
}

impl Resource {
    /// The resource at `uri`, called `name`.
    ///
    /// The scheme is yours to choose: `shop://catalog`, `file:///notes.md`.
    ///
    /// # Panics
    ///
    /// With `GIONG-E4500` if `uri` has no scheme, or a character that must be
    /// percent-encoded.
    #[track_caller]
    pub fn new(uri: &str, name: &str) -> Self {
        if !is_uri(uri) || uri.contains(['{', '}']) {
            invalid(
                format!("{uri:?} is not the URI of a resource"),
                "write a scheme and what follows it, such as \"shop://catalog\"; for a part \
                 that varies use Template.",
            );
        }
        Self {
            uri: uri.to_owned(),
            about: About::new(name),
        }
    }

    about!();

    pub(crate) fn declare(self) -> Declared {
        Declared {
            listed: self.about.listed("uri", &self.uri),
            mime: self.about.mime,
            cache: self.about.cache,
        }
    }
}

impl Template {
    /// The resources whose URIs fit `uri`, called `name`.
    ///
    /// # Panics
    ///
    /// With `GIONG-E4500` if `uri` is not a pattern as described above.
    #[track_caller]
    pub fn new(uri: &str, name: &str) -> Self {
        let pattern = match Pattern::parse(uri) {
            Ok(pattern) if is_uri(uri) => pattern,
            Ok(_) => refuse_pattern(uri, "it does not begin with a scheme"),
            Err(why) => refuse_pattern(uri, why),
        };
        Self {
            uri: uri.to_owned(),
            pattern,
            about: About::new(name),
        }
    }

    about!();

    /// What is kept, once the pattern's variables are the fields of
    /// `schema`.
    #[track_caller]
    pub(crate) fn declare(self, schema: &Value) -> Declared {
        let whose = format!("the template {}", self.uri);
        texts_only(&whose, schema);
        let fields: Vec<&str> = schema["properties"]
            .as_object()
            .into_iter()
            .flat_map(Map::keys)
            .map(String::as_str)
            .collect();
        let variables: Vec<&str> = self.pattern.variables().collect();
        if let Some(unread) = variables.iter().find(|v| !fields.contains(v)) {
            invalid(
                format!("{whose} has {{{unread}}}, which its handler does not read"),
                "give the handler's argument type a field of that name.",
            );
        }
        let needed = names(&schema["required"]);
        if let Some(missing) = needed.iter().find(|f| !variables.contains(f)) {
            invalid(
                format!("{whose} has no {{{missing}}}, which its handler needs"),
                "put it in the URI, or take the field out of the argument type.",
            );
        }
        Declared {
            listed: self.about.listed("uriTemplate", &self.uri),
            mime: self.about.mime,
            cache: self.about.cache,
        }
    }
}

#[track_caller]
fn refuse_pattern(uri: &str, why: &str) -> ! {
    invalid(
        format!("{uri:?} is not a pattern of URIs: {why}"),
        "write a scheme and {name} for each part that varies, such as \"shop://orders/{id}\", \
         or {+name} at the end for a whole path.",
    )
}

/// A URI with variables.
#[derive(Clone, Debug)]
pub(crate) struct Pattern {
    /// What stands before the first variable.
    start: String,
    variables: Vec<Variable>,
}

#[derive(Clone, Debug)]
struct Variable {
    name: String,
    /// It takes `/` too.
    path: bool,
    /// What stands between it and the next one, or the end.
    then: String,
}

impl Pattern {
    fn parse(text: &str) -> Result<Self, &'static str> {
        let mut pieces = text.split('{');
        let start = pieces.next().unwrap_or("").to_owned();
        let mut variables: Vec<Variable> = Vec::new();
        for piece in pieces {
            let (name, then) = piece.split_once('}').ok_or("a { without its }")?;
            let (path, name) = match name.strip_prefix('+') {
                Some(name) => (true, name),
                None => (false, name),
            };
            let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
            if name.is_empty() || !name.bytes().all(allowed) {
                return Err("a variable's name has letters, digits and _ only");
            }
            if let Some(last) = variables.last() {
                if last.path {
                    return Err("nothing varies after {+name}");
                }
                if last.then.is_empty() {
                    return Err("two variables need something between them");
                }
            }
            if variables.iter().any(|v| v.name == name) {
                return Err("a variable is there twice");
            }
            variables.push(Variable {
                name: name.to_owned(),
                path,
                then: then.to_owned(),
            });
        }
        let texts = variables.iter().map(|v| &v.then).chain([&start]);
        if texts.into_iter().any(|t| t.contains('}')) {
            return Err("a } without its {");
        }
        if variables.is_empty() {
            return Err("nothing in it varies; use Resource");
        }
        Ok(Self { start, variables })
    }

    fn variables(&self) -> impl Iterator<Item = &str> {
        self.variables.iter().map(|v| v.name.as_str())
    }

    /// The variables' values, as texts, if `uri` fits.
    pub(crate) fn read(&self, uri: &str) -> Option<Map> {
        let mut rest = uri.strip_prefix(self.start.as_str())?;
        let mut values = Map::new();
        for (i, variable) in self.variables.iter().enumerate() {
            let raw = if i + 1 == self.variables.len() {
                rest.strip_suffix(variable.then.as_str())?
            } else {
                rest.split_once(variable.then.as_str())?.0
            };
            rest = &rest[raw.len() + variable.then.len()..];
            values.insert(variable.name.as_str(), variable.decode(raw)?.into());
        }
        Some(values)
    }
}

impl Variable {
    /// The value, unless it is one that could lead a handler out of the
    /// directory it reads from.
    fn decode(&self, raw: &str) -> Option<String> {
        if !self.path && raw.contains('/') {
            return None;
        }
        let value = percent_decode(raw)?;
        let bad = value.is_empty()
            || (!self.path && value.contains('/'))
            || leads_out(&value, self.path, cfg!(windows));
        (!bad).then_some(value)
    }
}

/// Whether a handler that joins `value` to a directory could open something
/// else than a file in there. `windows` is what the build is for; the tests
/// try both everywhere.
fn leads_out(value: &str, path: bool, windows: bool) -> bool {
    // As giong-web does: there `:` names a drive or a file's stream.
    let other_file = |segment: &str| {
        segment.ends_with(['.', ' ']) || names_a_device(segment) || looks_short(segment)
    };
    value.contains('\0')
        || value.starts_with('/')
        || (windows && (value.contains(':') || value.starts_with('\\')))
        || (windows && !path && value.contains('\\'))
        || value
            .split(['/', '\\'])
            .any(|s| s == "." || s == ".." || (windows && other_file(s)))
}

/// Whether Windows opens this name as a device, such as `nul.txt`.
fn names_a_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ');
    let is = |device: &str| stem.eq_ignore_ascii_case(device);
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .into_iter()
        .any(is)
    {
        return true;
    }
    stem.split_at_checked(3).is_some_and(|(port, digit)| {
        ["COM", "LPT"]
            .into_iter()
            .any(|p| port.eq_ignore_ascii_case(p))
            && digit.chars().count() == 1
            && digit.contains(|c: char| c.is_ascii_digit() || "\u{b9}\u{b2}\u{b3}".contains(c))
    })
}

/// Whether Windows may take this name for the short one of another file:
/// `SECRE~1.TXT` for `secret-keys.txt`.
fn looks_short(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    let mut pairs = stem.as_bytes().windows(2);
    pairs.any(|w| w[0] == b'~' && w[1].is_ascii_digit())
}

fn percent_decode(text: &str) -> Option<String> {
    let mut bytes = text.bytes();
    let mut out = Vec::with_capacity(text.len());
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let mut digit = || char::from(bytes.next()?).to_digit(16);
                (digit()? << 4 | digit()?) as u8
            }
            b => b,
        });
    }
    String::from_utf8(out).ok()
}

/// What a resource holds: text or bytes.
///
/// ```
/// use giong_mcp_server::Contents;
///
/// let readme = Contents::text("# Hello").mime("text/markdown");
/// let logo = Contents::bytes(b"\x89PNG...").mime("image/png");
/// # let _ = (readme, logo);
/// ```
#[derive(Clone, Debug)]
pub struct Contents {
    key: &'static str,
    value: String,
    mime: Option<String>,
}

impl Contents {
    /// Text.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            key: "text",
            value: text.into(),
            mime: None,
        }
    }

    /// Bytes, sent in base64.
    pub fn bytes(bytes: &[u8]) -> Self {
        Self {
            key: "blob",
            value: base64(bytes),
            mime: None,
        }
    }

    /// Their media type, instead of the resource's.
    pub fn mime(mut self, mime: &str) -> Self {
        self.mime = Some(mime.to_owned());
        self
    }

    /// As MCP has them, for the resource at `uri` of type `mime`.
    pub(crate) fn at(self, uri: &str, mime: Option<&str>) -> Value {
        let mut contents = json!({ "uri": uri });
        if let Some(mime) = self.mime.as_deref().or(mime) {
            contents["mimeType"] = mime.into();
        }
        contents[self.key] = self.value.into();
        contents
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_pattern_fits() {
        for (pattern, uri, expected) in [
            ("a://{id}", "a://7", Some(json!({ "id": "7" }))),
            (
                "a://{id}",
                "a://H%C3%A0%20N%E1%BB%99i",
                Some(json!({ "id": "Hà Nội" })),
            ),
            ("a://{id}/x", "a://7/x", Some(json!({ "id": "7" }))),
            (
                "a://{x}-{y}",
                "a://1-2-3",
                Some(json!({ "x": "1", "y": "2-3" })),
            ),
            (
                "a://{x}/{y}.md",
                "a://b/c.md.md",
                Some(json!({ "x": "b", "y": "c.md" })),
            ),
            (
                "a://f/{+path}",
                "a://f/b/c.txt",
                Some(json!({ "path": "b/c.txt" })),
            ),
            (
                "a://{x}/{+path}.md",
                "a://1/2/3.md",
                Some(json!({ "x": "1", "path": "2/3" })),
            ),
            ("a://{id}", "a://", None),
            ("a://{id}", "b://7", None),
            ("a://{id}", "a://7/8", None),
            ("a://{id}/x", "a://7/y", None),
            ("a://{id}/x", "a://7", None),
            ("a://{x}-{y}", "a://1", None),
            // Out of the directory.
            ("a://{id}", "a://..", None),
            ("a://{id}", "a://%2e%2E", None),
            ("a://{id}", "a://a%2fb", None),
            ("a://{id}", "a://..%5c..%5cb", None),
            ("a://f/{+path}", "a://f/../b", None),
            ("a://f/{+path}", "a://f/b/%2e./c", None),
            ("a://f/{+path}", "a://f//etc/passwd", None),
            ("a://f/{+path}", "a://f/%2fetc/passwd", None),
            ("a://f/{+path}", "a://f/a%00.txt", None),
            (
                "a://f/{+path}",
                "a://f/C:/x",
                (!cfg!(windows)).then(|| json!({ "path": "C:/x" })),
            ),
            // No text.
            ("a://{id}", "a://%", None),
            ("a://{id}", "a://%4", None),
            ("a://{id}", "a://%+4", None),
            ("a://{id}", "a://%ff", None),
        ] {
            let read = Pattern::parse(pattern).unwrap().read(uri);
            assert_eq!(read.map(Value::Object), expected, "{pattern} {uri}");
        }
    }

    #[test]
    fn names_that_open_something_else_on_windows() {
        for (value, path) in [
            ("b/.. ", true),
            ("b/. /c", true),
            (".env.", false),
            ("a.txt ", false),
            ("C:x", false),
            ("a.txt::$DATA", true),
            ("\\\\server\\x", true),
            ("a\\b", false),
            ("b/con", true),
            ("nul.txt", false),
            ("COM1", false),
            ("lpt\u{b2}.log", false),
            ("SECRE~1.TXT", false),
        ] {
            assert!(leads_out(value, path, true), "{value}");
            assert!(!leads_out(value, path, false), "{value}");
        }
        for (value, path) in [
            ("a b/c.txt", true),
            ("a\\b", true),
            ("console", false),
            ("com10", false),
            ("com", false),
            ("a~b", false),
            ("Hà Nội", false),
        ] {
            assert!(!leads_out(value, path, true), "{value}");
        }
    }

    #[test]
    fn what_is_no_pattern() {
        for pattern in [
            "a://b",
            "a://{",
            "a://{x",
            "a://x}",
            "a://{x}}",
            "a://{}",
            "a://{x}{y}",
            "a://{x}/{x}",
            "a://{+x}/{y}",
            "a://{?x}",
            "a://{x,y}",
            "a://{x*}",
        ] {
            assert!(Pattern::parse(pattern).is_err(), "{pattern}");
        }
    }
}

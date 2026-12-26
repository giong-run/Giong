//! What a tool is called, what it takes, and what it answers.

use giong::error::Code;
use giong_json::{json, Map, Value};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::schema::{self, Direction};
use crate::text::base64;
use crate::{de, Contents, Error};

/// What a model reads about a tool before it calls it: its name, what it is
/// for, and what its arguments mean.
///
/// The names and types of the arguments, and which of them must be there,
/// come from the handler's argument type (see [`Mcp::tool`](crate::Mcp::tool)).
/// Doc comments do not: serde does not pass them on. Say what an argument
/// means with [`arg`](Self::arg).
///
/// ```
/// use giong_mcp_server::Tool;
///
/// let tool = Tool::new("forecast", "The highest temperature of the coming days in a city")
///     .arg("city", "City name, such as Hanoi")
///     .arg("days", "How many days, 1 if left out")
///     .read_only();
/// # let _ = tool;
/// ```
#[must_use = "a Tool does nothing until Mcp::tool gets it"]
pub struct Tool {
    pub(crate) name: String,
    title: Option<String>,
    description: String,
    args: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    hints: Map,
    given: Option<Value>,
    given_output: Option<Value>,
    returns: Option<Returns>,
}

/// What the tool said its answers are.
pub(crate) struct Returns {
    schema: Value,
    pub(crate) check: fn(&Value) -> Result<(), de::Error>,
}

/// An argument that clients repeat in the header `Mcp-Param-{name}`.
#[derive(Debug)]
pub(crate) struct ArgHeader {
    /// The whole header name.
    pub(crate) header: String,
    /// The fields that lead to the argument.
    pub(crate) path: Vec<String>,
}

/// A tool as the server keeps it.
pub(crate) struct Declared {
    pub(crate) name: String,
    /// Its entry in `tools/list`.
    pub(crate) listed: Value,
    pub(crate) headers: Vec<ArgHeader>,
    pub(crate) returns: Option<Returns>,
}

/// Panics with `GIONG-E4500` at the line that declared it.
#[track_caller]
pub(crate) fn invalid(what: impl Into<String>, fix: &'static str) -> ! {
    let error = giong::error::Error::new(Code::McpServerInvalid, what.into(), fix);
    panic!("{error}");
}

impl Tool {
    /// A tool called `name`, described to the model by `description`: what
    /// it does, and when to call it.
    ///
    /// # Panics
    ///
    /// With `GIONG-E4500` if the name is not 1 to 128 of `A-Z a-z 0-9 _ - .`.
    #[track_caller]
    pub fn new(name: &str, description: &str) -> Self {
        check_name("tool", name);
        Self {
            name: name.to_owned(),
            title: None,
            description: description.to_owned(),
            args: Vec::new(),
            headers: Vec::new(),
            hints: Map::new(),
            given: None,
            given_output: None,
            returns: None,
        }
    }

    /// A name for people, for clients that show one.
    pub fn title(mut self, title: &str) -> Self {
        self.title = Some(title.to_owned());
        self
    }

    /// Says what an argument means. `a.b` is the field `b` of the argument
    /// `a`, or of the things in the list `a`.
    ///
    /// A name the handler's argument type does not have is refused when the
    /// tool is added to the server.
    pub fn arg(mut self, name: &str, meaning: &str) -> Self {
        self.args.push((name.to_owned(), meaning.to_owned()));
        self
    }

    /// Has clients of MCP 2026-07-28 repeat an argument in the HTTP header
    /// `Mcp-Param-{header}`, so that a proxy can route on it without reading
    /// the body. A request whose header and body disagree is refused.
    ///
    /// For a string, an integer or a boolean, by the field names alone
    /// (`a.b`, and nothing inside a list). The header may be logged on its
    /// way: do not use it for secrets.
    pub fn arg_header(mut self, name: &str, header: &str) -> Self {
        self.headers.push((name.to_owned(), header.to_owned()));
        self
    }

    /// Declares that the tool answers with [`Output::json`] of a `T`, and
    /// tells clients what a `T` looks like.
    ///
    /// `T` is a struct with named fields. An answer that is not a `T` does
    /// not reach the client: the call fails with `GIONG-E4503`.
    pub fn returns<T: DeserializeOwned>(mut self) -> Self {
        self.returns = Some(Returns {
            schema: schema::of::<T>(Direction::Output),
            check: |value| de::from_value::<T>(value).map(drop),
        });
        self
    }

    /// The JSON Schema of the arguments, in place of the one made from the
    /// handler's argument type: for what serde does not tell (an enum with
    /// `#[serde(tag = ...)]`, `#[serde(flatten)]`), or for limits a type
    /// does not have (`maximum`, `pattern`).
    ///
    /// The schema tells clients and models what to send. What arrives is
    /// checked by reading it into the argument type, not against the schema:
    /// a handler whose limits are only in the schema checks them itself.
    pub fn input_schema(mut self, schema: Value) -> Self {
        self.given = Some(schema);
        self
    }

    /// The JSON Schema of the answers, in place of the one made from the type
    /// given to [`returns`](Self::returns): for what a type does not tell (a
    /// `description`, a `minimum`), or for answers that have no type.
    ///
    /// The tool answers with [`Output::json`] of an object. That is checked
    /// (`GIONG-E4503`), and so is the type given to `returns`, if there is
    /// one; whether the answer fits the schema is not.
    pub fn output_schema(mut self, schema: Value) -> Self {
        self.given_output = Some(schema);
        self
    }

    /// The tool changes nothing: clients may call it without asking the
    /// user.
    pub fn read_only(self) -> Self {
        self.hint("readOnlyHint", true)
    }

    /// Whether the tool may delete or overwrite something, which clients
    /// assume of a tool that is not [`read_only`](Self::read_only).
    pub fn destructive(self, destructive: bool) -> Self {
        self.hint("destructiveHint", destructive)
    }

    /// Calling the tool twice with the same arguments does what calling it
    /// once does: clients may call again when an answer is lost.
    pub fn idempotent(self) -> Self {
        self.hint("idempotentHint", true)
    }

    /// Whether the tool reaches things outside the service that it does not
    /// know beforehand, such as the web, which clients assume. One that looks
    /// into its own database does not.
    pub fn open_world(self, open: bool) -> Self {
        self.hint("openWorldHint", open)
    }

    fn hint(mut self, name: &str, is: bool) -> Self {
        self.hints.insert(name, is.into());
        self
    }

    /// The tool, with arguments of the type whose schema is `derived`.
    #[track_caller]
    pub(crate) fn declare(self, derived: Value) -> Declared {
        let name = &self.name;
        let by_hand = self.given.is_some();
        let mut schema = match self.given {
            Some(given) => given,
            None if derived["type"] == "null" => {
                json!({ "type": "object", "additionalProperties": false })
            }
            None => derived,
        };
        if schema["type"] != "object"
            || !(by_hand
                || schema
                    .get("additionalProperties")
                    .is_some_and(Value::is_boolean))
        {
            invalid(
                format!("what the tool {name} takes has no names a schema could list"),
                "take a struct with named fields, or () for no arguments; for a type that is \
                 flattened or has a tag inside, write the schema with Tool::input_schema.",
            );
        }
        let whose = format!("the tool {name}");
        describe(&whose, &mut schema, &self.args);
        for (arg, header) in &self.headers {
            match field(&mut schema, arg) {
                Some(at) => at["x-mcp-header"] = header.as_str().into(),
                None => no_such_argument(&whose, arg, &schema),
            }
        }
        let headers = arg_headers(name, &schema);
        for (arg, header) in &self.headers {
            let path: Vec<&str> = arg.split('.').collect();
            if !headers.iter().any(|h| h.path == path) {
                invalid(
                    format!("{arg}, of the tool {name}, cannot be in the header {header}: it is inside a list"),
                    "use an argument reached by field names alone.",
                );
            }
        }
        let mut listed = json!({
            "name": name.as_str(),
            "description": self.description,
            "inputSchema": schema,
        });
        if let Some(title) = self.title {
            listed["title"] = title.into();
        }
        if !self.hints.is_empty() {
            listed["annotations"] = Value::Object(self.hints);
        }
        let mut returns = self.returns;
        if let Some(schema) = self.given_output {
            if schema["type"] != "object" {
                invalid(
                    format!("the output schema of the tool {name} describes no object"),
                    "MCP sends objects: put the value in a field, and say \"type\": \"object\".",
                );
            }
            let check = returns.map_or(an_object as fn(&_) -> _, |r| r.check);
            returns = Some(Returns { schema, check });
        } else if returns
            .as_ref()
            .is_some_and(|r| r.schema["properties"].is_null())
        {
            invalid(
                format!("the tool {name} returns something that is not a struct with named fields"),
                "put the value in a field of a struct.",
            );
        }
        if let Some(returns) = &returns {
            listed["outputSchema"] = returns.schema.clone();
        }
        Declared {
            name: self.name,
            listed,
            headers,
            returns,
        }
    }
}

fn an_object(value: &Value) -> Result<(), de::Error> {
    match value {
        Value::Object(_) => Ok(()),
        _ => Err(serde::de::Error::custom("it is no object")),
    }
}

#[track_caller]
pub(crate) fn check_name(kind: &str, name: &str) {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"_-.".contains(&b);
    if name.is_empty() || name.len() > 128 || !name.bytes().all(allowed) {
        invalid(
            format!("{name:?} is not a {kind} name"),
            "use 1 to 128 of A-Z a-z 0-9 _ - .",
        );
    }
}

/// Writes what each argument means into the schema of `whose` arguments.
#[track_caller]
pub(crate) fn describe(whose: &str, schema: &mut Value, args: &[(String, String)]) {
    for (arg, meaning) in args {
        match field(schema, arg) {
            Some(at) => at["description"] = meaning.as_str().into(),
            None => no_such_argument(whose, arg, schema),
        }
    }
}

/// The texts in a list of them.
pub(crate) fn names(list: &Value) -> Vec<&str> {
    let list = list.as_array().into_iter().flatten();
    list.filter_map(Value::as_str).collect()
}

/// Checks that each argument of `whose`, with this schema, can be read from
/// a text.
#[track_caller]
pub(crate) fn texts_only(whose: &str, schema: &Value) {
    const FIX: &str = "take a struct whose fields are texts, numbers, booleans or enums of \
                       plain names, or () for nothing.";
    if schema["type"] == "null" {
        return;
    }
    let fields = schema["properties"].as_object();
    let Some(fields) = fields.filter(|_| schema["additionalProperties"] == false) else {
        invalid(format!("what {whose} takes has no names"), FIX);
    };
    for (name, field) in fields {
        // One serde says nothing about gets the text.
        let kind = field.get("type").and_then(Value::as_str);
        let text = matches!(kind, Some("string" | "integer" | "number" | "boolean"));
        if !text && field.as_object().is_some_and(|f| !f.is_empty()) {
            let what = format!("{name}, of {whose}, cannot be read from a text");
            invalid(what, FIX);
        }
    }
}

#[track_caller]
fn no_such_argument(whose: &str, arg: &str, schema: &Value) -> ! {
    let known: Vec<&str> = schema["properties"]
        .as_object()
        .into_iter()
        .flat_map(|p| p.keys())
        .map(String::as_str)
        .collect();
    let known = if known.is_empty() {
        "none".to_owned()
    } else {
        known.join(", ")
    };
    invalid(
        format!("{whose} has no argument {arg}; it has {known}"),
        "use the name clients send, after serde's rename.",
    )
}

/// The schema of the argument `path` names, looking into lists.
fn field<'a>(schema: &'a mut Value, path: &str) -> Option<&'a mut Value> {
    let mut at = schema;
    for name in path.split('.') {
        while at.get("items").is_some_and(Value::is_object) {
            at = at.get_mut("items")?;
        }
        at = at.get_mut("properties")?.get_mut(name)?;
    }
    at.is_object().then_some(at)
}

/// Every `x-mcp-header` in the schema, checked against MCP's rules for them.
#[track_caller]
fn arg_headers(tool: &str, schema: &Value) -> Vec<ArgHeader> {
    const FIX: &str = "give each header its own name, of letters, digits, - and _, and use it \
                       for a string, an integer or a boolean.";
    let mut found: Vec<ArgHeader> = Vec::new();
    let mut left: Vec<(Vec<String>, &Value)> = vec![(Vec::new(), schema)];
    while let Some((path, at)) = left.pop() {
        if let Some(header) = at.get("x-mcp-header") {
            let arg = path.join(".");
            let name = header.as_str().unwrap_or("");
            let allowed = |b: u8| b.is_ascii_alphanumeric() || b"-_".contains(&b);
            if name.is_empty() || !name.bytes().all(allowed) {
                invalid(
                    format!("{header} is not a header name ({arg} of the tool {tool})"),
                    FIX,
                );
            }
            let kind = at.get("type").and_then(Value::as_str).unwrap_or("");
            if !["string", "integer", "boolean"].contains(&kind) {
                invalid(
                    format!("{arg}, of the tool {tool}, cannot be in a header: it is no string, integer or boolean"),
                    FIX,
                );
            }
            let header = format!("Mcp-Param-{name}");
            if found.iter().any(|h| h.header.eq_ignore_ascii_case(&header)) {
                invalid(
                    format!("the tool {tool} has the header {name} for two arguments"),
                    FIX,
                );
            }
            found.push(ArgHeader {
                header,
                path: path.clone(),
            });
        }
        let inside = at.get("properties").and_then(Value::as_object);
        for (name, schema) in inside.into_iter().flatten() {
            let mut path = path.clone();
            path.push(name.clone());
            left.push((path, schema));
        }
    }
    found
}

/// What a tool answers with: text, pictures or sound for the model, or a
/// value for programs.
///
/// ```
/// use giong_mcp_server::Output;
///
/// let png: &[u8] = b"...";
/// let chart = Output::text("Sales by month").and(Output::image(png, "image/png"));
/// # let _ = chart;
/// ```
#[derive(Clone, Debug)]
pub struct Output {
    pub(crate) content: Vec<Value>,
    pub(crate) structured: Option<Value>,
}

impl Output {
    fn one(item: Value) -> Self {
        Self {
            content: vec![item],
            structured: None,
        }
    }

    /// Text for the model.
    pub fn text(text: impl Into<String>) -> Self {
        Self::one(json!({ "type": "text", "text": text.into() }))
    }

    /// A value: as it is for programs (`structuredContent`), and as JSON
    /// text for the model.
    ///
    /// Tell clients its fields with [`Tool::returns`] or
    /// [`Tool::output_schema`].
    ///
    /// # Errors
    ///
    /// When the value has no JSON form, such as a float that is NaN
    /// (`GIONG-E4310`).
    pub fn json<T: Serialize + ?Sized>(value: &T) -> Result<Self, Error> {
        let text = giong_json::serde::to_string(value)?;
        let structured = giong_json::parse(&text)?;
        Ok(Self {
            structured: Some(structured),
            ..Self::text(text)
        })
    }

    /// A picture, such as `image/png`.
    pub fn image(bytes: &[u8], mime: &str) -> Self {
        Self::one(json!({ "type": "image", "data": base64(bytes), "mimeType": mime }))
    }

    /// Sound, such as `audio/wav`.
    pub fn audio(bytes: &[u8], mime: &str) -> Self {
        Self::one(json!({ "type": "audio", "data": base64(bytes), "mimeType": mime }))
    }

    /// What a resource holds, whole, for a client that need not read it by
    /// itself: `uri` is the resource's own, whether or not this server has
    /// it.
    pub fn embed(uri: &str, contents: Contents) -> Self {
        Self::one(json!({ "type": "resource", "resource": contents.at(uri, None) }))
    }

    /// The URI of a resource, called `name`, for the client to read if it
    /// wants to.
    pub fn link(uri: &str, name: &str) -> Self {
        Self::one(json!({ "type": "resource_link", "uri": uri, "name": name }))
    }

    /// This, followed by `more`. The value for programs is this one's, or
    /// `more`'s when this has none.
    pub fn and(mut self, more: Output) -> Self {
        self.content.extend(more.content);
        self.structured = self.structured.or(more.structured);
        self
    }
}

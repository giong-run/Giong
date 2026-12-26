//! Prompts: texts a person picks, with blanks filled in.

use giong_json::{json, Value};

use crate::tool::{check_name, describe, names, texts_only};
use crate::Output;

/// What people see of a prompt before they pick it: its name, what it is
/// for, and what its arguments mean.
///
/// Clients show prompts as commands, and ask for the arguments in a form.
/// The arguments come from the handler's argument type (see
/// [`Mcp::prompt`](crate::Mcp::prompt)).
///
/// ```
/// use giong_mcp_server::Prompt;
///
/// let prompt = Prompt::new("review", "Reviews a change")
///     .arg("commit", "The commit to review, the last one if left out");
/// # let _ = prompt;
/// ```
#[must_use = "a Prompt does nothing until Mcp::prompt gets it"]
pub struct Prompt {
    pub(crate) name: String,
    description: String,
    args: Vec<(String, String)>,
}

impl Prompt {
    /// A prompt called `name`, described to people by `description`.
    ///
    /// # Panics
    ///
    /// With `GIONG-E4500` if the name is not 1 to 128 of `A-Z a-z 0-9 _ - .`.
    #[track_caller]
    pub fn new(name: &str, description: &str) -> Self {
        check_name("prompt", name);
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            args: Vec::new(),
        }
    }

    /// Says what an argument means.
    ///
    /// A name the handler's argument type does not have is refused when the
    /// prompt is added to the server.
    pub fn arg(mut self, name: &str, meaning: &str) -> Self {
        self.args.push((name.to_owned(), meaning.to_owned()));
        self
    }

    /// Its entry in `prompts/list`, with arguments of the type whose schema
    /// is `schema`, which gets the descriptions.
    #[track_caller]
    pub(crate) fn declare(&self, schema: &mut Value) -> Value {
        let whose = format!("the prompt {}", self.name);
        texts_only(&whose, schema);
        describe(&whose, schema, &self.args);
        let required = names(&schema["required"]);
        let properties = schema["properties"].as_object().into_iter().flatten();
        let arguments: Vec<Value> = properties
            .map(|(name, about)| {
                let needed = required.contains(&name.as_str());
                let mut argument = json!({ "name": name.as_str(), "required": needed });
                if let Some(meaning) = about.get("description") {
                    argument["description"] = meaning.clone();
                }
                argument
            })
            .collect();
        json!({
            "name": self.name.as_str(),
            "description": self.description.as_str(),
            "arguments": arguments,
        })
    }
}

/// What a prompt turns into: the messages a conversation begins with.
///
/// ```
/// use giong_mcp_server::{Messages, Output};
///
/// let messages = Messages::user(Output::text("What does this change break?"))
///     .and_assistant(Output::text("Let me read it first."))
///     .and_user(Output::text("Start with the tests."));
/// # let _ = messages;
/// ```
#[derive(Clone, Debug)]
pub struct Messages(Vec<Value>);

impl Messages {
    /// A message of the user, the first one.
    ///
    /// An [`Output`] of several things becomes a message for each.
    pub fn user(content: Output) -> Self {
        Self(Vec::new()).and("user", content)
    }

    /// These, then a message of the user.
    pub fn and_user(self, content: Output) -> Self {
        self.and("user", content)
    }

    /// These, then a message of the model, as if it had said it.
    pub fn and_assistant(self, content: Output) -> Self {
        self.and("assistant", content)
    }

    fn and(mut self, role: &str, content: Output) -> Self {
        let message = |item| json!({ "role": role, "content": item });
        self.0.extend(content.content.into_iter().map(message));
        self
    }

    /// The result of `prompts/get`.
    pub(crate) fn result(self) -> Value {
        json!({ "messages": self.0 })
    }
}

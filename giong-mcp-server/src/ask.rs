//! Questions to the user in the middle of a call.
//!
//! MCP 2026-07-28 keeps no session: a server that has a question ends the
//! request with it, and the client sends the request again with the answer.
//! What must last between the two, the client holds, signed (see
//! [`crate::seal`]).

use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use giong::error::Code;
use giong_json::{json, Map, Value};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::error::{Kind, Question};
use crate::protocol::{Era, META_CAPABILITIES};
use crate::schema::{self, Direction};
use crate::tool::invalid;
use crate::{de, seal, Call, Error};

/// How long an answer may take, in seconds.
const ANSWER_WITHIN: u64 = 10 * 60;
/// Most bytes a call leaves with its client: they come back with the next
/// request, whose body has a limit as well.
const MAX_STATE: usize = 64 * 1024;

/// What the user did with a question.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer<T> {
    /// They answered.
    Given(T),
    /// They said no.
    Declined,
    /// They closed the question without a choice.
    Cancelled,
}

impl<S> Call<S> {
    /// Asks the user a question and gives the answer, a struct whose fields
    /// the client shows as a form.
    ///
    /// ```
    /// use giong_mcp_server::{Call, Error, Output};
    /// use serde::Deserialize;
    ///
    /// #[derive(Deserialize)]
    /// struct Order {
    ///     item: String,
    /// }
    ///
    /// #[derive(Deserialize)]
    /// struct Confirm {
    ///     ok: bool,
    /// }
    ///
    /// async fn order(call: Call<()>, order: Order) -> Result<Output, Error> {
    ///     let price = call.once("price", async { Ok(120) }).await?;
    ///     let question = format!("Order {} for {price} USD?", order.item);
    ///     let answer: Confirm = call.ask("confirm", &question)?;
    ///     Ok(Output::text(if answer.ok { "ordered" } else { "not ordered" }))
    /// }
    /// ```
    ///
    /// **The handler starts again from the top once the answer is there.**
    /// The first time, `ask` returns an `Err` that carries the question:
    /// pass it on with `?`. The client asks its user and sends the call
    /// again, and this time `ask` gives the answer. So what stands before an
    /// `ask` runs again; put what may happen only once into
    /// [`once`](Self::once).
    ///
    /// * `key` names the question within the call. Several questions are
    ///   several `ask`s, one after the other.
    /// * `question` must be the same text each time: an answer to other words
    ///   does not count, and the user is asked again. So nobody agrees to a
    ///   price they were not shown.
    /// * The fields are texts, numbers, booleans, enums of plain names, or
    ///   lists of those enums. `()` has no fields, only yes or no: `ask`
    ///   gives `()` for a yes.
    /// * An answer that is not a `T` is asked for again, with what is wrong.
    ///
    /// The answers so far are with the client, signed by this server
    /// ([`Mcp::state_key`](crate::Mcp::state_key)) for this tool, these
    /// arguments and this [`caller`](Self::caller), for ten minutes from the
    /// last question. Callers the service does not name
    /// ([`App::handle_for`](crate::App::handle_for)) are all one. Within that
    /// time a client can send an answer more than once, and one that lets the
    /// question be asked again gets ten minutes more: what must happen exactly
    /// once, such as a payment, needs the service's own check for a
    /// repetition.
    ///
    /// # Errors
    ///
    /// When the user says no or closes the question, which the model reads
    /// (as `declined` or `cancelled`), and when the client cannot pass a
    /// question on: only those of MCP 2026-07-28 can, and not all of them do.
    ///
    /// # Panics
    ///
    /// With `GIONG-E4500` when a `T` is nothing a form can hold. In a
    /// handler that fails the call.
    #[track_caller]
    pub fn ask<T: DeserializeOwned>(&self, key: &str, question: &str) -> Result<T, Error> {
        let (code, what) = match self.try_ask(key, question)? {
            Answer::Given(answer) => return Ok(answer),
            Answer::Declined => ("declined", "the user said no to"),
            Answer::Cancelled => ("cancelled", "the user did not answer"),
        };
        Err(Error::new(code, format!("{what}: {question}")))
    }

    /// The same as [`ask`](Self::ask), for a handler that goes on when the
    /// user says no.
    ///
    /// # Errors
    ///
    /// The question itself, to be passed on with `?`, and when the client
    /// cannot pass a question on.
    ///
    /// # Panics
    ///
    /// As [`ask`](Self::ask).
    #[track_caller]
    pub fn try_ask<T: DeserializeOwned>(
        &self,
        key: &str,
        question: &str,
    ) -> Result<Answer<T>, Error> {
        let talk = &self.talk;
        let words = seal::fingerprint(&[question]);
        let mut kept = talk.kept.borrow_mut();
        let asked = kept.asked.get(key).filter(|a| a["words"] == words.as_str());
        let answer = asked.and_then(|asked| {
            let before = asked.get("answer").cloned();
            before.or_else(|| talk.answers.get(key).cloned())
        });
        let mut wrong = None;
        if let Some(answer) = answer {
            let read = match answer.get("action").and_then(Value::as_str) {
                Some("accept") => content(&answer).map(Answer::Given),
                Some("decline") => Ok(Answer::Declined),
                Some("cancel") => Ok(Answer::Cancelled),
                _ => Err("no answer is in it".to_owned()),
            };
            match read {
                Ok(read) => {
                    let answered = json!({ "words": words, "answer": answer });
                    kept.asked.insert(key, answered);
                    return Ok(read);
                }
                Err(why) => wrong = Some(why),
            }
        }

        match talk.can_ask {
            CanAsk::Yes => {}
            CanAsk::NoForms => return Err(Error(Kind::NoForms)),
            CanAsk::Handshake => {
                return Err(Error::new(
                    "client_cannot_ask",
                    "this needs an answer from the user, and only clients of MCP 2026-07-28 \
                     can pass a question on",
                ))
            }
        }
        let message = match wrong {
            Some(why) => format!("{question} ({why})"),
            None => question.to_owned(),
        };
        let schema = form(schema::of::<T>(Direction::Input));
        kept.asked.insert(key, json!({ "words": words }));
        let mut requests = json!({});
        requests[key] = json!({
            "method": "elicitation/create",
            "params": { "mode": "form", "message": message, "requestedSchema": schema },
        });
        let state = talk.seal(&kept)?;
        Err(Error(Kind::Asks(Question(json!({
            "resultType": "input_required",
            "inputRequests": requests,
            "requestState": state,
        })))))
    }

    /// Does `work` once for the whole call, however often
    /// [`ask`](Self::ask) starts the handler again: later runs get the value
    /// of the first.
    ///
    /// `key` names the work within the call. The value waits with the
    /// client, signed but readable: **nothing secret belongs in it**. All
    /// values and answers of a call have 64 KiB together. An error is not
    /// kept.
    ///
    /// It keeps the handler from repeating itself, not the client: one that
    /// sends an older answer again starts from there, and `work` that came
    /// after it is done again. One that lets the last question be asked again
    /// keeps the values for as long as it likes: put a time into a value that
    /// must not grow old, such as a price.
    ///
    /// Cancel safe if `work` is. A call that is dropped before its next
    /// question has kept nothing.
    ///
    /// # Errors
    ///
    /// Those of `work`, and when the value cannot be written as JSON or read
    /// back.
    pub async fn once<T, Fut>(&self, key: &str, work: Fut) -> Result<T, Error>
    where
        T: Serialize + DeserializeOwned,
        Fut: Future<Output = Result<T, Error>>,
    {
        let read = |value: &Value| {
            let unreadable = |e| Error(Kind::Hidden(format!("Call::once({key:?}): {e}")));
            de::from_value::<T>(value).map_err(unreadable)
        };
        let before = self.talk.kept.borrow().once.get(key).cloned();
        if let Some(value) = before {
            return read(&value);
        }
        let value = work.await?;
        let kept = giong_json::parse(&giong_json::serde::to_string(&value)?)?;
        // Now, and not after the user has answered.
        read(&kept)?;
        self.talk.kept.borrow_mut().once.insert(key, kept);
        Ok(value)
    }
}

/// The answer the user typed.
fn content<T: DeserializeOwned>(answer: &Value) -> Result<T, String> {
    let content = answer.get("content").unwrap_or(&Value::Null);
    let empty = content.as_object().map_or(content.is_null(), Map::is_empty);
    if empty {
        // The answer to a question that has no fields.
        if let Ok(nothing) = de::from_value(&Value::Null) {
            return Ok(nothing);
        }
    }
    // A form with nothing filled in may come without its content.
    let nothing = json!({});
    let content = if content.is_null() { &nothing } else { content };
    de::from_value(content).map_err(|e| e.to_string())
}

/// The schema as `elicitation/create` allows it: one level of fields.
#[track_caller]
fn form(mut schema: Value) -> Value {
    if schema["type"] == "null" {
        return json!({ "type": "object", "properties": {} });
    }
    let named = |v: &Value| v["type"] == "string" && v.get("enum").is_some();
    let fits = |field: &Value| match field["type"].as_str() {
        Some("string" | "integer" | "number" | "boolean") => true,
        Some("array") => named(&field["items"]),
        _ => false,
    };
    let fields = schema["properties"].as_object();
    let wrong = match fields.filter(|_| schema["additionalProperties"] == false) {
        None => Some("the answer has no named fields".to_owned()),
        Some(fields) => fields
            .iter()
            .find(|(_, field)| !fits(field))
            .map(|(name, _)| format!("{name}, of the answer, is nothing a form can ask for")),
    };
    if let Some(wrong) = wrong {
        invalid(
            wrong,
            "ask for a struct whose fields are texts, numbers, booleans, enums of plain names \
             or lists of those, or for ().",
        );
    }
    if let Some(schema) = schema.as_object_mut() {
        schema.remove("additionalProperties");
    }
    schema
}

/// Whether a call can ask its user anything.
#[derive(Clone, Copy, Debug)]
enum CanAsk {
    Yes,
    /// Its client did not say that it shows forms.
    NoForms,
    /// Its client speaks a version of MCP that would need a session.
    Handshake,
}

/// What a call has asked and done, over all the requests it takes.
#[derive(Default)]
struct Kept {
    /// By the question's key: `words`, a digest of the question, and the
    /// `answer` once it is there.
    asked: Map,
    /// The values of `once`.
    once: Map,
}

/// A call's side of the conversation with the user.
pub(crate) struct Talk {
    can_ask: CanAsk,
    key: [u8; 32],
    /// The method, the name, and who calls.
    of: [String; 3],
    arguments: Rc<Value>,
    kept: RefCell<Kept>,
    /// What the user said since the last request, by the question's key.
    answers: Map,
}

/// The parts of a request that belong to its conversation.
pub(crate) struct Turn {
    can_ask: CanAsk,
    of: [String; 3],
    answers: Map,
    state: Option<Value>,
}

impl Turn {
    /// Takes them out of the `params` of a call of `name`, for the `caller`
    /// with this id.
    pub(crate) fn take(
        era: Era,
        method: &str,
        name: &str,
        params: &mut Map,
        caller: Option<&str>,
    ) -> Self {
        // Nobody and somebody without a name are two callers.
        let caller = caller.map_or(String::new(), |id| format!("={id}"));
        let of = [method.to_owned(), name.to_owned(), caller];
        if era == Era::Handshake {
            return Self {
                can_ask: CanAsk::Handshake,
                of,
                answers: Map::new(),
                state: None,
            };
        }
        let meta = params.get("_meta");
        let elicitation = meta
            .and_then(|m| m.get(META_CAPABILITIES)?.get("elicitation"))
            .and_then(Value::as_object);
        // One that names no mode has this one.
        let forms = elicitation.is_some_and(|e| e.is_empty() || e.contains_key("form"));
        Self {
            can_ask: if forms { CanAsk::Yes } else { CanAsk::NoForms },
            of,
            answers: match params.remove("inputResponses") {
                Some(Value::Object(answers)) => answers,
                _ => Map::new(),
            },
            state: params.remove("requestState").filter(|s| !s.is_null()),
        }
    }
}

impl Talk {
    /// Goes on with what the client held, or says why it cannot be used.
    pub(crate) fn open(
        turn: Turn,
        arguments: Rc<Value>,
        key: [u8; 32],
    ) -> Result<Self, &'static str> {
        let mut talk = Self {
            can_ask: turn.can_ask,
            key,
            of: turn.of,
            arguments,
            kept: RefCell::default(),
            answers: turn.answers,
        };
        let Some(state) = turn.state else {
            return Ok(talk);
        };
        let text = state.as_str().and_then(|s| seal::open(&key, s));
        let text = text.ok_or("requestState was not signed by this server")?;
        // What it holds was read with the usual limit, and lies deeper here.
        let depth = giong_json::Options::new().max_depth(2 * 128);
        let Ok(Value::Object(mut state)) = depth.parse(&text) else {
            return Err("requestState cannot be read");
        };
        if state.get("call").and_then(Value::as_str) != Some(&talk.whose()) {
            return Err("requestState belongs to another call");
        }
        if state.get("until").and_then(Value::as_u64).unwrap_or(0) < now() {
            return Err("requestState is too old");
        }
        let mut part = |name| match state.remove(name) {
            Some(Value::Object(part)) => part,
            _ => Map::new(),
        };
        talk.kept = RefCell::new(Kept {
            asked: part("asked"),
            once: part("once"),
        });
        Ok(talk)
    }

    /// The one call the state is good for.
    fn whose(&self) -> String {
        let mut arguments = String::new();
        in_order(&self.arguments, &mut arguments);
        let [method, name, caller] = &self.of;
        seal::fingerprint(&[method, name, caller, &arguments])
    }

    fn seal(&self, kept: &Kept) -> Result<String, Error> {
        let state = json!({
            "call": self.whose(),
            "until": now() + ANSWER_WITHIN,
            "asked": kept.asked.clone(),
            "once": kept.once.clone(),
        })
        .to_string();
        if state.len() > MAX_STATE {
            return Err(Error(Kind::Hidden(format!(
                "the values of Call::once and the answers are {} bytes together, and a call can \
                 leave {MAX_STATE} with its client",
                state.len()
            ))));
        }
        Ok(seal::seal(&self.key, &state))
    }
}

/// A state that asked `question` and never ends, for the seeds of the fuzz
/// target.
#[cfg(test)]
pub(crate) fn seed_state(key: [u8; 32], tool: &str, asked: &str, question: &str) -> String {
    let turn = Turn::take(Era::Stateless, "tools/call", tool, &mut Map::new(), None);
    let Ok(talk) = Talk::open(turn, Rc::new(json!({})), key) else {
        unreachable!("it has no state to refuse")
    };
    let mut state =
        json!({ "call": talk.whose(), "until": u32::MAX, "asked": {}, "once": { "n": 7 } });
    state["asked"][asked] = json!({ "words": seal::fingerprint(&[question]) });
    seal::seal(&key, &state.to_string())
}

/// The text of the error for a state that cannot be used.
pub(crate) fn unusable(why: &str) -> String {
    format!(
        "{}: {why}; call again without requestState",
        Code::McpServerState
    )
}

/// The JSON of `value` with the names of its objects in order, since a client
/// may send them in another one the second time.
fn in_order(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_unstable_by_key(|(name, _)| *name);
            out.push('{');
            for (name, value) in entries {
                out.push_str(&Value::from(name.as_str()).to_string());
                out.push(':');
                in_order(value, out);
                out.push(',');
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for item in items {
                in_order(item, out);
                out.push(',');
            }
            out.push(']');
        }
        plain => out.push_str(&plain.to_string()),
    }
}

/// Seconds since 1970: the machines that share a key share this clock too.
fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(name: &str, caller: Option<&str>, state: Option<String>) -> Turn {
        let mut params = Map::new();
        if let Some(state) = state {
            params.insert("requestState", state.into());
        }
        Turn::take(Era::Stateless, "tools/call", name, &mut params, caller)
    }

    #[test]
    fn a_state_is_good_for_one_call() {
        let key = [3; 32];
        let arguments = Rc::new(json!({ "a": 1, "b": { "c": [2], "d": "x" } }));
        let talk = Talk::open(turn("buy", Some("ann"), None), arguments.clone(), key).unwrap();
        talk.kept.borrow_mut().once.insert("price", 120.into());
        let state = talk.seal(&talk.kept.borrow()).unwrap();
        let open = |name, caller, arguments: &Rc<Value>, key| {
            let turn = turn(name, caller, Some(state.clone()));
            Talk::open(turn, arguments.clone(), key)
                .map(|talk| talk.kept.into_inner().once["price"].clone())
        };
        assert_eq!(open("buy", Some("ann"), &arguments, key), Ok(120.into()));
        let reordered = Rc::new(json!({ "b": { "d": "x", "c": [2] }, "a": 1 }));
        assert_eq!(open("buy", Some("ann"), &reordered, key), Ok(120.into()));

        let other = Err("requestState belongs to another call");
        assert_eq!(open("sell", Some("ann"), &arguments, key), other);
        assert_eq!(open("buy", Some("bob"), &arguments, key), other);
        assert_eq!(open("buy", None, &arguments, key), other);
        let (method, params) = ("prompts/get", &mut Map::new());
        params.insert("requestState", state.clone().into());
        let prompt = Turn::take(Era::Stateless, method, "buy", params, Some("ann"));
        let open_prompt = Talk::open(prompt, arguments.clone(), key);
        assert_eq!(open_prompt.err(), other.clone().err());
        let more = Rc::new(json!({ "a": 2, "b": { "c": [2], "d": "x" } }));
        assert_eq!(open("buy", Some("ann"), &more, key), other);
        let signed = Err("requestState was not signed by this server");
        assert_eq!(open("buy", Some("ann"), &arguments, [4; 32]), signed);
    }

    #[test]
    fn what_a_client_leaves_out() {
        let mut params = Map::new();
        params.insert("requestState", Value::Null);
        let turn = Turn::take(Era::Stateless, "tools/call", "buy", &mut params, None);
        assert!(Talk::open(turn, Rc::default(), [3; 32]).is_ok());

        #[derive(serde::Deserialize)]
        struct Note {
            text: Option<String>,
        }
        let accepted = json!({ "action": "accept" });
        assert_eq!(content::<Note>(&accepted).unwrap().text, None);
    }

    #[test]
    fn nobody_is_not_somebody_without_a_name() {
        let whose = |caller| {
            let talk = Talk::open(turn("buy", caller, None), Rc::default(), [3; 32]);
            talk.unwrap().whose()
        };
        assert_ne!(whose(None), whose(Some("")));
    }

    #[test]
    fn other_arguments_never_look_the_same() {
        let texts = [
            r#"{}"#,
            r#"{"a":[]}"#,
            r#"{"a":{}}"#,
            r#"{"a":1}"#,
            r#"{"b":1}"#,
            r#"{"a":"1"}"#,
            r#"{"a":[1,[2]]}"#,
            r#"{"a":[[1,2]]}"#,
            r#"{"a":[1,2]}"#,
            r#"{"a":[12]}"#,
            r#"{"a":{"b":1},"c":1}"#,
            r#"{"a":{"b":1,"c":1}}"#,
            r#"{"a":"1,\"b\":2"}"#,
            r#"{"a":1,"b":2}"#,
        ];
        let mut seen = std::collections::HashMap::new();
        for text in texts {
            let mut out = String::new();
            in_order(&giong_json::parse(text).unwrap(), &mut out);
            assert_eq!(seen.insert(out, text), None, "{text}");
        }
    }

    #[test]
    fn a_state_ends() {
        let arguments = Rc::new(json!({}));
        let talk = Talk::open(turn("buy", None, None), arguments.clone(), [3; 32]).unwrap();
        for (until, good) in [(now() - 1, false), (now() + 60, true)] {
            let state = json!({ "call": talk.whose(), "until": until }).to_string();
            let turn = turn("buy", None, Some(seal::seal(&[3; 32], &state)));
            let open = Talk::open(turn, arguments.clone(), [3; 32]);
            assert_eq!(open.err(), (!good).then_some("requestState is too old"));
        }
        let before = now();
        let state = talk.seal(&Kept::default()).unwrap();
        let state = giong_json::parse(&seal::open(&[3; 32], &state).unwrap()).unwrap();
        let until = state["until"].as_u64().unwrap();
        assert!((before + 600..=now() + 600).contains(&until), "{until}");
    }
}

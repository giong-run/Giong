//! Questions to the user in the middle of a call.

mod common;

use std::cell::Cell;
use std::rc::Rc;

use giong_json::{json, Value};
use giong_mcp_server::{
    App, Call, Caller, Contents, Error, Mcp, Messages, Output, Prompt, Resource, Tool,
};
use serde::{Deserialize, Serialize};

use common::{ask, new, old, read};

#[derive(Default)]
struct State {
    /// How often a price was made.
    priced: Cell<u32>,
    /// What stands in a question that changes.
    word: Cell<u32>,
}

type Handed = Call<Rc<State>>;

#[derive(Deserialize)]
struct Order {
    item: String,
    #[serde(default)]
    count: u8,
}

#[derive(Debug, Deserialize, PartialEq)]
struct Details {
    size: Size,
    #[serde(default)]
    colours: Vec<Size>,
    note: Option<String>,
    weight: Option<u8>,
}

#[derive(Debug, Deserialize, PartialEq)]
enum Size {
    Small,
    Large,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct Lists {
    texts: Vec<String>,
}

async fn order(call: Handed, order: Order) -> Result<Output, Error> {
    let priced = &call.state().priced;
    let price = async {
        priced.set(priced.get() + 1);
        Ok(120 + priced.get())
    };
    let price = call.once("price", price).await?;
    let question = format!("{} {} for {price}?", order.count, order.item);
    let details: Details = call.ask("details", &question)?;
    let sure = call.try_ask::<()>("sure", "Sure?")?;
    Ok(Output::text(format!("{price} {details:?} {sure:?}")))
}

fn mcp() -> Mcp<Rc<State>> {
    Mcp::new("shop", "1.0.0")
        .tool(Tool::new("order", "Orders"), order)
        .tool(
            Tool::new("changes", "Asks in other words each time"),
            |call: Handed, _: ()| async move {
                let word = &call.state().word;
                word.set(word.get() + 1);
                call.ask::<()>("sure", &format!("Sure, {}?", word.get()))?;
                Ok(Output::text("sure"))
            },
        )
        .tool(
            Tool::new("asks_wrongly", "Asks for what no form has"),
            |call: Handed, _: ()| async move {
                call.ask::<Vec<String>>("x", "?")?;
                Ok(Output::text(""))
            },
        )
        .tool(
            Tool::new("asks_for_a_list", "Asks for what no form has"),
            |call: Handed, _: ()| async move {
                call.ask::<Lists>("x", "?")?;
                Ok(Output::text(""))
            },
        )
        .tool(
            Tool::new("keeps_much", "Keeps more than a client holds"),
            |call: Handed, _: ()| async move {
                call.once("much", async { Ok("x".repeat(70_000)) }).await?;
                call.ask::<()>("sure", "Sure?")?;
                Ok(Output::text(""))
            },
        )
        .prompt(
            Prompt::new("greet", "Greets"),
            |call: Handed, _: ()| async move {
                call.ask::<()>("sure", "Greet?")?;
                Ok(Messages::user(Output::text("hello")))
            },
        )
        .resource(
            Resource::new("shop://plan", "plan"),
            |call: Handed| async move {
                call.ask::<()>("sure", "Read it?")?;
                Ok(Contents::text("the plan"))
            },
        )
}

fn app() -> App<Rc<State>> {
    mcp().build(Rc::default())
}

/// The parameters of a call by a client that shows forms.
fn with_forms(mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/clientCapabilities": { "elicitation": { "form": {} } },
    });
    params
}

fn ordered() -> Value {
    with_forms(json!({ "name": "order", "arguments": { "item": "tea", "count": 2 } }))
}

/// `params`, sent again with what the server left and these answers.
fn answered(mut params: Value, asked: &Value, answers: Value) -> Value {
    params["requestState"] = asked["requestState"].clone();
    params["inputResponses"] = answers;
    params
}

fn accept(content: Value) -> Value {
    json!({ "action": "accept", "content": content })
}

async fn call<S: 'static>(app: &App<S>, method: &str, params: Value) -> Value {
    let (status, mut answer) = ask(app, new(method, params, &[])).await;
    assert_eq!(status, 200, "{answer}");
    match answer["error"].is_null() {
        true => answer["result"].take(),
        false => answer["error"].take(),
    }
}

/// The question a result asks, by its key.
fn question<'a>(result: &'a Value, key: &str) -> &'a str {
    assert_eq!(result["resultType"], "input_required", "{result}");
    let request = &result["inputRequests"][key];
    request["params"]["message"].as_str().expect("a question")
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().expect("a text")
}

#[test]
fn two_questions_and_a_price_made_once() {
    giong::block_on(async {
        let app = app();
        let first = call(&app, "tools/call", ordered()).await;
        let requests = json!({ "details": {
            "method": "elicitation/create",
            "params": {
                "mode": "form",
                "message": "2 tea for 121?",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "size": { "type": "string", "enum": ["Small", "Large"] },
                        "colours": { "type": "array",
                                     "items": { "type": "string", "enum": ["Small", "Large"] } },
                        "note": { "type": "string" },
                        "weight": { "type": "integer", "minimum": 0, "maximum": 255 },
                    },
                    "required": ["size"],
                },
            },
        } });
        assert_eq!(first["inputRequests"], requests);
        assert_eq!(first["resultType"], "input_required");
        assert!(first.get("content").is_none());

        // What is wrong with an answer is said with the question.
        let wrong = json!({ "details": accept(json!({ "size": "Small", "weight": 300 })) });
        let again = call(&app, "tools/call", answered(ordered(), &first, wrong)).await;
        assert_eq!(
            question(&again, "details"),
            "2 tea for 121? (`weight`: invalid value: integer `300`, expected u8)"
        );

        let details = json!({ "size": "Large", "note": "soon" });
        let details = json!({ "details": accept(details), "other": 1 });
        let second = call(&app, "tools/call", answered(ordered(), &again, details)).await;
        assert_eq!(question(&second, "sure"), "Sure?");
        let schema = &second["inputRequests"]["sure"]["params"]["requestedSchema"];
        assert_eq!(*schema, json!({ "type": "object", "properties": {} }));

        // A yes that says more than was asked is not one.
        let more = json!({ "sure": accept(json!({ "a": 1 })) });
        let more = call(&app, "tools/call", answered(ordered(), &second, more)).await;
        assert!(question(&more, "sure").starts_with("Sure? ("));

        // Only the new answer is sent: the state has the one before, which
        // stays.
        for (answer, then) in [
            (json!({ "action": "accept" }), "Given(())"),
            (accept(json!({})), "Given(())"),
            (json!({ "action": "decline" }), "Declined"),
            (json!({ "action": "cancel" }), "Cancelled"),
        ] {
            let late = json!({ "action": "decline" });
            let answers = json!({ "sure": answer, "details": late });
            let params = answered(ordered(), &second, answers);
            let end = call(&app, "tools/call", params).await;
            assert_eq!(end["resultType"], "complete");
            let details =
                r#"Details { size: Large, colours: [], note: Some("soon"), weight: None }"#;
            assert_eq!(text(&end), format!("121 {details} {then}"));
        }
    });
}

/// A no is told to the model by `ask`.
#[test]
fn a_no() {
    giong::block_on(async {
        let app = app();
        let first = call(&app, "tools/call", ordered()).await;
        for (action, says) in [
            ("decline", "declined: the user said no to: 2 tea for 121?"),
            (
                "cancel",
                "cancelled: the user did not answer: 2 tea for 121?",
            ),
        ] {
            let answer = json!({ "details": { "action": action } });
            let end = call(&app, "tools/call", answered(ordered(), &first, answer)).await;
            assert_eq!((text(&end), &end["isError"]), (says, &json!(true)));
        }
        // No answer, or none that says anything: the question again.
        for answers in [json!({}), json!({ "details": {} }), json!([])] {
            let end = call(&app, "tools/call", answered(ordered(), &first, answers)).await;
            assert!(question(&end, "details").starts_with("2 tea for 121?"));
        }
    });
}

/// An answer counts only for a question that was asked, in the same words.
#[test]
fn an_answer_to_another_question() {
    giong::block_on(async {
        let app = app();
        let yes = || json!({ "sure": { "action": "accept" } });
        let mut unasked = with_forms(json!({ "name": "changes" }));
        unasked["inputResponses"] = yes();
        let first = call(&app, "tools/call", unasked).await;
        assert_eq!(question(&first, "sure"), "Sure, 1?");
        let params = with_forms(json!({ "name": "changes" }));
        let second = call(&app, "tools/call", answered(params, &first, yes())).await;
        assert_eq!(question(&second, "sure"), "Sure, 2?");
    });
}

#[test]
fn prompts_and_resources_ask_too() {
    giong::block_on(async {
        let app = app();
        for (method, params, key) in [
            ("prompts/get", json!({ "name": "greet" }), "messages"),
            (
                "resources/read",
                json!({ "uri": "shop://plan" }),
                "contents",
            ),
        ] {
            let params = with_forms(params);
            let first = call(&app, method, params.clone()).await;
            question(&first, "sure");
            assert!(first.get("ttlMs").is_none());
            let yes = json!({ "sure": { "action": "accept" } });
            let end = call(&app, method, answered(params, &first, yes)).await;
            assert_eq!(end["resultType"], "complete");
            assert!(end[key].is_array(), "{end}");
        }
    });
}

#[test]
fn a_state_that_is_not_this_calls() {
    giong::block_on(async {
        let app = app();
        let first = call(&app, "tools/call", ordered()).await;
        let yes = || json!({ "details": accept(json!({ "size": "Small" })) });
        let unsigned = "GIONG-E4505: requestState was not signed by this server; \
                        call again without requestState";
        let other = "GIONG-E4505: requestState belongs to another call; \
                     call again without requestState";

        let mut dearer = ordered();
        dearer["arguments"]["count"] = 3.into();
        let mut forged = first.clone();
        forged["requestState"] = "e30=.e30=".into();
        let mut no_text = first.clone();
        no_text["requestState"] = 7.into();
        for (params, asked, says) in [
            (dearer, &first, other),
            (ordered(), &forged, unsigned),
            (ordered(), &no_text, unsigned),
        ] {
            let error = call(&app, "tools/call", answered(params, asked, yes())).await;
            assert_eq!(error, json!({ "code": -32602, "message": says }));
        }

        let params = answered(ordered(), &first, yes());
        let request = new("tools/call", params, &[]);
        let (_, answer) = read(app.handle_for(request, Caller::new("ann")).await);
        assert_eq!(answer["error"]["message"], other);

        // Another worker of this process knows it, and so does a server that
        // has the same key; one with another key does not.
        let keyed = |key| mcp().state_key([key; 32]).build(Rc::default());
        let params = || answered(ordered(), &first, yes());
        question(&call(&self::app(), "tools/call", params()).await, "sure");
        let error = call(&keyed(1), "tools/call", params()).await;
        assert_eq!(error["message"], unsigned);
        let first = call(&keyed(1), "tools/call", ordered()).await;
        let second = call(&keyed(1), "tools/call", answered(ordered(), &first, yes())).await;
        question(&second, "sure");
    });
}

#[test]
fn clients_that_cannot_ask() {
    giong::block_on(async {
        let app = app();
        for capabilities in [json!({}), json!({ "elicitation": { "url": {} } })] {
            let mut params = ordered();
            params["_meta"]["io.modelcontextprotocol/clientCapabilities"] = capabilities;
            let (status, answer) = ask(&app, new("tools/call", params, &[])).await;
            assert_eq!(status, 400);
            assert_eq!(answer["error"]["code"], -32021);
            assert_eq!(
                answer["error"]["data"],
                json!({ "requiredCapabilities": { "elicitation": { "form": {} } } })
            );
        }
        // Nor does a state help the older versions.
        let first = call(&app, "tools/call", ordered()).await;
        let yes = json!({ "details": accept(json!({ "size": "Small" })) });
        for params in [ordered(), answered(ordered(), &first, yes)] {
            let (_, answer) = ask(&app, old("tools/call", params)).await;
            let says = text(&answer["result"]);
            assert!(says.starts_with("client_cannot_ask: "), "{says}");
        }
        // One that names no mode shows forms.
        let mut params = ordered();
        params["_meta"]["io.modelcontextprotocol/clientCapabilities"] =
            json!({ "elicitation": {} });
        question(&call(&app, "tools/call", params).await, "details");
    });
}

/// Mistakes of the handler fail the call, and the log says why.
#[test]
fn questions_that_cannot_be() {
    giong::block_on(async {
        let app = app();
        for name in ["asks_wrongly", "asks_for_a_list", "keeps_much"] {
            let params = with_forms(json!({ "name": name }));
            let end = call(&app, "tools/call", params).await;
            assert!(text(&end).starts_with("GIONG-E4502: "), "{end}");
        }
    });
}

/// Two servers of a process share its key, and may have a tool of one name.
#[test]
fn a_state_of_another_server() {
    giong::block_on(async {
        let shop = |name: &str, price: u32| {
            let buy = move |call: Call<()>, _: ()| async move {
                let price = call.once("price", async { Ok(price) }).await?;
                call.ask::<()>("sure", "Sure?")?;
                Ok(Output::text(price.to_string()))
            };
            Mcp::new(name, "1.0.0").tool(Tool::new("buy", "Buys"), buy)
        };
        let params = || with_forms(json!({ "name": "buy" }));
        let yes = || json!({ "sure": { "action": "accept" } });
        for key in [None, Some([1; 32])] {
            let app = |name, price| match key {
                None => shop(name, price).build(()),
                Some(key) => shop(name, price).state_key(key).build(()),
            };
            let first = call(&app("cheap", 1), "tools/call", params()).await;
            let retry = || answered(params(), &first, yes());
            let same = call(&app("cheap", 1), "tools/call", retry()).await;
            assert_eq!(text(&same), "1");
            let other = call(&app("dear", 1000), "tools/call", retry()).await;
            let says = other["message"].as_str().unwrap_or_default();
            assert!(says.starts_with("GIONG-E4505: "), "{other}");
        }
    });
}

/// A value is written and not read back.
#[derive(Deserialize, Serialize)]
struct OneWay {
    #[serde(skip_deserializing)]
    a: u8,
}

/// As deep as JSON is read.
fn deep() -> Value {
    (0..128).fold(Value::Null, |inner, _| json!([inner]))
}

#[test]
fn what_once_keeps() {
    giong::block_on(async {
        let tries = Rc::new(Cell::new(0));
        let app = Mcp::new("keeper", "1.0.0")
            .tool(
                Tool::new("two", "Keeps two values, one of them large"),
                |call: Call<Rc<Cell<u32>>>, _: ()| async move {
                    let a = call.once("a", async { Ok("a".repeat(60_000)) }).await?;
                    let b = call.once("b", async { Ok("b".to_owned()) }).await?;
                    call.ask::<()>("sure", "Sure?")?;
                    Ok(Output::text(format!("{} {b}", a.len())))
                },
            )
            .tool(
                Tool::new("fails", "Keeps no error"),
                |call: Call<Rc<Cell<u32>>>, _: ()| async move {
                    let tries = call.state().clone();
                    let work = async {
                        tries.set(tries.get() + 1);
                        match tries.get() {
                            1 => Err(Error::new("busy", "later")),
                            n => Ok(n),
                        }
                    };
                    let n = call.once("n", work).await.unwrap_or(0);
                    call.ask::<()>("sure", "Sure?")?;
                    Ok(Output::text(n.to_string()))
                },
            )
            .tool(
                Tool::new("deep", "Keeps a deep value"),
                |call: Call<Rc<Cell<u32>>>, _: ()| async move {
                    let kept: Value = call.once("deep", async { Ok(deep()) }).await?;
                    call.ask::<()>("sure", "Sure?")?;
                    Ok(Output::text((kept == deep()).to_string()))
                },
            )
            .tool(
                Tool::new("one_way", "Keeps what cannot be read"),
                |call: Call<Rc<Cell<u32>>>, _: ()| async move {
                    call.once("x", async { Ok(OneWay { a: 1 }) }).await?;
                    call.ask::<()>("sure", "Sure?")?;
                    Ok(Output::text(""))
                },
            )
            .build(tries);
        for (name, says) in [("two", "60000 b"), ("fails", "2"), ("deep", "true")] {
            let params = || with_forms(json!({ "name": name }));
            let first = call(&app, "tools/call", params()).await;
            question(&first, "sure");
            let yes = json!({ "sure": { "action": "accept" } });
            let end = call(&app, "tools/call", answered(params(), &first, yes)).await;
            assert_eq!(text(&end), says, "{name}");
        }
        // Before the user is asked, not after they have answered.
        let end = call(&app, "tools/call", with_forms(json!({ "name": "one_way" }))).await;
        assert!(text(&end).starts_with("GIONG-E4502: "), "{end}");
    });
}

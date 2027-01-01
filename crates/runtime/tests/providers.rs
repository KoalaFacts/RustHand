//! The providers against upstream: `golden/providers.json` holds what upstream's Python (at the pinned commit) makes
//! of each input. Bodies are compared as the text that is sent, so key order and number formats count.

mod common;

use common::host::FakeHost;
use common::providers::message_events;
use common::{text, tool_use};
use rusthand_runtime::errors::CallError;
use rusthand_runtime::providers::anthropic::Anthropic;
use rusthand_runtime::providers::chat::Chat;
use rusthand_runtime::providers::convert::convert;
use rusthand_runtime::providers::responses::Responses;
use rusthand_runtime::providers::{self, Call, Reply, CHAT, RESPONSES};
use rusthand_runtime::pyjson::dumps;
use serde_json::{json, Value};
use std::io::{self, BufReader, Read};

fn list(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn body(case: &Value) -> Value {
    let items = list(&case["items"]);
    let tools = [json!({"type": "function", "name": "bash", "description": "run", "parameters": {"type": "object"}})];
    let call = Call {
        cfg: &case["cfg"],
        prompt: "You are é.",
        items: &items,
        tools: &tools,
        session_id: "0123456789ab4def8123456789abcdef",
        request_ends: &[],
        token: None,
        credential: "none",
    };
    let plan = case["plan"] == true;
    match case["provider"].as_str().unwrap() {
        RESPONSES => Responses.body(&call, plan),
        CHAT => Chat.body(&call, plan),
        _ => Anthropic.params(&call),
    }
}

/// The effort fields and whether reasoning is sent back, as they show in a request.
fn efforts(rows: &Value) -> Value {
    let row = |r: &Value| {
        let mut call = json!({"provider": CHAT, "items": [], "plan": true, "cfg": {
            "api_base": format!("https://{}/v1", r[0].as_str().unwrap()), "model": r[1]}});
        let plain = body(&call);
        let mut fields = Vec::new();
        for effort in [json!(null), json!("none"), json!("off"), json!("low"), json!("max")] {
            call["cfg"]["reasoning_effort"] = effort;
            let mut with = body(&call);
            with.as_object_mut().unwrap().retain(|k, _| plain.get(k).is_none());
            fields.push(with);
        }
        // one assistant message with a call and no reasoning, one with reasoning
        call["items"] = json!([{"role": "assistant", "content": "", "tool_calls": [{"id": "a"}]},
            {"role": "assistant", "content": "x", "reasoning_content": "r"}]);
        let mut sends = Vec::new();
        for setting in ["auto", "always", "never"] {
            call["cfg"]["send_reasoning"] = setting.into();
            let messages = list(&body(&call)["messages"]);
            let last = messages.last().unwrap();
            let kept = last.get("reasoning_content").is_some();
            sends.push(json!([kept, messages[1].get("reasoning_content").is_some()]));
        }
        json!([r[0], r[1], fields, sends])
    };
    list(rows).iter().map(row).collect()
}

fn run(case: &Value) -> Value {
    let api = || providers::get(case["provider"].as_str()).unwrap();
    let mut items = list(&case["items"]);
    match case["op"].as_str().unwrap() {
        "body" => body(case),
        "cache_points" => {
            let ends: Vec<usize> = list(&case["ends"]).iter().map(|n| n.as_u64().unwrap() as usize).collect();
            json!(Anthropic::cache_points(&ends, &list(&case["messages"])))
        }
        "efforts" => efforts(&case["want"]),
        "steerable" => list(&case["want"]).iter().map(|row| json!([row[0], Responses.steerable(&row[0])])).collect(),
        "open" => api().open_calls(&items).into(),
        "pair" => json!([api().pair_calls(&mut items, "none"), items]),
        "strip_images" => json!([api().strip_images(&mut items), items]),
        "strip_reasoning" => json!([api().strip_reasoning(&mut items), items]),
        "convert" => convert(&items, case["provider"].as_str().unwrap(), case["to"].as_str().unwrap()).unwrap().into(),
        "user" => api().user(&items),
        "notes" => {
            let model = case["model"].as_str().unwrap();
            api().add_note(&mut items, model, "one");
            api().add_note(&mut items, model, "two");
            items.into()
        }
        "tool_result" => api().tool_result(&json!("id"), "out"),
        "digest" => {
            let reply = Reply { output: case["output"].clone(), stop_reason: case["stop"].clone(), ..Reply::default() };
            let d = api().digest(&reply, case["keep"] == true);
            let calls: Vec<Value> =
                d.calls.iter().map(|c| json!([c.call_id, c.name, c.arguments, c.invalid])).collect();
            json!([d.items, calls, d.text])
        }
        "chat_stream" => {
            let mut host = FakeHost::default();
            match Chat.read_stream(case["stream"].as_str().unwrap().as_bytes(), &mut host) {
                Ok(r) => json!({"reply": {"output": r.output, "usage": r.usage, "model": r.model, "status": r.status,
                    "refusal": r.refusal, "incomplete_details": r.incomplete_details}, "events": host.events}),
                Err(CallError::Stream(f)) => json!({"failure": [f.code, f.body]}),
                Err(CallError::Interrupted(why)) => json!({ "interrupted": why }),
                Err(e) => panic!("{e:?}"),
            }
        }
        op => panic!("unknown case {op}"),
    }
}

#[test]
fn everything_upstream_makes_is_made_the_same() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("golden/providers.json")).unwrap();
    assert!(cases.len() > 200);
    let mut wrong = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        // the efforts and steering tables are compared row by row
        let (got, want) = (run(case), &case["want"]);
        let rows = matches!(case["op"].as_str(), Some("efforts" | "steerable"));
        let pairs = if rows { list(&got).into_iter().zip(list(want)).collect() } else { vec![(got, want.clone())] };
        for (got, want) in pairs {
            if dumps(&got) != dumps(&want) {
                let input = dumps(&json!([case["provider"], case["to"], case["cfg"], case["items"], case["stream"]]));
                wrong.push(format!("{i} {}: {input}\n  got  {}\n  want {}", case["op"], dumps(&got), dumps(&want)));
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong[..wrong.len().min(8)].join("\n"));
}

/// A connection that was reset: every read fails.
struct Reset;

impl Read for Reset {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::ConnectionReset.into())
    }
}

#[test]
fn a_message_ends_with_message_stop_whatever_the_connection_does_next() {
    let blocks = [text("Hello"), tool_use("read", 1, json!({"path": "a.txt"}))];
    let events = message_events(&blocks, "tool_use", &Value::Null, &json!("claude"));
    let read = |events: &[Value]| {
        let sent: String =
            events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect();
        Anthropic.read_stream(BufReader::new(sent.as_bytes().chain(Reset)), &mut FakeHost::default())
    };

    let message = read(&events).expect("the reply was complete before the reset");
    assert_eq!(message["content"], json!(blocks));
    assert_eq!(message["stop_reason"], "tool_use");

    // without its last event it is not complete, even when the stop reason is there
    let (last, cut) = events.split_last().unwrap();
    assert_eq!(last["type"], "message_stop");
    assert!(matches!(read(cut), Err(CallError::Network(_))));
}

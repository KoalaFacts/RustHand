//! Server-sent events, and the reply a stream of them adds up to.

use crate::errors::{CallError, NetError, StreamFailure};
use crate::pyjson;
use crate::util::{clip, truthy};
use serde_json::{Map, Value};
use std::io::BufRead;

/// Sees every streamed event; an error (a cancelled turn) ends the stream.
pub type Listener<'a> = dyn FnMut(&str, &Value) -> Result<(), CallError> + 'a;

/// One event: its name, when it has one, and its data.
pub type Event = (Option<String>, String);

/// The events of a stream.
pub struct Events<R> {
    lines: R,
    ended: bool,
}

pub fn iter_sse<R: BufRead>(lines: R) -> Events<R> {
    Events { lines, ended: false }
}

impl<R: BufRead> Iterator for Events<R> {
    type Item = Result<Event, CallError>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut event = None;
        let mut data: Vec<String> = Vec::new();
        let mut raw = Vec::new();
        while !self.ended {
            raw.clear();
            match self.lines.read_until(b'\n', &mut raw) {
                Ok(0) => self.ended = true,
                Ok(_) => {}
                Err(e) => {
                    self.ended = true;
                    return Some(Err(NetError::from(e).into()));
                }
            }
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if !data.is_empty() {
                    return Some(Ok((event, data.join("\n"))));
                }
                event = None;
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => event = Some(value.to_string()),
                "data" => data.push(value.to_string()),
                _ => {} // comments (an empty field name), ids and retry times
            }
        }
        None
    }
}

/// The items of a Responses reply as they complete, by output index.
#[derive(Default)]
pub struct OutputItems(Vec<(i64, Value)>);

impl OutputItems {
    /// Take in a `response.output_item.done` event.
    pub fn push(&mut self, event: &Value) {
        if event["item"].is_object() {
            let index = event["output_index"].as_i64().unwrap_or(self.0.len() as i64);
            self.0.push((index, event["item"].clone()));
        }
    }

    /// The final response with its output put together: the closing event may carry an empty list.
    pub fn finish(&mut self, event: &Value) -> Map<String, Value> {
        let mut last = event["response"].as_object().cloned().unwrap_or_default();
        if !self.0.is_empty() {
            self.0.sort_by_key(|(index, _)| *index);
            last.insert("output".into(), self.0.drain(..).map(|(_, item)| item).collect());
        }
        last
    }
}

/// The failure a `response.failed` or `error` event reports, if `kind` is one of them. `raw` is the event as it came.
pub fn failure(kind: &str, event: &Value, raw: impl FnOnce() -> String) -> Option<StreamFailure> {
    match kind {
        "response.failed" => {
            let error = &event["response"]["error"];
            let error = if truthy(error) { error.clone() } else { Value::Object(Map::new()) };
            Some(StreamFailure::from_error(&error, false))
        }
        "error" => {
            let source = if truthy(&event["code"]) { event } else { &event["error"] };
            let code = StreamFailure::from_error(source, false).code;
            Some(StreamFailure::new(code, raw()))
        }
        _ => None,
    }
}

/// Assemble a streamed Responses API call into the response object a non-streamed call returns. Output items come
/// from `response.output_item.done` (complete items, including encrypted reasoning); the final `response.completed`
/// (or `response.incomplete`) supplies status and usage. Anything else is a failure.
pub fn read_stream(lines: impl BufRead, listener: &mut Listener) -> Result<Value, CallError> {
    let mut items = OutputItems::default();
    for next in iter_sse(lines) {
        let (event, data) = next?;
        if data.trim() == "[DONE]" {
            break;
        }
        let Ok(d) = pyjson::loads(&data) else { continue };
        let kind = d["type"].as_str().filter(|t| !t.is_empty()).map(String::from).or(event).unwrap_or_default();
        listener(&kind, &d)?;
        match kind.as_str() {
            "response.output_item.done" => items.push(&d),
            "response.completed" | "response.incomplete" => return Ok(Value::Object(items.finish(&d))),
            _ => {
                if let Some(failure) = failure(&kind, &d, || data) {
                    return Err(failure.into());
                }
            }
        }
    }
    Err(CallError::Interrupted("the stream ended before response.completed".into()))
}

/// A non-streamed reply that came with HTTP 200. Some services (gateways, compatible APIs) report failures in a 200
/// body, or a connection cut short leaves a body that parses but is not a finished response: an "error" body is a
/// [`StreamFailure`], anything `complete` does not accept is an interruption, so the call is retried rather than a
/// partial reply kept in the transcript.
pub fn check_json_reply(data: Value, complete: impl FnOnce(&Value) -> bool) -> Result<Value, CallError> {
    if !data.is_object() {
        let kind = match data {
            Value::Null => "NoneType",
            Value::Bool(_) => "bool",
            Value::Number(_) => "number",
            Value::String(_) => "str",
            _ => "list",
        };
        return Err(CallError::Interrupted(format!("the API returned {kind} instead of a response object")));
    }
    if truthy(&data["error"]) {
        return Err(StreamFailure::from_error(&error_object(&data["error"]), true).into());
    }
    if !complete(&data) {
        let text = pyjson::dumps(&data);
        return Err(CallError::Interrupted(format!("the API returned an unfinished response: {}", clip(&text, 500))));
    }
    Ok(data)
}

/// An `error` value as an object: a plain string becomes its message.
pub fn error_object(error: &Value) -> Value {
    if error.is_object() {
        error.clone()
    } else {
        serde_json::json!({ "message": crate::util::py_str(error) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn events(text: &str) -> Vec<Event> {
        iter_sse(text.as_bytes()).map(Result::unwrap).collect()
    }

    fn read(text: &str) -> Result<Value, CallError> {
        read_stream(text.as_bytes(), &mut |_, _| Ok(()))
    }

    #[test]
    fn events_are_split_as_the_standard_says() {
        let got =
            events(": hello\r\nevent: a\r\ndata: 1\r\ndata:2\r\n\r\nid: 7\n\ndata:  x\n\nevent: lost\n\ndata: end");
        let want = [(Some("a"), "1\n2"), (None, " x"), (None, "end")];
        let got: Vec<_> = got.iter().map(|(e, d)| (e.as_deref(), d.as_str())).collect();
        assert_eq!(got, want[..2].iter().chain([&want[2]]).copied().collect::<Vec<_>>());
    }

    #[test]
    fn the_output_is_put_together_in_order() {
        let text = [
            json!({"type": "response.output_item.done", "output_index": 1, "item": {"id": "b"}}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "a"}}),
            json!({"type": "response.completed", "response": {"status": "completed", "output": [], "usage": {}}}),
        ]
        .map(|e| format!("data: {e}\n\n"))
        .concat();
        let mut seen = Vec::new();
        let got = read_stream(("data: not json\n\n".to_string() + &text).as_bytes(), &mut |kind, _| {
            seen.push(kind.to_string());
            Ok(())
        });
        assert_eq!(got.unwrap(), json!({"status": "completed", "output": [{"id": "a"}, {"id": "b"}], "usage": {}}));
        assert_eq!(seen.len(), 3);
    }

    #[test]
    fn failures_and_cut_streams_are_errors() {
        let cut = read("data: {\"type\": \"response.created\"}\n\n");
        assert!(matches!(cut, Err(CallError::Interrupted(_))));
        assert!(matches!(read("data: [DONE]\n\n"), Err(CallError::Interrupted(_))));
        let failed =
            json!({"type": "response.failed", "response": {"error": {"code": "server_error", "message": "x"}}});
        let Err(CallError::Stream(f)) = read(&format!("data: {failed}\n\n")) else { panic!() };
        assert_eq!(f.code.as_deref(), Some("server_error"));
        assert_eq!(f.body, r#"{"error": {"code": "server_error", "message": "x"}}"#);
        let Err(CallError::Stream(f)) = read("event: error\ndata: {\"error\": {\"code\": \"busy\"}}\n\n") else {
            panic!()
        };
        assert_eq!((f.code.as_deref(), f.body.as_str()), (Some("busy"), "{\"error\": {\"code\": \"busy\"}}"));
        let stopped = read_stream("data: {}\n\n".as_bytes(), &mut |_, _| Err(CallError::Cancelled));
        assert_eq!(stopped, Err(CallError::Cancelled));
    }

    #[test]
    fn json_replies_must_be_whole() {
        let done = |d: &Value| d["status"] == "completed";
        assert!(check_json_reply(json!({"status": "completed"}), done).is_ok());
        assert_eq!(
            check_json_reply(json!({"status": "in_progress"}), done).unwrap_err().to_string(),
            "the API returned an unfinished response: {\"status\": \"in_progress\"}"
        );
        assert!(check_json_reply(json!([]), done).unwrap_err().to_string().contains("returned list instead"));
        let Err(CallError::Stream(f)) = check_json_reply(json!({"error": "overloaded"}), done) else { panic!() };
        assert_eq!((f.code, f.body.as_str()), (None, "{\"error\": {\"message\": \"overloaded\"}}"));
        let Err(CallError::Stream(f)) = check_json_reply(json!({"error": {"type": "t"}}), done) else { panic!() };
        assert_eq!(f.code.as_deref(), Some("t"));
    }
}

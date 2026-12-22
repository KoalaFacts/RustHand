//! What a turn tells the outside while it runs: the log, the journal, the call trace and a display. It is also the
//! side of the agent a provider sees ([`Host`]).

use crate::calltrace::Trace;
use crate::control::Control;
use crate::errors::{CallError, NetError, NetKind};
use crate::net::Abort;
use crate::providers::{Host, Reply, Steer};
use crate::pyjson::{dumps_unicode, round_to};
use crate::util::{clip, local_time, now};
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::PathBuf;

/// A display: sees model calls, tools, edits, streamed events and log lines.
pub type Observer = Box<dyn FnMut(&str, &Value) + Send>;

/// A problem with the session's own files. It ends the turn: retrying is for the network.
pub fn local_error(what: &str, e: io::Error) -> CallError {
    CallError::Network(NetError::new(NetKind::Local, format!("{what}: {e}")))
}

pub struct Link {
    pub control: Control,
    pub observer: Option<Observer>,
    pub log_dir: PathBuf,
    pub log_to_stderr: bool,
    /// What each call sent and got back; kept out of the model's view.
    pub trace: Trace,
    /// The current turn's number.
    pub turn: i64,
    /// Whether someone types at an interface (see the Responses provider).
    pub steerable: bool,
    /// The service refused WebSocket mode: HTTP for the session.
    pub ws_off: bool,
    pub no_stream_options: bool,
    /// A summary is being made: its text is not the conversation's.
    pub compacting: bool,
    /// The request being sent in this attempt (its number in the trace).
    pub request: Option<u64>,
    pub response_started: bool,
    pub last_transport: &'static str,
    /// Usage of the responses that ended before the last one of a steered chain.
    pub earlier: Vec<Reply>,
    /// The reasoning summaries of this attempt; a failed attempt's must not reappear in the conversation.
    pub summaries: Vec<String>,
    /// The one being streamed.
    summary: String,
}

impl Link {
    pub fn new(control: Control, log_dir: PathBuf, trace: Trace) -> Link {
        Link {
            control,
            observer: None,
            log_dir,
            log_to_stderr: true,
            trace,
            turn: 0,
            steerable: false,
            ws_off: false,
            no_stream_options: false,
            compacting: false,
            request: None,
            response_started: false,
            last_transport: "http",
            earlier: Vec::new(),
            summaries: Vec::new(),
            summary: String::new(),
        }
    }

    /// Forget the last attempt.
    pub(crate) fn begin(&mut self) {
        self.request = None;
        self.response_started = false;
        self.last_transport = "http";
        self.earlier.clear();
        self.summaries.clear();
        self.summary.clear();
    }

    pub fn observe(&mut self, kind: &str, data: Value) {
        if let Some(observer) = &mut self.observer {
            observer(kind, &data);
        }
    }

    pub fn log(&mut self, message: &str) {
        let line = format!("{} {message}", local_time("%H:%M:%S"));
        let _ = self.append("harness.log", &line); // a log that cannot be written must not stop the turn
        if self.log_to_stderr {
            eprintln!("{line}");
        }
        self.observe("log", json!({ "message": message }));
    }

    fn append(&self, file: &str, line: &str) -> io::Result<()> {
        let mut file = OpenOptions::new().create(true).append(true).open(self.log_dir.join(file))?;
        file.write_all((line.to_string() + "\n").as_bytes())
    }

    /// Add a line to journal.jsonl. `fields` is a JSON object.
    pub fn journal(&mut self, kind: &str, fields: Value) -> Result<(), CallError> {
        let mut rec = json!({"ts": round_to(now(), 3), "turn": self.turn, "kind": kind});
        if let (Some(rec), Value::Object(fields)) = (rec.as_object_mut(), fields) {
            rec.extend(fields);
        }
        self.append("journal.jsonl", &dumps_unicode(&rec)).map_err(|e| local_error("journal.jsonl", e))
    }

    /// Record how the attempt ended, when it got as far as a request.
    pub(crate) fn outcome(&mut self, ok: bool, fields: Value) -> Result<(), CallError> {
        match self.request {
            Some(n) => self.trace.response(n, ok, fields).map_err(|e| local_error("the call trace", e)),
            None => Ok(()),
        }
    }
}

impl Host for Link {
    fn sending(&mut self, body: &Value, key: &str, cache_points: &[usize]) -> Result<(), CallError> {
        let n = self.trace.request(body, key, self.turn, cache_points);
        self.request = Some(n.map_err(|e| local_error("the call trace", e))?);
        Ok(())
    }

    fn on_stream(&mut self, kind: &str, data: &Value) -> Result<(), CallError> {
        self.control.check()?;
        if self.compacting {
            return Ok(());
        }
        if kind == "response.reasoning_summary_text.delta" {
            self.summary += data["delta"].as_str().unwrap_or_default();
        } else if kind == "response.reasoning_summary_part.done" && !self.summary.is_empty() {
            let text = std::mem::take(&mut self.summary);
            let noted = self.trace.note(self.request, "summary", json!({ "text": text }));
            noted.map_err(|e| local_error("the call trace", e))?;
            self.summaries.push(clip(&text, 20000).to_string());
        }
        if self.observer.is_some() {
            self.observe("stream", json!({"event": kind, "data": data}));
        }
        Ok(())
    }

    fn check_cancel(&self) -> Result<(), CallError> {
        self.control.check()
    }

    fn new_abort(&mut self) -> Abort {
        let abort = Abort::default();
        self.control.set_call(Some(abort.clone()));
        abort
    }

    fn response_started(&mut self, started: bool) {
        self.response_started = started;
    }

    fn transport(&mut self, name: &'static str) {
        self.last_transport = name;
    }

    fn fallback_http(&mut self, detail: &str) {
        self.ws_off = true;
        let message = "Falling back from WebSockets to HTTPS transport.";
        self.log(&format!("{message} {detail}"));
        self.observe("transport_fallback", json!({"message": message, "detail": clip(detail, 2000)}));
    }

    fn steerable(&self) -> bool {
        // a summary is a call of its own: what is typed meanwhile waits for the conversation's next call
        self.steerable && !self.ws_off && !self.compacting
    }

    fn set_steer(&mut self, steer: Option<Steer>) {
        self.control.set_steer(steer);
    }

    fn account(&mut self, earlier: Reply) {
        self.earlier.push(earlier);
    }

    fn no_stream_options(&self) -> bool {
        self.no_stream_options
    }

    fn set_no_stream_options(&mut self) {
        self.no_stream_options = true;
    }
}

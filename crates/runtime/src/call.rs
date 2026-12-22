//! One model call: credentials, retries, what it cost, and what to tell the person when it fails.

use crate::agent::Agent;
use crate::compaction;
use crate::errors::{
    error_detail, image_input_error, non_retryable, pattern, retry_delay, CallError, ModelError, NetKind,
    CONNECTION_RETRY_DELAY_S, LOCAL_REFUSED_TRIES, USAGE_LIMIT_CODE,
};
use crate::link::local_error;
use crate::pricing::{self, Pricing};
use crate::providers::{list, text, whole, Call, Reply};
use crate::pyjson::round_to;
use crate::util::{clip, general, now, py_str, truthy};
use serde_json::{json, Value};

/// The input of a call that is not the conversation's: a summary's.
pub(crate) struct Request {
    pub cfg: Value,
    pub prompt: String,
    pub items: Vec<Value>,
}

/// What a retry is for.
struct Retry<'a> {
    wait: f64,
    reason: &'a str,
    /// From 0.
    attempt: u32,
    status: Option<u16>,
    detail: &'a str,
    /// "request", "stream", "connection".
    layer: &'static str,
    max_retries: Option<u32>,
}

impl Agent {
    fn retry_limit(&self, key: &str) -> u32 {
        let value = &self.cfg[key];
        let value = if value.is_null() { &crate::agent::default_config()[key] } else { value };
        value.as_f64().or_else(|| value.as_str()?.trim().parse().ok()).unwrap_or(0.0).clamp(0.0, 100.0) as u32
    }

    /// Wait before a retry. False when the waits have used up the configured budget (a cap on waits, not a deadline).
    fn backoff(&mut self, retry: Retry) -> Result<bool, CallError> {
        if self.cfg["retry_budget_s"].as_f64().is_some_and(|budget| self.retry_waited + retry.wait > budget) {
            return Ok(false);
        }
        let (reason, layer, attempt) = (retry.reason, retry.layer, retry.attempt + 1);
        let wait = general(retry.wait);
        self.link.log(&format!("model call failed ({reason}); retrying in {wait}s ({layer} retry {attempt})"));
        self.link.observe(
            "retry",
            json!({"reason": reason, "status": retry.status, "wait_s": retry.wait, "attempt": attempt,
                "detail": clip(retry.detail, 2000), "layer": layer, "max_retries": retry.max_retries,
                "retry_at": now() + retry.wait, "waiting_for_network": layer == "connection"}),
        );
        (self.sleeper)(&self.control, retry.wait)?;
        self.retry_waited += retry.wait;
        if retry.status.is_some_and(|s| s == 429 || s >= 500) {
            self.add("throttle_waits", 1);
            self.meta["throttle_wait_s"] = (self.amount("throttle_wait_s") + retry.wait).into();
        }
        Ok(true)
    }

    fn send_once(&mut self, request: Option<&Request>, token: Option<&str>, kind: &str) -> Result<Reply, CallError> {
        let started = now();
        self.link.begin();
        let tools = if request.is_some() { vec![] } else { self.tools() };
        let session_id = self.meta["session_id"].as_str().unwrap_or_default().to_string();
        let call = Call {
            cfg: request.map_or(&self.cfg, |r| &r.cfg),
            prompt: request.map_or(&self.prompt, |r| &r.prompt),
            items: request.map_or(&self.items, |r| &r.items),
            tools: &tools,
            session_id: &session_id,
            request_ends: if request.is_some() { &[] } else { &self.request_ends },
            token,
            credential: kind,
        };
        let sent = self.provider.send(&call, &mut self.link);
        self.control.set_call(None);
        for earlier in std::mem::take(&mut self.link.earlier) {
            self.account(&earlier)?;
        }
        let took = now() - started;
        let mut reply = match sent {
            Ok(reply) => reply,
            Err(e) => {
                let (status, code, body) = match &e {
                    CallError::Status(s) => (Some(s.status), None, s.body.clone()),
                    CallError::Stream(s) => (None, s.code.clone(), s.body.clone()),
                    other => (None, None, other.to_string()),
                };
                self.link.outcome(
                    false,
                    json!({"latency_s": round_to(took, 3), "error_type": e.type_name(), "status": status,
                        "code": code, "error": body}),
                )?;
                return Err(e);
            }
        };
        reply.latency_s = took;
        let mut fields = json!({"latency_s": round_to(took, 3), "status": reply.status, "output": reply.output,
            "usage": reply.usage});
        for (key, value) in [
            ("incomplete_details", &reply.incomplete_details),
            ("refusal", &reply.refusal),
            ("stop_reason", &reply.stop_reason),
        ] {
            if truthy(value) {
                fields[key] = value.clone();
            }
        }
        self.link.outcome(true, fields)?;
        for text in std::mem::take(&mut self.link.summaries) {
            self.link.journal("reasoning", json!({ "text": text }))?;
        }
        if let (Some(len), None) = (reply.request_len, request) {
            self.request_ends.push(len);
            let extra = self.request_ends.len().saturating_sub(3);
            self.request_ends.drain(..extra);
        }
        Ok(reply)
    }

    /// Send a request, again when the service or the connection failed before it began to answer.
    fn send_request(&mut self, request: Option<&Request>, token: Option<&str>, kind: &str) -> Result<Reply, CallError> {
        let limit = self.retry_limit("request_max_retries");
        let mut attempt = 0;
        loop {
            self.control.check()?;
            let error = match self.send_once(request, token, kind) {
                Ok(reply) => return Ok(reply),
                Err(e) => e,
            };
            self.control.check()?;
            match &error {
                CallError::Status(e) => {
                    let last = ModelError::new(e.status, e.body.clone());
                    // Some servers (Apple's `fm serve`) report an overflow as a 5xx; resending cannot make it fit.
                    if e.status < 500
                        || non_retryable(last.code.as_deref())
                        || compaction::overflow(&last)
                        || attempt == limit
                    {
                        return Err(error);
                    }
                    let again = self.backoff(Retry {
                        wait: e.retry_after.unwrap_or_else(|| retry_delay(attempt, self.retry_delay_s)),
                        reason: &format!("HTTP {}", e.status),
                        attempt,
                        status: Some(e.status),
                        detail: &error_detail(&e.body),
                        layer: "request",
                        max_retries: Some(limit),
                    })?;
                    if !again {
                        return Err(self.gave_up(&CallError::Model(last), false).into());
                    }
                }
                CallError::Network(e) => {
                    if !e.network_error() {
                        return Err(error);
                    }
                    if e.kind == NetKind::Certificate {
                        return Err(ModelError::new(0, e.problem()).into());
                    }
                    if self.link.response_started {
                        return Err(CallError::Interrupted(e.problem()));
                    }
                    let local = e.refused_here(self.cfg["api_base"].as_str().unwrap_or_default());
                    if local && attempt + 1 >= LOCAL_REFUSED_TRIES {
                        return Err(self.gave_up(&error, true).into());
                    }
                    if attempt == limit {
                        return Err(error);
                    }
                    let again = self.backoff(Retry {
                        wait: retry_delay(attempt, self.retry_delay_s),
                        reason: &e.problem(),
                        attempt,
                        status: None,
                        detail: "",
                        layer: "request",
                        max_retries: Some(if local { limit.min(LOCAL_REFUSED_TRIES - 1) } else { limit }),
                    })?;
                    if !again {
                        return Err(self.gave_up(&error, false).into());
                    }
                }
                _ => return Err(error),
            }
            attempt += 1;
        }
    }

    fn gave_up(&mut self, last: &CallError, local: bool) -> ModelError {
        let mut error = match last {
            CallError::Model(e) => ModelError::new(e.status, e.body.clone()),
            _ if local => {
                let base = self.cfg["api_base"].as_str().unwrap_or_default();
                let place = base.split_once("//").map_or(base, |(_, rest)| rest.split('/').next().unwrap_or(rest));
                ModelError::new(
                    0,
                    format!(
                        "nothing is listening at {place} (the connection was refused). That address is on this \
                         machine: start the server there (a gateway such as LiteLLM, or Ollama), or point api_base at \
                         the right port. Not retried for longer, because waiting does not start a server"
                    ),
                )
            }
            other => ModelError::new(0, other.connection_problem()),
        };
        error.retried_s = self.retry_waited;
        self.link.log(&format!("model call failed after retrying for {:.0}s: {error}", self.retry_waited));
        error
    }

    /// One model call with the conversation as it is, outside a turn.
    pub fn ask(&mut self) -> Result<Reply, CallError> {
        self.call_model(None)
    }

    /// One request that is not the conversation's: no tools and no second try. Its use is not counted.
    pub fn ask_once(&mut self, prompt: &str, items: Vec<Value>) -> Result<Reply, CallError> {
        let request = Request { cfg: self.cfg.clone(), prompt: prompt.into(), items };
        let (token, kind) = self.credentials(false)?;
        self.control.check()?;
        self.send_once(Some(&request), token.as_deref(), kind)
    }

    /// Call the model with the conversation, or with a request of its own. The error is the one the turn ends with.
    pub(crate) fn call_model(&mut self, request: Option<&Request>) -> Result<Reply, CallError> {
        let (mut force_refresh, mut refreshed) = (false, false);
        let (mut unreadable, mut retries, mut connection_retries) = (0, 0, 0);
        let limit = self.retry_limit("stream_max_retries");
        self.retry_waited = 0.0;
        loop {
            self.control.check()?;
            let credentials = self.credentials(force_refresh);
            self.control.check()?;
            let (token, kind) = match credentials {
                Ok(found) => found,
                Err(e @ CallError::Auth(_)) => {
                    let again = retries < limit
                        && self.backoff(Retry {
                            wait: retry_delay(retries, self.retry_delay_s),
                            reason: &format!("sign-in refresh: {e}"),
                            attempt: retries,
                            status: None,
                            detail: "",
                            layer: "stream",
                            max_retries: Some(limit),
                        })?;
                    if !again {
                        return Err(self.gave_up(&e, false).into());
                    }
                    retries += 1;
                    continue;
                }
                Err(e) => return Err(e),
            };
            force_refresh = false;
            self.meta["auth"] = kind.into();
            let error = match self.send_request(request, token.as_deref(), kind) {
                Ok(reply) => return Ok(reply),
                Err(e) => e,
            };
            self.control.check()?;
            let (mut wait, mut status, mut detail) = (None, None, String::new());
            let (last, reason) = match error {
                CallError::Unreadable(why) => {
                    unreadable += 1;
                    let why = format!("the API returned a response that could not be parsed ({why})");
                    let last = ModelError::new(200, why);
                    if unreadable > 1 {
                        return Err(last.into());
                    }
                    status = Some(200);
                    (CallError::Model(last), "the response could not be read".to_string())
                }
                CallError::Status(e) => {
                    let last = ModelError::new(e.status, e.body.clone());
                    if e.status == 401 && matches!(kind, "chatgpt" | "google") && !refreshed {
                        refreshed = true;
                        force_refresh = true;
                        continue;
                    }
                    if non_retryable(last.code.as_deref()) {
                        return Err(last.into());
                    }
                    // HTTP 5xx has already used its request retries. Only server advice permits another batch.
                    let limited = matches!(last.code.as_deref(), Some("rate_limit_exceeded" | "rate_limit_error"));
                    let advised = (e.status == 429 || e.status >= 500) && e.retry_after.is_some();
                    let last = CallError::Model(last);
                    if !(matches!(e.status, 408 | 409) || (e.status == 429 && limited) || advised) {
                        return Err(self.gave_up(&last, false).into());
                    }
                    wait = e.retry_after;
                    status = Some(e.status);
                    detail = error_detail(&e.body);
                    (last, format!("HTTP {}", e.status))
                }
                CallError::Stream(e) => {
                    let code = e.code.as_deref();
                    let over = code == Some(USAGE_LIMIT_CODE);
                    let last = ModelError::new(if over { 429 } else { 200 }, e.body.clone());
                    let final_word = non_retryable(code)
                        || image_input_error(&e.body)
                        || compaction::overflow(&last)
                        || (self.edited_pending && last.rejects_transcript_edit());
                    let full = matches!(code, Some("server_overloaded" | "policy_capacity_unavailable"));
                    if final_word || (full && e.retry_after.is_none()) {
                        return Err(last.into());
                    }
                    wait = e.retry_after;
                    status = Some(last.status);
                    detail = error_detail(&e.body);
                    (CallError::Model(last), format!("the stream failed ({})", code.unwrap_or("None")))
                }
                e @ CallError::Interrupted(_) => {
                    detail = e.to_string();
                    let reason = e.connection_problem();
                    (e, reason)
                }
                CallError::Network(e) => {
                    let reason = e.problem();
                    let error = CallError::Network(e.clone());
                    if e.refused_here(self.cfg["api_base"].as_str().unwrap_or_default()) {
                        return Err(self.gave_up(&error, true).into());
                    }
                    if !e.network_error() {
                        return Err(error);
                    }
                    // Timeouts have a bounded stream budget; a lost network can recover without a new user turn.
                    let unbounded = self.cfg.get("unbounded_connection_retries").is_none_or(truthy);
                    if e.connection_failure() && unbounded {
                        let wait = CONNECTION_RETRY_DELAY_S * 2f64.powi(connection_retries.min(4));
                        let again = self.backoff(Retry {
                            wait: wait.min(60.0),
                            reason: &reason,
                            attempt: connection_retries as u32,
                            status: None,
                            detail: &reason,
                            layer: "connection",
                            max_retries: None,
                        })?;
                        if !again {
                            return Err(self.gave_up(&error, false).into());
                        }
                        connection_retries += 1;
                        continue;
                    }
                    (error, reason)
                }
                other => return Err(other),
            };
            let retry = |wait| Retry {
                wait,
                reason: &reason,
                attempt: retries,
                status,
                detail: &detail,
                layer: "stream",
                max_retries: Some(limit),
            };
            if retries >= limit {
                let switch = self.link.last_transport == "websocket" && !self.link.ws_off;
                if !switch || (wait.is_some() && !self.backoff(retry(wait.unwrap_or(0.0)))?) {
                    return Err(self.gave_up(&last, false).into());
                }
                use crate::providers::Host;
                self.link.fallback_http(if detail.is_empty() { &reason } else { &detail });
                retries = 0;
                continue;
            }
            let pause = wait.unwrap_or_else(|| retry_delay(retries, self.retry_delay_s));
            if !self.backoff(retry(pause))? {
                return Err(self.gave_up(&last, false).into());
            }
            retries += 1;
        }
    }

    /// A failed model call in words the person can act on: who answered, what it means, the service's own message,
    /// and what to do; the raw body stays in the call trace.
    pub fn failure_text(&self, e: &ModelError) -> String {
        pattern!(ENDS_IN_LINK, r"https?://\S+$");
        let host = self.service();
        let mut detail = if e.status != 0 { error_detail(&e.body) } else { e.body.clone() };
        // a sentence ends with a full stop, unless it ends with a link, which the stop would break when clicked
        if !detail.ends_with(['.', '!', '?']) && !ENDS_IN_LINK.is_match(&detail) {
            detail.push('.');
        }
        let retried = match e.retried_s > 0.0 {
            true => format!(", still after retrying for {:.0}s", e.retried_s),
            false => String::new(),
        };
        match e.status {
            0 => format!("No answer from {host}{retried}: {detail}"),
            401 => {
                let hint = &self.login_hint;
                let variable = text(&self.cfg["api_key_env"]).unwrap_or(self.provider.api_key_env());
                let (what, fix) = match self.meta["auth"] == "chatgpt" {
                    true => ("ChatGPT sign-in", format!("Run {hint} to sign in again.")),
                    false => ("API key", format!("Check the key in ${variable}, or save a new one with {hint}.")),
                };
                format!("{host} did not accept the {what} (HTTP 401): {detail} {fix}")
            }
            status if status == 402 || e.code.as_deref() == Some("insufficient_quota") => {
                format!("{host} says the account has no credit or quota left (HTTP {status}): {detail}")
            }
            403 => format!("{host} refused the request (HTTP 403): {detail}"),
            404 => format!(
                "{host} does not know the model {} or the address (HTTP 404): {detail} Pick another model with \
                 /model, or check api_base.",
                py_str(&self.cfg["model"])
            ),
            413 => format!("The request is too large for {host} (HTTP 413): {detail}"),
            429 => format!("{host} is limiting requests from this account (HTTP 429){retried}: {detail}"),
            500.. => format!("{host} is failing (HTTP {}){retried}: {detail}", e.status),
            200 => format!("{host} sent a reply that could not be read{retried}: {detail}"),
            status => format!("{host} answered HTTP {status}: {detail}"),
        }
    }

    /// Count a response's tokens and cost.
    pub(crate) fn account(&mut self, reply: &Reply) -> Result<(), CallError> {
        let usage = &reply.usage;
        let count = |v: &Value| whole(v).unwrap_or(0);
        let input = count(&usage["input_tokens"]);
        let cached = count(&usage["input_tokens_details"]["cached_tokens"]);
        let written = count(&usage["input_tokens_details"]["cache_write_tokens"]);
        let output = count(&usage["output_tokens"]);
        let reasoning = count(&usage["output_tokens_details"]["reasoning_tokens"]);
        let model = py_str(&self.cfg["model"]);
        let price = Pricing::from_value(&self.cfg["pricing_per_token"]).or_else(|| pricing::lookup(&model));
        let cost = match price {
            Some(price) => Some(price.cost(input, cached, written, output)),
            None => usage["cost_usd"].as_f64(),
        };
        if cost.is_none() {
            self.meta["cost_known"] = false.into();
        }
        for (key, n) in [
            ("model_calls", 1),
            ("input_tokens", input),
            ("cached_tokens", cached),
            ("cache_write_tokens", written),
            ("output_tokens", output),
            ("reasoning_tokens", reasoning),
        ] {
            self.add(key, n);
        }
        self.meta["cost_usd"] = round_to(self.amount("cost_usd") + cost.unwrap_or(0.0), 6).into();
        self.meta["last_context_tokens"] = input.into();
        self.context_est = None;
        self.meta["model_latency_s"] = round_to(self.amount("model_latency_s") + reply.latency_s, 1).into();
        let mut fields = json!({"request": self.link.request, "model": reply.model, "request_model": model});
        if self.link.compacting {
            fields["purpose"] = "compaction".into();
        }
        let more = json!({"status": reply.status, "input_tokens": input, "cached_tokens": cached,
            "cache_write_tokens": written, "output_tokens": output, "reasoning_tokens": reasoning,
            "cost_usd": cost.map(|c| round_to(c, 6)), "latency_s": round_to(reply.latency_s, 1),
            "incomplete": reply.incomplete_details});
        for (key, value) in more.as_object().into_iter().flatten() {
            fields[key] = value.clone();
        }
        self.link.journal("model_call", fields)
    }

    /// A response that a safety classifier stopped ends the turn: none of it is kept in the transcript or run, and the
    /// request is not retried or sent to another model. Returns what the person is told, or `None` when the response
    /// is not a refusal.
    pub(crate) fn handle_refusal(&mut self, reply: &Reply) -> Result<Option<String>, CallError> {
        let details = match &reply.refusal {
            Value::Null if refused_in(&reply.output) => json!({"type": "refusal"}),
            Value::Null => return Ok(None),
            details => details.clone(),
        };
        let category = text(&details["category"]).map(String::from);
        let discarded = match &reply.output {
            Value::Object(message) => message.len(),
            output => list(output).len(),
        };
        self.link.journal("refusal", json!({"details": details, "discarded_blocks": discarded}))?;
        let note = json!({"category": category, "discarded_blocks": discarded});
        let noted = self.link.trace.note(self.link.request, "refusal", note);
        noted.map_err(|e| local_error("the call trace", e))?;
        let (model, shown) = (py_str(&self.cfg["model"]), category.as_deref().unwrap_or("unknown"));
        self.link.log(&format!("classifier refusal [{shown}] on {model}: stopped"));
        let category = category.map(|c| format!(" ({c})")).unwrap_or_default();
        Ok(Some(format!(
            "the model's safety classifier declined this turn{category}; nothing from that response was kept or run"
        )))
    }
}

/// Whether a Responses message in `output` is a refusal.
pub(crate) fn refused_in(output: &Value) -> bool {
    let messages = list(output).iter().filter(|item| item["type"] == "message");
    messages.flat_map(|item| list(&item["content"])).any(|part| part["type"] == "refusal")
}

/// Whether an answer says the context is too long, in any of the ways services say it.
pub(crate) fn context_full(e: &ModelError) -> bool {
    pattern!(
        FULL,
        "(?i)context (?:length|window)|maximum context|prompt is too long|input token count.*exceeds|\
         exceeded the model's context size"
    );
    e.code.as_deref() == Some("context_length_exceeded") || FULL.is_match(&e.body)
}

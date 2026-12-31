//! The loop: call the model and run its tools until the turn ends.

use crate::agent::{Agent, RunError};
use crate::brand;
use crate::call::{context_full, refused_in, Request};
use crate::compaction::{self, Context, PREFIX, SUFFIX, SYSTEM};
use crate::control::Stop;
use crate::errors::{image_input_error, pattern, unpaired, CallError, ModelError, USAGE_LIMIT_CODE};
use crate::link::local_error;
use crate::progress::Reminder;
use crate::providers::{whole, Reply, ToolCall};
use crate::pyjson::{dumps, dumps_unicode, loads};
use crate::tools::invalid_arguments;
use crate::util::{clip, commas, general, text_part, truthy, uuid4_hex, write_json};
use serde_json::{json, Value};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;

/// The status of a run that a limit set for this run ended.
pub const STOPPED_LIMIT: &str = "stopped_limit";

/// (status, summary or reply text)
pub type Ending = (String, String);

fn ending(status: &str, summary: impl Into<String>) -> Ending {
    (status.to_string(), summary.into())
}

/// What the loop does after a failed call.
enum Recovery {
    /// The transcript was repaired: call again.
    Again,
    End(Ending),
}

impl Agent {
    /// Headless: work on task.md until the model replies without a tool call or a stop condition is reached. Returns
    /// the process's exit code.
    pub fn run(&mut self) -> Result<i32, RunError> {
        let _lock = self.lock()?;
        if self.start()? {
            let (turn, items) = (self.count("turn"), self.items.len());
            self.link.log(&format!("resumed at turn {turn} ({items} items)"));
        } else {
            let task = std::fs::read_to_string(self.h.join("task.md")).unwrap_or_else(|_| "No task given.".into());
            self.items = vec![self.provider.user(&[text_part(&task)])];
            self.save_transcript(true)?;
            let shown = |key: &str| crate::util::py_str(&self.cfg[key]);
            let line = format!(
                "start: model={} effort={} api={}",
                shown("model"),
                shown("reasoning_effort"),
                shown("api_base")
            );
            self.link.log(&line);
        }
        let (status, summary) = self.run_turn(false)?;
        self.finish(&status, &summary)?;
        Ok(i32::from(status == "error" || status == "stopped_usage_limit"))
    }

    /// Interactive, between turns: something the person shares without asking for a turn (e.g. `!command`).
    pub fn add_user_context(&mut self, text: &str) -> Result<(), CallError> {
        self.load_transcript_if_edited("between turns")?;
        self.items.push(self.provider.user(&[text_part(text)]));
        self.link.journal("user", json!({"text": text, "context_only": true}))?;
        self.save_transcript(true)
    }

    /// Interactive: add the person's message (and any images) and run one turn. An interface that lets the person
    /// cancel from the moment they send calls [`Control::reset`](crate::control::Control::reset) itself, first, and
    /// passes `clear_cancel` false.
    pub fn submit(&mut self, text: &str, images: &[Value], clear_cancel: bool) -> Result<Ending, RunError> {
        let _lock = self.lock()?;
        if clear_cancel {
            self.control.reset();
        }
        self.sync()?;
        self.load_transcript_if_edited("between turns")?; // e.g. edited by the person with /context
        self.flush_notes();
        self.items.push(self.provider.user(&[&[text_part(text)], images].concat()));
        self.link.journal("user", json!({"text": text, "images": images.len()}))?;
        self.meta["status"] = "running".into();
        self.save_transcript(true)?;
        self.control.check()?; // only now: a message that was stopped at once is kept as well
        let (status, summary) = self.run_turn(true)?;
        let ended = matches!(status.as_str(), "replied" | "done");
        self.meta["status"] = if ended { "idle" } else { &status }.into();
        self.meta["finish_summary"] = if ended { Value::Null } else { summary.as_str().into() };
        if matches!(status.as_str(), "error" | STOPPED_LIMIT) {
            self.link.journal("turn_end", json!({"status": status, "summary": summary}))?;
        }
        self.save_meta()?;
        Ok((status, summary))
    }

    /// The person, or the time limit, stopped the turn. Close tool calls left without a result so the transcript stays
    /// valid.
    pub fn interrupted(&mut self) -> Result<(), CallError> {
        let by = if self.control.stopped_by() == Some(Stop::Time) { "the time limit" } else { "the user" };
        for id in self.provider.open_calls(&self.items) {
            let result = format!("[interrupted by {by} before this finished]");
            self.items.push(self.provider.tool_result(&id, &result));
        }
        self.notes.push(format!("[harness] {by} interrupted your previous turn."));
        self.link.journal("interrupt", json!({}))?;
        self.meta["status"] = "idle".into();
        self.control.reset();
        self.save_transcript(true)?;
        self.save_meta()
    }

    /// Whether the cost so far has reached a limit, the session's or that of this run, which began at a cost of
    /// `start_cost`, and how the turn then ends.
    fn over_budget(&self, start_cost: f64) -> Result<Option<Ending>, CallError> {
        if self.max_run_cost.is_some_and(|max| self.amount("cost_usd") - start_cost >= max) {
            return Ok(Some(ending(STOPPED_LIMIT, "the cost limit was reached")));
        }
        let limit = self.limit("max_cost_usd")?;
        let shown = &self.cfg["max_cost_usd"];
        Ok(limit
            .filter(|limit| self.amount("cost_usd") >= *limit)
            .map(|_| ending("stopped_max_cost", format!("max_cost_usd={shown} reached"))))
    }

    /// Call the model and run its tools until the turn ends; returns (status, summary). A turn ends when the model
    /// replies without a tool call (summary = the reply; status "done" headless, "replied" interactive) or a stop
    /// condition is reached.
    pub fn run_turn(&mut self, interactive: bool) -> Result<Ending, CallError> {
        // Keep session-wide turn numbers while giving each run its own loop budget.
        let (start_turn, start_cost) = (self.count("turn"), self.amount("cost_usd"));
        let mut empty_replies = 0;
        let mut progress = (self.cfg["progress_updates"] == true).then(Reminder::default);
        let mut overflow_compacted = false;
        loop {
            if self.limit("max_turns")?.is_some_and(|max| (self.count("turn") - start_turn) as f64 >= max) {
                return Ok(ending("stopped_max_turns", format!("max_turns={} reached", self.cfg["max_turns"])));
            }
            if let Some(end) = self.over_budget(start_cost)? {
                return Ok(end);
            }
            self.control.check()?;
            self.load_transcript_if_edited("before the call")?;
            self.flush_notes();
            for (message, images) in self.control.take_pending(None) {
                self.items.push(self.provider.user(&[&[text_part(&message)], images.as_slice()].concat()));
                self.link.journal("user", json!({"text": message, "queued": true, "images": images.len()}))?;
                self.link.observe("delivered", json!({"text": message, "images": images}));
            }
            self.set_turn(self.count("turn") + 1);
            if !overflow_compacted {
                self.compact_context(false)?;
            }
            if let Some(end) = self.over_budget(start_cost)? {
                return Ok(end);
            }
            if let Some(reminder) = &mut progress {
                if let Some(note) = reminder.note() {
                    let count = reminder.sent;
                    self.append_note(note);
                    self.link.journal("progress_reminder", json!({ "count": count }))?;
                    self.save_transcript(true)?;
                }
            }
            self.link.observe("model_call", json!({"turn": self.count("turn")}));
            let summaries = compaction::settings(&self.cfg).enabled;
            let checkpoint = summaries.then(|| self.context(|context| context.checkpoint()));
            let reply = match self.call_model(None) {
                Ok(reply) => reply,
                Err(CallError::Model(e)) => match self.recover(&e, summaries, &mut overflow_compacted)? {
                    Recovery::Again => continue,
                    Recovery::End(end) => return Ok(end),
                },
                Err(CallError::NeedLogin(why)) => return Ok(ending("error", why)),
                Err(e) => return Err(e),
            };
            self.edited_pending = false; // the API accepted what we sent
            self.steered(&reply.steered)?;
            self.account(&reply)?;
            overflow_compacted = false;
            if let Some(mut checkpoint) = checkpoint {
                checkpoint["tokens"] = self.count("last_context_tokens").into();
                self.meta["compaction_usage"] = checkpoint;
            }
            if let Some(refused) = self.handle_refusal(&reply)? {
                self.save_transcript(true)?;
                self.save_meta()?;
                return Ok(ending("stopped_refusal", refused));
            }
            let keep_reasoning = self.cfg.get("keep_reasoning_items").is_none_or(truthy);
            let digest = self.provider.digest(&reply, keep_reasoning);
            let cut_off = reply.status == "incomplete";
            if digest.calls.is_empty() && digest.text.trim().is_empty() && !cut_off {
                // A completed API request can still contain no answer. Retry without adding empty assistant turns or
                // extra harness notes to the context; the trace and usage keep every attempt.
                empty_replies += 1;
                self.items.extend(digest.items.into_iter().filter(|item| item["role"] == "user"));
                self.save_transcript(true)?;
                self.save_meta()?;
                if empty_replies >= 3 {
                    return Ok(ending(
                        "error",
                        "the model returned no assistant text or tool calls in 3 consecutive responses; no final \
                         answer was received",
                    ));
                }
                let wait = self.retry_delay_s;
                self.link.log(&format!(
                    "model returned no assistant text or tool calls; retrying in {}s ({empty_replies}/2)",
                    general(wait)
                ));
                self.link.observe(
                    "retry",
                    json!({"reason": "the model sent an empty reply", "status": null, "wait_s": wait,
                        "attempt": empty_replies, "max_retries": 2, "layer": "empty"}),
                );
                (self.sleeper)(&self.control, wait)?;
                continue;
            }
            empty_replies = 0;
            if let Some(reminder) = &mut progress {
                reminder.observe(&digest.text);
            }
            self.items.extend(digest.items);
            if cut_off {
                let details = dumps(&reply.incomplete_details);
                self.notes.push(format!("[harness] the model response was cut off: {details}"));
            }
            if !digest.text.is_empty() {
                self.link.journal("assistant", json!({"text": digest.text}))?;
            }
            if truthy(&reply.input_transformations) {
                // Anthropic: thinking blocks the API dropped (e.g. after edits)
                self.link.journal("input_transformations", json!({"entries": reply.input_transformations}))?;
            }
            for (k, call) in digest.calls.iter().enumerate() {
                self.control.check()?;
                self.run_tool(call, k + 1)?;
            }
            self.load_transcript_if_edited("mid-turn")?; // edited through bash during this turn: keep the edit
            self.flush_notes(); // so transcript.json is exactly what the next call sends
            let status_line = self.status_line();
            if self.cfg.get("status_line").is_none_or(truthy) {
                self.append_note(&status_line);
            }
            self.save_transcript(true)?;
            self.save_meta()?;
            let (calls, items) = (digest.calls.len(), self.items.len());
            let shown = status_line.strip_prefix("[harness] ").unwrap_or(&status_line);
            self.link.log(&format!("{shown} | {calls} tool calls | {items} items"));
            // A reply cut off by the output limit is not the model's decision to stop: it gets another call.
            if calls == 0 && !cut_off {
                return Ok(ending(if interactive { "replied" } else { "done" }, digest.text));
            }
        }
    }

    /// Messages the running response took in mid-turn: out of the inbox, into the journal where they went in.
    fn steered(&mut self, texts: &[String]) -> Result<(), CallError> {
        texts.iter().for_each(|text| self.control.delivered(text));
        for text in texts {
            self.link.journal("user", json!({"text": text, "queued": true, "steered": true}))?;
            self.link.observe("delivered", json!({"text": text, "steered": true}));
        }
        Ok(())
    }

    /// Run one tool call and add its result to the transcript. A tool error is the model's to see, not a crash.
    fn run_tool(&mut self, call: &ToolCall, k: usize) -> Result<(), CallError> {
        let name = call.name.as_deref();
        let shown = name.unwrap_or("None");
        let (args, refused) = match loads(&call.arguments) {
            Ok(args) => {
                let refused = call.invalid.clone().or_else(|| invalid_arguments(name, &args));
                (args, refused)
            }
            Err(e) => (json!({}), Some(format!("{shown}: arguments are not valid JSON ({e})"))),
        };
        self.add("tool_calls", 1);
        // whole: replay and traces need it
        self.link.journal("tool_call", json!({"tool": name, "args": dumps_unicode(&args)}))?;
        if name == Some("bash") && refused.is_none() {
            self.wait_for_files()?; // before the command is shown as running
        }
        // output: where a bash command's output is being written, for a display to show it as it comes
        let output = (name == Some("bash") && refused.is_none()).then(|| self.out_path(k));
        let output = output.map(|p| p.to_string_lossy().into_owned());
        self.link.observe("tool_start", json!({"name": name, "args": args, "output": output}));
        let result = match refused {
            Some(why) => why,
            None if name == Some("bash") => match self.tool_bash(&args, k) {
                Ok(result) => result,
                Err(CallError::Network(e)) => {
                    let result = format!("{shown}: the tool call failed ({e})");
                    self.link.journal("tool_error", json!({"tool": name, "error": clip(&result, 3000)}))?;
                    result
                }
                Err(e) => return Err(e),
            },
            None => format!("unknown tool {shown}"),
        };
        self.items.push(self.provider.tool_result(&call.call_id, &result));
        self.link.observe("tool_end", json!({"name": name, "args": args, "result": result}));
        Ok(())
    }

    /// After a call failed for good: repair the transcript if that can help, else end the turn.
    fn recover(&mut self, e: &ModelError, summaries: bool, compacted: &mut bool) -> Result<Recovery, CallError> {
        pattern!(EFFORT, r"(?i)\beffort\b|\breasoning_effort\b");
        pattern!(IMAGE, "(?i)image|vision|multimodal");
        pattern!(REASONING, "(?i)reasoning|encrypted|thinking|signature|thought");
        // An effort validation error cannot be repaired by rewriting the conversation or dropping thinking.
        if e.status == 400 && EFFORT.is_match(&e.body) {
            return Ok(Recovery::End(ending("error", self.failure_text(e))));
        }
        let full = |agent: &Agent| {
            let window = whole(&agent.cfg["context_window"]).map(|w| format!(" of {}", commas(w)));
            Ok(Recovery::End(ending(
                "context_full",
                format!(
                    "the context no longer fits the model's window{} tokens (last request: {} tokens before this turn)",
                    window.unwrap_or_default(),
                    commas(agent.count("last_context_tokens"))
                ),
            )))
        };
        if summaries && compaction::overflow(e) {
            if !*compacted && self.compact_context(true)? {
                *compacted = true;
                return Ok(Recovery::Again);
            }
            return full(self);
        }
        if self.edited_pending && e.rejects_transcript_edit() && self.last_good().is_file() {
            self.items = self.last_good_items()?;
            let reason = match e.status {
                400 | 422 => format!("HTTP {}", e.status),
                _ => "stream validation".into(),
            };
            let error = clip(&e.body, 1500);
            self.append_note(&format!(
                "[harness] the API rejected your edited transcript ({reason}); the last accepted transcript was \
                 restored. Error: {error}"
            ));
            self.link.journal("transcript_revert", json!({ "error": error }))?;
            self.edited_pending = false;
            self.save_transcript(true)?;
            self.save_meta()?;
            return Ok(Recovery::Again);
        }
        if e.status == 400 && unpaired(&e.body) && self.repair_tool_pairs()? > 0 {
            return Ok(Recovery::Again);
        }
        let error = clip(&e.body, 1000);
        let refused = matches!(e.status, 400 | 422);
        let about_images = (refused && IMAGE.is_match(&e.body)) || (e.status == 200 && image_input_error(&e.body));
        // A rejected image part poisons every later request, including crash resumes: drop the attachments and keep
        // going rather than losing the run. Each image is replaced by a marker that says so.
        if about_images && self.provider.strip_images(&mut self.items) > 0 {
            if refused {
                self.append_note(&format!(
                    "[harness] the API rejected an attached image (HTTP {}), so every image attached so far was \
                     removed from your transcript. Inspect such files with bash before viewing them. Error: {error}",
                    e.status
                ));
            }
            self.link.journal("image_strip", json!({ "error": error }))?;
            self.save_transcript(true)?;
            self.save_meta()?;
            return Ok(Recovery::Again);
        }
        // Encrypted reasoning only verifies for the model that produced it, e.g. after /model.
        if e.status == 400 && REASONING.is_match(&e.body) && self.provider.strip_reasoning(&mut self.items) > 0 {
            self.append_note(&format!(
                "[harness] the API rejected earlier reasoning items (HTTP 400), so they were removed from your \
                 transcript. Error: {error}"
            ));
            self.link.journal("reasoning_strip", json!({ "error": error }))?;
            self.save_transcript(true)?;
            self.save_meta()?;
            return Ok(Recovery::Again);
        }
        if e.code.as_deref() == Some(USAGE_LIMIT_CODE) {
            let usage = crate::auth::USAGE_URL;
            return Ok(Recovery::End(ending(
                "stopped_usage_limit",
                format!(
                    "Usage limit reached on your ChatGPT plan (or on RustHand's share of it). Manage usage: {usage}"
                ),
            )));
        }
        if context_full(e) {
            return full(self);
        }
        Ok(Recovery::End(ending("error", self.failure_text(e))))
    }

    // ---- summaries ------------------------------------------------------------------------------------------------ //
    /// What the next request is made of.
    fn context<T>(&self, of: impl FnOnce(&Context) -> T) -> T {
        of(&Context {
            items: &self.items,
            model: &self.cfg["model"],
            provider: self.provider.name(),
            prompt: &self.prompt,
            tools: &self.tools(),
        })
    }

    /// The size of the next request in tokens, as well as it is known.
    pub fn context_tokens(&self) -> i64 {
        self.context(|context| context.tokens(&self.meta["compaction_usage"]))
    }

    fn compaction_event(&mut self, kind: &str, fields: Value) -> Result<(), CallError> {
        self.link.journal(kind, fields.clone())?;
        self.link.observe(kind, fields);
        Ok(())
    }

    /// Replace older messages by a summary, when that is switched on and the context has grown past its threshold (or
    /// `force`). Returns whether it did. On any failure the original history stays.
    pub fn compact_context(&mut self, force: bool) -> Result<bool, CallError> {
        let settings = compaction::settings(&self.cfg);
        if !settings.enabled {
            return Ok(false);
        }
        let before = self.context_tokens();
        if !force && compaction::threshold(&self.cfg, &settings).is_none_or(|limit| before <= limit) {
            return Ok(false);
        }
        let Some(prepared) = compaction::prepare(&self.items, settings.keep_recent_tokens) else {
            return Ok(false);
        };
        self.control.check()?;
        let original_sha = self.transcript_sha.clone();
        let reason = if force { "overflow" } else { "threshold" };
        self.link.observe("compaction_start", json!({"tokens_before": before, "reason": reason}));
        // the summary's own call must not count as the conversation's last request
        let (last_context, context_est) = (self.meta["last_context_tokens"].clone(), self.context_est);
        self.link.compacting = true;
        let made = self.summarize(&prepared);
        self.link.compacting = false;
        self.meta["last_context_tokens"] = last_context;
        self.context_est = context_est;
        self.save_meta()?;
        let summary = match made {
            Ok(Ok(summary)) => summary,
            // Keep the error out of model context; the person's original history remains authoritative.
            Ok(Err(why)) => {
                self.compaction_event("compaction_failed", json!({ "error": why }))?;
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        self.control.check()?;
        let summary = self.provider.user(&[text_part(&format!("{PREFIX}{summary}{SUFFIX}"))]);
        let replacement = [vec![summary], prepared.kept].concat();
        if compaction::estimate_all(&replacement) >= compaction::estimate_all(&self.items) {
            let error = json!({"error": "the summary would not reduce the context"});
            self.compaction_event("compaction_failed", error)?;
            return Ok(false);
        }
        // A concurrent transcript edit must win over the summary of the old version.
        self.load_transcript_if_edited("before the call")?;
        if self.transcript_sha != original_sha {
            let error = json!({"error": "the transcript changed while summarizing; kept the edit"});
            self.compaction_event("compaction_failed", error)?;
            return Ok(false);
        }
        let name = format!("compaction-{:04}-{}.json", self.count("turn"), &uuid4_hex()[..8]);
        let archive = self.out_dir.join(name);
        write_json(&archive, &json!({"items": self.items})).map_err(|e| local_error("the archive", e))?;
        let traced = self.link.trace.edit(self.link.turn, "compaction", &self.items, &replacement);
        traced.map_err(|e| local_error("the call trace", e))?;
        let original = std::mem::replace(&mut self.items, replacement);
        self.request_ends.clear();
        if let Some(meta) = self.meta.as_object_mut() {
            meta.shift_remove("compaction_usage");
        }
        let after = self.context_tokens();
        self.context_est = Some(after);
        self.edited_pending = true;
        self.save_transcript(true)?;
        self.save_meta()?;
        self.compaction_event(
            "compaction",
            json!({"tokens_before": before, "estimated_tokens_after": after, "old_items": original.len(),
                "new_items": self.items.len(), "archive": archive.to_string_lossy(), "reason": reason}),
        )?;
        Ok(true)
    }

    /// Ask the model for the summary. `Ok(Err(..))` says why there is none; `Err` ends the turn.
    fn summarize(&mut self, prepared: &compaction::Prepared) -> Result<Result<String, String>, CallError> {
        let mut parts = Vec::new();
        for (items, previous, split) in
            [(&prepared.history, prepared.previous.as_str(), false), (&prepared.prefix, "", true)]
        {
            if items.is_empty() && (previous.is_empty() || split) {
                continue;
            }
            let content = compaction::prompt(items, self.provider.name(), previous, split);
            let items = vec![self.provider.user(&[text_part(&content)])];
            let mut cap = whole(&self.cfg["max_output_tokens"]).unwrap_or(16384);
            if let Some(window) = whole(&self.cfg["context_window"]) {
                let used = compaction::estimate_all(&items) + compaction::estimate(&SYSTEM.into());
                cap = cap.min(window - used - 1024);
            }
            if cap < 256 {
                return Ok(Err("not enough context space to generate a summary".into()));
            }
            let mut cfg = self.cfg.clone();
            if let Some(extra) = cfg["request_extra"].as_object_mut() {
                for key in [
                    "tools",
                    "tool_choice",
                    "parallel_tool_calls",
                    "messages",
                    "input",
                    "system",
                    "instructions",
                    "max_tokens",
                    "max_completion_tokens",
                    "max_output_tokens",
                    "response_format",
                    "text",
                ] {
                    extra.shift_remove(key);
                }
            }
            cfg["max_output_tokens"] = cap.into();
            cfg["mid_turn_steering"] = "off".into();
            cfg["parallel_tool_calls"] = true.into();
            let reply = match self.call_model(Some(&Request { cfg, prompt: SYSTEM.into(), items })) {
                Ok(reply) => reply,
                Err(CallError::Model(e)) => return Ok(Err(self.failure_text(&e))),
                Err(e @ (CallError::NeedLogin(_) | CallError::Network(_))) => return Ok(Err(e.to_string())),
                Err(e) => return Err(e),
            };
            self.account(&reply)?;
            let digest = self.provider.digest(&reply, false);
            let said = digest.text.trim();
            if reply.status != "completed" || !digest.calls.is_empty() || said.is_empty() || declined(&reply) {
                let why = "the summary was empty, incomplete, refused, or contained tool calls";
                return Ok(Err(why.into()));
            }
            let heading = if split { "## Current Task (Early Messages)\n" } else { "" };
            parts.push(format!("{heading}{said}"));
        }
        Ok(Ok(parts.join("\n\n")))
    }
}

fn declined(reply: &Reply) -> bool {
    truthy(&reply.refusal) || reply.stop_reason == "refusal" || refused_in(&reply.output)
}

/// Run the session in `root` headless, as a process of its own does: a crash is recorded in the session. Returns the
/// exit code.
pub fn run_session(root: &Path) -> i32 {
    let mut agent = match Agent::new(root) {
        Ok(agent) => agent,
        Err(e) => {
            eprintln!("{}: the session in {} could not be opened: {e}", brand::COMMAND, root.display());
            return 1;
        }
    };
    let ran = catch_unwind(AssertUnwindSafe(|| agent.run()));
    let why = match ran {
        Ok(Ok(code)) => return code,
        Ok(Err(e @ RunError::Busy(_))) => {
            // Another process owns the session. Its files are current; this process loaded nothing to save.
            agent.link.log(&format!("not started: {e}"));
            return 2;
        }
        Ok(Err(RunError::Stopped(e))) => format!("{}: {e}", e.type_name()),
        Err(panic) => {
            let said = panic.downcast_ref::<String>().map(String::as_str);
            format!("panic: {}", said.or(panic.downcast_ref::<&str>().copied()).unwrap_or("no message"))
        }
    };
    agent.link.log(&format!("crash:\n{why}"));
    agent.meta["status"] = "error".into();
    agent.add("crashes", 1);
    agent.meta["finish_summary"] = "harness process crashed; see .state/last_error.txt".into();
    if agent.state_loaded {
        let _ = agent.save_transcript(false).and_then(|()| agent.save_meta());
    }
    let _ = std::fs::write(agent.state_dir.join("last_error.txt"), why + "\n");
    1
}

/// The session a headless process works on when it is told none.
pub fn session_from_env() -> std::path::PathBuf {
    let set = [brand::SESSION_ENV, brand::UPSTREAM_SESSION_ENV].into_iter().filter_map(std::env::var_os);
    set.filter(|v| !v.is_empty()).map(Into::into).next().unwrap_or_else(|| "/rusthand".into())
}

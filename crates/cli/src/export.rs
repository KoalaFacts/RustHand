//! A session's history from its journal, for the resume replay and the exports.
//!
//! The journal records everything that happened, including what the model later cut from its own context. Attached
//! images are stored in the session's images/ directory in the order they were sent; each user entry says how many it
//! carried.

use crate::context::unix_lines;
use crate::headless::short_count;
use crate::session::{info, transcript_items, Info};
use base64::Engine;
use pulldown_cmark::{html::push_html, CowStr, Event, Options, Parser, Tag};
use rusthand_runtime::brand::VERSION;
use rusthand_runtime::images::image_mime;
use rusthand_runtime::pyjson::{dumps, loads};
use rusthand_runtime::util::{clip, commas, local_time, py_str, read_json, truthy};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

const MOST_OUTPUT_LINES: usize = 400;
/// The largest image put into a page.
const MOST_IMAGE_BYTES: usize = 8_000_000;
/// Before 0.1 upstream's journal kept this many characters of a reply, and 3000 of a call's arguments.
const OLD_TEXT_CUT: usize = 4000;
const OLD_ARGS_CUT: usize = 3000;

pub fn journal(dir: &Path) -> Vec<Value> {
    let raw = std::fs::read(dir.join("log").join("journal.jsonl")).unwrap_or_default();
    String::from_utf8_lossy(&raw).lines().filter_map(|line| loads(line).ok()).filter(Value::is_object).collect()
}

/// Calls and replies still in transcript.json, by what the old journal kept of them, to make those whole again.
#[derive(Default)]
struct Known {
    args: HashMap<String, Value>,
    texts: HashMap<String, String>,
}

impl Known {
    fn in_transcript(dir: &Path) -> Known {
        let mut known = Known::default();
        for item in transcript_items(dir) {
            if let (true, Some(parts)) = (item["role"] == "assistant", item["content"].as_array()) {
                let text: String = parts.iter().filter_map(|c| c["text"].as_str()).collect();
                let kept = clip(&text, OLD_TEXT_CUT);
                if kept.len() < text.len() {
                    known.texts.insert(kept.into(), text);
                }
            }
            if let Some(args) = item["arguments"].as_str().and_then(|a| loads(a).ok()).filter(Value::is_object) {
                known.args.insert(clip(&dumps(&args), OLD_ARGS_CUT).into(), args);
            }
        }
        known
    }

    /// A call's arguments from the journal. One that was cut and is no longer in the transcript is read as far as its
    /// first value goes (`_partial`).
    fn arguments(&self, raw: &str) -> Value {
        if let Ok(args) = loads(if raw.is_empty() { "{}" } else { raw }) {
            return if args.is_object() { args } else { json!({}) };
        }
        if let Some(args) = self.args.get(raw) {
            return args.clone();
        }
        let first = raw.strip_prefix("{\"").and_then(|rest| rest.split_once("\": \""));
        if let Some((name, body)) = first.filter(|(name, _)| name.chars().all(|c| c.is_alphanumeric() || c == '_')) {
            // back off past a half-written escape at the cut
            let cuts = body.char_indices().rev().map(|(i, _)| i).take(7);
            for end in std::iter::once(body.len()).chain(cuts) {
                if let Ok(value) = loads(&format!("\"{}\"", &body[..end])) {
                    return json!({ name: value, "_partial": true });
                }
            }
        }
        json!({ "_truncated": raw })
    }
}

/// A message as the person wrote it: without the context put before the first one (only there; a "</context>" inside
/// a pasted text stays).
pub fn user_text(text: &str) -> &str {
    match text.starts_with("<context>") {
        true => text.split_once("</context>").map_or("", |(_, said)| said).trim(),
        false => text.trim(),
    }
}

/// What happened, in order. Each entry has a `kind`: user, shared, assistant, reasoning, bash (or another tool's
/// name), finish, edit, compaction, compaction_failed, interrupt, refusal, changes, step, turn_end. A rewind takes back
/// everything from the message it went back before.
pub fn timeline(dir: &Path) -> Vec<Value> {
    let known = Known::in_transcript(dir);
    let mut out: Vec<Value> = Vec::new();
    let mut pending: Option<Value> = None;
    for event in journal(dir) {
        let kind = event["kind"].as_str().unwrap_or_default();
        let text = || py_or_empty(&event["text"]);
        if matches!(kind, "user" | "interrupt" | "assistant" | "rewind") {
            // a tool call that never got a result
            out.extend(pending.take().map(|mut call| {
                call["stopped"] = (kind == "interrupt").into();
                call
            }));
        }
        let with = |keys: &[&str]| {
            let mut entry = Map::from_iter([("kind".to_string(), json!(kind))]);
            entry.extend(keys.iter().map(|k| (k.to_string(), event[*k].clone())));
            Value::Object(entry)
        };
        let entry = match kind {
            "user" if truthy(&event["context_only"]) => json!({"kind": "shared", "text": text()}),
            "user" => json!({"kind": kind, "text": user_text(&text()), "queued": truthy(&event["queued"]),
                "images": event["images"].as_i64().unwrap_or(0), "ts": event["ts"]}),
            "assistant" => {
                let kept = text();
                let cut = kept.chars().count() == OLD_TEXT_CUT;
                let whole = known.texts.get(&kept).filter(|_| cut);
                json!({"kind": kind, "text": whole.unwrap_or(&kept), "partial": cut && whole.is_none(),
                    "ts": event["ts"]})
            }
            "tool_call" => {
                out.extend(pending.take());
                let args = known.arguments(event["args"].as_str().unwrap_or_default());
                if event["tool"] != "finish" {
                    pending = Some(json!({"kind": py_str(&event["tool"]), "args": args, "result": null}));
                    continue;
                }
                // recorded while the model ended a task with a call of its own
                json!({"kind": "finish", "summary": py_or_empty(&args["summary"]),
                    "partial": truthy(&args["_partial"]), "ts": event["ts"]})
            }
            "tool_result" => match pending.take_if(|call| call["kind"] == event["tool"]) {
                Some(mut call) => {
                    call["result"] = event;
                    call
                }
                None => continue,
            },
            "transcript_edit" => {
                let mut entry = json!({"kind": "edit", "you": event["when"] == "between turns",
                    "before": event["items_before"], "after": event["items_after"]});
                for key in ["tokens_before", "tokens_after_est", "images_before", "images_after", "viewed"] {
                    entry[key] = event[key].clone();
                }
                entry
            }
            "compaction" | "compaction_failed" => {
                with(&["tokens_before", "estimated_tokens_after", "error", "archive"])
            }
            "interrupt" => with(&["ts"]),
            "reasoning" => json!({"kind": kind, "text": text(), "ts": event["ts"]}),
            "changes" => {
                // the files a turn changed, as the web interface recorded them
                let files = Some(event["files"].clone()).filter(truthy).unwrap_or_else(|| json!([]));
                json!({"kind": kind, "files": files, "commit": event["commit"], "to": event["to"]})
            }
            "rewind" => {
                let said = |e: &Value| e["kind"] == "user" && e["queued"] != true;
                let mut starts = out.iter().enumerate().filter(|(_, e)| said(e)).map(|(i, _)| i);
                let keep = starts.nth(event["users"].as_u64().unwrap_or(0) as usize).unwrap_or(out.len());
                out.truncate(keep);
                continue;
            }
            "refusal" => with(&["details"]),
            "turn_end" => json!({"kind": kind, "status": event["status"],
                "summary": event.get("summary").unwrap_or(&json!("")), "ts": event["ts"]}),
            "model_call" => {
                let mut entry = with(&["model", "input_tokens", "cached_tokens", "output_tokens"]);
                entry["kind"] = "step".into();
                entry
            }
            _ => continue,
        };
        out.push(entry);
    }
    out.extend(pending);
    out
}

fn py_or_empty(v: &Value) -> String {
    if v.is_null() {
        String::new()
    } else {
        py_str(v)
    }
}

/// A command's full output from its file, without the "$ command" line the file starts with.
pub fn bash_output(entry: &Value) -> String {
    let Some(raw) = entry["result"]["output"].as_str().and_then(|path| std::fs::read(path).ok()) else {
        return String::new();
    };
    let text = unix_lines(&raw);
    let command = entry["args"]["command"].as_str().map(|c| format!("$ {c}\n"));
    match command.as_ref().and_then(|c| text.strip_prefix(c.as_str())) {
        Some(output) => output.into(),
        None => text.split_once('\n').map_or(text.as_str(), |(_, rest)| rest).into(),
    }
}

/// The lines of an output, its middle left out when there are more than `most`.
fn some_lines(output: &str, most: usize) -> Vec<String> {
    let lines: Vec<&str> = output.trim_end_matches('\n').lines().collect();
    if lines.len() <= most {
        return lines.into_iter().map(String::from).collect();
    }
    let half = most / 2;
    let gap = format!("… {} lines …", lines.len() - most);
    let ends = [&lines[..half], &[gap.as_str()], &lines[lines.len() - half..]].concat();
    ends.into_iter().map(String::from).collect()
}

// ---- images ------------------------------------------------------------------------------------------------------- //
/// The images sent in a session, in order.
pub fn stored_images(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir.join("images")).into_iter().flatten().flatten();
    let mut paths: Vec<PathBuf> = entries.map(|e| e.path()).collect();
    paths.sort();
    paths
}

/// Keep an image under the next number.
pub fn store_image(dir: &Path, data: &[u8]) -> std::io::Result<PathBuf> {
    let folder = dir.join("images");
    std::fs::create_dir_all(&folder)?;
    let extension = match image_mime(data) {
        Some("image/png") => "png",
        Some("image/jpeg") => "jpg",
        Some("image/gif") => "gif",
        Some("image/webp") => "webp",
        _ => "bin",
    };
    let number = |p: &PathBuf| p.file_stem()?.to_str()?.parse::<u32>().ok();
    let mut next = stored_images(dir).iter().filter_map(number).max().unwrap_or(0) + 1;
    loop {
        let path = folder.join(format!("{next:04}.{extension}"));
        match std::fs::File::create_new(&path) {
            Ok(mut file) => return file.write_all(data).map(|()| path),
            // another writer may have chosen this number meanwhile
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => next += 1,
            Err(e) => return Err(e),
        }
    }
}

// ---- notes in one line -------------------------------------------------------------------------------------------- //
/// What a context edit did, in tokens: "48.2K → ≈9.6K tokens (-80%)"; in items when no request has reported usage.
pub fn edit_note(edit: &Value) -> String {
    let (before, after) = (edit["tokens_before"].as_f64().unwrap_or(0.0), edit["tokens_after_est"].as_f64());
    let mut note = match after {
        Some(after) if before != 0.0 => {
            let change = 100.0 * (after - before) / before;
            format!("{} → ≈{} tokens ({change:+.0}%)", short_count(before), short_count(after))
        }
        _ => format!("{} → {} items", py_str(&edit["before"]), py_str(&edit["after"])),
    };
    let count = |key: &str| edit[key].as_i64().unwrap_or(0);
    let images = count("images_after") - count("images_before");
    if images != 0 {
        note += &format!(" · {images:+} image{}", if images.abs() == 1 { "" } else { "s" });
    }
    note
}

/// The images a model put into its context to view them: "2 images · 1400×954, 1400×954".
pub fn viewed_note(viewed: &Value) -> String {
    let viewed = viewed.as_array().map(Vec::as_slice).unwrap_or_default();
    let size = |v: &Value| match truthy(&v["w"]) {
        true => format!("{}×{}", v["w"], v["h"]),
        false => format!("{} KB", v["kb"].as_i64().unwrap_or(0)),
    };
    let shown: Vec<String> = viewed.iter().take(3).map(size).collect();
    let more = if viewed.len() > 3 { format!(", +{}", viewed.len() - 3) } else { String::new() };
    let plural = if viewed.len() == 1 { "" } else { "s" };
    format!("{} image{plural} · {}{more}", viewed.len(), shown.join(", "))
}

pub fn compaction_note(event: &Value) -> String {
    if truthy(&event["error"]) {
        return format!("Context compaction skipped: {}", py_str(&event["error"]));
    }
    let count = |key: &str| commas(event[key].as_i64().unwrap_or(0));
    let (before, after) = (count("tokens_before"), count("estimated_tokens_after"));
    format!("Context compacted: {before} → ~{after} tokens; original transcript archived")
}

// ---- Markdown ----------------------------------------------------------------------------------------------------- //
fn config_of(dir: &Path) -> Value {
    read_json(&dir.join("config.json")).ok().flatten().unwrap_or_default()
}

/// A session that is only partly there is still exported.
fn about(dir: &Path) -> (Option<Info>, String) {
    let info = info(dir);
    let title = info.as_ref().map(|i| i.title.clone()).filter(|t| !t.is_empty());
    let id = || dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    (info, title.unwrap_or_else(id))
}

/// The whole session as Markdown: every message, command, output, patch and context edit, including what the model
/// later removed from its own context.
pub fn markdown(dir: &Path) -> String {
    const FENCE: &str = "````";
    let (info, title) = about(dir);
    let (data, meta) = info.map(|i| (i.data, i.meta)).unwrap_or_default();
    let cfg = config_of(dir);
    let provider = cfg["provider"].as_str().unwrap_or("openai-responses");
    let mut out = vec![
        format!("# {title}"),
        String::new(),
        format!(
            "RustHand session `{}` · {} · {provider} {} · started {}",
            dir.file_name().unwrap_or_default().to_string_lossy(),
            py_str(&data["cwd"]),
            py_str(&cfg["model"]),
            py_str(&data["created"])
        ),
        String::new(),
    ];
    let known = Known::in_transcript(dir);
    let mut console = false; // a command's block is open until its result
    for event in journal(dir) {
        let kind = event["kind"].as_str().unwrap_or_default();
        let mut add = |lines: &[&str]| out.extend(lines.iter().map(|l| l.to_string()));
        if console && matches!(kind, "user" | "assistant" | "tool_call" | "transcript_edit" | "interrupt") {
            add(&[FENCE, ""]);
            console = false;
        }
        let text = py_or_empty(&event["text"]);
        match kind {
            "user" if truthy(&event["context_only"]) => {
                add(&["## You (shared)", "", &format!("{FENCE}text"), &text, FENCE, ""]);
            }
            "user" => {
                let queued = if truthy(&event["queued"]) { " (queued while the model worked)" } else { "" };
                add(&[&format!("## You{queued}"), "", user_text(&text), ""]);
            }
            "assistant" if !text.is_empty() => add(&["## Model", "", &text, ""]),
            "tool_call" => {
                let args = known.arguments(event["args"].as_str().unwrap_or_default());
                match event["tool"].as_str() {
                    Some("bash") => {
                        add(&[&format!("{FENCE}console"), &format!("$ {}", py_or_empty(&args["command"]))]);
                        if let Some(reported) = args["reported"].as_str() {
                            add(&[&format!("(reported as: {reported})")]);
                        }
                        console = true;
                    }
                    Some("apply_patch") => {
                        add(&[&format!("{FENCE}diff"), py_or_empty(&args["patch"]).trim(), FENCE, ""]);
                    }
                    Some("finish") => add(&[&format!("**Finished:** {}", py_or_empty(&args["summary"])), ""]),
                    _ => add(&[&format!("`{}` {}", py_str(&event["tool"]), dumps(&args)), ""]),
                }
            }
            "tool_result" if event["tool"] == "bash" => {
                if !console {
                    add(&[&format!("{FENCE}console")]);
                }
                let output = event["output"].as_str().and_then(|path| std::fs::read(path).ok());
                let output = output.map(|raw| unix_lines(&raw)).unwrap_or_default();
                let output = output.split_once('\n').map_or(output.as_str(), |(_, rest)| rest);
                let status = match truthy(&event["killed"]) {
                    true => "killed (timeout)".into(),
                    false => format!("exit {}", py_str(&event["exit_code"])),
                };
                let lines = some_lines(output, 60);
                add(&lines.iter().map(String::as_str).collect::<Vec<_>>());
                add(&[&format!("[{status}, {}s]", py_str(&event["duration_s"])), FENCE, ""]);
                console = false;
            }
            "transcript_edit" if truthy(&event["viewed"]) => {
                add(&[&format!("> ◉ The model viewed {}", viewed_note(&event["viewed"])), ""]);
            }
            "transcript_edit" => {
                let who = if event["when"] == "between turns" { "You edited" } else { "The model edited" };
                let mut edit = event.clone();
                edit["before"] = event["items_before"].clone();
                edit["after"] = event["items_after"].clone();
                add(&[&format!("> ↺ {who} the context: {}", edit_note(&edit)), ""]);
            }
            "interrupt" => add(&["> ⏹ interrupted", ""]),
            _ => {}
        }
    }
    if console {
        out.extend([FENCE.to_string(), String::new()]);
    }
    if truthy(&meta) {
        let count = |key: &str| meta[key].as_i64().unwrap_or(0);
        let share = if count("input_tokens") > 0 {
            100.0 * count("cached_tokens") as f64 / count("input_tokens") as f64
        } else {
            0.0
        };
        let cost = match meta["cost_known"] == false {
            true => "cost unknown".to_string(),
            false => format!("${:.2} at API prices", meta["cost_usd"].as_f64().unwrap_or(0.0)),
        };
        // an agent program does not say how many it made
        let calls = match crate::agentcli::by_id(provider) {
            Some(_) => String::new(),
            None => format!("{} model calls · ", count("model_calls")),
        };
        let line = format!(
            "{calls}{} tool calls · input {} tokens ({share:.0}% cached) · output {} · {cost}",
            count("tool_calls"),
            commas(count("input_tokens")),
            commas(count("output_tokens"))
        );
        out.extend(["---".to_string(), String::new(), line, String::new()]);
    }
    out.join("\n")
}

// ---- HTML --------------------------------------------------------------------------------------------------------- //
const CSS: &str = include_str!("../assets/export.css");

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out += "&amp;",
            '<' => out += "&lt;",
            '>' => out += "&gt;",
            '"' => out += "&quot;",
            '\'' => out += "&#x27;",
            c => out.push(c),
        }
    }
    out
}

/// Whether a page may link to an address: nothing that runs or opens a local file. Browsers ignore case, white space
/// and control characters in a scheme.
fn safe_link(url: &str) -> bool {
    let plain: String =
        url.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect::<String>().to_lowercase();
    !["javascript:", "vbscript:", "file:", "data:"].iter().any(|scheme| plain.starts_with(scheme))
}

/// Markdown as HTML. HTML in the text is shown, never used.
pub fn render_markdown(text: &str) -> String {
    let link = |url: CowStr<'static>| if safe_link(&url) { url } else { CowStr::Borrowed("") };
    let events =
        Parser::new_ext(text, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH).map(|event| match event {
            Event::Html(html) | Event::InlineHtml(html) => Event::Text(html),
            Event::Start(Tag::Link { link_type, dest_url, title, id }) => {
                Event::Start(Tag::Link { link_type, dest_url: link(dest_url.into_static()), title, id })
            }
            Event::Start(Tag::Image { link_type, dest_url, title, id }) => {
                Event::Start(Tag::Image { link_type, dest_url: link(dest_url.into_static()), title, id })
            }
            other => other,
        });
    let mut out = String::new();
    push_html(&mut out, events);
    out
}

fn picture(path: &Path) -> String {
    let Ok(data) = std::fs::read(path) else { return String::new() };
    let Some(mime) = image_mime(&data).filter(|_| data.len() <= MOST_IMAGE_BYTES) else { return String::new() };
    let name = escape(&path.file_name().unwrap_or_default().to_string_lossy());
    let data = base64::engine::general_purpose::STANDARD.encode(data);
    format!("<img class=\"att\" alt=\"{name}\" src=\"data:{mime};base64,{data}\">")
}

fn tool(ok: bool, name: &str, arg: &str, side: &str, body: &str) -> String {
    let class = if ok { "" } else { "bad" };
    format!(
        "<div class=\"entry\"><details class=\"tool {class}\"><summary><span class=\"dot\">●</span><span \
         class=\"name\">{}</span><span class=\"arg\">{}</span><span class=\"side\">{}</span></summary><div \
         class=\"body\">{body}</div></details></div>",
        escape(name),
        escape(arg),
        escape(side)
    )
}

fn diff(patch: &str) -> String {
    let shown = patch.lines().filter(|line| !["*** Begin Patch", "*** End Patch"].contains(line));
    let row = |line: &str| {
        let class = match line {
            l if l.starts_with("***") || l.starts_with("@@") => "f",
            l if l.starts_with('+') => "a",
            l if l.starts_with('-') => "d",
            _ => "",
        };
        format!("<div class=\"{class}\">{}</div>", if line.is_empty() { " ".into() } else { escape(line) })
    };
    format!("<div class=\"diff\">{}</div>", shown.map(row).collect::<String>())
}

fn note(text: &str) -> String {
    format!("<div class=\"note\">{}</div>", escape(text))
}

/// The session as a web page that needs nothing beside it.
pub fn html(dir: &Path) -> String {
    let (info, title) = about(dir);
    let (data, meta) = info.map(|i| (i.data, i.meta)).unwrap_or_default();
    let cfg = config_of(dir);
    let cwd = PathBuf::from(data["cwd"].as_str().unwrap_or("/"));
    let mut images = stored_images(dir).into_iter();
    let entries: Vec<String> = timeline(dir).iter().filter_map(|e| entry_html(e, &cwd, &mut images)).collect();
    let mut stats = Vec::new();
    if truthy(&meta) {
        let count = |key: &str| meta[key].as_i64().unwrap_or(0);
        let input = count("input_tokens");
        let cached = match input {
            0 => "–".to_string(),
            _ => format!("{:.0}%", 100.0 * count("cached_tokens") as f64 / input as f64),
        };
        let plan = meta["auth"] == "chatgpt";
        let cost = match meta["cost_known"] == false {
            true => "unknown".to_string(),
            false => format!("{}${:.2}", if plan { "≈" } else { "" }, meta["cost_usd"].as_f64().unwrap_or(0.0)),
        };
        stats = vec![
            ("Model calls", count("model_calls").to_string()),
            ("Tool calls", count("tool_calls").to_string()),
            ("Input tokens", commas(input)),
            ("Cached", cached),
            ("Output tokens", commas(count("output_tokens"))),
            (if plan { "Cost at API prices" } else { "Cost" }, cost),
            ("Context edits", count("transcript_edits").to_string()),
        ];
    }
    let stat = |(name, value): &(&str, String)| format!("<div class=\"stat\"><b>{}</b>{name}</div>", escape(value));
    let created = py_or_empty(&data["created"]).replace('T', " ");
    let title = escape(&title);
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width, initial-scale=1\"><title>{title} · RustHand</title><style>{CSS}</style></head>\
         <body><main><header><h1>{title}</h1><div class=\"meta\">{} · {} · {} · started {}</div></header><div \
         class=\"stats\">{}</div>{}<footer>Exported from RustHand {VERSION} on {} · session {}</footer></main></body>\
         </html>\n",
        escape(&py_or_empty(&cfg["model"])),
        escape(&py_or_empty(&cfg["reasoning_effort"])),
        escape(&py_or_empty(&data["cwd"])),
        escape(clip(&created, 16)),
        stats.iter().map(stat).collect::<String>(),
        entries.join("\n"),
        local_time("%Y-%m-%d %H:%M"),
        escape(&dir.file_name().unwrap_or_default().to_string_lossy()),
    )
}

fn entry_html(e: &Value, cwd: &Path, images: &mut impl Iterator<Item = PathBuf>) -> Option<String> {
    let text = |key: &str| py_or_empty(&e[key]);
    let result = &e["result"];
    let argument = |key: &str| {
        let args = &e["args"];
        py_or_empty(if truthy(&args[key]) { &args[key] } else { &args["_truncated"] })
    };
    let relative = |path: &str| match Path::new(path).strip_prefix(cwd) {
        Ok(inside) => inside.display().to_string(),
        Err(_) => path.to_string(),
    };
    let fine = result["ok"] != false;
    Some(match e["kind"].as_str()? {
        "user" => {
            let count = e["images"].as_u64().unwrap_or(0) as usize;
            let pictures: String = images.take(count).map(|p| picture(&p)).collect();
            let queued = if e["queued"] == true { " · sent while the model worked" } else { "" };
            let said = escape(&text("text"));
            format!(
                "<div class=\"entry\"><div class=\"label\">You{queued}</div><div class=\"you\">{said}</div>{pictures}\
                 </div>"
            )
        }
        "shared" => format!(
            "<div class=\"entry\"><div class=\"label\">You · shared output</div><pre class=\"out\">{}</pre></div>",
            escape(&text("text"))
        ),
        "assistant" => format!("<div class=\"entry reply\">{}</div>", render_markdown(&text("text"))),
        "bash" => {
            let command = argument("command");
            let killed = truthy(&result["killed"]);
            let side = match (result.is_null(), killed) {
                (true, _) => "interrupted".to_string(),
                (_, true) => "killed (timeout)".into(),
                _ => format!("exit {}", py_str(&result["exit_code"])),
            };
            let took = Some(&result["duration_s"]).filter(|d| !d.is_null()).map(|d| format!(" · {}s", py_str(d)));
            let lines = some_lines(&bash_output(e), MOST_OUTPUT_LINES);
            let mut body = format!("<pre class=\"out\"><code>$ {}</code></pre>", escape(&command));
            if let Some(reported) = e["args"]["reported"].as_str() {
                body += &format!("<pre class=\"out\">(reported as: {})</pre>", escape(reported));
            }
            if !lines.is_empty() {
                body += &format!("<pre class=\"out\">{}</pre>", escape(&lines.join("\n")));
            }
            let first = command.lines().next().unwrap_or_default();
            tool(result["exit_code"] == 0 && !killed, "Bash", first, &(side + &took.unwrap_or_default()), &body)
        }
        "apply_patch" => {
            let patch = argument("patch");
            let named = |line: &str| {
                let heads = ["*** Update File:", "*** Add File:", "*** Delete File:"];
                heads.iter().find_map(|head| line.strip_prefix(head)).map(|f| f.trim().to_string())
            };
            let recorded = result["files"].as_array().filter(|f| !f.is_empty());
            let files: Vec<String> = match recorded {
                Some(files) => files.iter().map(|f| relative(&py_str(f))).collect(),
                None => patch.lines().filter_map(named).map(|f| relative(&f)).collect(),
            };
            let count = |sign: char| patch.lines().filter(|l| l.starts_with(sign)).count();
            let mut body = diff(&patch);
            if !fine {
                body += &format!("<pre class=\"out\">{}</pre>", escape(&py_or_empty(&result["error"])));
            }
            tool(fine, "Edit", &files.join(", "), &format!("+{} −{}", count('+'), count('-')), &body)
        }
        "view_image" => {
            let path = if truthy(&result["path"]) { py_str(&result["path"]) } else { argument("path") };
            let body = if fine { picture(Path::new(&path)) } else { String::new() };
            tool(fine, "View", &relative(&path), "", &body)
        }
        "finish" => {
            let cut = match e["partial"] == true {
                true => "<p class=\"note\">… the rest of this reply was not kept in the log</p>",
                false => "",
            };
            format!("<div class=\"entry done reply\">{}{cut}</div>", render_markdown(&text("summary")))
        }
        "edit" if truthy(&e["viewed"]) => tool(true, "View", &viewed_note(&e["viewed"]), "", ""),
        "edit" => {
            let who = if e["you"] == true { "You edited the context" } else { "The model edited its context" };
            note(&format!("✂ {who}: {}", edit_note(e)))
        }
        "compaction" | "compaction_failed" => note(&compaction_note(e)),
        "interrupt" => note("Interrupted"),
        "refusal" => note("The model declined to continue"),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_and_unsafe_links_in_markdown_do_nothing() {
        let shown = render_markdown("<script>alert(1)</script>\n\na <b onclick=x>b</b> `c<d`");
        assert!(!shown.contains("<script") && !shown.contains("<b ") && shown.contains("&lt;script&gt;"), "{shown}");
        let bad = ["javascript:alert(1)", "JaVaScRiPt:x", "&#106;avascript:x", "data:text/html,x", "file:///etc/x"];
        for url in bad {
            let shown = render_markdown(&format!("[a]({url}) ![b]({url})")).to_lowercase();
            assert!(!shown.contains("script:") && !shown.contains("data:") && !shown.contains("file:"), "{shown}");
        }
        assert!(render_markdown("[a](https://x.example/)").contains("href=\"https://x.example/\""));
        assert!(render_markdown("| a |\n|---|\n| ~~b~~ |").contains("<td><del>b</del></td>"));
    }

    #[test]
    fn images_are_numbered_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let png = b"\x89PNG\r\n\x1a\n____";
        for want in ["0001.png", "0002.png"] {
            assert_eq!(store_image(dir.path(), png).unwrap(), dir.path().join("images").join(want));
        }
        std::fs::write(dir.path().join("images").join("0041.jpg"), "").unwrap();
        assert!(store_image(dir.path(), b"?").unwrap().ends_with("0042.bin"));
        assert_eq!(stored_images(dir.path()).len(), 4);
    }
}

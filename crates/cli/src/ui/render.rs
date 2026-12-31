//! What the agent does, as the person sees it: their messages on a band, the replies as Markdown, a run of commands as
//! one line, the model's context edits. It only watches: nothing here changes what the model sees.
//!
//! A turn hangs off one vertical line; each step is a branch of it, and the turn's receipt closes it.

use super::log::{Log, Look, Print};
use super::markdown;
use super::meter;
use super::palette::Palette;
use super::phrases::{past_tense, summary};
use super::rich::{beside, gutter, paint, paint_row, rich, wrap_lines, Ink, Rich};
use super::text::{duration, fit, line_width, span, visible, width, Line, Style};
use crate::agentcli::shown;
use crate::export;
use crate::headless::short_count;
use regex::Regex;
use rusthand_runtime::pyjson::dumps_unicode;
use rusthand_runtime::util::{now, py_str, truthy};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::f64::consts::PI;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::LazyLock;

const PIPE: &str = " │";
const BRANCH: &str = " ├─ ";
const CLOSE: &str = " ╰─ ";
/// Tool output, under the thread.
const INDENT: &str = " │    ";
/// Of a failed command's output, and failed commands per run.
const FAILED_LINES: usize = 8;
const FAILED_SHOWN: usize = 3;
/// Of a running command's output, under the activity line.
const TAIL_LINES: usize = 4;
/// Seconds without a byte back before "Waiting for …".
const WAIT_NOTE: f64 = 5.0;
/// Seconds without a word from an agent program before that is shown: one that sends heartbeats does so every 30.
const SILENT_NOTE: f64 = 45.0;
/// The result of a command the person stopped, which never sent one.
const STOPPED: &str = "[stopped]";

/// A line of a command's output as text to show: its colours and other escapes left out, a progress bar as it stands.
pub fn plain_line(line: &str) -> String {
    static ESCAPES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\x1b\[[0-9;?<>=]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][A-Z0-9]",
            r"|[\x00-\x08\x0b-\x1f\x7f\x{80}-\x{9f}]"
        ))
        .expect("a valid pattern")
    });
    let line = line.trim_end_matches('\r').rsplit('\r').next().unwrap_or_default();
    ESCAPES.replace_all(&line.replace('\t', "    "), "").into_owned()
}

/// A command's result as its output, whether it succeeded, and how it ended: "2.0s", "exit 1 · 2.0s".
pub(crate) fn bash_parts(result: &str) -> (&str, bool, String) {
    let (body, tail) = match result.rsplit_once('\n') {
        Some((body, tail)) if tail.starts_with('[') => (body, tail),
        None if result.starts_with('[') => ("", result),
        _ => return (result, false, "not run".into()),
    };
    let ok = tail.starts_with("[exit 0");
    let parts: Vec<&str> = tail.trim_matches(['[', ']']).split(", ").skip(usize::from(ok)).collect();
    (body, ok, parts.join(" · "))
}

/// The last `most` lines of a command's output, where a failure says why; what is left out is counted first.
fn tail_lines(body: &str, most: usize, hint: &str) -> Vec<String> {
    let lines: Vec<&str> = body.trim_end_matches('\n').lines().collect();
    if lines.len() <= most {
        return lines.into_iter().map(String::from).collect();
    }
    let left = lines.len() - most + 1;
    let kept = lines[left..].iter().map(|line| line.to_string());
    std::iter::once(format!("… +{left} earlier lines{hint}")).chain(kept).collect()
}

struct Call {
    args: Value,
    /// `None` while it runs.
    result: Option<String>,
}

impl Call {
    fn command(&self) -> &str {
        self.args["command"].as_str().unwrap_or_default()
    }

    fn stopped(&self) -> bool {
        self.result.as_deref() == Some(STOPPED)
    }

    fn failed(&self) -> bool {
        !self.stopped() && self.result.as_deref().is_some_and(|result| !bash_parts(result).1)
    }
}

/// The shell commands between two other things on the thread.
#[derive(Default)]
struct Run {
    calls: Vec<Call>,
    /// What the running one has written, while the commands are shown whole.
    so_far: String,
}

/// A tool of an agent program. Several can be at work at once.
struct Tool {
    id: String,
    /// `$ command`, or the tool and what it works on.
    shown: String,
    state: State,
    output: String,
}

enum State {
    Open,
    Done,
    Failed(String),
    /// The program did not let its model do it: what is said of that.
    Denied(String),
    Stopped,
}

/// Rows of a run of tools that went well.
const TOOLS_SHOWN: usize = 6;

/// A line for each tool; one that failed or was not allowed stays in sight with the reason. Ctrl-O: all of them, with
/// what they gave.
fn tool_rows(tools: &[Tool], look: &Look) -> Vec<Line> {
    let recent = tools.len().saturating_sub(TOOLS_SHOWN);
    let told = |(i, tool): &(usize, &Tool)| look.expanded || *i >= recent || !matches!(tool.state, State::Done);
    let shown: Vec<&Tool> = tools.iter().enumerate().filter(told).map(|(_, tool)| tool).collect();
    let mut rows = Vec::new();
    let left = tools.len() - shown.len();
    if left > 0 {
        let more = format!("… {left} earlier tool call{} (ctrl+o)", if left == 1 { "" } else { "s" });
        rows.push(row_with(BRANCH, rich(Ink::Dim, more), &Rich::new(), look));
    }
    for tool in shown {
        let lead = if rows.is_empty() { BRANCH } else { " │  " };
        let meta = match &tool.state {
            State::Open => rich(Ink::Accent, "running"),
            State::Done => Rich::new(),
            State::Failed(why) => rich(Ink::Err, why),
            State::Denied(_) => rich(Ink::Warn, "not allowed"),
            State::Stopped => rich(Ink::Dim, "stopped"),
        };
        let mut lines = tool.shown.trim().lines();
        let first = visible(lines.next().unwrap_or_default().into());
        let more = lines.clone().count();
        let note = if more > 0 && !look.expanded {
            format!(" +{more} line{}", if more == 1 { "" } else { "s" })
        } else {
            String::new()
        };
        let beside = if meta.is_empty() { 0 } else { size(&meta) + 2 };
        let room = edge(look).saturating_sub(width(lead) + beside + width(&note)).max(12);
        let parts = match first.strip_prefix("$ ") {
            Some(command) => {
                vec![
                    (Ink::Shell, "$ ".into()),
                    (Ink::Plain, fit(command, room.saturating_sub(2).max(10))),
                    (Ink::Dim, note),
                ]
            }
            None => vec![(Ink::Plain, fit(&first, room)), (Ink::Dim, note)],
        };
        rows.push(row_with(lead, parts, &meta, look));
        if let State::Denied(why) = &tool.state {
            let lead = rich(Ink::Rule, INDENT);
            rows.extend(gutter(&lead, &lead, &rich(Ink::Warn, why), look.columns, look.p));
        }
        if look.expanded {
            const MOST: usize = 500;
            rows.extend(lines.map(|line| output_row(" │  ", &format!("  {line}"), Ink::Plain, look)));
            let output: Vec<&str> = tool.output.trim_end_matches('\n').lines().collect();
            rows.extend(output.iter().take(MOST).map(|line| output_row(INDENT, line, Ink::Dim, look)));
            if output.len() > MOST {
                rows.push(output_row(INDENT, &format!("… +{} lines", output.len() - MOST), Ink::Dim, look));
            }
        } else if let State::Failed(_) = &tool.state {
            let tail = tail_lines(&tool.output, FAILED_LINES, " (ctrl+o)");
            rows.extend(tail.iter().map(|line| output_row(INDENT, line, Ink::Dim, look)));
        }
    }
    rows
}

/// One thing that was printed.
pub struct Block(Content);

enum Content {
    /// The space between two things: the thread, or nothing.
    Gap(bool),
    Text {
        mark: Rich,
        rest: Rich,
        text: Rich,
    },
    Reply {
        first: bool,
        done: bool,
        text: String,
    },
    Message {
        text: String,
        labels: Vec<String>,
    },
    Run(Run),
    Tools(Vec<Tool>),
    Call {
        name: String,
        args: Value,
        meta: Rich,
    },
    Viewed {
        what: String,
        meta: Rich,
    },
    Output {
        lines: Vec<String>,
        status: String,
        ink: Ink,
        thread: bool,
    },
    Built {
        thread: bool,
        build: Box<dyn Fn(&Look) -> Vec<Line>>,
    },
}

impl Print for Block {
    fn rows(&self, look: &Look) -> Vec<Line> {
        let p = look.p;
        match &self.0 {
            Content::Gap(thread) => vec![if *thread { vec![span(p.rule(), PIPE)] } else { Vec::new() }],
            Content::Text { mark, rest, text } => gutter(mark, rest, text, look.columns, p),
            Content::Reply { first, done, text } => {
                let rest = vec![span(p.rule(), " │  ")];
                let mut mark = if *first { vec![span(p.rule(), BRANCH)] } else { rest.clone() };
                if *done {
                    mark.push(span(p.ok(), "✓ "));
                }
                let room = look.columns.saturating_sub(line_width(&mark)).max(10);
                beside(&mark, &rest, markdown::render(text, room, p))
            }
            Content::Message { text, labels } => message_rows(text, labels, look),
            Content::Run(run) if look.expanded => run.whole(look),
            Content::Run(run) => run.summed_up(look),
            Content::Tools(tools) => tool_rows(tools, look),
            Content::Call { name, args, meta } => vec![call_row(BRANCH, name, args, meta, look)],
            Content::Viewed { what, meta } => {
                let parts = vec![(Ink::Accent, "◉ ".into()), (Ink::Plain, what.clone())];
                vec![row_with(BRANCH, parts, meta, look)]
            }
            Content::Output { lines, status, ink, thread } => {
                let indent = if *thread { INDENT } else { "      " };
                let ended = Some((Ink::Err, status)).filter(|(_, status)| !status.is_empty());
                let lines = lines.iter().map(|line| (*ink, line)).chain(ended);
                lines.map(|(ink, line)| output_row(indent, line, ink, look)).collect()
            }
            Content::Built { thread, build } => {
                let lead = vec![span(p.rule(), if *thread { " │  " } else { "  " })];
                let room = look.columns.saturating_sub(line_width(&lead)).max(10);
                beside(&lead, &lead, build(&Look { columns: room, ..*look }))
            }
        }
    }

    fn message(&self) -> bool {
        matches!(self.0, Content::Message { .. })
    }
}

fn output_row(indent: &str, line: &str, ink: Ink, look: &Look) -> Line {
    let room = look.columns.saturating_sub(width(indent) + 1).max(10);
    vec![span(look.p.rule(), indent), span(ink.style(look.p), fit(&plain_line(line), room))]
}

/// A shaded band across the full width sets what the person sent apart from the thread.
fn message_rows(text: &str, labels: &[String], look: &Look) -> Vec<Line> {
    let mut lines: Vec<String> = text.lines().map(plain_line).collect();
    if lines.len() > 12 {
        // the end stays in sight: a question asked after a long paste is there
        let more = format!("… {} more lines", lines.len() - 9);
        lines.splice(6..lines.len() - 3, [more]);
    }
    let mut body = rich(Ink::Bold, lines.join("\n"));
    body.extend(labels.iter().map(|label| (Ink::Dim, format!("\n⎿  {label}"))));
    let mut rows = gutter(&rich(Ink::AccentBold, " › "), &rich(Ink::Plain, "   "), &body, look.columns, look.p);
    for row in &mut rows {
        let free = look.columns.saturating_sub(line_width(row));
        row.push(span(Style::PLAIN, " ".repeat(free)));
        row.iter_mut().for_each(|part| part.style = part.style.on(look.p.band));
    }
    rows
}

/// A tool call in pieces that fit in `room` cells: $ and the command (its first line, cut where the room ends), or the
/// tool's name and arguments.
fn call_parts(name: &str, args: &Value, room: usize) -> Rich {
    if name != "bash" {
        let shown = fit(&dumps_unicode(args), room.saturating_sub(width(name) + 2).max(12));
        return vec![(Ink::Bold, name.into()), (Ink::Plain, format!("({shown})"))];
    }
    let command = args["command"].as_str().unwrap_or_default().trim();
    let more = command.lines().count().saturating_sub(1);
    let mut notes = String::new();
    if more > 0 {
        notes += &format!(" +{more} line{}", if more == 1 { "" } else { "s" });
    }
    if let Some(limit) = args["timeout_s"].as_f64().filter(|limit| *limit > 0.0) {
        notes += &format!(" · timeout {}", duration(limit));
    }
    let room = room.saturating_sub(2 + width(&notes)).max(12);
    // whole: what runs must not be able to hide a part of itself
    let first = visible(command.lines().next().unwrap_or_default().into());
    vec![(Ink::Shell, "$ ".into()), (Ink::Plain, fit(&first, room)), (Ink::Dim, notes)]
}

/// The right edge of a very wide terminal is taken as column 110, so that how a call ended stays within sight of it.
fn edge(look: &Look) -> usize {
    look.columns.min(110).saturating_sub(1)
}

fn size(text: &Rich) -> usize {
    text.iter().map(|(_, part)| width(part)).sum()
}

fn call_row(lead: &str, name: &str, args: &Value, meta: &Rich, look: &Look) -> Line {
    let beside = if meta.is_empty() { 0 } else { size(meta) + 2 };
    row_with(lead, call_parts(name, args, edge(look).saturating_sub(width(lead) + beside)), meta, look)
}

/// A branch of the thread, and on its right what came of it.
fn row_with(lead: &str, parts: Rich, meta: &Rich, look: &Look) -> Line {
    let mut row = vec![span(look.p.rule(), lead)];
    row.extend(paint_row(&parts, look.p));
    if !meta.is_empty() {
        let free = edge(look).saturating_sub(line_width(&row) + size(meta)).max(2);
        row.push(span(Style::PLAIN, " ".repeat(free)));
        row.extend(paint_row(meta, look.p));
    }
    row
}

impl Run {
    fn running(&self) -> bool {
        self.calls.last().is_some_and(|call| call.result.is_none())
    }

    /// "Ran 2 shell commands" once done, "Running …" while one runs. A command that failed stays in sight under it, with
    /// the end of its output, which is where the reason usually is.
    fn summed_up(&self, look: &Look) -> Vec<Line> {
        let running = self.running();
        let ink = if running { Ink::Plain } else { Ink::Dim };
        let mut line = summary(self.calls.iter().map(Call::command), running, ink);
        let failed: Vec<&Call> = self.calls.iter().filter(|call| call.failed()).collect();
        if !failed.is_empty() {
            line.push((Ink::Err, format!(" · {} failed", failed.len())));
        }
        if self.calls.iter().any(Call::stopped) {
            line.push((Ink::Dim, " · stopped".into()));
        }
        let mut rows = gutter(&rich(Ink::Rule, BRANCH), &rich(Ink::Rule, " │  "), &line, look.columns, look.p);
        let hint = if look.columns >= 56 { " (ctrl+o for all of it)" } else { " (ctrl+o)" };
        for call in failed.iter().take(FAILED_SHOWN) {
            let (body, _, status) = bash_parts(call.result.as_deref().unwrap_or_default());
            rows.push(call_row(INDENT, "bash", &call.args, &rich(Ink::Err, status), look));
            let tail = tail_lines(body, FAILED_LINES, hint);
            rows.extend(tail.iter().map(|line| output_row(" │      ", line, Ink::Dim, look)));
        }
        if failed.len() > FAILED_SHOWN {
            let more = format!("… and {} more failed (ctrl+o for every command)", failed.len() - FAILED_SHOWN);
            let lead = rich(Ink::Rule, INDENT);
            rows.extend(gutter(&lead, &lead, &rich(Ink::Dim, more), look.columns, look.p));
        }
        rows
    }

    /// Each command whole (a heredoc's every line), how it ended and all of its output; the one running with what it
    /// has written so far.
    fn whole(&self, look: &Look) -> Vec<Line> {
        const MOST: usize = 500;
        let mut rows = Vec::new();
        for (i, call) in self.calls.iter().enumerate() {
            if i > 0 {
                rows.push(vec![span(look.p.rule(), PIPE)]);
            }
            let (body, status) = match &call.result {
                None => (self.so_far.as_str(), rich(Ink::Accent, "running")),
                Some(result) => {
                    let (body, ok, status) = bash_parts(result);
                    (body, rich(if ok { Ink::Dim } else { Ink::Err }, status))
                }
            };
            rows.push(call_row(BRANCH, "bash", &call.args, &status, look));
            for line in call.command().trim().lines().skip(1) {
                rows.push(output_row(" │  ", &format!("  {line}"), Ink::Plain, look));
            }
            if call.result.is_none() && body.trim().is_empty() {
                continue;
            }
            let lines: Vec<&str> = body.trim_end_matches('\n').lines().collect();
            rows.extend(lines.iter().take(MOST).map(|line| output_row(INDENT, line, Ink::Dim, look)));
            if lines.is_empty() {
                rows.push(output_row(INDENT, "(no output)", Ink::Dim, look));
            } else if lines.len() > MOST {
                rows.push(output_row(INDENT, &format!("… +{} lines", lines.len() - MOST), Ink::Dim, look));
            }
        }
        rows
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Thinking {
    /// Not in the conversation; the step under way is the activity line.
    #[default]
    Titles,
    /// Each step's whole summary.
    Full,
    Off,
}

impl Thinking {
    pub const ALL: [(Thinking, &'static str); 3] =
        [(Thinking::Titles, "titles"), (Thinking::Full, "full"), (Thinking::Off, "off")];

    pub fn named(name: &str) -> Option<Thinking> {
        Thinking::ALL.iter().find(|(_, n)| *n == name).map(|(mode, _)| *mode)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Thinking,
    Writing,
    Tool,
}

/// A command that runs now.
struct Running {
    command: String,
    /// Where its output is being written.
    output: Option<PathBuf>,
}

/// Where the screen stood when a model call began: a retry goes back to it.
struct Before {
    print: usize,
    printed: bool,
    streamed: usize,
}

/// What the activity line needs to know besides.
pub struct Turn<'a> {
    pub seconds: f64,
    pub stopping: bool,
    pub queued: &'a [String],
    /// They wait for the next turn, not for a step of this one.
    pub later: bool,
    pub columns: usize,
}

pub struct Renderer {
    pub log: Log<Block>,
    pub thinking: Thinking,
    /// Who is waited for, by its host name.
    pub server: String,
    /// Where the session works: the paths in it are shown from there.
    pub folder: PathBuf,
    /// Characters streamed this turn, for the activity line's token count.
    pub streamed: usize,
    /// Rows of the whole screen.
    pub screen: usize,
    /// Anything is printed yet: things are separated by a row.
    pub printed: bool,
    /// Inside a turn: things hang off the thread.
    pub in_turn: bool,
    /// The current reply has its branch already.
    in_reply: bool,
    /// Text is being streamed: the line not complete yet, and the lines waiting for the end of their Markdown block.
    partial: String,
    block: Vec<String>,
    fence: bool,
    /// The reasoning step under way, what of its title is known, and where the paragraph after it starts.
    reasoning: String,
    title: Option<String>,
    title_end: usize,
    run: Option<usize>,
    running: Option<Running>,
    /// The tools of an agent program that follow one another, and where each of this turn's is.
    tools: Option<usize>,
    placed: HashMap<String, usize>,
    /// How many are at work.
    open: usize,
    /// What the program was last seen doing (`agentcli::progress`).
    progress: Value,
    /// The files are being recorded for /undo: what comes next waits for it.
    recording: bool,
    phase: Phase,
    since: f64,
    /// Something of this model call has come back.
    heard: bool,
    /// Why the call is being tried again, and when.
    retrying: Option<(String, f64)>,
    before: Option<Before>,
}

impl Renderer {
    pub fn new(columns: usize, screen: usize, palette: &'static Palette) -> Renderer {
        Renderer {
            log: Log::new(columns, palette),
            thinking: Thinking::default(),
            server: "the server".into(),
            folder: PathBuf::new(),
            streamed: 0,
            screen,
            printed: false,
            in_turn: false,
            in_reply: false,
            partial: String::new(),
            block: Vec::new(),
            fence: false,
            reasoning: String::new(),
            title: None,
            title_end: 0,
            run: None,
            running: None,
            tools: None,
            placed: HashMap::new(),
            open: 0,
            progress: Value::Null,
            recording: false,
            phase: Phase::Thinking,
            since: 0.0,
            heard: false,
            retrying: None,
            before: None,
        }
    }

    /// An empty page: for another session, or the same one drawn again.
    pub fn clear(&mut self) {
        let old = std::mem::replace(self, Renderer::new(self.log.columns(), self.screen, self.log.palette()));
        (self.log, self.thinking, self.server, self.folder) = (old.log, old.thinking, old.server, old.folder);
        self.log.clear();
    }

    fn print(&mut self, content: Content) -> usize {
        self.log.print(Block(content))
    }

    /// The row between two things. Something said `aside` (a command typed while the model works, a notice) leaves a
    /// running command's line to finish where it is.
    fn gap(&mut self, aside: bool) {
        if !(aside && (self.running.is_some() || self.open > 0)) {
            (self.run, self.tools) = (None, None);
        }
        self.in_reply = false;
        if self.printed {
            self.print(Content::Gap(self.in_turn));
        }
        self.printed = true;
    }

    /// What a line under the thread starts with: the thread while a turn is open, the same room without one.
    fn lead(&self) -> Rich {
        rich(Ink::Rule, if self.in_turn { " │  " } else { "  " })
    }

    fn text(&mut self, mark: Rich, rest: Rich, text: Rich) {
        self.print(Content::Text { mark, rest, text });
    }

    // ---- streamed text ---------------------------------------------------------------------------------------------- //
    /// The streamed text is complete, for now: show what waits.
    pub fn close_line(&mut self) {
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.reply_line(&line);
        }
        self.flush_block();
    }

    fn flush_block(&mut self) {
        self.fence = false;
        if !self.block.is_empty() {
            let text = std::mem::take(&mut self.block).join("\n");
            self.reply(text, false);
        }
    }

    fn reply(&mut self, text: String, done: bool) {
        let first = !self.in_reply;
        if first {
            self.gap(false);
        } else {
            self.print(Content::Gap(true));
        }
        self.in_reply = true;
        self.print(Content::Reply { first, done, text });
    }

    fn write(&mut self, text: &str) {
        self.phase = Phase::Writing;
        self.partial += text;
        while let Some((line, rest)) = self.partial.split_once('\n') {
            let (line, rest) = (line.to_string(), rest.to_string());
            self.partial = rest;
            self.reply_line(&line);
        }
    }

    /// A reply is shown a Markdown block at a time: at a blank line, or when a code fence closes.
    fn reply_line(&mut self, line: &str) {
        let text = line.trim();
        if text.starts_with("```") || text.starts_with("~~~") {
            self.block.push(line.into());
            self.fence = !self.fence;
            if !self.fence {
                self.flush_block();
            }
        } else if text.is_empty() && !self.fence {
            self.flush_block();
        } else {
            self.block.push(line.into());
        }
    }

    // ---- what the agent says ------------------------------------------------------------------------------------------ //
    pub fn event(&mut self, kind: &str, data: &Value) {
        match kind {
            "model_call" => {
                self.settle(true);
                self.close_line();
                self.in_reply = false;
                (self.retrying, self.heard) = (None, false);
                (self.phase, self.since, self.progress) = (Phase::Thinking, now(), Value::Null);
                let (print, printed, streamed) = (self.log.next(), self.printed, self.streamed);
                self.before = Some(Before { print, printed, streamed });
            }
            "retry" => self.retry(data, false),
            "transport_fallback" => {
                self.retry(&json!({"reason": data["message"], "detail": data["detail"], "wait_s": 0}), true);
            }
            "stream" => self.stream(data["event"].as_str().unwrap_or_default(), &data["data"]),
            "tool_start" if data["shown"].is_string() => {
                self.settle(true);
                self.close_line();
                self.cli_tool(data);
            }
            "tool_end" if data["id"].is_string() => self.cli_tool_end(data),
            "denied" => self.cli_denied(data),
            "recording" => self.recording = data["on"] == true,
            "cli_progress" => self.progress = data.clone(),
            "cli_notice" => self.notice(data["message"].as_str().unwrap_or_default(), Ink::Dim),
            "tool_start" => {
                self.settle(true);
                self.close_line();
                self.tool_start(&py_str(&data["name"]), &data["args"], data["output"].as_str().map(PathBuf::from));
            }
            "tool_end" => self.tool_end(&py_str(&data["name"]), &data["args"], &py_str(&data["result"])),
            "compaction" | "compaction_failed" => {
                let ink = if truthy(&data["error"]) { Ink::Warn } else { Ink::Dim };
                self.notice(&export::compaction_note(data), ink);
            }
            "transcript_edit" if truthy(&data["viewed"]) => self.images_viewed(data),
            "transcript_edit" => self.context_edit(data),
            "delivered" => self.user(data["text"].as_str().unwrap_or_default(), &[]),
            _ => {}
        }
    }

    fn stream(&mut self, event: &str, data: &Value) {
        (self.retrying, self.heard) = (None, true);
        let delta = data["delta"].as_str().unwrap_or_default();
        match event {
            "response.output_text.delta" => {
                self.settle(true);
                self.streamed += delta.chars().count();
                self.write(delta);
            }
            "response.reasoning_summary_part.added" => self.settle(true),
            "response.reasoning_summary_text.delta" => {
                self.streamed += delta.chars().count();
                self.reasoning += delta;
                self.find_title(false);
            }
            "response.reasoning_summary_part.done" => self.find_title(true),
            "response.output_item.done" | "response.completed" => {
                self.settle(true);
                self.close_line();
            }
            _ => {}
        }
    }

    /// A reasoning summary is "**Title**" and a paragraph. While the step is under way its title is the activity line; a
    /// summary without a bold title gets its first line once complete.
    fn find_title(&mut self, complete: bool) {
        static TITLE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?s)^\s*\*\*(.+?)\*\*\s*").expect("a valid pattern"));
        if self.title.is_some() {
            return;
        }
        if let Some(found) = TITLE.captures(&self.reasoning) {
            self.title_end = found.get(0).map_or(0, |all| all.end());
            self.title = Some(found[1].trim().into());
        } else if let Some(first) = self.reasoning.trim_start().lines().next().filter(|_| complete) {
            self.title_end = self.reasoning.len() - self.reasoning.trim_start().len() + first.len();
            self.title = Some(first.chars().take(100).collect());
        }
    }

    /// A reasoning step has ended. The conversation leaves it out unless its whole summaries are asked for; one cut
    /// short keeps its -ing title.
    pub fn settle(&mut self, finished: bool) {
        self.find_title(true);
        let text = std::mem::take(&mut self.reasoning);
        let body = text[std::mem::take(&mut self.title_end)..].trim().to_string();
        let Some(title) = self.title.take().filter(|_| self.thinking == Thinking::Full) else { return };
        self.close_line();
        self.gap(false);
        let title = if finished { past_tense(&title) } else { title };
        self.text(rich(Ink::Plain, " ◇ "), rich(Ink::Rule, " │ "), rich(Ink::Plain, title));
        let lines: Vec<&str> = body.lines().filter(|line| !line.trim().is_empty()).collect();
        if !lines.is_empty() {
            let lead = rich(Ink::Rule, " │ "); // under its title, which starts a cell left of a reply
            self.text(lead.clone(), lead, rich(Ink::DimItalic, lines.join("\n")));
        }
    }

    /// A model call is tried again: what the failed attempt had streamed comes off the screen (the retry streams the
    /// whole reply again), and the activity line says why.
    fn retry(&mut self, data: &Value, fallback: bool) {
        self.partial.clear();
        self.block.clear();
        self.reasoning.clear();
        (self.fence, self.title, self.title_end) = (false, None, 0);
        if let Some(before) = &self.before {
            self.log.drop_from(before.print);
            (self.printed, self.streamed) = (before.printed, before.streamed);
            (self.in_reply, self.run) = (false, None);
        }
        let reason = data["reason"].as_str().unwrap_or_default();
        let has = |word: &str| reason.contains(word);
        let refused = has("refused") && !truthy(&data["status"]);
        let status = match () {
            _ if truthy(&data["status"]) => format!("HTTP {}", py_str(&data["status"])),
            _ if has("cut") => "connection cut".into(),
            _ if has("refused") => "connection refused".into(),
            _ if has("answer") || has("reach") => "no answer".into(),
            _ if reason.is_empty() => "failed".into(),
            _ => reason.to_string(),
        };
        let detail = match refused {
            true => format!("is the server running at {}?", self.server),
            false => data["detail"].as_str().unwrap_or_default().to_string(),
        };
        let mut why = if detail.is_empty() { status } else { format!("{status}: {detail}") };
        if truthy(&data["waiting_for_network"]) {
            why = format!("Waiting for network · {why}");
        }
        if fallback {
            self.notice(&why, Ink::Warn);
        } else {
            let attempt = data["attempt"].as_i64().unwrap_or(1);
            why += &match data["max_retries"].as_i64() {
                Some(most) => format!(" · {} retry {attempt}/{most}", data["layer"].as_str().unwrap_or("stream")),
                None => format!(" · attempt {}", attempt + 1),
            };
        }
        let at = data["retry_at"].as_f64().filter(|at| *at > 0.0);
        self.retrying = Some((why, at.unwrap_or_else(|| now() + data["wait_s"].as_f64().unwrap_or(0.0))));
    }

    // ---- people ------------------------------------------------------------------------------------------------------- //
    pub fn user(&mut self, text: &str, labels: &[String]) {
        self.close_line();
        self.gap(false);
        self.print(Content::Message { text: text.into(), labels: labels.to_vec() });
        self.in_turn = true;
        self.placed.clear(); // a program may use its tools' names again
    }

    /// A slash command as it was typed: a word to this program, not to the model, so it starts no turn.
    pub fn command(&mut self, text: &str) {
        self.close_line();
        self.gap(true);
        self.text(rich(Ink::AccentBold, " › "), rich(Ink::Plain, "   "), rich(Ink::Plain, text));
    }

    /// The person's own `!command`. They ran it to see it: most of a screen of its output stays in sight.
    pub fn shell(&mut self, command: &str, code: i32, output: &str) {
        self.close_line();
        self.gap(false);
        self.text(rich(Ink::ShellBold, " ! "), rich(Ink::Plain, "   "), rich(Ink::Shell, command));
        let keep = self.screen.saturating_sub(12).max(20);
        let mut lines: Vec<String> = output.trim_end_matches('\n').lines().map(String::from).collect();
        if lines.len() > keep {
            let (head, tail) = (keep / 2, keep - keep / 2 - 1);
            let more = format!("… +{} lines", lines.len() - head - tail);
            lines.splice(head..lines.len() - tail, [more]);
        }
        if lines.is_empty() {
            lines.push("(no output)".into());
        }
        let status = if code == 0 { String::new() } else { format!("exit {code}") };
        self.print(Content::Output { lines, status, ink: Ink::Dim, thread: self.in_turn });
    }

    /// A command's answer, under the command (beside the thread when a turn is under way).
    pub fn info(&mut self, text: Rich) {
        self.close_line();
        let lead = self.lead();
        self.text(lead.clone(), lead, text);
        self.printed = true;
    }

    pub fn say(&mut self, text: &str, ink: Ink) {
        self.info(rich(ink, text));
    }

    /// An answer that is laid out anew at each width.
    pub fn show(&mut self, build: impl Fn(&Look) -> Vec<Line> + 'static) {
        self.close_line();
        self.print(Content::Built { thread: self.in_turn, build: Box::new(build) });
        self.printed = true;
    }

    /// Something to know that nobody asked for.
    pub fn notice(&mut self, text: &str, ink: Ink) {
        self.close_line();
        self.gap(true);
        let lead = self.lead();
        self.text(lead.clone(), lead, rich(ink, text));
    }

    /// End the thread with its closing branch: the turn's receipt, or what went wrong.
    pub fn close_turn(&mut self, text: Rich) {
        self.close_line();
        self.stop_tools();
        self.gap(false);
        self.text(rich(Ink::Rule, CLOSE), rich(Ink::Plain, "    "), text);
        (self.in_turn, self.running) = (false, None);
    }

    /// The turn is done: how long it took, and what it `used` when that is known.
    pub fn worked(&mut self, seconds: Option<f64>, used: &str) {
        let took = seconds.map_or("Done".into(), |s| format!("Worked for {}", duration(s))) + used;
        self.close_turn(vec![(Ink::Ok, "✓ ".into()), (Ink::Dim, took)]);
    }

    pub fn interrupted(&mut self) {
        if let Some(run) = self.run {
            // its run reads "Ran …", not "Running …", from here on
            self.change_run(run, |run| {
                for call in run.calls.iter_mut().filter(|call| call.result.is_none()) {
                    call.result = Some(STOPPED.into());
                }
            });
        }
        self.settle(false);
        self.close_turn(vec![
            (Ink::Err, "Interrupted".into()),
            (Ink::Dim, " · tell the model what to do instead".into()),
        ]);
    }

    // ---- tools -------------------------------------------------------------------------------------------------------- //
    fn change_run(&mut self, run: usize, change: impl FnOnce(&mut Run)) {
        self.log.change(run, |block| {
            if let Content::Run(run) = &mut block.0 {
                change(run);
            }
        });
    }

    fn tool_start(&mut self, name: &str, args: &Value, output: Option<PathBuf>) {
        (self.phase, self.since) = (Phase::Tool, now());
        if name != "bash" {
            return; // shown once it ends
        }
        self.running = Some(Running { command: args["command"].as_str().unwrap_or_default().into(), output });
        let run = match self.run {
            Some(run) => run,
            None => {
                self.gap(false);
                let run = self.print(Content::Run(Run::default()));
                self.run = Some(run);
                run
            }
        };
        let call = Call { args: args.clone(), result: None };
        self.change_run(run, |run| {
            run.so_far.clear();
            run.calls.push(call);
        });
    }

    fn tool_end(&mut self, name: &str, args: &Value, result: &str) {
        (self.phase, self.since, self.heard) = (Phase::Thinking, now(), true);
        self.running = None;
        match self.run.filter(|_| name == "bash") {
            Some(run) => self.change_run(run, |run| {
                if let Some(call) = run.calls.iter_mut().find(|call| call.result.is_none()) {
                    call.result = Some(result.into());
                }
            }),
            None => {
                self.gap(false);
                let meta = rich(Ink::Err, "failed");
                self.print(Content::Call { name: name.into(), args: args.clone(), meta });
                let lines: Vec<String> = result.lines().take(3).map(String::from).collect();
                self.print(Content::Output { lines, status: String::new(), ink: Ink::Err, thread: true });
            }
        }
    }

    // ---- the tools of an agent program ---------------------------------------------------------------------------------- //
    fn cli_tool(&mut self, data: &Value) {
        (self.phase, self.since, self.heard) = (Phase::Tool, now(), true);
        let at = match self.tools {
            Some(at) => at,
            None => {
                self.gap(false);
                let at = self.print(Content::Tools(Vec::new()));
                self.tools = Some(at);
                at
            }
        };
        let text = |key: &str| data[key].as_str().unwrap_or_default().to_string();
        let tool = Tool { id: text("id"), shown: text("shown"), state: State::Open, output: String::new() };
        self.placed.insert(tool.id.clone(), at);
        self.open += 1;
        self.change_tools(at, |tools| tools.push(tool));
    }

    fn change_tools(&mut self, at: usize, change: impl FnOnce(&mut Vec<Tool>)) {
        self.log.change(at, |block| {
            if let Content::Tools(tools) = &mut block.0 {
                change(tools);
            }
        });
    }

    /// The tool with this ID, wherever it was printed. Returns whether there is one.
    fn change_tool(&mut self, id: &str, change: impl FnOnce(&mut Tool)) -> bool {
        let Some(at) = self.placed.get(id).copied() else { return false };
        self.change_tools(at, |tools| {
            if let Some(tool) = tools.iter_mut().rfind(|tool| tool.id == id) {
                change(tool);
            }
        });
        true
    }

    fn cli_tool_end(&mut self, data: &Value) {
        (self.phase, self.since, self.heard) = (Phase::Thinking, now(), true);
        self.open = self.open.saturating_sub(1);
        let failed =
            data["failed"].as_str().map(|why| match why.strip_prefix("[exit ").and_then(|w| w.split_once(']')) {
                Some((code, _)) => format!("exit {code}"),
                None => "failed".into(),
            });
        self.change_tool(data["id"].as_str().unwrap_or_default(), |tool| {
            tool.output = data["result"].as_str().unwrap_or_default().into();
            if !matches!(tool.state, State::Denied(_)) {
                tool.state = failed.map_or(State::Done, State::Failed);
            }
        });
    }

    fn cli_denied(&mut self, data: &Value) {
        let text = |key: &str| data[key].as_str().unwrap_or_default().to_string();
        let why = text("message");
        if text("id").is_empty() || !self.change_tool(&text("id"), |tool| tool.state = State::Denied(why)) {
            self.notice(&format!("✗ not allowed: {}", text("shown")), Ink::Warn);
        }
    }

    /// Those that never gave a result.
    fn stop_tools(&mut self) {
        self.open = 0;
        let mut places: Vec<usize> = self.placed.drain().map(|(_, at)| at).collect();
        places.sort_unstable();
        places.dedup();
        for at in places {
            self.change_tools(at, |tools| {
                for tool in tools.iter_mut().filter(|tool| matches!(tool.state, State::Open)) {
                    tool.state = State::Stopped;
                }
            });
        }
    }

    fn context_edit(&mut self, data: &Value) {
        self.close_line();
        self.gap(false);
        let who = match data["when"] == "between turns" {
            true => "You edited the context",
            false => "The model edited its own context",
        };
        let text = vec![(Ink::Bold, who.into()), (Ink::Dim, " · ".into()), (Ink::Plain, export::edit_note(data))];
        self.text(rich(Ink::Plain, " ◆ "), rich(Ink::Plain, "   "), text);
    }

    /// A transcript edit that only put images in, which is how the model views one: a branch like a tool call.
    fn images_viewed(&mut self, data: &Value) {
        self.close_line();
        self.gap(false);
        let (before, after) = (data["tokens_before"].as_f64().unwrap_or(0.0), data["tokens_after_est"].as_f64());
        let meta = match after.filter(|_| before > 0.0) {
            Some(after) => {
                let sign = if after >= before { '+' } else { '-' };
                rich(Ink::Dim, format!("≈{sign}{} tokens", short_count((after - before).abs())))
            }
            None => Rich::new(),
        };
        self.print(Content::Viewed { what: format!("Viewed {}", export::viewed_note(&data["viewed"])), meta });
    }

    // ---- a resumed session ---------------------------------------------------------------------------------------------- //
    /// The session so far, as it looked live: each turn closed by its receipt, or by how it ended. Of a long one the
    /// last `most` steps; returns how many are left out.
    pub fn replay(&mut self, entries: &[Value], most: usize) -> usize {
        let shown = |entry: &&Value| !matches!(entry["kind"].as_str(), Some("step" | "shared" | "refusal"));
        let entries: Vec<&Value> = entries.iter().filter(shown).collect();
        let mut hidden = entries.len().saturating_sub(most);
        // from the start of a turn, not halfway into one
        while hidden > 0 && hidden < entries.len() && entries[hidden]["kind"] != "user" {
            hidden += 1;
        }
        if hidden > 0 {
            let note = format!("… {hidden} earlier steps · ctrl+o shows them (/export the whole session)");
            self.notice(&note, Ink::Dim);
        }
        let (mut started, mut last): (Option<f64>, Option<f64>) = (None, None);
        let close = |r: &mut Renderer, started: Option<f64>, last: Option<f64>| {
            if r.in_turn {
                r.worked(started.zip(last).map(|(from, to)| to - from).filter(|took| *took >= 0.0), "");
            }
        };
        for entry in &entries[hidden..] {
            if entry["kind"] == "user" && !truthy(&entry["queued"]) {
                close(self, started, last);
                started = entry["ts"].as_f64();
            }
            self.replay_entry(entry);
            last = entry["ts"].as_f64().or(entry["result"]["ts"].as_f64()).or(last);
        }
        close(self, started, last);
        hidden
    }

    fn replay_entry(&mut self, entry: &Value) {
        let kind = entry["kind"].as_str().unwrap_or_default();
        let text = |key: &str| entry[key].as_str().unwrap_or_default();
        let cut = |r: &mut Renderer| {
            if truthy(&entry["partial"]) {
                let lead = rich(Ink::Rule, " │  ");
                let note = "… the rest of this reply was not kept in the log (sessions before this version cut long \
                            replies)";
                r.text(lead.clone(), lead, rich(Ink::Dim, note));
            }
        };
        match kind {
            "user" => {
                let images = entry["images"].as_i64().unwrap_or(0);
                let label = format!("{images} image{}", if images == 1 { "" } else { "s" });
                self.user(text("text"), if images > 0 { std::slice::from_ref(&label) } else { &[] });
            }
            "assistant" => {
                self.close_line();
                self.in_reply = false;
                self.write(&format!("{}\n", text("text")));
                self.close_line();
                cut(self);
            }
            "finish" => {
                self.close_line();
                self.in_reply = false;
                if !text("summary").trim().is_empty() {
                    self.reply(text("summary").into(), true);
                }
                cut(self);
            }
            "edit" => {
                let mut data = entry.clone();
                data["when"] = if truthy(&entry["you"]) { "between turns".into() } else { "".into() };
                self.event("transcript_edit", &data);
            }
            "compaction" | "compaction_failed" => self.event(kind, entry),
            "interrupt" => self.interrupted(),
            "turn_end" if !matches!(entry["status"].as_str(), None | Some("replied" | "done")) => {
                let said = format!("{}: {}", text("status"), text("summary"));
                self.close_turn(rich(Ink::Err, said.trim_end_matches([':', ' '])));
            }
            "bash"
                if !entry["args"]["_truncated"].is_null()
                    || entry["result"].is_null() && !truthy(&entry["stopped"]) =>
            {
                let command = entry["args"]["_truncated"].as_str().or(entry["args"]["command"].as_str());
                self.failed_call(kind, &json!({"command": command.unwrap_or_default()}), entry);
            }
            "bash" => {
                let result = &entry["result"];
                let seconds = result["duration_s"].as_f64().unwrap_or(0.0);
                let result = match () {
                    _ if result.is_null() => STOPPED.into(),
                    _ => {
                        let ended = match truthy(&result["killed"]) {
                            true => format!("[killed after {}s timeout]", py_str(&result["duration_s"])),
                            false => format!("[exit {}, {seconds:.1}s]", py_str(&result["exit_code"])),
                        };
                        format!("{}\n{ended}", export::bash_output(entry).trim_end_matches('\n'))
                    }
                };
                self.tool_start("bash", &entry["args"], None);
                self.tool_end("bash", &entry["args"], &result);
            }
            "apply_patch" | "view_image" => self.failed_call(kind, &entry["args"], entry),
            _ if entry["args"].is_object() => {
                // a tool of an agent program
                let id = format!("{}", self.placed.len());
                let output = export::bash_output(entry);
                let failed = entry["result"]["exit_code"].as_i64().is_some_and(|code| code != 0).then_some("failed");
                let shown = shown(kind, &entry["args"], Some(&self.folder));
                self.event("tool_start", &json!({"id": id, "shown": shown}));
                if !entry["result"].is_null() {
                    self.event("tool_end", &json!({"id": id, "result": output, "failed": failed}));
                }
            }
            _ => {}
        }
    }

    /// A call as a line of its own, marked when it failed.
    fn failed_call(&mut self, name: &str, args: &Value, entry: &Value) {
        let result = &entry["result"];
        let ok = match name {
            "bash" => result["exit_code"] == 0 && !truthy(&result["killed"]),
            _ => truthy(result) && result["ok"] != false,
        };
        self.close_line();
        self.gap(false);
        let meta = if ok { Rich::new() } else { rich(Ink::Err, "failed") };
        self.print(Content::Call { name: name.into(), args: args.clone(), meta });
    }

    // ---- the activity line ------------------------------------------------------------------------------------------------ //
    /// What the model is doing right now. A call tried again counts down to its next attempt and says why; a call nothing
    /// has come back for says it waits for the server: no model thinks without a byte.
    pub fn doing(&self) -> String {
        if self.recording {
            return "Recording the files".into();
        }
        if self.running.is_some() || self.open > 0 {
            return "Running".into();
        }
        if self.progress["doing"] == "background" {
            return "Waiting".into(); // the row under it says for what
        }
        if let Some((why, at)) = &self.retrying {
            let left = (at - now()).ceil();
            return match left > 0.0 {
                true => format!("Retrying in {left}s · {why}"),
                false => format!("Retrying now · {why}"),
            };
        }
        if self.phase == Phase::Thinking && !self.heard && now() - self.since > WAIT_NOTE {
            return format!("Waiting for {} to answer", self.server);
        }
        let otherwise = if self.phase == Phase::Writing { "Writing" } else { "Thinking" };
        self.title.clone().unwrap_or_else(|| otherwise.into())
    }

    /// While the model works: a dot that breathes in the accent, what the model is doing with a band of light running
    /// along it, for how long, how much has streamed and the key that stops it. Under it the command that is running,
    /// with its own clock and the end of its output, and the messages waiting for the model's next step.
    pub fn activity(&self, turn: &Turn) -> Vec<Line> {
        let (p, columns, now) = (self.log.palette(), turn.columns, now());
        let pulse = 0.5 + 0.5 * (now * 2.0 * PI / meter::BREATH).sin();
        let mut parts = vec![duration(turn.seconds)];
        let tokens = (self.streamed as f64 / 4.0).round();
        if tokens > 0.0 {
            parts.push(format!("↓ {} tokens", short_count(tokens).to_lowercase()));
        }
        if !turn.stopping {
            parts.push("esc to interrupt".into());
        }
        let doing = if turn.stopping { "Stopping".into() } else { self.doing() };
        // what is being done comes before the key and the count
        while parts.len() > 1 && width(&doing) + width(&parts.join(" · ")) + 7 > columns {
            parts.pop();
        }
        let tail = format!("  {}", parts.join(" · "));
        let mut doing = fit(&doing, columns.saturating_sub(width(&tail) + 6).max(12));
        if !doing.ends_with('…') {
            doing.push('…');
        }
        let mut line = vec![span(Style::fg(meter::tint(p.dim, p.accent, 0.35 + 0.65 * pulse)), " ● ")];
        let lights = meter::shimmer(doing.chars().count(), now, p);
        line.extend(doing.chars().zip(lights).map(|(c, light)| span(Style::fg(light), c)));
        line.push(span(p.dim(), tail));
        let mut rows = vec![line];
        if let Some(running) = &self.running {
            let clock = format!(" · {}", duration(now - self.since));
            let first = visible(running.command.trim().lines().next().unwrap_or_default().into());
            let room = columns.saturating_sub(8 + width(&clock)).max(12);
            rows.push(vec![
                span(p.rule(), " │  "),
                span(p.shell(), "$ "),
                span(Style::PLAIN, fit(&first, room)),
                span(p.dim(), clock),
            ]);
            if !self.log.expanded() {
                let tail = running.tail(TAIL_LINES);
                rows.extend(tail.iter().map(|line| output_row(INDENT, line, Ink::Dim, &self.look(columns))));
            }
        }
        let busy = self.progress["tasks"].as_array().is_some_and(|tasks| !tasks.is_empty());
        let silent = self.progress["silent_seconds"].as_f64().is_some_and(|silent| silent >= SILENT_NOTE);
        for (_, key) in [(busy, "what"), (silent, "heard")].into_iter().filter(|(told, _)| *told) {
            let said = fit(self.progress[key].as_str().unwrap_or_default(), columns.saturating_sub(5).max(12));
            rows.push(vec![span(p.rule(), " │  "), span(p.dim(), said)]);
        }
        for (n, text) in turn.queued.iter().enumerate() {
            let first = plain_line(text.lines().next().unwrap_or_default());
            let mut note = if turn.later { " · after this turn" } else { " · at the next step" }.to_string();
            if n + 1 == turn.queued.len() && width(&first) + width(&note) + 26 <= columns {
                note += " · ↑ takes it back";
            }
            let said = fit(&first, columns.saturating_sub(8 + width(&note)).max(12)) + &note;
            rows.push(vec![span(p.rule(), " │  "), span(p.accent(), "↳ "), span(p.dim(), said)]);
        }
        rows
    }

    fn look(&self, columns: usize) -> Look<'static> {
        Look { columns, p: self.log.palette(), expanded: self.log.expanded() }
    }

    /// With the commands shown whole, the running one's output grows in the log as it comes.
    pub fn follow(&mut self) {
        let Some((run, running)) = self.run.zip(self.running.as_ref()).filter(|_| self.log.expanded()) else { return };
        let so_far = running.read(None);
        self.change_run(run, |run| run.so_far = so_far);
    }
}

impl Running {
    /// What the command has written, without the "$ command" line its file starts with; at most the last `most` bytes.
    fn read(&self, most: Option<u64>) -> String {
        let read = || -> std::io::Result<(Vec<u8>, bool)> {
            let Some(path) = &self.output else { return Ok((Vec::new(), true)) };
            let mut file = std::fs::File::open(path)?;
            let from = most.map_or(0, |most| file.metadata().map_or(0, |m| m.len().saturating_sub(most)));
            file.seek(SeekFrom::Start(from))?;
            let mut raw = Vec::new();
            file.read_to_end(&mut raw)?;
            Ok((raw, from == 0))
        };
        let (raw, whole) = read().unwrap_or_default();
        let text = String::from_utf8_lossy(&raw).replace("\r\n", "\n");
        let head = format!("$ {}\n", self.command);
        text.strip_prefix(&head).filter(|_| whole).map_or(text.clone(), String::from)
    }

    fn tail(&self, lines: usize) -> Vec<String> {
        let text = self.read(Some(16_384));
        let mut kept: Vec<String> = text.lines().map(plain_line).filter(|line| !line.trim().is_empty()).collect();
        kept.split_off(kept.len().saturating_sub(lines))
    }
}

/// Rows of text as an answer: `text` painted and wrapped.
pub fn paragraph(text: &Rich, look: &Look) -> Vec<Line> {
    wrap_lines(&paint(text, look.p), look.columns)
}

#[cfg(test)]
mod tests {
    use super::super::palette::DARK;
    use super::super::text::{plain, plain_lines};
    use super::*;

    fn renderer(columns: usize) -> Renderer {
        Renderer::new(columns, 40, &DARK)
    }

    fn shown(r: &Renderer) -> String {
        plain_lines(r.log.rows())
    }

    fn bash(r: &mut Renderer, command: &str, result: &str) {
        r.event("tool_start", &json!({"name": "bash", "args": {"command": command}}));
        r.event("tool_end", &json!({"name": "bash", "args": {"command": command}, "result": result}));
    }

    fn delta(r: &mut Renderer, text: &str) {
        r.event("stream", &json!({"event": "response.output_text.delta", "data": {"delta": text}}));
    }

    #[test]
    fn a_turn_hangs_off_its_thread() {
        let mut r = renderer(60);
        r.user("do it", &["shot.png · 2 KB".into()]);
        r.event("model_call", &json!({"turn": 1}));
        delta(&mut r, "Intro.\n\n- a\n- b\n\nsee");
        assert!(!shown(&r).contains("see")); // its block is not complete
        r.event("stream", &json!({"event": "response.output_item.done", "data": {}}));
        bash(&mut r, "ls", "x\n[exit 0, 0.1s]");
        bash(&mut r, "make", "y\n[exit 0, 0.1s]");
        r.worked(Some(75.0), "");
        let lines: Vec<String> = shown(&r).lines().map(|line| line.trim_end().to_string()).collect();
        assert_eq!(
            lines,
            [
                " › do it",
                "   ⎿  shot.png · 2 KB",
                " │",
                " ├─ Intro.",
                " │",
                " │  - a",
                " │  - b",
                " │",
                " │  see",
                " │",
                " ├─ Listed 1 directory, ran 1 shell command",
                " │",
                " ╰─ ✓ Worked for 1m 15s"
            ]
        );
        assert!(r.log.rows()[0].iter().all(|s| s.style.bg == Some(DARK.band)) && line_width(&r.log.rows()[0]) == 60);
    }

    #[test]
    fn a_failed_command_shows_the_end_of_its_output_and_says_how_to_see_the_rest() {
        let mut r = renderer(100);
        r.user("build it", &[]);
        let output: String = (0..30).map(|i| format!("step {i}\n")).collect::<String>() + "error: linker failed";
        for n in 0..5 {
            let result = match n {
                0 => format!("{output}\n[exit 2, 3.0s]"),
                4 => "fine\n[exit 0, 0.1s]".into(),
                _ => "\n[exit 2, 3.0s]".into(),
            };
            bash(&mut r, &format!("make target{n}"), &result);
        }
        r.close_turn(rich(Ink::Plain, "done"));
        let text = shown(&r);
        let lines: Vec<&str> = text.lines().collect();
        let at = lines.iter().position(|line| line.contains("Ran 5 shell commands · 4 failed")).unwrap();
        assert!(lines[at + 1].starts_with(" │    $ make target0") && lines[at + 1].ends_with("exit 2 · 3.0s"));
        assert_eq!(lines[at + 2], " │      … +24 earlier lines (ctrl+o for all of it)");
        assert_eq!((lines[at + 3], lines[at + 9]), (" │      step 24", " │      error: linker failed"));
        assert!(
            lines[at + 10].starts_with(" │    $ make target1") && lines[at + 11].starts_with(" │    $ make target2")
        );
        assert_eq!(lines[at + 12], " │    … and 1 more failed (ctrl+o for every command)");
        assert!(!text.contains("target4") && !text.contains("fine"));
        r.log.set_expanded(true);
        let text = shown(&r);
        assert!(text.contains("target4") && text.contains("fine") && text.contains("step 3\n"));
    }

    #[test]
    fn long_lines_wrap_beside_the_thread_in_a_narrow_terminal() {
        let mut r = renderer(44);
        r.user("look around", &[]);
        let long: String = (0..20).map(|i| format!("line {i}\n")).collect();
        for command in [
            "rg -n one src",
            "cat a.txt",
            "ls -la",
            "python3 very_long_script_name.py --with --many",
            "make a",
            "make b",
        ] {
            let failed = command.starts_with(['p', 'm']);
            bash(&mut r, command, &if failed { format!("{long}[exit 1, 0.1s]") } else { "[exit 0, 0.1s]".into() });
        }
        r.notice("The context is 91% full. The model sees this too and can trim its transcript.", Ink::Warn);
        r.close_turn(rich(Ink::Err, "The conversation no longer fits: too many tokens. /context opens it."));
        let text = shown(&r);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.iter().all(|line| width(line) <= 44), "{text}");
        assert!(lines[2].starts_with(" ├─ Searched for 1 pattern, read 1 file,") && lines[3].starts_with(" │  "));
        let cut = lines.iter().find(|line| line.contains("very_long")).unwrap();
        assert!(cut.starts_with(" │    $ python3 very_long_s") && cut.contains('…') && cut.ends_with("exit 1 · 0.1s"));
        assert!(lines.contains(&" │      … +13 earlier lines (ctrl+o)"));
        let close = lines.iter().position(|line| line.starts_with(" ╰─")).unwrap();
        assert!(close + 1 < lines.len() && lines[close + 1..].iter().all(|line| line.starts_with("    ")));
    }

    #[test]
    fn a_slash_command_starts_no_turn() {
        let mut r = renderer(80);
        r.command("/status");
        r.say("Model  gpt", Ink::Plain);
        r.command("/help");
        r.show(|look| paragraph(&rich(Ink::Dim, "commands"), look));
        r.user("hello", &[]);
        let text = shown(&r);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[..5], [" › /status", "  Model  gpt", "", " › /help", "  commands"]);
        assert!(!text.contains(" │") && lines[6].starts_with(" › hello"));
        r.command("/theme");
        r.say("Theme: dark", Ink::Plain);
        assert!(shown(&r).ends_with(" │\n › /theme\n │  Theme: dark"));
    }

    #[test]
    fn a_command_typed_while_one_runs_leaves_its_line_to_finish() {
        let mut r = renderer(80);
        r.user("go", &[]);
        r.event("tool_start", &json!({"name": "bash", "args": {"command": "sleep 15; echo step1"}}));
        assert!(shown(&r).contains("Running 1 shell command…"));
        r.command("/model");
        r.say("/model runs once the model is done", Ink::Dim);
        let ended = json!({"name": "bash", "args": {"command": "sleep 15"}, "result": "step1\n[exit 0, 15.2s]"});
        r.event("tool_end", &ended);
        r.worked(Some(25.0), "");
        let text = shown(&r);
        assert!(!text.contains("Running") && text.matches("Ran 1 shell command").count() == 1, "{text}");
    }

    #[test]
    fn a_stopped_command_reads_as_ran_and_stopped() {
        let mut r = renderer(80);
        r.user("go", &[]);
        r.event("tool_start", &json!({"name": "bash", "args": {"command": "sleep 30"}}));
        r.interrupted();
        let text = shown(&r);
        assert!(text.contains("Ran 1 shell command · stopped") && text.contains(" ╰─ Interrupted · tell the model"));
        assert!(!text.contains("Running") && !r.in_turn);
    }

    #[test]
    fn long_messages_and_your_own_output_keep_their_ends() {
        let mut r = renderer(80);
        let paste: String = (1..=1000).map(|i| format!("log line {i}\n")).collect();
        r.user(&format!("{paste}How many lines?"), &[]);
        let text = shown(&r);
        assert!(text.contains("log line 1 ") && text.contains("How many lines?") && text.contains("… 992 more lines"));
        let mut r = renderer(80);
        r.shell("seq 1 500", 1, &(1..=500).map(|i| format!("{i}\r\n")).collect::<String>());
        let text = shown(&r);
        assert!(
            text.starts_with(" ! seq 1 500\n      1\n") && text.contains("… +473 lines") && text.ends_with("exit 1")
        );
    }

    #[test]
    fn a_retry_takes_the_cut_reply_back_counts_down_and_says_why() {
        let mut r = renderer(100);
        r.user("go", &[]);
        r.event("model_call", &json!({"turn": 1}));
        let before = shown(&r);
        delta(&mut r, "First paragraph.\n\nsecond");
        assert!(shown(&r).contains("First paragraph."));
        r.event(
            "retry",
            &json!({"reason": "HTTP 429", "status": 429, "wait_s": 8, "attempt": 1, "detail": "Rate limit reached"}),
        );
        assert_eq!(shown(&r), before);
        assert_eq!(r.doing(), "Retrying in 8s · HTTP 429: Rate limit reached · attempt 2");
        r.retrying.as_mut().unwrap().1 = 0.0;
        assert!(r.doing().starts_with("Retrying now"));
        r.server = "127.0.0.1:4000".into();
        r.event("retry", &json!({"reason": "connection refused", "wait_s": 1, "max_retries": 5}));
        assert!(r.doing().ends_with("connection refused: is the server running at 127.0.0.1:4000? · stream retry 1/5"));
        r.event("model_call", &json!({"turn": 1}));
        assert_eq!(r.doing(), "Thinking");
        r.since -= 30.0;
        assert_eq!(r.doing(), "Waiting for 127.0.0.1:4000 to answer");
        r.event("stream", &json!({"event": "response.created", "data": {}}));
        assert_eq!(r.doing(), "Thinking");
        r.event("transport_fallback", &json!({"message": "Falling back to HTTPS.", "detail": "It closed."}));
        assert_eq!(shown(&r).matches("Falling back to HTTPS.: It closed.").count(), 1);
    }

    #[test]
    fn reasoning_is_the_activity_line_and_shown_when_asked_for() {
        for (mode, said) in [(Thinking::Titles, false), (Thinking::Full, true)] {
            let mut r = renderer(80);
            r.thinking = mode;
            r.user("go", &[]);
            r.event("model_call", &json!({}));
            let step = json!({"event": "response.reasoning_summary_text.delta",
                "data": {"delta": "**Clarifying the task**\n\nIt is unclear."}});
            r.event("stream", &step);
            assert_eq!(r.doing(), "Clarifying the task");
            delta(&mut r, "Hi.\n");
            assert_eq!(r.doing(), "Writing");
            assert_eq!(shown(&r).contains(" ◇ Clarified the task\n │ It is unclear."), said);
        }
    }

    #[test]
    fn the_activity_line_names_the_running_command_and_times_it() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.txt");
        let lines: String = (1..=6).map(|i| format!("line{i}\n")).collect();
        std::fs::write(&output, format!("$ pytest -q\necho done\n{lines}")).unwrap();
        let mut r = renderer(60);
        let turn =
            |queued: &'static [String]| Turn { seconds: 75.0, stopping: false, queued, later: false, columns: 60 };
        let args = json!({"command": "pytest -q\necho done"});
        r.event("tool_start", &json!({"name": "bash", "args": args, "output": output}));
        r.since -= 8.0;
        let text = plain_lines(&r.activity(&turn(&[])));
        assert!(
            text.starts_with(" ● Running…  1m 15s · esc to interrupt\n │  $ pytest -q · 8s\n │    line3\n"),
            "{text}"
        );
        assert!(!text.contains("line2") && text.ends_with("line6"));
        r.log.set_expanded(true);
        r.follow();
        let whole = shown(&r);
        assert!(whole.contains("running") && whole.contains("  echo done\n │    line1\n"), "{whole}");
        assert_eq!(r.activity(&turn(&[])).len(), 2);
        let queued: &'static [String] = Box::leak(Box::new(["also look at the docs".to_string()]));
        let text = plain_lines(&r.activity(&turn(queued)));
        assert!(text.ends_with(" │  ↳ also look at the docs · at the next step"));
        r.running = None;
        r.title = Some("Clarifying the task".into());
        r.streamed = 4800;
        assert_eq!(plain(&r.activity(&turn(&[]))[0]), " ● Clarifying the task…  1m 15s · ↓ 1.2k tokens");
        r.title = Some("Working out which of the three failing tests share a cause and which do not".into());
        let cut = plain(&r.activity(&turn(&[]))[0]);
        assert!(cut.ends_with("…  1m 15s") && !cut.contains("……") && width(&cut) <= 60, "{cut}");
        let stopping = Turn { stopping: true, ..turn(&[]) };
        assert!(plain(&r.activity(&stopping)[0]).starts_with(" ● Stopping…  1m 15s"));
    }

    #[test]
    fn the_activity_line_names_what_an_agent_program_waits_for_and_its_silence() {
        let mut r = renderer(80);
        let turn = Turn { seconds: 75.0, stopping: false, queued: &[], later: true, columns: 80 };
        r.event("model_call", &Value::Null);
        let progress = |doing: &str, tasks: Value, silent: f64| {
            json!({"doing": doing, "tasks": tasks, "silent_seconds": silent,
                "what": "waiting for background tasks: Run the suites (12m 00s)", "heard": "last heard from X"})
        };
        r.event("cli_progress", &progress("thinking", json!([]), 31.0));
        assert_eq!(plain_lines(&r.activity(&turn)), " ● Thinking…  1m 15s · esc to interrupt");
        r.event("cli_progress", &progress("background", json!([{"what": "Run the suites"}]), 50.0));
        assert_eq!(
            plain_lines(&r.activity(&turn)),
            " ● Waiting…  1m 15s · esc to interrupt\n │  waiting for background tasks: Run the suites (12m 00s)\n │  \
             last heard from X"
        );
        r.event("model_call", &Value::Null);
        assert_eq!(r.activity(&turn).len(), 1);
    }

    #[test]
    fn context_edits_and_viewed_images() {
        let mut r = renderer(80);
        r.user("go", &[]);
        r.event("transcript_edit", &json!({"before": 9, "after": 4, "tokens_before": 48200, "tokens_after_est": 9600}));
        let viewed = json!({"viewed": [{"w": 14, "h": 9}], "tokens_before": 1000, "tokens_after_est": 3000});
        r.event("transcript_edit", &viewed);
        let text = shown(&r);
        assert!(text.contains(" ◆ The model edited its own context · 48.2K → ≈9.6K tokens (-80%)"), "{text}");
        assert!(text.contains(" ├─ ◉ Viewed 1 image · 14×9") && text.ends_with("≈+2.0K tokens"));
    }

    #[test]
    fn a_resumed_session_reads_as_it_did_live() {
        let mut entries = Vec::new();
        for i in 0..24 {
            entries
                .push(json!({"kind": "user", "text": format!("message {i}"), "ts": 100.0 * f64::from(i), "images": 1}));
            entries.push(json!({"kind": "assistant", "text": format!("reply {i}"), "ts": 100.0 * f64::from(i) + 3.0}));
        }
        let mut r = renderer(80);
        assert_eq!(r.replay(&entries, 40), 8);
        let text = shown(&r);
        assert!(text.starts_with("  … 8 earlier steps · ctrl+o shows them") && !text.contains("message 3 "));
        assert!(text.contains(" › message 4 ") && text.contains("⎿  1 image") && text.ends_with(" ╰─ ✓ Worked for 3s"));
        assert_eq!(text.matches("Worked for 3s").count(), 20);
        r.clear();
        assert_eq!(r.replay(&entries, usize::MAX), 0);
        assert!(shown(&r).starts_with(" › message 0"));

        let mut r = renderer(80);
        let args = json!({"command": "make"});
        r.replay(
            &[
                json!({"kind": "user", "text": "a", "ts": 1.0}),
                json!({"kind": "bash", "args": args, "result": {"exit_code": 1, "duration_s": 2.0}}),
                json!({"kind": "bash", "args": args, "result": null, "stopped": true}),
                json!({"kind": "interrupt"}),
                json!({"kind": "user", "text": "b"}),
                json!({"kind": "bash", "args": {"_truncated": "{\"command\": \"x"}, "result": null}),
                json!({"kind": "finish", "summary": "All good.", "partial": true}),
                json!({"kind": "turn_end", "status": "error", "summary": "no key"}),
            ],
            40,
        );
        let text = shown(&r);
        assert!(text.contains("Ran 2 shell commands · 1 failed · stopped") && text.contains("exit 1 · 2.0s"), "{text}");
        assert!(
            text.contains(" ╰─ Interrupted") && text.contains(" ├─ ✓ All good.") && text.contains("not kept in the")
        );
        assert!(text.contains("failed\n") && text.ends_with(" ╰─ error: no key"));
    }

    #[test]
    fn nothing_that_moves_the_cursor_gets_through() {
        assert_eq!(plain_line("\x1b[31mred\x1b[0m\t\x1b]0;title\x07x\x08 10%\r20%\r"), "20%");
        assert_eq!(plain_line("\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\ \x1b(B."), "link .");
    }
}

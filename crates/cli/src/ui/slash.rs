//! The commands of the interactive session, as `/help` groups them; the `/` menu lists them in this order.

pub type Group = (&'static str, &'static [(&'static str, &'static str)]);

pub const GROUPS: &[Group] = &[
    (
        "Conversation",
        &[
            ("/diff", "file changes since your last message (/diff all: since the first; /diff PATH: one file)"),
            ("/undo", "put the files back as they were before your last message"),
            ("/copy", "copy the model's last reply (/copy 2: the one before it; /copy code: a code block in it)"),
            ("/fork", "copy this conversation into a new session and go on there (also /branch)"),
            ("/context", "open the model's editable transcript in $EDITOR"),
            ("/thinking", "show the model's reasoning summaries (full) or leave them out"),
            ("/export", "save this session as a web page (or Markdown: /export notes.md)"),
        ],
    ),
    (
        "Session",
        &[
            ("/new", "start a new session in this directory"),
            ("/resume", "switch to an earlier session (ctrl+a: every folder's; ctrl+r renames, ctrl+d deletes)"),
            ("/rename", "give this session a title"),
            ("/status", "model, credentials, context and cost of this session"),
            ("/quit", "leave (Ctrl-D also works)"),
        ],
    ),
    (
        "Model",
        &[
            ("/model", "switch the model"),
            ("/effort", "reasoning effort, among those the model takes"),
            ("/usage", "this session's tokens and cost (and your ChatGPT plan's page)"),
        ],
    ),
    (
        "Setup",
        &[
            ("/login", "sign in with ChatGPT, or save an OpenAI or Anthropic API key"),
            ("/logout", "remove the ChatGPT sign-in or a saved API key"),
            ("/mcp", "your MCP servers and their tools"),
            ("/skills", "the skills a new session here is told about"),
            ("/theme", "dark or light colours, or auto (the terminal's)"),
            ("/vim", "vim keys in the input, or back to the usual ones"),
            ("/mouse", "turn mouse capture off (the terminal selects) or back on (wheel scrolls, drag copies)"),
            ("/help", "commands and keys"),
        ],
    ),
];

/// The menu fills these in and waits for what comes after them.
pub const NEEDS_ARGUMENT: &[&str] = &["/rename"];

/// Run while the model works; the others wait until it is done.
pub const WHILE_BUSY: &[&str] =
    &["/help", "/status", "/usage", "/thinking", "/theme", "/skills", "/diff", "/copy", "/quit", "/vim", "/mouse"];

pub fn all() -> impl Iterator<Item = (&'static str, &'static str)> {
    GROUPS.iter().flat_map(|(_, commands)| commands.iter().copied())
}

/// The words other coding agents use, so that habit does not end in "no command"; not in the menu.
pub fn meant(command: &str) -> &str {
    match command {
        "/exit" => "/quit",
        "/clear" => "/new",
        "/branch" => "/fork",
        command => command,
    }
}

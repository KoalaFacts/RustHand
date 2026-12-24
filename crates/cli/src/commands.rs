//! The subcommands that sign in and look around.

use crate::agentcli::{self, CLIS};
use crate::cli::{Login, Logout, Models};
use crate::connections;
use crate::context::git;
use crate::services::{self, places, service, Service, SERVICES};
use crate::settings::{address, provider_of, text, Config, Home};
use crate::terminal::{read_line, read_secret};
use rusthand_runtime::auth::{self, api_key, FormError, LoginOptions, Store, USAGE_URL};
use rusthand_runtime::brand::{COMMAND, VERSION};
use rusthand_runtime::errors::NetKind;
use rusthand_runtime::google;
use rusthand_runtime::providers::{ANTHROPIC, COPILOT, RESPONSES};
use rusthand_runtime::shell::{find_bash, NO_BASH};
use rusthand_runtime::util::{now, truthy};
use serde_json::Value;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// An exit code, or what went wrong.
pub type Outcome = Result<i32, Box<dyn Error + Send + Sync>>;

const NO_COPILOT: &str = "GitHub Copilot is not ported yet (PLAN.md, Phase 10).";

fn plan_line() -> String {
    format!("Using ChatGPT plan · Manage usage: {USAGE_URL}")
}

fn name_of(account: &Value) -> &str {
    account["email"].as_str().filter(|e| !e.is_empty()).or(account["subject"].as_str()).unwrap_or("unknown")
}

// ---- login -------------------------------------------------------------------------------------------------------- //
pub fn login(home: &Home, args: &Login) -> Outcome {
    if let Some(name) = &args.key_env {
        return login_key(home, args, None, name);
    }
    match (args.service.as_str(), service(&args.service)) {
        ("copilot", _) => Err(NO_COPILOT.into()),
        (_, Some(service)) if service.google() => login_google(home, args, service),
        (_, Some(service)) => login_key(home, args, Some(service), service.api_key_env),
        _ => login_chatgpt(home, args),
    }
}

fn login_chatgpt(home: &Home, args: &Login) -> Outcome {
    let store = home.store();
    let hint = remote_sign_in(args.port);
    if let Some(hint) = &hint {
        eprintln!("{hint}");
    }
    let nothing: fn(&str) = |_| {};
    let open: fn(&str) = if args.no_browser || hint.is_some() { nothing } else { auth::open_browser };
    let options =
        LoginOptions { new_account: args.new_account, port: args.port, open_browser: &open, ..LoginOptions::default() };
    let (account, first) = match auth::login(&store, &options) {
        Ok(signed_in) => signed_in,
        Err(e) => return Err(format!("Sign-in failed: {e}").into()),
    };
    println!("Signed in with ChatGPT as {}.", name_of(&account));
    if !truthy(&account["plan_usage"]) {
        println!(
            "Plan usage was not granted, so RustHand cannot use your ChatGPT plan with this sign-in. Run `{COMMAND} \
             login` again and allow it, or use your own API key (`{COMMAND} login openai`)."
        );
        return Ok(1);
    }
    if first {
        println!(
            "\nYou're using your ChatGPT plan\nRustHand's requests count toward your ChatGPT plan usage. You can cap \
             its weekly share or check your usage at {USAGE_URL}\n"
        );
    }
    println!("{}", plan_line());
    if args.default {
        home.set_default_provider(RESPONSES, &Config::new())?;
    }
    Ok(0)
}

/// On a machine reached over SSH, or in a container, the browser that signs in is on another computer, and the sign-in
/// ends at 127.0.0.1 on this one, which that browser cannot reach. What to do about it, or `None` here.
pub fn remote_sign_in(port: u16) -> Option<String> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if set("SSH_CONNECTION") || set("SSH_TTY") {
        return Some(format!(
            "This is a remote machine: the sign-in ends at 127.0.0.1:{port} here. Forward that port from your own \
             computer first (ssh -L {port}:127.0.0.1:{port} <this host>), then open the link there."
        ));
    }
    let container = ["/.dockerenv", "/run/.containerenv"].iter().any(|f| cfg!(unix) && Path::new(f).exists());
    container.then(|| {
        format!(
            "This is a container: the sign-in ends at 127.0.0.1:{port} inside it, which your browser cannot reach. \
             Sign in on your own machine instead, or publish the port."
        )
    })
}

/// The places the service's address leaves open, from the options or typed at a terminal; an error when one is missing
/// or malformed.
fn ask_places(args: &Login, service: &Service) -> Result<Vec<(&'static str, String)>, Box<dyn Error + Send + Sync>> {
    let mut out = Vec::new();
    for place in places(service) {
        let given = match place.name {
            "region" => &args.region,
            "resource" => &args.resource,
            _ => &args.project,
        };
        let value = match given {
            Some(value) => value.trim().to_string(),
            None => read_line(&format!("{} {}", service.label, place.name), &place.offered())?,
        };
        if let Some(problem) = place.problem(&value) {
            let how = if value.is_empty() { format!(" Pass --{}.", place.name) } else { String::new() };
            return Err(format!("{problem}{how}").into());
        }
        out.push((place.name, value));
    }
    Ok(out)
}

fn removed(home: &Home, dropped: &[String]) -> String {
    match dropped.is_empty() {
        true => ".".into(),
        false => {
            let path = home.settings_path();
            format!(" (removed the previous provider's {} from {}).", dropped.join(", "), path.display())
        }
    }
}

/// Point new sessions at a Vertex AI service in the person's project. Nothing is saved but that: requests are signed
/// with their Google Cloud sign-in, which Google's own tools keep.
fn login_google(home: &Home, args: &Login, service: &Service) -> Outcome {
    let places = ask_places(args, service)?;
    let dropped = home.set_default_provider(service.provider, &services::settings(service, &places, None)?)?;
    let project = places.first().map_or("", |(_, value)| value);
    println!("New sessions use {} in the project {project}{}", service.label, removed(home, &dropped));
    if let Some(problem) = google::problem() {
        eprintln!("{problem}");
    }
    Ok(0)
}

fn login_key(home: &Home, args: &Login, service: Option<&Service>, name: &str) -> Outcome {
    let label = service.map_or(name, |s| s.label);
    let mut extra = Config::new();
    if let Some(service) = service {
        let places = ask_places(args, service)?;
        let model = match (&args.deployment, service.deployment) {
            (_, false) => None,
            (Some(named), _) => Some(named.trim().to_string()),
            (None, _) => Some(read_line(&format!("{label} deployment name"), service.model)?),
        };
        extra = services::settings(service, &places, model.as_deref())?;
    }
    let key = read_secret(&format!("{label} API key (not shown): "))?;
    if key.is_empty() {
        return Err("No key given; nothing was saved.".into());
    }
    let store = home.store();
    let others = store.has_login() || SERVICES.iter().any(|s| api_key(&store, Some(s.api_key_env)).is_some());
    store.set_api_key(name, Some(&key))?;
    println!(
        "Saved in {} (only your account can read it). It is used when {name} is not set in the environment.",
        store.path.display()
    );
    let Some(service) = service else {
        println!("Name it in the settings that use it: \"api_key_env\": \"{name}\".");
        return Ok(0);
    };
    let settings = home.load_settings();
    let set = |(k, v): (&String, &Value)| k == "model" || settings.get(k) == Some(v);
    let current = provider_of(&settings) == service.provider && extra.iter().all(set);
    if args.default || (!current && !others) {
        // the only credential there is: it is used
        let dropped = home.set_default_provider(service.provider, &extra)?;
        println!("New sessions use {label}{}", removed(home, &dropped));
    } else if !current {
        let mut flags = format!("--provider {}", service.provider);
        if let Some(base) = text(&extra, "api_base") {
            flags += &format!(" --api-base {base} --api-key-env {name}");
        }
        if let Some(model) = text(&extra, "model") {
            flags += &format!(" --model {model}");
        }
        println!(
            "Use it with `{COMMAND} {flags}`, or make it the default: `{COMMAND} login {} --default`.",
            service.id
        );
    }
    Ok(0)
}

pub fn logout(home: &Home, args: &Logout) -> Outcome {
    let store = home.store();
    let key = match (&args.key_env, service(&args.service)) {
        (Some(name), _) => Some((name.as_str(), name.as_str())),
        (None, Some(service)) if service.google() => {
            return Err(
                "RustHand keeps no Google sign-in; sign out with `gcloud auth application-default revoke`.".into()
            )
        }
        (None, Some(service)) => Some((service.label, service.api_key_env)),
        (None, None) => None,
    };
    if let Some((label, name)) = key {
        match store.set_api_key(name, None)? {
            true => println!("Removed the saved {label} API key."),
            false => println!("No {label} API key is saved."),
        }
        return Ok(0);
    }
    if args.service == "copilot" {
        return Err(NO_COPILOT.into());
    }
    if !store.active()?.is_some_and(|a| truthy(&a["refresh_token"])) {
        println!("Not signed in.");
    } else if auth::logout(&store)? {
        println!("Signed out; the refresh token was revoked.");
    } else {
        println!(
            "Signed out locally, but revocation could not be confirmed. To be sure, disconnect it in ChatGPT Settings > \
             Security and login > Sign in with ChatGPT."
        );
    }
    Ok(0)
}

// ---- what there is ------------------------------------------------------------------------------------------------ //
/// Every credential RustHand could use, without showing any of them.
pub fn status(home: &Home) -> Outcome {
    let store = home.store();
    let account = store.active()?.filter(|a| truthy(&a["refresh_token"]));
    match &account {
        Some(account) => {
            println!("Signed in with ChatGPT as {}", name_of(account));
            match truthy(&account["plan_usage"]) {
                true => println!("{}", plan_line()),
                false => {
                    println!("Plan usage is not enabled for this sign-in; run `{COMMAND} login` again and allow it.")
                }
            }
            let left = account["expires_at"].as_f64().unwrap_or(0.0) - now();
            let state = if left > 0.0 { format!("valid for {} min", (left / 60.0) as i64) } else { "expired".into() };
            println!("Access token: {state} (refreshed automatically)");
        }
        None => println!("Not signed in with ChatGPT (`{COMMAND} login`)."),
    }
    let saved = store.api_keys();
    let mut names: Vec<&str> = SERVICES.iter().map(|s| s.api_key_env).filter(|n| !n.is_empty()).collect();
    names.extend(saved.keys().map(String::as_str));
    names.sort();
    names.dedup();
    let mut found = false;
    for name in names {
        let set = std::env::var_os(name).is_some_and(|v| !v.is_empty());
        if set || saved.contains_key(name) {
            println!("API key {name}: {}", if set { "environment" } else { "saved" });
            found = true;
        }
    }
    if !found {
        println!("No API keys (`{COMMAND} login openai`, `{COMMAND} login anthropic`, or the environment).");
    }
    let through = if home.gateway().is_some() { " (through the gateway in config.json)" } else { "" };
    println!("Provider of new sessions: {}{through}", provider_of(&home.load_settings()));
    println!("Credentials: {}", store.path.display());
    let program = agentcli::of(&home.load_settings()).and_then(|cli| cli.find());
    Ok(i32::from(account.is_none() && !found && program.is_none()))
}

/// Pick the connection of new sessions, or show which there are.
pub fn choose(home: &Home, wanted: Option<&str>) -> Outcome {
    if let Some(wanted) = wanted {
        let label = home.change_settings(|data| connections::choose(data, wanted))?;
        println!("New sessions use {label}.");
        if let Some(cli) = agentcli::of(&home.load_settings()).filter(|cli| cli.find().is_none()) {
            println!("{}", cli.missing());
        }
        return Ok(0);
    }
    let settings = home.load_settings();
    let active = provider_of(&settings);
    for cli in &CLIS {
        let mark = if cli.id == active { '*' } else { ' ' };
        let found = if cli.find().is_some() { "" } else { "  (not found)" };
        println!("{mark} {:<14} {}{found}", cli.id, cli.label);
    }
    let saved = settings.get("connections").and_then(Value::as_object);
    for (id, profile) in saved.into_iter().flatten() {
        if profile["config"].as_object().is_some_and(|c| agentcli::of(c).is_some()) {
            continue; // listed above
        }
        let mark = if text(&settings, "active_connection") == Some(id) { '*' } else { ' ' };
        println!("{mark} {id:<14} {}", profile["name"].as_str().unwrap_or_default());
    }
    if saved.is_none() {
        println!("* {active:<14} {}", connections::label(&connections::config_of(&settings)));
    }
    Ok(0)
}

/// Why a model list could not be loaded. Only known kinds and status codes are told: what a service says can contain
/// credentials.
pub fn discovery_error(e: &FormError) -> String {
    match e {
        FormError::Status(401, _) => "Authentication failed (HTTP 401). Check the API key or sign in again.".into(),
        FormError::Status(403, _) => "Access denied (HTTP 403). Check this credential's permissions.".into(),
        FormError::Status(status @ (404 | 405), _) => format!(
            "Model list endpoint not found or unsupported (HTTP {status}). Check the address; a model ID can still be \
             entered manually."
        ),
        FormError::Status(408 | 504, _) => "Connection check timed out. Try again later.".into(),
        FormError::Status(status, _) => {
            format!("The service could not list models (HTTP {status}). Try again later.")
        }
        FormError::Net(e) if e.kind == NetKind::Timeout => "Connection check timed out. Try again later.".into(),
        FormError::Net(_) => "Could not reach the service. Check the address, network and TLS certificates.".into(),
        FormError::Unreadable(_) => "Could not load models. This service may not support model discovery; a model ID \
             can still be entered manually."
            .into(),
    }
}

/// The models of the provider new sessions use (or --provider), with whatever credential a session would.
pub fn models(home: &Home, args: &Models) -> Outcome {
    if args.sync {
        let synced = home.sync_catalog(args.catalog_url.as_deref(), Duration::from_secs(15));
        match synced.map_err(|e| format!("Could not sync model catalog: {}", e.reason()))? {
            0 => println!("Catalog sync is disabled (`model_catalog_url` is empty) or returned no entries."),
            n => println!("Synced {n} model entries into {}.", home.0.join("models.json").display()),
        }
        return Ok(0);
    }
    let settings = home.load_settings();
    let gateway = home.gateway().filter(|_| args.provider.is_none());
    let name = args.provider.as_deref().unwrap_or(provider_of(&settings));
    if name == COPILOT {
        return Err(NO_COPILOT.into());
    }
    if let Some(cli) = agentcli::by_id(name) {
        println!("{} has its own list of models; pass one of them with --model.", cli.label);
        return Ok(0);
    }
    let (own_base, own_env) = address(name)?;
    // the address and the key variable set belong to the provider they were set for
    let mine = provider_of(&settings) == name;
    let set = |key: &str| {
        let through = gateway.as_ref().and_then(|gw| gw[key].as_str()).filter(|v| !v.is_empty());
        through.or(text(&settings, key).filter(|_| mine)).map(String::from)
    };
    let base = set("api_base").unwrap_or_else(|| own_base.into());
    let env = set("api_key_env").unwrap_or_else(|| own_env.into());
    if base.is_empty() {
        return Err("This provider has no address of its own: set \"api_base\" in config.json.".into());
    }
    let store = home.store();
    let own = base.trim_end_matches('/') == own_base.trim_end_matches('/');
    let token = match api_key(&store, Some(&env)) {
        _ if name == RESPONSES && gateway.is_none() && own && store.has_login() => sign_in_token(&store)?,
        Some(key) => key,
        None if own => {
            let mut config = Config::new();
            config.insert("provider".into(), name.into());
            return Err(home.credentials_problem(&config).unwrap_or(format!("Set {env}.")).into());
        }
        None => String::new(),
    };
    let api = if name == ANTHROPIC { ANTHROPIC } else { name };
    let listed = home.refresh_models(&token, &base, api, Duration::from_secs(60)).map_err(|e| discovery_error(&e))?;
    for m in listed.iter().filter(|m| m.get("visibility").is_none_or(|v| v == "list")) {
        let Some(slug) = m["slug"].as_str() else { continue };
        match m["display_name"].as_str().filter(|name| !name.is_empty() && *name != slug) {
            Some(name) => println!("{slug}  ({name})"),
            None => println!("{slug}"),
        }
    }
    Ok(0)
}

fn sign_in_token(store: &Store) -> Result<String, Box<dyn Error + Send + Sync>> {
    Ok(store.access_token(false)?)
}

/// The skills a session started here would be told about, and where they are looked for.
pub fn skills(home: &Home) -> Outcome {
    let cwd = std::env::current_dir()?;
    let trusted = home.trust(&cwd) == Some(true);
    let found = home.skills(&cwd, trusted);
    for s in &found {
        let about: String = s.description.chars().take(100).collect();
        println!("{}  {about}\n    {}", s.name, s.path.display());
    }
    if found.is_empty() {
        println!("No skills. A skill is a directory with a SKILL.md that opens with `name:` and `description:`, in:");
        for dir in home.skill_dirs(&cwd, trusted) {
            println!("  {}", dir.display());
        }
    }
    if !trusted {
        println!("This folder is not trusted, so its own skills are left out.");
    }
    Ok(0)
}

/// Upstream asks this in its interface only; the command serves headless use.
pub fn trust(home: &Home, trusted: bool) -> Outcome {
    let cwd = std::env::current_dir()?;
    home.set_trust(&cwd, trusted)?;
    let folder = crate::context::project_key(&cwd);
    match trusted {
        true => println!("Trusted: {folder}\nIts AGENTS.md and project skills are loaded in new sessions."),
        false => println!("Not trusted: {folder}\nIts AGENTS.md and project skills are left out."),
    }
    println!("Commands run with your own permissions either way; there is no sandbox.");
    Ok(0)
}

// ---- doctor ------------------------------------------------------------------------------------------------------- //
/// Look at the environment and at what must be private, without any API call.
pub fn doctor(home: &Home) -> Outcome {
    let mut ok = true;
    let mut row = |passed: Option<bool>, label: &str, detail: String| {
        ok &= passed != Some(false);
        let mark = match passed {
            Some(true) => "✓",
            Some(false) => "✗",
            None => "!",
        };
        println!("  {mark} {label:<16} {detail}");
    };
    let cwd = std::env::current_dir()?;
    println!("RustHand {VERSION} doctor ({} {})", std::env::consts::OS, std::env::consts::ARCH);
    match git(&cwd, &["--version"]) {
        Some(version) => row(Some(true), "git", version.trim().into()),
        None => row(None, "git", "not found (/undo snapshots disabled)".into()),
    }
    match find_bash() {
        Some(bash) if bash.is_file() => row(Some(true), "bash", bash.display().to_string()),
        Some(bash) => row(Some(false), "bash", format!("{} (from RUSTHAND_BASH) is not a file", bash.display())),
        None => row(Some(false), "bash", NO_BASH.into()),
    }
    let problem = home.new_config(&cwd, true, &Config::new()).map_or_else(Some, |cfg| home.credentials_problem(&cfg));
    match problem {
        None => row(Some(true), "credentials", "configured".into()),
        Some(_) => row(Some(false), "credentials", format!("not configured — run `{COMMAND} login` or set an API key")),
    }
    for cli in &CLIS {
        match cli.find() {
            Some(path) => row(Some(true), cli.id, path.display().to_string()),
            None => row(None, cli.id, format!("not found (no `{}` on PATH)", cli.program)),
        }
    }
    for name in ["auth.json", "web.json"] {
        if let Some((private, detail)) = privacy(&home.0.join(name)) {
            row(Some(private), name, detail);
        }
    }
    let names = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"];
    let set = names.iter().filter_map(|k| Some((k, std::env::var(k).ok().filter(|v| !v.is_empty())?)));
    let proxies: Vec<String> = set.map(|(k, v)| format!("{k}={}", hide_user(&v))).collect();
    row(Some(true), "proxy", if proxies.is_empty() { "none".into() } else { proxies.join(", ") });
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    row(Some(true), "editor", var("VISUAL").or(var("EDITOR")).unwrap_or("unset".into()));
    let terminal = match (var("WT_SESSION"), var("TERM_PROGRAM"), var("TERM")) {
        (Some(_), ..) => "Windows Terminal".into(),
        (_, Some(program), _) => program,
        (_, _, Some(term)) => term,
        _ if cfg!(windows) => "console window (Windows Terminal shows more)".into(),
        _ => "unknown (TERM is not set)".into(),
    };
    row(Some(true), "terminal", terminal);
    let own = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    let dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    match own.filter(|own| !dirs.iter().any(|d| crate::context::resolve(d) == crate::context::resolve(own))) {
        None => row(Some(true), "PATH", format!("`{COMMAND}` can be typed anywhere")),
        Some(own) => row(None, "PATH", format!("{} is not on PATH", own.display())),
    }
    let parts = ["sessions", "trace", "snapshots", "trash", "web.log"].map(|name| (name, size_of(&home.0.join(name))));
    let total: u64 = parts.iter().map(|(_, size)| size).sum();
    let shown: Vec<String> =
        parts.iter().filter(|(_, size)| *size > 0).map(|(name, size)| format!("{name} {}", bytes(*size))).collect();
    let detail = match shown.is_empty() {
        true => format!("0 B in {}", home.0.display()),
        false => format!("{} in {} ({})", bytes(total), home.0.display(), shown.join(", ")),
    };
    row(if total > 1_000_000_000 { None } else { Some(true) }, "disk", detail);
    Ok(i32::from(!ok))
}

/// Whether only its owner can read a file; `None` when it is not there. On Windows the access list inherited from the
/// user's profile decides, and moving the data directory elsewhere can open it.
fn privacy(path: &Path) -> Option<(bool, String)> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        let open = mode & 0o077 != 0;
        let how = if open { format!(" (too open; run `chmod 600 {}`)", path.display()) } else { String::new() };
        Some((!open, format!("mode {mode:o}{how}")))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        let profile = crate::context::resolve(&rusthand_runtime::brand::user_home());
        let inside = crate::context::resolve(path).starts_with(profile);
        let detail = if inside { "in your user profile" } else { "outside your user profile: check who can read it" };
        Some((inside, detail.into()))
    }
}

/// A proxy address without its user name and password. They end at the last `@`: a password may hold any other sign
/// without being encoded, and such a setting works.
fn hide_user(proxy: &str) -> String {
    let start = proxy.find("://").map_or(0, |at| at + 3);
    match proxy.rfind('@').filter(|at| *at >= start) {
        Some(at) => format!("{}***{}", &proxy[..start], &proxy[at..]),
        None => proxy.into(),
    }
}

/// Bytes in a file, or in all files under a folder. Links are not followed.
pub fn size_of(path: &Path) -> u64 {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            std::fs::read_dir(path).into_iter().flatten().flatten().map(|e| size_of(&e.path())).sum()
        }
        Ok(meta) => meta.len(),
        Err(_) => 0,
    }
}

pub fn bytes(n: u64) -> String {
    let mut size = n as f64;
    for unit in ["B", "KB", "MB"] {
        if size < 1024.0 {
            return if unit == "B" { format!("{n} B") } else { format!("{size:.1} {unit}") };
        }
        size /= 1024.0;
    }
    format!("{size:.1} GB")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxies_are_shown_without_their_password() {
        for (given, want) in [
            ("http://user:p@ss#/?@proxy:8080", "http://***@proxy:8080"),
            ("user:pw@proxy:1", "***@proxy:1"),
            ("http://proxy:8080", "http://proxy:8080"),
            ("localhost,.example", "localhost,.example"),
        ] {
            assert_eq!(hide_user(given), want);
        }
        assert_eq!((bytes(12), bytes(1536), bytes(3 << 30)), ("12 B".into(), "1.5 KB".into(), "3.0 GB".into()));
    }
}
